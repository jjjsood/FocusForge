// SPDX-License-Identifier: GPL-3.0-only

//! The VRAM working-set budget: how many tiles `crate::stack_tile`'s
//! pipeline keeps in flight on the device, the device-side twin of the tile
//! scheduler's host-memory budget. Names no `wgpu` type, so it is not
//! feature-gated.
//!
//! **Probe.** wgpu 30 exposes no adapter memory size
//! (gfx-rs/wgpu#2447), so [`probe_budget`] allocates and backs off:
//! from a start request ([`PROBE_START_MULTIPLE`] x
//! [`DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT`] unless the caller starts lower, as
//! it does on integrated graphics), halved per refusal down to
//! [`PROBE_MIN_DEVICE_BYTES`], at most [`PROBE_MAX_ATTEMPTS`] tries.
//! [`buffer_limit_shortfalls`] checks single buffers.
//!
//! **One frame's intermediates plus the tile's fixed buffers.** wgpu does not
//! promise that a dropped `wgpu::Buffer` is reclaimed before a later poll,
//! yet on wgpu 29.0.4 and 30.0.2 the device peak of a tile measures flat in
//! frame count (8, 32 and 128 frames), so [`device_bytes_per_tile`] takes no
//! frame count. `tests/harness/budget_gpu.rs` fails if a driver stops
//! reclaiming, and holds every method's model between the allocator's peak and
//! 1.25 times it at each planned side: 1.17 (warped) and 1.23 (unwarped) for
//! the Laplacian; from 1 MP, 1.00 to 1.01 for depth map and 1.00 to 1.10 for
//! weighted average.
//!
//! **Integrated adapters.** A warped tile's counted device memory reaches
//! 1.13 times its model and an unwarped one's 0.92 times: [`gate_bytes`]
//! admits permit bytes up to the device budget divided by 1.5, and
//! [`permit_bytes`] charges an unwarped tile or an ECC session 0.98 / 1.5 of
//! its model, so a warped 1152 px tile runs two at a time and an unwarped one
//! four. The gate sums the bytes of its live permits ([`byte_sum_admission`]).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use focusforge_core::gpu::FuseMethod;
use focusforge_core::host::HostFacts;
use focusforge_core::params::Provenance;
use focusforge_core::tile::SampleFormat;

use crate::limits::LimitShortfall;
use crate::pack::packed_len;
use crate::warp_coords::ROW_BYTES;

/// The device-side twin of `scheduler::DEFAULT_MAX_BYTES_IN_FLIGHT`, with the
/// same stated reasoning: wgpu exposes no real VRAM size to derive this from.
pub const DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT: u64 = 1 << 30;

/// The device budget an integrated adapter has while no stage has claimed
/// device bytes.
pub const UNCLAIMED_FLOOR: u64 = DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT;

/// The most device budget an integrated adapter gets, however many bytes the
/// stages claim: a claim above it is clamped. Same-binary runs with a budget
/// above about 1 GiB were slower on a Ryzen 7000 iGPU and flat on an Intel
/// UHD 620, so in practice the budget in force is this value.
///
/// A 4 GiB ceiling with one tile per host thread was 11 to 14 % faster for
/// Laplace on the UHD 620 but 7 % slower for aligned depth map (aligned weighted
/// average 6 %, within run spread), and up to 10 % slower on the Ryzen iGPU when
/// the GPU is forced.
pub const INTEGRATED_BUDGET_CAP_BYTES: u64 = 1 << 30;

/// The divisor of the share of usable RAM an integrated adapter's cap may be:
/// a quarter of the memory the process can use.
const INTEGRATED_RAM_SHARE_DIVISOR: u64 = 4;

/// The integrated cap for a host: [`INTEGRATED_BUDGET_CAP_BYTES`], or a
/// quarter of the usable RAM when that is less, never below
/// [`PROBE_MIN_DEVICE_BYTES`]. A host whose RAM could not be read (usable
/// memory 0) keeps [`INTEGRATED_BUDGET_CAP_BYTES`].
pub fn integrated_cap_for(facts: &HostFacts) -> u64 {
    match facts.usable_memory() {
        0 => INTEGRATED_BUDGET_CAP_BYTES,
        usable => (usable / INTEGRATED_RAM_SHARE_DIVISOR)
            .clamp(PROBE_MIN_DEVICE_BYTES, INTEGRATED_BUDGET_CAP_BYTES),
    }
}

/// The integrated budget in force: the larger of `floor` and the bytes
/// `claimed`, held to `cap`.
fn integrated_budget_bytes(floor: u64, claimed: u64, cap: u64) -> u64 {
    floor.max(claimed).min(cap)
}

/// The uniform and parameter buffers of a weighted-average tile, plus the
/// rounding the allocator adds to each live buffer. The pooled uniforms are
/// reused by every frame, so this does not grow with the frame count; 1 MiB
/// leaves room for a driver that rounds each of the tile's two dozen buffers
/// up to 64 KiB.
const PARAMS_SLACK_BYTES: u64 = 1 << 20;

/// `w*h*spp*4` bytes -- one resident `f32` plane at `spp` samples per pixel.
fn plane(w: u64, h: u64, spp: u64) -> u64 {
    w * h * spp * 4
}

/// `ceil(w*h*spp/2)*4` bytes -- one packed-`u32` buffer of `w*h*spp` `u16`
/// samples, exactly [`crate::pack::packed_len`]'s own byte length.
fn packed(w: u64, h: u64, spp: u64) -> u64 {
    packed_len((w * h * spp) as usize) as u64
}

/// One transferred frame buffer (upload or warp destination) at `format`:
/// packed `u16`s, or a plane of `f32`s.
fn transfer(w: u64, h: u64, spp: u64, format: SampleFormat) -> u64 {
    match format {
        SampleFormat::U16 => packed(w, h, spp),
        SampleFormat::F32 => plane(w, h, spp),
    }
}

/// `(w_k, h_k)` for `k = 0..=levels`: `dims[0]` is the tile's own
/// `(width, height)`, and every following entry is the previous one's
/// `div_ceil(2)` halving -- the same chain `gaussian_levels_gpu` walks via
/// `pyramid::reduce`.
fn level_dims(width: u32, height: u32, levels: u32) -> Vec<(u64, u64)> {
    let mut dims = Vec::with_capacity(levels as usize + 1);
    let mut w = u64::from(width);
    let mut h = u64::from(height);
    dims.push((w, h));
    for _ in 0..levels {
        w = w.div_ceil(2);
        h = h.div_ceil(2);
        dims.push((w, h));
    }
    dims
}

/// Every byte one `warp_fuse_tile_gpu` call allocates on the device for a
/// single frame's contribution: the warp destination / identity upload, the
/// warped-only row records and re-uploaded source, the `f32` base plane, and
/// every reduce and per-level (expand/laplacian/score) intermediate the
/// pyramid builds while folding this one frame in. On [`SampleFormat::F32`]
/// the upload or warp destination is the base plane itself.
fn per_frame_bytes(
    width: u32,
    height: u32,
    spp: u32,
    levels: u32,
    warped: bool,
    format: SampleFormat,
) -> u64 {
    let dims = level_dims(width, height, levels);
    let spp64 = u64::from(spp);
    let (w0, h0) = dims[0];

    // Warp destination buffer / identity-transform upload, and the source
    // `crate::transfer::upload_tile` re-uploads when warped.
    let mut total = transfer(w0, h0, spp64, format);

    if warped {
        // Row records of the warp kernel, one per destination row.
        total += ROW_BYTES as u64 * h0;
        // Re-uploaded source; a model, not a bound, for a large transform
        // whose `Transform::source_footprint` read rect exceeds the
        // destination rect.
        total += transfer(w0, h0, spp64, format);
        // Eligibility mask (one `u32` per pixel) per level and for the residual.
        total += dims.iter().map(|&(w, h)| 4 * w * h).sum::<u64>();
    }

    // The `f32` base plane, via `plane_from_packed`.
    if format == SampleFormat::U16 {
        total += plane(w0, h0, spp64);
    }

    // Reduce: `k = 1..=levels`, `plane(w_k,h_{k-1}) + plane(w_k,h_k)`.
    for k in 1..=(levels as usize) {
        let (wk, hk) = dims[k];
        let (_, hk_minus_1) = dims[k - 1];
        total += plane(wk, hk_minus_1, spp64) + plane(wk, hk, spp64);
    }

    // Per level `k = 0..levels`: expand pair, Laplacian, two score buffers.
    for k in 0..(levels as usize) {
        let (wk, hk) = dims[k];
        let (_, hk_plus_1) = dims[k + 1];
        // Expand pair.
        total += plane(wk, hk_plus_1, spp64) + plane(wk, hk, spp64);
        // Laplacian.
        total += plane(wk, hk, spp64);
        // Score rows + cols.
        total += 2 * 4 * wk * hk;
    }

    total
}

/// Every byte one `warp_fuse_tile_gpu` call allocates on the device exactly
/// once per tile, independent of frame count: the running best level and its
/// interleaved `(score, winner)` plane per level, the residual sum pair and
/// its eligible-frame count, the collapse's expand-and-add per level, the packed
/// output, and the tile's two readback staging buffers.
fn once_per_tile_bytes(width: u32, height: u32, spp: u32, levels: u32) -> u64 {
    let dims = level_dims(width, height, levels);
    let spp64 = u64::from(spp);
    let (w0, h0) = dims[0];
    let mut total = 0u64;

    // Running best level + interleaved (score, winner) plane, per level.
    for &(wk, hk) in dims.iter().take(levels as usize) {
        total += plane(wk, hk, spp64) + 8 * wk * hk;
    }

    // Residual sum and its compensation term, at the coarsest level.
    let (wl, hl) = dims[levels as usize];
    total += 2 * plane(wl, hl, spp64);
    // Eligible-frame count per residual pixel.
    total += 4 * wl * hl;

    // Collapse: expand pair + add, per level.
    for k in 0..(levels as usize) {
        let (wk, hk) = dims[k];
        let (_, hk_plus_1) = dims[k + 1];
        total += plane(wk, hk_plus_1, spp64) + plane(wk, hk, spp64);
        total += plane(wk, hk, spp64);
    }

    // Packed output.
    total += packed(w0, h0, spp64);

    // Two readback staging buffers.
    total += packed(w0, h0, spp64);
    total += 8 * w0 * h0;

    total
}

/// The device bytes one `crate::stack_tile::warp_fuse_tile_gpu` call holds
/// at its peak for a `width x height` rect at `spp` samples per pixel and
/// `levels` pyramid depth, independent of frame count: one frame's
/// intermediates plus the tile's fixed buffers. A 512x512, 3 spp, 5-level
/// warped tile peaks at 40.2 MB over the allocator baseline; the model says
/// 46.8 MB (1.17 times; unwarped 1.23 times at every planned side, on
/// integrated and discrete adapters alike). `warped` is one flag for the whole
/// tile, in the conservative direction.
///
/// Two exclusions: the 16-32 B uniform params buffers (held per tile in
/// `crate::fuse::TileBatch`, by content or by label and length, so a frame
/// after the tile's first adds none) are under 0.1% of the sum, and the
/// warped-source term is a model, not a bound, for the reason named there.
/// Every other term dominates both by orders of magnitude.
pub fn device_bytes_per_tile(
    width: u32,
    height: u32,
    spp: u32,
    levels: u32,
    warped: bool,
    format: SampleFormat,
) -> u64 {
    let per_frame = per_frame_bytes(width, height, spp, levels, warped, format);
    let once = once_per_tile_bytes(width, height, spp, levels);
    per_frame + once
}

/// The device bytes one weighted-average tile holds at its peak for a
/// `width x height` rect at `spp`, independent of frame count: one frame's
/// upload, detail plane, score and weight, plus the accumulators and readback.
/// `warped` is one conservative flag for the tile. A frame's fresh buffers
/// count twice: wgpu stages every upload in a copy of its own, so one upload
/// pair is live, which the per-frame wait holds on a discrete adapter too.
/// The model is at most 1.10 times the measured peak for tiles of 1 MP or more
/// and 1.23 times for smaller ones; the high ends come from a pair freed early.
pub fn weighted_average_bytes_per_tile(
    width: u32,
    height: u32,
    spp: u32,
    warped: bool,
    format: SampleFormat,
) -> u64 {
    let (w, h, s) = (u64::from(width), u64::from(height), u64::from(spp));
    let (half_w, half_h) = (w.div_ceil(2), h.div_ceil(2));

    // Per frame: the upload (twice), the warped-only destination, row records
    // and eligibility masks (the masks twice), the base plane, one reduce and
    // one expand pair, the detail plane, the score's row sums and scores, and
    // the weight plane.
    let upload = transfer(w, h, s, format);
    let mut total = 2 * upload;
    if warped {
        total += upload + ROW_BYTES as u64 * h + 2 * 4 * w * h;
    }
    if format == SampleFormat::U16 {
        total += plane(w, h, s);
    }
    total += plane(half_w, h, s) + plane(half_w, half_h, s);
    total += plane(w, half_h, s) + plane(w, h, s);
    total += plane(w, h, s);
    total += 2 * 4 * w * h;
    total += 4 * w * h;

    // Once per tile: the numerator and plain-sum planes, the `{best, winner}`
    // and `{den, count}` state, the blended plane, and the readback (a packed
    // output and its staging buffer for `u16`, a plane for `f32`, and the
    // state's staging buffer).
    total += 2 * plane(w, h, s) + 2 * 8 * w * h + plane(w, h, s);
    total += match format {
        SampleFormat::U16 => 2 * packed(w, h, s),
        SampleFormat::F32 => plane(w, h, s),
    };
    total += 8 * w * h;
    total + PARAMS_SLACK_BYTES
}

/// The device bytes one depth-map tile holds at its peak for a `width x height`
/// rect at `spp`, independent of frame count and radii: one frame's upload,
/// detail plane, integer score and one-channel smoothed score, plus the
/// `{score, winner}` state, the winning samples and the readback. `warped` and
/// the twice-counted fresh buffers follow [`weighted_average_bytes_per_tile`].
/// A warp adds an eighth of an upload for its source's footprint. Tiles of 1 MP
/// or more measure 1.001 to 1.007 times under the model, 0.2 to 1 MP up to 1.03
/// times, a 48x200 sliver 1.9 times (the slack), alike on both adapter kinds.
pub fn depth_map_bytes_per_tile(
    width: u32,
    height: u32,
    spp: u32,
    warped: bool,
    format: SampleFormat,
) -> u64 {
    let (w, h, s) = (u64::from(width), u64::from(height), u64::from(spp));
    let (half_w, half_h) = (w.div_ceil(2), h.div_ceil(2));

    // Per frame: the upload (twice), the warped-only destination, row records
    // and eligibility masks, the base plane, one reduce and one expand pair,
    // the detail plane, and the row sums and scores of the integer and the
    // `f32` score.
    let upload = transfer(w, h, s, format);
    let mut total = 2 * upload;
    if warped {
        total += upload + ROW_BYTES as u64 * h + 2 * 4 * w * h;
        // A warp reads a source wider than the rect, in four upload-sized
        // buffers (two uploads, two staging copies): 2 % wider for a 0.4
        // degree rotation with 0.5 % scale at 1600 px. An eighth of an upload
        // covers 3 % wider.
        total += upload / 8;
    }
    if format == SampleFormat::U16 {
        total += plane(w, h, s);
    }
    total += plane(half_w, h, s) + plane(half_w, half_h, s);
    total += plane(w, half_h, s) + plane(w, h, s);
    total += plane(w, h, s);
    total += 2 * 4 * w * h + 2 * 4 * w * h;

    // Once per tile: the `{score, winner}` state, the winning samples, the
    // readback (a packed output and its staging buffer for `u16`, a plane for
    // `f32`) and the state's staging buffer.
    total += 8 * w * h + plane(w, h, s);
    total += match format {
        SampleFormat::U16 => 2 * packed(w, h, s),
        SampleFormat::F32 => plane(w, h, s),
    };
    total += 8 * w * h;
    total + PARAMS_SLACK_BYTES
}

/// Bytes per pixel of the range projection's buffers: the luma range (16),
/// the violation state (8), the vote's choice (8), the picked sample (16) and
/// three `u32` mask planes (violated, eroded, opened).
const RANGE_PROJECTION_BYTES_PER_PIXEL: u64 = 16 + 8 + 8 + 16 + 3 * 4;

/// The device bytes range projection adds to one `width x height` tile, over
/// [`device_bytes_per_tile`]: its buffers, allocated once per tile, the row
/// half-widths of the widest opening (17 `u32`), the bitset of the
/// `frame_count` frames the opened pixels need (one bit a frame) and its
/// readback staging copy, and, when `warped`, the coverage mask of the one
/// frame in flight (one `u32` per pixel). An unwarped tile on a discrete
/// adapter measures up to 1.27 times under the model because one 8 B/px buffer
/// is freed before the readback peak; an integrated adapter holds 1.22 times.
pub fn range_projection_bytes(width: u32, height: u32, warped: bool, frame_count: usize) -> u64 {
    let pixels = u64::from(width) * u64::from(height);
    let mask = if warped { 4 * pixels } else { 0 };
    let needed = 4 * frame_count.div_ceil(32) as u64;
    RANGE_PROJECTION_BYTES_PER_PIXEL * pixels + mask + 4 * 17 + 2 * needed
}

/// The device bytes of one frame tile's focus score at `width x height`:
/// the packed upload, the base plane, the two reduce and the two expand
/// passes, the detail plane, the score's row sums and scores, and the
/// readback staging buffer.
pub fn sharpness_bytes_per_tile(width: u32, height: u32, spp: u32) -> u64 {
    let (w, h, s) = (u64::from(width), u64::from(height), u64::from(spp));
    let (half_w, half_h) = (w.div_ceil(2), h.div_ceil(2));
    packed(w, h, s)
        + plane(w, h, s)
        + plane(half_w, h, s)
        + plane(half_w, half_h, s)
        + 3 * plane(w, h, s)
        + 3 * plane(w, h, 1)
}

/// The account of a `width x height` tile whose `bytes` exceed the device
/// `budget` and so runs on the host; `None` when it fits.
pub fn tile_shortfall_message(width: u32, height: u32, bytes: u64, budget: u64) -> Option<String> {
    (bytes > budget).then(|| {
        format!(
            "one {width}x{height} tile needs {bytes} B on the device, above the device budget of \
             {budget} B; continuing on the CPU path"
        )
    })
}

/// Bytes per pixel of range projection's widest buffers, the luma range and
/// the picked sample.
const RANGE_PROJECTION_WIDEST_BYTES_PER_PIXEL: u64 = 16;

/// Whether `method` runs range projection after the fuse.
pub fn projects_range(method: FuseMethod) -> bool {
    matches!(
        method,
        FuseMethod::Laplacian {
            range_projection: Some(_),
            ..
        }
    )
}

/// The single largest buffer one `warp_fuse_tile_gpu` call allocates, at any
/// realistic geometry: the larger of the `f32` base plane and the per-pixel
/// coordinate buffer a non-affine transform uploads over the whole read rect,
/// and with `range_projection` that projection's widest buffers. Sound to
/// check against both hard limits with one number because `max_buffer_size` is
/// never below `max_storage_buffer_binding_size` in `downlevel_defaults()`.
pub fn largest_buffer_bytes(width: u32, height: u32, spp: u32, range_projection: bool) -> u64 {
    let (w, h) = (u64::from(width), u64::from(height));
    let projection = if range_projection {
        RANGE_PROJECTION_WIDEST_BYTES_PER_PIXEL
    } else {
        0
    };
    plane(w, h, u64::from(spp))
        .max(w * h * crate::warp_coords::COORD_BYTES as u64)
        .max(w * h * projection)
}

/// The tile scheduler's `in_flight_for_budget`, by shape: floored at 1 so a
/// budget smaller than one tile still progresses, and capped at `cap`
/// (`available_parallelism()`, as the scheduler passes it; floored at 1).
pub fn tiles_in_flight_for_budget(bytes_per_tile: u64, max_device_bytes: u64, cap: usize) -> usize {
    let cap = cap.max(1);
    if bytes_per_tile == 0 {
        return cap;
    }
    let raw = (max_device_bytes / bytes_per_tile).max(1);
    raw.min(cap as u64) as usize
}

/// The device bytes of one frame kept resident for a range-projection second
/// pass: the frame as the transfer produced it, packed `u16` or the `f32`
/// plane.
pub fn resident_frame_bytes(width: u32, height: u32, spp: u32, format: SampleFormat) -> u64 {
    transfer(u64::from(width), u64::from(height), u64::from(spp), format)
}

/// How many of a tile's `frame_count` frames of `frame_bytes` each the tile
/// may keep resident: the frames that fit the room a tile has beside its own
/// `tile_bytes` when `max_bytes` is shared by the tiles in flight, so keeping
/// them never lowers [`tiles_in_flight_for_budget`].
pub fn resident_frame_count(
    tile_bytes: u64,
    frame_bytes: u64,
    frame_count: usize,
    max_bytes: u64,
    cap: usize,
) -> usize {
    if frame_bytes == 0 {
        return 0;
    }
    let in_flight = tiles_in_flight_for_budget(tile_bytes, max_bytes, cap) as u64;
    let room = (max_bytes / in_flight).saturating_sub(tile_bytes);
    (room / frame_bytes).min(frame_count as u64) as usize
}

/// Whether a tile of `entering_bytes` may join `live_count` live tiles that
/// hold `live_bytes`: the gate is empty, or the count is under `cap` and the
/// bytes fit `max_bytes`. An empty gate admits a tile above the budget, so a
/// budget smaller than one tile still progresses.
pub fn byte_sum_admission(
    live_count: usize,
    live_bytes: u64,
    entering_bytes: u64,
    max_bytes: u64,
    cap: usize,
) -> bool {
    live_count == 0 || (live_count < cap && live_bytes.saturating_add(entering_bytes) <= max_bytes)
}

/// The percentage of a warped tile's modelled bytes an integrated adapter's
/// gate budgets for. With the per-frame wait, a 1152 px warped tile grows an
/// Intel UHD 620's counted device memory by 1.13 times its model and its
/// allocator peak stays at 0.99 times the model from 4 to 64 frames; at 1.5
/// the warped fuse window of a 45 MP stack peaks near 0.8 of the budget and
/// the warm fuse stage takes about 55 s.
const INTEGRATED_USE_PERCENT_OF_MODEL: u64 = 150;

/// The modelled bytes the permit gate admits at once: the device budget on a
/// discrete adapter, the budget scaled down by what an `integrated` adapter's
/// allocator measures above the model.
pub fn gate_bytes(device_bytes: u64, integrated: bool) -> u64 {
    if integrated {
        (u128::from(device_bytes) * 100 / u128::from(INTEGRATED_USE_PERCENT_OF_MODEL)) as u64
    } else {
        device_bytes
    }
}

/// The device budget at which an integrated adapter's gate admits exactly
/// `tiles_in_flight` permits of one tile of `model_bytes`: the inverse of
/// [`gate_bytes`] over those permits' bytes, rounded up. Saturates at
/// `u64::MAX`.
pub fn integrated_device_budget(model_bytes: u64, warped: bool, tiles_in_flight: usize) -> u64 {
    let permits =
        u128::from(tiles_in_flight as u64) * u128::from(permit_bytes(model_bytes, warped, true));
    let budget = (permits * u128::from(INTEGRATED_USE_PERCENT_OF_MODEL)).div_ceil(100);
    u64::try_from(budget).unwrap_or(u64::MAX)
}

/// The percentage of an unwarped tile's modelled bytes an integrated
/// adapter's gate budgets for. A 1152 px unwarped tile grows an Intel UHD
/// 620's counted device memory by 0.92 times its model; at 0.98 the unwarped
/// fuse window of a 45 MP stack peaks at 0.96 of the budget with up to seven
/// tiles in flight, and the warm fuse stage takes about 37 s.
const INTEGRATED_UNWARPED_USE_PERCENT_OF_MODEL: u64 = 98;

/// The bytes a permit holds against [`gate_bytes`]: the modelled bytes, and on
/// an integrated adapter an unwarped tile's or an ECC session's (charged as
/// an unwarped tile) scaled by the unwarped factor over the warped one, so the
/// gate that budgets warped tiles at 150 % of their model budgets unwarped
/// ones at 98 %.
pub fn permit_bytes(model_bytes: u64, warped: bool, integrated: bool) -> u64 {
    if integrated && !warped {
        (u128::from(model_bytes) * u128::from(INTEGRATED_UNWARPED_USE_PERCENT_OF_MODEL))
            .div_ceil(u128::from(INTEGRATED_USE_PERCENT_OF_MODEL)) as u64
    } else {
        model_bytes
    }
}

/// Every hard device limit `largest` (one buffer's byte size) exceeds.
/// Plain `u64` limits in (both wgpu fields are `u64` in wgpu 30), so it is
/// unit-testable without a GPU.
pub fn buffer_limit_shortfalls(
    largest: u64,
    max_storage_buffer_binding_size: u64,
    max_buffer_size: u64,
) -> Vec<LimitShortfall> {
    let mut out = Vec::new();
    if largest > max_storage_buffer_binding_size {
        out.push(LimitShortfall {
            limit: "max_storage_buffer_binding_size",
            required: largest,
            available: max_storage_buffer_binding_size,
        });
    }
    if largest > max_buffer_size {
        out.push(LimitShortfall {
            limit: "max_buffer_size",
            required: largest,
            available: max_buffer_size,
        });
    }
    out
}

/// The largest square read-rect side that [`buffer_limit_shortfalls`] (over
/// [`largest_buffer_bytes`], with or without `range_projection`) accepts under
/// the given limits. The 1-D dispatch
/// is folded into rows (`crate::pipeline::linear_groups`), so no workgroup
/// limit bounds it.
pub fn max_tile_side(
    samples_per_pixel: u32,
    range_projection: bool,
    max_storage_buffer_binding_size: u64,
    max_buffer_size: u64,
) -> u32 {
    let bytes_per_pixel = largest_buffer_bytes(1, 1, samples_per_pixel.max(1), range_projection);
    let by_buffer = max_storage_buffer_binding_size.min(max_buffer_size) / bytes_per_pixel;
    u32::try_from(by_buffer.isqrt()).unwrap_or(u32::MAX)
}

/// The device-side VRAM working-set budget: a byte count and where it came
/// from. Mirrors `HostBudget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceBudget {
    bytes: u64,
    provenance: Provenance,
}

impl DeviceBudget {
    /// A budget [`probe_budget`] actually settled on.
    pub fn probed(bytes: u64) -> Self {
        DeviceBudget {
            bytes,
            provenance: Provenance::Host,
        }
    }

    /// A caller-supplied budget: never probes -- the constructor
    /// `GpuBackend::with_max_device_bytes` uses for a test that needs an
    /// explicit ceiling without touching the real device, mirroring
    /// `HostBudget::explicit`.
    pub fn explicit(bytes: u64) -> Self {
        DeviceBudget {
            bytes,
            provenance: Provenance::Explicit,
        }
    }

    /// Applies a ceiling: lowers to `ceiling` (reported `Explicit`) only when
    /// it is below the current value; otherwise changes nothing, provenance
    /// included. Same rule as `HostBudget::capped_to`.
    pub fn capped_to(self, ceiling: Option<u64>) -> Self {
        match ceiling {
            Some(ceiling) if ceiling < self.bytes => DeviceBudget {
                bytes: ceiling,
                provenance: Provenance::Explicit,
            },
            _ => self,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn provenance(&self) -> Provenance {
        self.provenance
    }
}

/// The optimistic starting multiple of [`DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT`]
/// [`probe_budget`] first asks for on every adapter but an integrated one --
/// bounded, not unbounded, because a Vulkan adapter without
/// `VK_EXT_memory_budget` never refuses at all, so an unbounded start would
/// settle at "as much as possible" instead of a stated ceiling. The in-flight *tile* count stays
/// capped independently by `VramBudget`'s `cap` field.
pub const PROBE_START_MULTIPLE: u64 = 8;

/// The floor the probe backs off to and stops: one `max_buffer_size` chunk
/// at `downlevel_defaults()` (`crate::limits::required_limits`,
/// `wgpu::Limits::downlevel_defaults().max_buffer_size == 256 MiB`).
pub const PROBE_MIN_DEVICE_BYTES: u64 = 256 << 20;

/// The number of attempts [`probe_budget`] makes before giving up -- exactly
/// the number of halvings from `PROBE_START_MULTIPLE *
/// DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT` (8 GiB) down to
/// [`PROBE_MIN_DEVICE_BYTES`] (256 MiB), inclusive of the first,
/// unhalved attempt: `8 GiB / 256 MiB == 32 == 2^5`, five halvings plus the
/// initial request is six attempts. Derived from the other two constants
/// rather than picked independently.
pub const PROBE_MAX_ATTEMPTS: u32 = 6;

/// What [`probe_budget`] settled on: a byte count and how many attempts it
/// took, or -- refused all the way down to [`PROBE_MIN_DEVICE_BYTES`] -- the
/// floor and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Settled { bytes: u64, attempts: u32 },
    Exhausted { floor: u64, detail: String },
}

/// Allocate-and-back-off: starts at `start`, halving on each refusal down to
/// `PROBE_MIN_DEVICE_BYTES`, for at most `PROBE_MAX_ATTEMPTS` attempts. The
/// request never grows after a refusal, so it cannot oscillate.
/// `try_reserve` attempts to reserve that many bytes on the device and
/// returns `Err` naming why on refusal.
pub fn probe_budget(
    start: u64,
    mut try_reserve: impl FnMut(u64) -> Result<(), String>,
) -> ProbeOutcome {
    let mut request = start;
    let mut last_detail = String::new();
    for attempt in 1..=PROBE_MAX_ATTEMPTS {
        match try_reserve(request) {
            Ok(()) => {
                return ProbeOutcome::Settled {
                    bytes: request,
                    attempts: attempt,
                };
            }
            Err(detail) => {
                last_detail = detail;
                if request <= PROBE_MIN_DEVICE_BYTES {
                    break;
                }
                request = (request / 2).max(PROBE_MIN_DEVICE_BYTES);
            }
        }
    }
    ProbeOutcome::Exhausted {
        floor: PROBE_MIN_DEVICE_BYTES,
        detail: last_detail,
    }
}

/// Whether a permit counts toward the gate's live count or only toward its
/// byte sum.
#[derive(Clone, Copy)]
enum PermitKind {
    Live,
    Resident,
}

/// An RAII permit that owns its budget, so a holder may outlive the call that
/// admitted it (an ECC session). Dropping it always releases what it counted
/// and wakes every waiter, an early `?` return included.
pub struct OwnedPermit {
    budget: Arc<VramBudget>,
    bytes: u64,
    kind: PermitKind,
}

impl Drop for OwnedPermit {
    fn drop(&mut self) {
        self.budget.release(self.bytes, self.kind);
    }
}

/// Bytes and permits the budget currently admits against, live and resident.
#[derive(Default)]
struct Gate {
    /// Permits from [`VramBudget::acquire_owned`].
    live_count: usize,
    live_bytes: u64,
    /// Permits from [`VramBudget::acquire_resident`].
    resident_bytes: u64,
    /// The device bytes held by live [`BudgetClaim`]s.
    claimed: u64,
    /// The tile count a refusal lowered the gate to; `None` admits up to the
    /// budget's `cap`.
    lowered: Option<usize>,
    /// Each lowering as `(live count at the refusal, new limit)`.
    reductions: Vec<(usize, usize)>,
}

impl Gate {
    fn admits(&self, entering_bytes: u64, max_bytes: u64, cap: usize) -> bool {
        byte_sum_admission(
            self.live_count,
            self.live_bytes.saturating_add(self.resident_bytes),
            entering_bytes,
            max_bytes,
            cap,
        )
    }
}

/// Device bytes one stage has claimed from an integrated adapter's budget;
/// dropping it returns them and wakes every waiter.
pub struct BudgetClaim {
    budget: Arc<VramBudget>,
    bytes: u64,
}

impl Drop for BudgetClaim {
    fn drop(&mut self) {
        let mut gate = self.budget.in_flight.lock().unwrap();
        gate.claimed = gate.claimed.saturating_sub(self.bytes);
        self.budget.condvar.notify_all();
    }
}

/// A counting gate bounding how many tiles' device allocations are live at
/// once, mirroring the tile scheduler's host-memory budget one crate over.
/// Blocking a rayon worker inside [`Self::acquire_owned`] cannot deadlock here:
/// the permit is released by an RAII guard on the same thread, nothing
/// nested inside the permit region re-enters the pool, and the scheduler's
/// pool always has at least one thread.
///
/// A tile is admitted while the bytes of the live permits, the resident
/// bytes ([`Self::acquire_resident`]) and its own fit the budget
/// ([`byte_sum_admission`]), so tiles of different sizes share it exactly; a
/// tile above the budget runs alone, however many bytes are resident.
///
/// The budget in force ([`Self::device_budget`]) is `base` capped to
/// `ceiling` on a discrete or other adapter. On an integrated adapter `base`
/// is the floor and the budget is the larger of it and the sum of the live
/// [`BudgetClaim`]s, held to the integrated cap
/// ([`INTEGRATED_BUDGET_CAP_BYTES`] unless [`Self::with_integrated_cap`] lowers
/// it) and then capped to `ceiling`.
pub struct VramBudget {
    base: DeviceBudget,
    ceiling: Option<u64>,
    integrated: bool,
    integrated_cap: u64,
    cap: usize,
    in_flight: Mutex<Gate>,
    condvar: Condvar,
    peak: AtomicUsize,
}

impl VramBudget {
    /// `cap` is `std::thread::available_parallelism()` (unwrap_or 1) at
    /// construction time, the same source the scheduler's own budget reads.
    pub fn new(base: DeviceBudget, ceiling: Option<u64>, integrated: bool) -> Self {
        let cap = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        VramBudget {
            base,
            ceiling,
            integrated,
            integrated_cap: INTEGRATED_BUDGET_CAP_BYTES,
            cap,
            in_flight: Mutex::new(Gate::default()),
            condvar: Condvar::new(),
            peak: AtomicUsize::new(0),
        }
    }

    /// Replaces the integrated cap, which [`Self::new`] sets to
    /// [`INTEGRATED_BUDGET_CAP_BYTES`]. Adapters other than integrated ones
    /// ignore it.
    pub fn with_integrated_cap(mut self, integrated_cap: u64) -> Self {
        self.integrated_cap = integrated_cap;
        self
    }

    fn in_force(&self, gate: &Gate) -> DeviceBudget {
        self.in_force_with(gate.claimed)
    }

    fn in_force_with(&self, claimed: u64) -> DeviceBudget {
        if self.integrated {
            let bytes = integrated_budget_bytes(self.base.bytes(), claimed, self.integrated_cap);
            DeviceBudget::probed(bytes).capped_to(self.ceiling)
        } else {
            self.base.capped_to(self.ceiling)
        }
    }

    fn gate_limit(&self, gate: &Gate) -> u64 {
        gate_bytes(self.in_force(gate).bytes(), self.integrated)
    }

    fn count_limit(&self, gate: &Gate) -> usize {
        gate.lowered.unwrap_or(self.cap)
    }

    /// The device budget in force now, and where it came from.
    pub fn device_budget(&self) -> DeviceBudget {
        self.in_force(&self.in_flight.lock().unwrap())
    }

    /// The budget the backend started from: the probed bytes, or on an
    /// integrated adapter the floor.
    pub fn base_bytes(&self) -> u64 {
        self.base.bytes()
    }

    /// The `--max-vram` ceiling, if any.
    pub fn ceiling(&self) -> Option<u64> {
        self.ceiling
    }

    /// The bytes of live permits the gate admits at once.
    pub fn max_bytes(&self) -> u64 {
        self.gate_limit(&self.in_flight.lock().unwrap())
    }

    /// The bytes of live permits the gate admits once an integrated adapter's
    /// claims have reached its cap; [`Self::max_bytes`] on any other adapter.
    pub fn gate_bytes_at_cap(&self) -> u64 {
        gate_bytes(
            self.in_force_with(self.integrated_cap).bytes(),
            self.integrated,
        )
    }

    /// The most tiles of `bytes_per_tile` device bytes the gate holds at once.
    pub fn limit_for(&self, bytes_per_tile: u64) -> usize {
        tiles_in_flight_for_budget(bytes_per_tile, self.max_bytes(), self.in_flight_limit())
    }

    /// The most tiles the gate admits at once: `cap` until a refusal lowers
    /// it.
    pub fn in_flight_limit(&self) -> usize {
        self.count_limit(&self.in_flight.lock().unwrap())
    }

    /// Halves the limit to half the live count (never below one, never above
    /// the limit in force) after a tile's allocation refusal, while the
    /// refused permit is held. `true` when the limit is now below
    /// `admitted_limit`, the one the tile was admitted under, so it can run
    /// again; `false` when it was already alone at the floor.
    pub fn lower_in_flight(&self, admitted_limit: usize) -> bool {
        let mut gate = self.in_flight.lock().unwrap();
        let current = self.count_limit(&gate);
        let live = gate.live_count;
        let lowered = current.min((live / 2).max(1));
        if lowered < current {
            gate.lowered = Some(lowered);
            gate.reductions.push((live, lowered));
            tracing::warn!(
                live,
                from = current,
                to = lowered,
                "device out of memory: tiles in flight lowered"
            );
        }
        lowered < admitted_limit
    }

    /// The steps [`Self::lower_in_flight`] took since the last call, as `(live
    /// count at the refusal, new limit)`; restores the limit to `cap`.
    pub fn take_in_flight_reductions(&self) -> Vec<(usize, usize)> {
        let mut gate = self.in_flight.lock().unwrap();
        gate.lowered = None;
        self.condvar.notify_all();
        std::mem::take(&mut gate.reductions)
    }

    /// Claims `device_bytes` of device budget until the returned claim drops,
    /// raising an integrated adapter's budget when the claims outgrow its
    /// floor, up to its integrated cap, and waking every waiting tile. A claim
    /// above the cap is clamped, so the budget in force is the cap whenever the
    /// claims reach it.
    pub fn claim(self: &Arc<Self>, device_bytes: u64) -> BudgetClaim {
        let mut gate = self.in_flight.lock().unwrap();
        gate.claimed = gate.claimed.saturating_add(device_bytes);
        self.condvar.notify_all();
        BudgetClaim {
            budget: Arc::clone(self),
            bytes: device_bytes,
        }
    }

    /// [`resident_frame_count`] at this budget's bytes and cap.
    pub fn resident_frames(&self, tile_bytes: u64, frame_bytes: u64, frame_count: usize) -> usize {
        resident_frame_count(
            tile_bytes,
            frame_bytes,
            frame_count,
            self.max_bytes(),
            self.cap,
        )
    }

    /// Blocks until [`byte_sum_admission`] admits a tile of `bytes_per_tile`
    /// device bytes, then returns its RAII permit, which holds those bytes
    /// until it drops and keeps the budget alive.
    pub fn acquire_owned(self: &Arc<Self>, bytes_per_tile: u64) -> OwnedPermit {
        self.admit(bytes_per_tile);
        OwnedPermit {
            budget: Arc::clone(self),
            bytes: bytes_per_tile,
            kind: PermitKind::Live,
        }
    }

    /// A permit for `bytes` of device memory that stays allocated between
    /// sessions (a prepared template's device copy). It never waits and never
    /// counts toward the live count, so a holder that lives as long as a run
    /// cannot keep an empty gate from admitting its first session; its bytes
    /// count against every later admission.
    pub fn acquire_resident(self: &Arc<Self>, bytes: u64) -> OwnedPermit {
        let mut gate = self.in_flight.lock().unwrap();
        gate.resident_bytes += bytes;
        tracing::debug!(
            bytes,
            resident_bytes = gate.resident_bytes,
            "vram resident permit admitted"
        );
        OwnedPermit {
            budget: Arc::clone(self),
            bytes,
            kind: PermitKind::Resident,
        }
    }

    /// The bytes held by [`Self::acquire_resident`] permits.
    pub fn resident_bytes(&self) -> u64 {
        self.in_flight.lock().unwrap().resident_bytes
    }

    #[cfg(test)]
    fn admits(&self, bytes: u64) -> bool {
        let gate = self.in_flight.lock().unwrap();
        gate.admits(bytes, self.gate_limit(&gate), self.count_limit(&gate))
    }

    fn admit(&self, bytes_per_tile: u64) {
        let mut gate = self.in_flight.lock().unwrap();
        while !gate.admits(
            bytes_per_tile,
            self.gate_limit(&gate),
            self.count_limit(&gate),
        ) {
            gate = self.condvar.wait(gate).unwrap();
        }
        gate.live_count += 1;
        gate.live_bytes += bytes_per_tile;
        self.peak.fetch_max(gate.live_count, Ordering::SeqCst);
        tracing::debug!(
            kind = "owned",
            bytes = bytes_per_tile,
            live = gate.live_count,
            live_bytes = gate.live_bytes,
            "vram permit admitted"
        );
    }

    fn release(&self, bytes: u64, kind: PermitKind) {
        let mut gate = self.in_flight.lock().unwrap();
        match kind {
            PermitKind::Live => {
                gate.live_count -= 1;
                gate.live_bytes -= bytes;
            }
            PermitKind::Resident => gate.resident_bytes -= bytes,
        }
        tracing::debug!(
            bytes,
            live = gate.live_count,
            live_bytes = gate.live_bytes,
            resident_bytes = gate.resident_bytes,
            "vram permit released"
        );
        self.condvar.notify_all();
    }

    /// The most tiles admitted at once since construction or the last
    /// [`Self::reset_peak`].
    pub fn peak_in_flight(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Restarts the high-water interval [`Self::peak_in_flight`] reads.
    /// Call only while no permit is live: a reset racing a concurrent
    /// `acquire_owned`'s `fetch_max` would lose a real admission.
    pub fn reset_peak(&self) {
        self.peak.store(0, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::describe_shortfalls;
    use focusforge_core::algorithm::StackAlgorithm;
    use focusforge_core::fuse::laplacian::Laplacian;
    use focusforge_core::params::{ParamValue, ParamValues, Provenance};
    use focusforge_core::tile::TilePlan;

    #[test]
    fn range_projection_bytes_sum_its_buffers() {
        // 4 x 4: 60 B a pixel over 16 pixels, the half-widths, the needed-frame
        // bitset with its staging copy (one word up to 32 frames), and the
        // coverage mask a warped tile adds.
        assert_eq!(range_projection_bytes(4, 4, false, 3), 60 * 16 + 68 + 8);
        assert_eq!(
            range_projection_bytes(4, 4, true, 3),
            60 * 16 + 68 + 8 + 4 * 16
        );
        assert_eq!(range_projection_bytes(4, 4, false, 32), 60 * 16 + 68 + 8);
        assert_eq!(range_projection_bytes(4, 4, false, 33), 60 * 16 + 68 + 16);
        assert_eq!(range_projection_bytes(4, 4, false, 61), 60 * 16 + 68 + 16);
        // Not square, and the same for either output type: the model adds to
        // `device_bytes_per_tile` whatever its sample format.
        assert_eq!(
            range_projection_bytes(6, 3, true, 3),
            60 * 18 + 68 + 8 + 4 * 18
        );
        for format in [SampleFormat::U16, SampleFormat::F32] {
            let off = device_bytes_per_tile(6, 3, 3, 1, true, format);
            let on = off + range_projection_bytes(6, 3, true, 3);
            assert!(on > off);
            assert!(tile_shortfall_message(6, 3, on, on - 1).is_some());
            assert!(tile_shortfall_message(6, 3, on, on).is_none());
        }
    }

    #[test]
    fn resident_frame_bytes_is_the_transferred_frame() {
        // 37 x 5 x 3 = 555 samples: packed rounds up to a whole `u32`.
        assert_eq!(resident_frame_bytes(37, 5, 3, SampleFormat::U16), 556 * 2);
        assert_eq!(resident_frame_bytes(37, 5, 3, SampleFormat::F32), 555 * 4);
        assert_eq!(
            resident_frame_bytes(768, 768, 3, SampleFormat::U16),
            768 * 768 * 6
        );
    }

    #[test]
    fn resident_frame_count_keeps_only_the_free_room() {
        let (tile, frame) = (1000u64, 100u64);
        // One tile in flight at 1900 B: 900 B of room, 9 frames.
        assert_eq!(resident_frame_count(tile, frame, 50, 1900, 8), 9);
        // Never above the frame count.
        assert_eq!(resident_frame_count(tile, frame, 5, 1900, 8), 5);
        assert_eq!(resident_frame_count(tile, frame, 0, 1900, 8), 0);
        // No room beside the tile, or a tile above the budget.
        assert_eq!(resident_frame_count(tile, frame, 50, 1000, 8), 0);
        assert_eq!(resident_frame_count(tile, frame, 50, 600, 8), 0);
        // The cap binds the tiles in flight: 8 x 1000 B fill 9000 B, the 1000 B
        // of room left per tile hold 10 frames.
        assert_eq!(resident_frame_count(tile, frame, 50, 16_000, 8), 10);
        // A budget that gives exactly the cap's tiles and no room.
        assert_eq!(resident_frame_count(tile, frame, 50, 8000, 8), 0);
        assert_eq!(resident_frame_count(tile, 0, 50, 8000, 8), 0);
    }

    #[test]
    fn resident_frame_count_never_lowers_the_tiles_in_flight() {
        for (tile, frame, max, cap) in [
            (1000u64, 100u64, 4500u64, 8usize),
            (1000, 100, 16_000, 8),
            (1000, 100, 123_456, 32),
            (777, 33, 1 << 20, 32),
            (130_000_000, 3_538_944, 8 << 30, 32),
            (1000, 100, 999, 8),
        ] {
            let k = resident_frame_count(tile, frame, 64, max, cap) as u64;
            assert!(
                tiles_in_flight_for_budget(tile + k * frame, max, cap)
                    >= tiles_in_flight_for_budget(tile, max, cap),
                "tile {tile}, frame {frame}, budget {max}, cap {cap}: k {k}"
            );
        }
    }
    #[test]
    fn weighted_average_bytes_sum_its_buffers() {
        // 8x6, one channel, unwarped u16. Per frame: packed upload (twice) 96,
        // base 192, reduce 96 + 48, expand 96 + 192, detail 192, row sums +
        // scores 2 x 192, weight 192. Once: numerator, plain sum, two 8 B/px
        // state buffers, blended plane, packed output and its staging, 8 B/px
        // state staging: 192 + 192 + 768 + 192 + 96 + 96 + 384.
        let per_frame = 2 * 96 + 192 + 144 + 288 + 192 + 384 + 192;
        let once = 192 + 192 + 768 + 192 + 96 + 96 + 384;
        assert_eq!(
            weighted_average_bytes_per_tile(8, 6, 1, false, SampleFormat::U16),
            per_frame + once + PARAMS_SLACK_BYTES
        );
        // f32: the upload (twice) is the base plane, and the composite is read
        // back as a plane with no packed output.
        assert_eq!(
            weighted_average_bytes_per_tile(8, 6, 1, false, SampleFormat::F32),
            (per_frame - 2 * 96 - 192 + 2 * 192) + (once - 96 - 96 + 192) + PARAMS_SLACK_BYTES
        );
        // Warped: the warp destination, row records, a second eligibility
        // mask beside the first.
        assert_eq!(
            weighted_average_bytes_per_tile(8, 6, 1, true, SampleFormat::U16)
                - weighted_average_bytes_per_tile(8, 6, 1, false, SampleFormat::U16),
            ROW_BYTES as u64 * 6 + 96 + 2 * 4 * 48
        );
    }

    #[test]
    fn weighted_average_bytes_differ_from_the_laplacian_model() {
        for (w, h, spp) in [(1500, 1600, 3), (2048, 1152, 1)] {
            for format in [SampleFormat::U16, SampleFormat::F32] {
                let weighted = |warped| weighted_average_bytes_per_tile(w, h, spp, warped, format);
                assert!(weighted(true) > weighted(false), "{w}x{h} {format:?}");
                for warped in [false, true] {
                    assert_ne!(
                        weighted(warped),
                        device_bytes_per_tile(w, h, spp, 5, warped, format),
                        "{w}x{h} {format:?} warped {warped}"
                    );
                }
            }
            // The two formats hold the same bytes: a `u16` tile's packed
            // upload and plane make up the `f32` tile's two planes.
            assert_eq!(
                weighted_average_bytes_per_tile(w, h, spp, false, SampleFormat::U16),
                weighted_average_bytes_per_tile(w, h, spp, false, SampleFormat::F32)
            );
        }
    }

    #[test]
    fn depth_map_bytes_sum_its_buffers() {
        // 8x6, one channel, unwarped u16. Per frame: packed upload (twice) 96,
        // base 192, reduce 96 + 48, expand 96 + 192, detail 192, the integer
        // score's row sums + scores 2 x 192, the `f32` score's 2 x 192. Once:
        // the 8 B/px state, `best_level`, packed output and its staging, the
        // 8 B/px state staging: 384 + 192 + 96 + 96 + 384.
        let per_frame = 2 * 96 + 192 + 144 + 288 + 192 + 384 + 384;
        let once = 384 + 192 + 96 + 96 + 384;
        assert_eq!(
            depth_map_bytes_per_tile(8, 6, 1, false, SampleFormat::U16),
            per_frame + once + PARAMS_SLACK_BYTES
        );
        // f32: the upload (twice) is the base plane; the composite is read back
        // as one plane.
        assert_eq!(
            depth_map_bytes_per_tile(8, 6, 1, false, SampleFormat::F32),
            (per_frame - 2 * 96 - 192 + 2 * 192) + (once - 96 - 96 + 192) + PARAMS_SLACK_BYTES
        );
        // Warped: the warp destination, row records, a second eligibility mask
        // and an eighth of an upload for the source's footprint.
        assert_eq!(
            depth_map_bytes_per_tile(8, 6, 1, true, SampleFormat::U16)
                - depth_map_bytes_per_tile(8, 6, 1, false, SampleFormat::U16),
            ROW_BYTES as u64 * 6 + 96 + 2 * 4 * 48 + 96 / 8
        );
    }

    #[test]
    fn depth_map_bytes_hold_a_warped_tile_whose_source_exceeds_its_rect() {
        // A 1600x1600, 3 spp depth-map tile warped by a gentle
        // similarity (0.4 degree, 0.5 % scale) allocates 341,791,552 B over
        // the baseline: its source footprint is 2 % wider than the rect, in
        // the two upload buffers and their two staging copies.
        const MEASURED: u64 = 341_791_552;
        let modelled = depth_map_bytes_per_tile(1600, 1600, 3, true, SampleFormat::U16);
        assert!(
            modelled >= MEASURED,
            "{modelled} B modelled under the {MEASURED} B a warped tile allocates"
        );
        assert!(
            modelled * 5 <= MEASURED * 6,
            "{modelled} B modelled more than 1.2 times the {MEASURED} B a warped tile allocates"
        );
    }

    #[test]
    fn depth_map_bytes_differ_from_the_other_models() {
        for (w, h, spp) in [(1500, 1600, 3), (2048, 1152, 1)] {
            for format in [SampleFormat::U16, SampleFormat::F32] {
                for warped in [false, true] {
                    let depth = depth_map_bytes_per_tile(w, h, spp, warped, format);
                    let case = format!("{w}x{h} {format:?} warped {warped}");
                    assert_ne!(
                        depth,
                        weighted_average_bytes_per_tile(w, h, spp, warped, format),
                        "{case}"
                    );
                    assert_ne!(
                        depth,
                        device_bytes_per_tile(w, h, spp, 5, warped, format),
                        "{case}"
                    );
                }
                assert!(
                    depth_map_bytes_per_tile(w, h, spp, true, format)
                        > depth_map_bytes_per_tile(w, h, spp, false, format),
                    "{w}x{h} {format:?}"
                );
            }
        }
    }

    #[test]
    fn sharpness_tile_bytes_sum_its_buffers() {
        // 4x4, one channel: packed 32, base 64, reduce 32 + 16, expand and
        // detail 3 x 64, row sums + scores + staging 3 x 64.
        assert_eq!(
            sharpness_bytes_per_tile(4, 4, 1),
            32 + 64 + 32 + 16 + 192 + 192
        );
        assert!(sharpness_bytes_per_tile(512, 512, 3) > sharpness_bytes_per_tile(512, 512, 1));
    }

    // --- DeviceBudget ---

    #[test]
    fn probed_reports_host_provenance() {
        let budget = DeviceBudget::probed(12_345);
        assert_eq!(budget.bytes(), 12_345);
        assert_eq!(budget.provenance(), Provenance::Host);
    }

    #[test]
    fn capped_to_lowers_when_the_ceiling_is_smaller() {
        let budget = DeviceBudget::probed(1_000).capped_to(Some(100));
        assert_eq!(budget.bytes(), 100);
        assert_eq!(budget.provenance(), Provenance::Explicit);
    }

    #[test]
    fn capped_to_leaves_a_higher_ceiling_unchanged() {
        let original = DeviceBudget::probed(1_000);
        let capped = original.capped_to(Some(u64::MAX));
        assert_eq!(capped, original);
        assert_eq!(capped.provenance(), Provenance::Host);
    }

    #[test]
    fn capped_to_none_leaves_the_budget_unchanged() {
        let original = DeviceBudget::probed(1_000);
        assert_eq!(original.capped_to(None), original);
    }

    // --- probe_budget ---

    const OPTIMISTIC_START: u64 = PROBE_START_MULTIPLE * DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT;

    /// A scripted reservation: refuses any request strictly above
    /// `accepts_up_to`, recording every requested byte count it was asked
    /// to try.
    struct FakeProbe {
        accepts_up_to: u64,
        requests: Mutex<Vec<u64>>,
    }

    impl FakeProbe {
        fn new(accepts_up_to: u64) -> Self {
            FakeProbe {
                accepts_up_to,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn try_reserve(&self, bytes: u64) -> Result<(), String> {
            self.requests.lock().unwrap().push(bytes);
            if bytes <= self.accepts_up_to {
                Ok(())
            } else {
                Err(format!("refused {bytes} bytes"))
            }
        }
    }

    #[test]
    fn probe_settles_immediately_when_the_optimistic_start_is_accepted() {
        let probe = FakeProbe::new(u64::MAX);
        let outcome = probe_budget(OPTIMISTIC_START, |bytes| probe.try_reserve(bytes));
        match outcome {
            ProbeOutcome::Settled { bytes, attempts } => {
                assert_eq!(
                    bytes,
                    PROBE_START_MULTIPLE * DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT
                );
                assert_eq!(attempts, 1);
            }
            ProbeOutcome::Exhausted { .. } => panic!("expected Settled, got Exhausted"),
        }
        assert_eq!(probe.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_injected_refusal_shrinks_and_settles_at_the_largest_accepted_value() {
        // Refuses the optimistic start (8 GiB) but accepts everything at or
        // below one halving down (4 GiB): the loop must shrink exactly once
        // and settle there.
        let ceiling = PROBE_START_MULTIPLE * DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT / 2;
        let probe = FakeProbe::new(ceiling);
        let outcome = probe_budget(OPTIMISTIC_START, |bytes| probe.try_reserve(bytes));
        match outcome {
            ProbeOutcome::Settled { bytes, attempts } => {
                assert_eq!(bytes, ceiling);
                assert_eq!(attempts, 2);
            }
            ProbeOutcome::Exhausted { .. } => panic!("expected Settled, got Exhausted"),
        }
    }

    #[test]
    fn probe_converges_within_the_attempt_bound_and_never_raises_the_request() {
        // Never accepts anything -- the worst case for both the attempt
        // bound and monotonicity.
        let probe = FakeProbe::new(0);
        let outcome = probe_budget(OPTIMISTIC_START, |bytes| probe.try_reserve(bytes));
        let requests = probe.requests.lock().unwrap().clone();
        assert!(
            requests.len() as u32 <= PROBE_MAX_ATTEMPTS,
            "probe made {} attempts, bound is {PROBE_MAX_ATTEMPTS}",
            requests.len()
        );
        for pair in requests.windows(2) {
            assert!(
                pair[1] <= pair[0],
                "request size must never grow: {:?}",
                requests
            );
        }
        match outcome {
            ProbeOutcome::Exhausted { floor, .. } => {
                assert_eq!(floor, PROBE_MIN_DEVICE_BYTES);
            }
            ProbeOutcome::Settled { .. } => panic!("expected Exhausted, got Settled"),
        }
    }

    #[test]
    fn refused_all_the_way_down_yields_exhausted_naming_the_floor() {
        let probe = FakeProbe::new(0);
        let outcome = probe_budget(OPTIMISTIC_START, |bytes| probe.try_reserve(bytes));
        match outcome {
            ProbeOutcome::Exhausted { floor, detail } => {
                assert_eq!(floor, PROBE_MIN_DEVICE_BYTES);
                assert!(!detail.is_empty());
            }
            ProbeOutcome::Settled { .. } => panic!("expected Exhausted, got Settled"),
        }
        // Exactly `PROBE_MAX_ATTEMPTS` halvings from the optimistic start
        // down to the floor -- the bound is derived, not picked
        // independently.
        let requests = probe.requests.lock().unwrap();
        assert_eq!(requests.len() as u32, PROBE_MAX_ATTEMPTS);
        assert_eq!(*requests.last().unwrap(), PROBE_MIN_DEVICE_BYTES);
    }

    /// A probe that starts at the floor makes one request, keeps it on
    /// acceptance and reports exhausted on refusal.
    #[test]
    fn a_probe_starting_at_the_floor_makes_one_request_and_is_exhausted_on_refusal() {
        let accepted = FakeProbe::new(u64::MAX);
        let outcome = probe_budget(PROBE_MIN_DEVICE_BYTES, |bytes| accepted.try_reserve(bytes));
        assert_eq!(
            outcome,
            ProbeOutcome::Settled {
                bytes: PROBE_MIN_DEVICE_BYTES,
                attempts: 1
            }
        );
        assert_eq!(*accepted.requests.lock().unwrap(), [PROBE_MIN_DEVICE_BYTES]);

        let refused = FakeProbe::new(PROBE_MIN_DEVICE_BYTES - 1);
        let outcome = probe_budget(PROBE_MIN_DEVICE_BYTES, |bytes| refused.try_reserve(bytes));
        match outcome {
            ProbeOutcome::Exhausted { floor, detail } => {
                assert_eq!(floor, PROBE_MIN_DEVICE_BYTES);
                assert!(!detail.is_empty());
            }
            ProbeOutcome::Settled { .. } => panic!("expected Exhausted, got Settled"),
        }
        assert_eq!(*refused.requests.lock().unwrap(), [PROBE_MIN_DEVICE_BYTES]);
    }

    #[test]
    fn device_bytes_per_tile_at_fixture_scale() {
        // 512x512, 3 spp, 5 levels, warped -- the geometry `budget_gpu.rs`'s
        // serialization and allocator tests drive.
        let bytes = device_bytes_per_tile(512, 512, 3, 5, true, SampleFormat::U16);
        assert_eq!(bytes, 46_822_400);
    }

    #[test]
    fn fixture_scale_in_flight_is_an_exact_count_at_least_two() {
        let bytes = device_bytes_per_tile(512, 512, 3, 5, true, SampleFormat::U16);
        let in_flight = tiles_in_flight_for_budget(bytes, DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT, 32);
        assert_eq!(in_flight, 22);
        assert!(
            in_flight >= 2,
            "the GPU test needs a permit count to collapse"
        );
    }

    /// Largest allocator-report delta over baseline measured for one 512x512
    /// 3 spp warped tile (RTX 5070 Ti, wgpu 30.0.2), at 8, 32 and 128 frames.
    const MEASURED_TILE_PEAK_BYTES: u64 = 40_042_304;

    #[test]
    fn device_bytes_per_tile_tracks_the_measured_peak() {
        let bytes = device_bytes_per_tile(512, 512, 3, 5, true, SampleFormat::U16);
        let tenths = bytes * 10 / MEASURED_TILE_PEAK_BYTES;
        assert!(
            (10..=12).contains(&tenths),
            "{bytes} B is {tenths}/10 x the measured peak"
        );
    }

    #[test]
    fn device_bytes_per_tile_scales_with_the_rect() {
        assert_eq!(
            device_bytes_per_tile(704, 704, 3, 5, true, SampleFormat::U16),
            88_517_264
        );
        assert_eq!(
            device_bytes_per_tile(300, 187, 3, 5, true, SampleFormat::U16),
            10_042_332
        );
        assert_eq!(
            device_bytes_per_tile(512, 512, 3, 5, false, SampleFormat::U16),
            43_839_488
        );
    }

    #[test]
    fn f32_tile_bytes_count_four_bytes_per_transfer_sample() {
        // 301x187x3 is an odd sample count, so the packed form rounds up.
        for (w, h) in [(512u32, 512u32), (301, 187)] {
            let samples = u64::from(w) * u64::from(h) * 3;
            let plane = 4 * samples;
            let packed = packed_len(samples as usize) as u64;
            let u16_warped = device_bytes_per_tile(w, h, 3, 5, true, SampleFormat::U16);
            let f32_warped = device_bytes_per_tile(w, h, 3, 5, true, SampleFormat::F32);
            // Destination and re-uploaded source are `plane`s; the base plane is the destination.
            assert_eq!(
                f32_warped + 2 * packed,
                u16_warped + plane,
                "{w}x{h} warped"
            );
            let u16_identity = device_bytes_per_tile(w, h, 3, 5, false, SampleFormat::U16);
            let f32_identity = device_bytes_per_tile(w, h, 3, 5, false, SampleFormat::F32);
            assert_eq!(f32_identity + packed, u16_identity, "{w}x{h} identity");
        }
        // The `f32` tile costs no more than the `u16` one at the fixture geometry.
        assert_eq!(
            device_bytes_per_tile(512, 512, 3, 5, true, SampleFormat::F32),
            46_822_400
        );
        assert_eq!(
            device_bytes_per_tile(512, 512, 3, 5, false, SampleFormat::F32),
            43_839_488 - 1_572_864
        );
    }

    #[test]
    fn a_tile_above_the_budget_names_its_bytes_and_the_host_path() {
        assert_eq!(
            tile_shortfall_message(512, 256, 53_098_496, 53_098_496),
            None
        );
        let message = tile_shortfall_message(512, 256, 53_098_497, 53_098_496)
            .expect("one byte over the budget is a shortfall");
        assert_eq!(
            message,
            "one 512x256 tile needs 53098497 B on the device, above the device budget of \
             53098496 B; continuing on the CPU path"
        );
    }

    /// The 576 px read-rect size and the `--max-vram` value (55 MB) the
    /// device-peak and device-loss CLI tests run with on the 512x512 fixture
    /// at five levels.
    #[test]
    fn the_cli_one_tile_cap_covers_the_asked_rect_and_stays_below_two_planned_tiles() {
        const TILE_SIZE: u32 = 576;
        const CAP: u64 = 55_000_000;
        const LEVELS: i64 = 5;

        let mut cfg = ParamValues::new();
        cfg.insert("levels".to_string(), ParamValue::Int(LEVELS));
        let support = Laplacian.tile_support(&cfg);
        let plan = TilePlan::new(512, 512, TILE_SIZE, support).expect("the fixture plans");
        assert!(plan.len() > 1, "{} tiles", plan.len());

        // The rect `pipeline::run` asks about; a warped run costs more than
        // an unwarped one, so the warped figure is the one the cap covers.
        let asked = TILE_SIZE.min(512);
        let asked_bytes =
            device_bytes_per_tile(asked, asked, 3, LEVELS as u32, true, SampleFormat::U16);
        assert!(asked_bytes <= CAP, "{asked_bytes} B above the cap");

        // The cheapest planned read rect is an unwarped one; two of them
        // must not fit.
        let cheapest = plan
            .tiles()
            .iter()
            .map(|t| {
                let read = t.read();
                device_bytes_per_tile(
                    read.width,
                    read.height,
                    3,
                    LEVELS as u32,
                    false,
                    SampleFormat::U16,
                )
            })
            .min()
            .expect("the plan has tiles");
        assert!(CAP < 2 * cheapest, "{CAP} B admits two {cheapest} B tiles");
        assert_eq!(tiles_in_flight_for_budget(cheapest, CAP, 32), 1);
    }

    /// Laptop (Intel UHD 620, wgpu 29.0.4) allocator peak over baseline of one
    /// 1152 px 3 spp 5-level tile, warped and unwarped. With the per-frame
    /// wait the peak is the same at 4, 16 and 64 frames and over two passes.
    const MEASURED_INTEGRATED_TILE_PEAK_BYTES: u64 = 250_958_976;
    const MEASURED_INTEGRATED_UNWARPED_TILE_PEAK_BYTES: u64 = 180_392_064;

    /// The 45 MP canvas's read rects, as warped or unwarped model bytes.
    fn plan_45mp_model_bytes(warped: bool) -> Vec<u64> {
        let mut cfg = ParamValues::new();
        cfg.insert("levels".to_string(), ParamValue::Int(5));
        let support = Laplacian.tile_support(&cfg);
        let plan = TilePlan::new(8192, 5464, 1152, support).expect("the canvas plans");
        plan.tiles()
            .iter()
            .map(|t| {
                let read = t.read();
                device_bytes_per_tile(read.width, read.height, 3, 5, warped, SampleFormat::U16)
            })
            .collect()
    }

    struct Replay {
        live_count: usize,
        live_model: u64,
        live_measured: u64,
    }

    /// Admits `models` in order, releasing the oldest live tile whenever the
    /// entering one is refused; the largest live count, model bytes and
    /// measured bytes seen.
    fn replay_admission(
        models: &[u64],
        max_bytes: u64,
        cap: usize,
        measured: impl Fn(u64) -> u64,
    ) -> Replay {
        let mut live = std::collections::VecDeque::new();
        let mut peak = Replay {
            live_count: 0,
            live_model: 0,
            live_measured: 0,
        };
        for &entering in models {
            while !live.is_empty()
                && !byte_sum_admission(live.len(), live.iter().sum(), entering, max_bytes, cap)
            {
                live.pop_front();
            }
            live.push_back(entering);
            peak.live_count = peak.live_count.max(live.len());
            peak.live_model = peak.live_model.max(live.iter().sum());
            peak.live_measured = peak
                .live_measured
                .max(live.iter().map(|b| measured(*b)).sum());
        }
        peak
    }

    /// The live permit bytes stay within the gate, and a single tile of
    /// either kind is admitted and measures within the budget. An unwarped
    /// tile is admitted as at 98 % of its model, a warped one as at 150 %.
    #[test]
    fn integrated_admission_keeps_the_live_permit_bytes_within_the_gate() {
        let budget = DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT;
        let gate = gate_bytes(budget, true);
        for (warped, full_measured, percent) in [
            (true, MEASURED_INTEGRATED_TILE_PEAK_BYTES, 150),
            (false, MEASURED_INTEGRATED_UNWARPED_TILE_PEAK_BYTES, 98),
        ] {
            let models = plan_45mp_model_bytes(warped);
            let permits: Vec<u64> = models
                .iter()
                .map(|model| permit_bytes(*model, warped, true))
                .collect();
            let full_model = device_bytes_per_tile(1152, 1152, 3, 5, warped, SampleFormat::U16);
            let full_permit = permit_bytes(full_model, warped, true);
            assert_eq!(models.iter().filter(|b| **b == full_model).count(), 40);
            let peak = replay_admission(&permits, gate, 8, |permit| {
                full_measured * permit / full_permit
            });
            assert!(
                peak.live_model <= gate,
                "warped={warped}: {} B of live permits against {gate} B",
                peak.live_model
            );
            let full_only = replay_admission(&[full_permit; 40], gate, 8, |permit| permit);
            let at_factor = budget * 100 / percent / full_model;
            assert_eq!(full_only.live_count as u64, at_factor, "warped={warped}");
            assert!(
                full_measured <= budget,
                "warped={warped}: one tile measures {full_measured} B against {budget} B"
            );
        }
    }

    #[test]
    fn an_unwarped_integrated_permit_is_the_unwarped_factor_over_the_warped_factor() {
        assert_eq!(permit_bytes(1000, false, true), 654);
        assert_eq!(permit_bytes(1003, false, true), 656);
    }

    #[test]
    fn a_warped_or_discrete_permit_holds_the_model_bytes() {
        assert_eq!(permit_bytes(1000, true, true), 1000);
        assert_eq!(permit_bytes(1000, false, false), 1000);
        assert_eq!(permit_bytes(1000, true, false), 1000);
    }

    /// At the unwarped factor an integrated gate keeps as many unwarped
    /// permits live as its bytes allow up to the cap, and a discrete gate as
    /// many as fit the budget.
    #[test]
    fn integrated_unwarped_permits_in_flight_follow_the_unwarped_factor() {
        let budget = DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT;
        let integrated_gate = gate_bytes(budget, true);
        for (session, live) in [(60_000_000u64, 8), (120_000_000, 8), (200_000_000, 5)] {
            let permit = permit_bytes(session, false, true);
            let integrated = replay_admission(&[permit; 40], integrated_gate, 8, |p| p);
            let discrete = replay_admission(
                &[permit_bytes(session, false, false); 40],
                gate_bytes(budget, false),
                8,
                |p| p,
            );
            assert_eq!(integrated.live_count, live, "session {session}");
            assert_eq!(
                discrete.live_count as u64,
                (budget / session).min(8),
                "session {session}"
            );
        }
    }

    #[test]
    fn a_discrete_budget_keeps_thirty_two_full_tiles_in_flight() {
        let budget = 16 * (1 << 30);
        let models = plan_45mp_model_bytes(true);
        let peak = replay_admission(&models, gate_bytes(budget, false), 32, |model| model);
        assert_eq!(peak.live_count, 32);
        assert!(peak.live_model <= budget);
    }

    #[test]
    fn byte_sum_admission_refuses_an_edge_tile_past_the_budget() {
        let full = device_bytes_per_tile(1152, 1152, 3, 5, true, SampleFormat::U16);
        let edge = device_bytes_per_tile(1152, 632, 3, 5, true, SampleFormat::U16);
        let budget = DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT;
        // Four full tiles fit; an edge tile after them does not, though its
        // own count limit (7) would admit it.
        assert!(byte_sum_admission(3, 3 * full, full, budget, 8));
        assert!(!byte_sum_admission(4, 4 * full, edge, budget, 8));
        assert!(tiles_in_flight_for_budget(edge, budget, 8) > 4);
    }

    #[test]
    fn byte_sum_admission_admits_an_exact_fit_and_an_empty_gate() {
        assert!(byte_sum_admission(1, 60, 40, 100, 8));
        assert!(!byte_sum_admission(1, 60, 41, 100, 8));
        assert!(byte_sum_admission(0, 0, 500, 100, 8));
    }

    #[test]
    fn byte_sum_admission_bounds_the_count() {
        assert!(!byte_sum_admission(2, 2, 1, u64::MAX, 2));
        assert!(byte_sum_admission(1, 1, 1, u64::MAX, 2));
    }

    #[test]
    fn a_discrete_gate_is_the_device_budget() {
        assert_eq!(gate_bytes(8 << 30, false), 8 << 30);
    }

    #[test]
    fn an_integrated_gate_is_the_budget_over_the_integrated_factor() {
        assert_eq!(gate_bytes(1 << 30, true), 715_827_882);
        assert_eq!(gate_bytes(u64::MAX, true), u64::MAX / 3 * 2);
    }

    #[test]
    fn in_flight_never_exceeds_the_cap() {
        // A tiny bytes-per-tile so the budget alone would allow hundreds
        // live, but the cap must still win.
        let in_flight = tiles_in_flight_for_budget(4, u64::MAX, 4);
        assert_eq!(in_flight, 4);
    }

    #[test]
    fn zero_bytes_per_tile_short_circuits_to_the_cap() {
        let in_flight = tiles_in_flight_for_budget(0, DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT, 7);
        assert_eq!(in_flight, 7);
    }

    #[test]
    fn cap_floors_at_one_even_if_available_parallelism_reports_zero() {
        let in_flight = tiles_in_flight_for_budget(0, DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT, 0);
        assert_eq!(in_flight, 1);
    }

    #[test]
    fn largest_buffer_bytes_is_the_larger_of_plane_and_coordinates() {
        let pixels = 512 * 512;
        // 12 B/px of coordinates against 4 B per sample of plane; with range
        // projection its 16 B/px buffers bind at every sample count.
        for (range_projection, spp, bytes_per_pixel) in [
            (false, 1, 12),
            (false, 3, 12),
            (false, 4, 16),
            (true, 1, 16),
            (true, 3, 16),
            (true, 4, 16),
        ] {
            assert_eq!(
                largest_buffer_bytes(512, 512, spp, range_projection),
                pixels * bytes_per_pixel,
                "samples per pixel {spp}, range projection {range_projection}"
            );
        }
        assert_eq!(largest_buffer_bytes(200, 100, 1, false), 200 * 100 * 12);
        assert_eq!(largest_buffer_bytes(200, 100, 1, true), 200 * 100 * 16);
    }

    #[test]
    fn buffer_limit_shortfalls_names_the_short_limit_with_both_numbers() {
        let shortfalls = buffer_limit_shortfalls(400 << 20, 128 << 20, 256 << 20);
        assert!(!shortfalls.is_empty());
        let message = describe_shortfalls(&shortfalls);
        assert!(message.contains("max_storage_buffer_binding_size"));
        assert!(message.contains(&(400u64 << 20).to_string()));
        assert!(message.contains(&(128u64 << 20).to_string()));
    }

    #[test]
    fn buffer_limit_shortfalls_is_empty_when_in_budget() {
        let shortfalls = buffer_limit_shortfalls(64 << 20, 128 << 20, 256 << 20);
        assert!(shortfalls.is_empty());
    }

    const DEFAULT_BINDING: u64 = 128 << 20;
    const DEFAULT_BUFFER: u64 = 256 << 20;

    #[test]
    fn max_tile_side_is_buffer_bound_for_every_spp() {
        // The coordinate buffer binds at spp 1 and 3, the plane at spp 4; the
        // smaller of the two buffer limits binds.
        for (spp, side) in [(1, 3344), (3, 3344), (4, 2896)] {
            for (binding, buffer) in [
                (DEFAULT_BINDING, DEFAULT_BUFFER),
                (DEFAULT_BUFFER, DEFAULT_BINDING),
            ] {
                assert_eq!(
                    max_tile_side(spp, false, binding, buffer),
                    side,
                    "samples per pixel {spp}"
                );
            }
        }
    }

    /// Only a Laplacian run with range projection on plans from its 16 B/px
    /// buffers; every other method keeps the coordinate and plane bound.
    #[test]
    fn max_tile_side_counts_range_projection_only_when_the_method_runs_it() {
        let side = |spp, method| {
            max_tile_side(spp, projects_range(method), DEFAULT_BINDING, DEFAULT_BUFFER)
        };
        let off = [
            FuseMethod::Laplacian {
                levels: 5,
                range_projection: None,
            },
            FuseMethod::WeightedAverage {
                radius: 5,
                exponent: 4.0,
            },
            FuseMethod::DepthMap {
                score_radius: 4,
                smoothing_radius: 8,
            },
        ];
        let on = FuseMethod::Laplacian {
            levels: 5,
            range_projection: Some(4),
        };
        for spp in [1, 3] {
            for method in off {
                assert_eq!(side(spp, method), 3344, "spp {spp}, {method:?}");
            }
            assert_eq!(side(spp, on), 2896, "spp {spp}, range projection on");
        }
    }

    #[test]
    fn max_tile_side_is_the_largest_side_the_buffer_check_accepts() {
        for (spp, range_projection) in [1, 3, 4]
            .into_iter()
            .flat_map(|spp| [(spp, false), (spp, true)])
        {
            let side = max_tile_side(spp, range_projection, DEFAULT_BINDING, DEFAULT_BUFFER);
            let accepts = |side: u32| {
                buffer_limit_shortfalls(
                    largest_buffer_bytes(side, side, spp, range_projection),
                    DEFAULT_BINDING,
                    DEFAULT_BUFFER,
                )
                .is_empty()
            };
            assert!(accepts(side), "spp {spp}: {side} must be accepted");
            assert!(
                !accepts(side + 1),
                "spp {spp}: {} must be refused",
                side + 1
            );
        }
    }

    fn discrete_budget(bytes: u64) -> VramBudget {
        VramBudget::new(DeviceBudget::probed(bytes), None, false)
    }

    /// An integrated budget whose cap sits well above the floor, so the
    /// claims show through.
    fn integrated_budget(ceiling: Option<u64>) -> Arc<VramBudget> {
        let mut budget = VramBudget::new(DeviceBudget::probed(UNCLAIMED_FLOOR), ceiling, true);
        budget.cap = 32;
        budget.integrated_cap = 16 * UNCLAIMED_FLOOR;
        Arc::new(budget)
    }

    /// An integrated budget with the cap it ships with.
    fn integrated_budget_at_its_cap(ceiling: Option<u64>) -> Arc<VramBudget> {
        let mut budget = VramBudget::new(DeviceBudget::probed(UNCLAIMED_FLOOR), ceiling, true);
        budget.cap = 32;
        Arc::new(budget)
    }

    #[test]
    fn the_integrated_cap_is_one_gib() {
        assert_eq!(INTEGRATED_BUDGET_CAP_BYTES, 1 << 30);
    }

    fn host_with(total: u64, cgroup_limit: Option<u64>) -> HostFacts {
        HostFacts::new(total, total / 2, cgroup_limit, None, 8)
    }

    #[test]
    fn integrated_cap_follows_the_ram_share() {
        const GIB: u64 = 1 << 30;
        for (total, cap) in [
            (GIB / 2, PROBE_MIN_DEVICE_BYTES),
            (GIB, PROBE_MIN_DEVICE_BYTES),
            (2 * GIB, 512 << 20),
            (3 * GIB, 768 << 20),
            (3 * GIB + 3, 768 << 20),
            (4 * GIB - 4, GIB - 1),
            (4 * GIB, GIB),
            (8 * GIB, GIB),
            (32 * GIB, GIB),
        ] {
            assert_eq!(
                integrated_cap_for(&host_with(total, None)),
                cap,
                "usable RAM {total}"
            );
        }
    }

    #[test]
    fn integrated_cap_keeps_one_gib_without_a_ram_reading() {
        const GIB: u64 = 1 << 30;
        assert_eq!(
            integrated_cap_for(&HostFacts::fallback()),
            INTEGRATED_BUDGET_CAP_BYTES
        );
        assert_eq!(
            integrated_cap_for(&host_with(0, None)),
            INTEGRATED_BUDGET_CAP_BYTES
        );
        assert_eq!(
            integrated_cap_for(&host_with(32 * GIB, Some(2 * GIB))),
            512 << 20,
            "the share follows a cgroup limit below the total"
        );
        assert_eq!(
            integrated_cap_for(&host_with(2 * GIB, Some(32 * GIB))),
            512 << 20,
            "a limit above the total is ignored"
        );
        assert_eq!(
            integrated_cap_for(&host_with(32 * GIB, Some(32 * GIB))),
            INTEGRATED_BUDGET_CAP_BYTES,
            "a limit equal to the total is ignored"
        );
    }

    #[test]
    fn a_ram_bounded_cap_lowers_the_gate_like_a_ceiling() {
        const BOUND: u64 = 512 << 20;
        let bounded = || {
            let mut budget = VramBudget::new(DeviceBudget::probed(UNCLAIMED_FLOOR), None, true)
                .with_integrated_cap(BOUND);
            budget.cap = 32;
            Arc::new(budget)
        };
        let (bounded, ceiling) = (bounded(), integrated_budget_at_its_cap(Some(BOUND)));
        for claim in [0, 8 * UNCLAIMED_FLOOR] {
            let _held = (claim > 0).then(|| (bounded.claim(claim), ceiling.claim(claim)));
            assert_eq!(bounded.device_budget().bytes(), BOUND);
            assert_eq!(
                bounded.device_budget().bytes(),
                ceiling.device_budget().bytes()
            );
            assert_eq!(bounded.max_bytes(), ceiling.max_bytes());
            assert_eq!(bounded.gate_bytes_at_cap(), ceiling.gate_bytes_at_cap());
            for tile in [BOUND / 64, BOUND / 8, BOUND / 2] {
                assert_eq!(bounded.limit_for(tile), ceiling.limit_for(tile));
            }
            assert_eq!(bounded.device_budget().provenance(), Provenance::Host);
            assert_eq!(ceiling.device_budget().provenance(), Provenance::Explicit);
        }

        let above = VramBudget::new(
            DeviceBudget::probed(UNCLAIMED_FLOOR),
            Some(INTEGRATED_BUDGET_CAP_BYTES),
            true,
        )
        .with_integrated_cap(BOUND);
        assert_eq!(above.device_budget().bytes(), BOUND);
        assert_eq!(above.device_budget().provenance(), Provenance::Host);
    }

    #[test]
    fn integrated_cap_leaves_discrete_budgets_alone() {
        let budget = Arc::new(discrete_budget(8 << 30).with_integrated_cap(PROBE_MIN_DEVICE_BYTES));
        assert_eq!(budget.device_budget().bytes(), 8 << 30);
        assert_eq!(budget.max_bytes(), gate_bytes(8 << 30, false));
        let _claim = budget.claim(1 << 40);
        assert_eq!(budget.device_budget().bytes(), 8 << 30);
        assert_eq!(budget.max_bytes(), gate_bytes(8 << 30, false));
    }

    #[test]
    fn integrated_budget_bytes_is_the_larger_of_floor_and_claims_under_the_cap() {
        let floor = UNCLAIMED_FLOOR;
        let cap = 4 * floor;
        assert_eq!(integrated_budget_bytes(floor, 0, cap), floor);
        assert_eq!(integrated_budget_bytes(floor, floor / 2, cap), floor);
        assert_eq!(integrated_budget_bytes(floor, 2 * floor, cap), 2 * floor);
        assert_eq!(integrated_budget_bytes(floor, 4 * floor, cap), cap);
        assert_eq!(integrated_budget_bytes(floor, u64::MAX, cap), cap);
        assert_eq!(integrated_budget_bytes(floor, 2 * floor, floor), floor);
    }

    #[test]
    fn one_large_claim_is_clamped_to_the_integrated_cap() {
        let budget = integrated_budget_at_its_cap(None);
        let _claim = budget.claim(8 * INTEGRATED_BUDGET_CAP_BYTES);
        assert_eq!(budget.device_budget().bytes(), INTEGRATED_BUDGET_CAP_BYTES);
        assert_eq!(budget.device_budget().provenance(), Provenance::Host);
        assert_eq!(
            budget.max_bytes(),
            gate_bytes(INTEGRATED_BUDGET_CAP_BYTES, true)
        );
    }

    #[test]
    fn many_claims_together_are_clamped_to_the_integrated_cap() {
        let budget = integrated_budget_at_its_cap(None);
        let claims: Vec<_> = (0..6)
            .map(|_| budget.claim(INTEGRATED_BUDGET_CAP_BYTES / 2))
            .collect();
        assert_eq!(budget.device_budget().bytes(), INTEGRATED_BUDGET_CAP_BYTES);
        drop(claims);
        assert_eq!(budget.device_budget().bytes(), UNCLAIMED_FLOOR);
    }

    #[test]
    fn integrated_device_budget_admits_exactly_n_permits() {
        let mut shapes = vec![(1152, 632)];
        for side in [704, 1152, 1536] {
            shapes.push((side, side));
        }
        for (width, height) in shapes {
            for format in [SampleFormat::U16, SampleFormat::F32] {
                for warped in [true, false] {
                    let model = device_bytes_per_tile(width, height, 3, 5, warped, format);
                    let permit = permit_bytes(model, warped, true);
                    for n in [1usize, 4, 8, 32] {
                        let what = format!("{width}x{height} {format:?} warped={warped} n={n}");
                        let gate = gate_bytes(integrated_device_budget(model, warped, n), true);
                        assert_eq!(tiles_in_flight_for_budget(permit, gate, 32), n, "{what}");
                        let live = (n - 1) as u64 * permit;
                        assert!(byte_sum_admission(n - 1, live, permit, gate, 64), "{what}");
                        assert!(
                            !byte_sum_admission(n, n as u64 * permit, permit, gate, 64),
                            "{what}: permit {} fits",
                            n + 1
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn integrated_device_budget_saturates() {
        assert_eq!(integrated_device_budget(u64::MAX, true, 32), u64::MAX);
        assert_eq!(integrated_device_budget(1000, true, 0), 0);
    }

    #[test]
    fn an_integrated_budget_in_force_is_the_floor_or_the_sum_of_claims() {
        let budget = integrated_budget(None);
        let at = |budget: &VramBudget| budget.device_budget();
        assert_eq!(at(&budget).bytes(), UNCLAIMED_FLOOR);
        assert_eq!(at(&budget).provenance(), Provenance::Host);
        assert_eq!(budget.max_bytes(), gate_bytes(UNCLAIMED_FLOOR, true));

        let small = budget.claim(UNCLAIMED_FLOOR / 4);
        assert_eq!(
            at(&budget).bytes(),
            UNCLAIMED_FLOOR,
            "a small claim stays on the floor"
        );
        let large = budget.claim(4 * UNCLAIMED_FLOOR);
        assert_eq!(
            at(&budget).bytes(),
            4 * UNCLAIMED_FLOOR + UNCLAIMED_FLOOR / 4
        );
        assert_eq!(budget.max_bytes(), gate_bytes(at(&budget).bytes(), true));
        drop(small);
        assert_eq!(at(&budget).bytes(), 4 * UNCLAIMED_FLOOR);
        drop(large);
        assert_eq!(at(&budget).bytes(), UNCLAIMED_FLOOR);
    }

    #[test]
    fn limit_for_follows_the_claims() {
        let budget = integrated_budget(None);
        let permit = 200 << 20;
        let on_floor = budget.limit_for(permit);
        let claim = budget.claim(integrated_device_budget(permit, true, 12));
        assert!(budget.limit_for(permit) > on_floor);
        assert_eq!(budget.limit_for(permit), 12);
        drop(claim);
        assert_eq!(budget.limit_for(permit), on_floor);
    }

    #[test]
    fn a_claim_that_raises_the_limit_wakes_a_waiter() {
        let budget = integrated_budget(None);
        let gate = budget.max_bytes();
        let holder = budget.acquire_owned(gate);
        let (sent, received) = std::sync::mpsc::channel();
        let waiter = {
            let budget = budget.clone();
            std::thread::spawn(move || {
                let permit = budget.acquire_owned(gate);
                sent.send(()).unwrap();
                drop(permit);
            })
        };
        assert!(
            received
                .recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "the gate is full until a claim raises it"
        );
        let _claim = budget.claim(4 * UNCLAIMED_FLOOR);
        received
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the claim wakes the waiter");
        waiter.join().unwrap();
        drop(holder);
    }

    #[test]
    fn a_ceiling_lowers_an_integrated_budget_and_never_raises_it() {
        let low = integrated_budget(Some(UNCLAIMED_FLOOR / 2));
        let _claim = low.claim(4 * UNCLAIMED_FLOOR);
        assert_eq!(low.device_budget().bytes(), UNCLAIMED_FLOOR / 2);
        assert_eq!(low.device_budget().provenance(), Provenance::Explicit);

        let at_the_shipped_cap =
            integrated_budget_at_its_cap(Some(INTEGRATED_BUDGET_CAP_BYTES / 4));
        let _claim = at_the_shipped_cap.claim(8 * INTEGRATED_BUDGET_CAP_BYTES);
        assert_eq!(
            at_the_shipped_cap.device_budget(),
            DeviceBudget::explicit(INTEGRATED_BUDGET_CAP_BYTES / 4),
            "a ceiling below the shipped cap lowers it"
        );

        let high = integrated_budget(Some(8 * UNCLAIMED_FLOOR));
        let _claim = high.claim(2 * UNCLAIMED_FLOOR);
        assert_eq!(high.device_budget().bytes(), 2 * UNCLAIMED_FLOOR);
        assert_eq!(high.device_budget().provenance(), Provenance::Host);
    }

    #[test]
    fn a_discrete_budget_ignores_claims_and_keeps_its_probed_bytes() {
        let budget = Arc::new(VramBudget::new(DeviceBudget::probed(8 << 30), None, false));
        let _claim = budget.claim(1 << 40);
        assert_eq!(budget.device_budget(), DeviceBudget::probed(8 << 30));
        assert_eq!(budget.max_bytes(), 8 << 30);

        let capped = VramBudget::new(DeviceBudget::probed(8 << 30), Some(1 << 30), false);
        assert_eq!(capped.device_budget(), DeviceBudget::explicit(1 << 30));
    }

    #[test]
    fn a_tiny_budget_serializes_two_threads_to_one_at_a_time() {
        // No GPU needed: `VramBudget` itself names no `wgpu` type. Two
        // threads both try to acquire a one-permit budget; this proves the
        // gate actually blocks rather than merely computing a limit.
        let budget = std::sync::Arc::new(discrete_budget(1));
        let live = std::sync::Arc::new(AtomicUsize::new(0));
        let observed_concurrent = std::sync::Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let budget = budget.clone();
            let live = live.clone();
            let observed_concurrent = observed_concurrent.clone();
            handles.push(std::thread::spawn(move || {
                let _permit = budget.acquire_owned(1);
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                observed_concurrent.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(5));
                live.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(observed_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(budget.peak_in_flight(), 1);
        assert_eq!(budget.limit_for(1), 1);
    }

    #[test]
    fn resident_bytes_count_against_the_byte_sum_but_never_block_an_empty_gate() {
        let mut gate = discrete_budget(100);
        gate.cap = 4;
        let budget = Arc::new(gate);
        // Two resident templates already exceed the budget between them.
        let first = budget.acquire_resident(70);
        let second = budget.acquire_resident(70);
        assert_eq!(budget.resident_bytes(), 140);
        assert!(
            budget.admits(1_000),
            "an empty gate admits one session of any size"
        );
        let session = budget.acquire_owned(1_000);
        assert_eq!(budget.peak_in_flight(), 1);
        assert!(
            !budget.admits(1),
            "resident bytes and a live session over the budget make a second session wait"
        );
        drop(session);
        drop(first);
        assert_eq!(budget.resident_bytes(), 70);
        assert!(budget.admits(1_000), "the gate is empty again");
        // A live session of 20 B next to 70 B resident leaves room for 10 B.
        let session = budget.acquire_owned(20);
        assert!(budget.admits(10));
        assert!(!budget.admits(11));
        drop(session);
        drop(second);
        assert_eq!(budget.resident_bytes(), 0);
        assert_eq!(
            budget.peak_in_flight(),
            1,
            "resident permits never count as live"
        );
    }

    #[test]
    fn reset_peak_restarts_the_high_water_interval() {
        // One permit at a time on one thread: `cap` comes from
        // `available_parallelism`, so a nested `acquire_owned` on a single-core
        // host would block forever.
        let budget = Arc::new(discrete_budget(1));

        let permit = budget.acquire_owned(1);
        drop(permit);
        assert_eq!(budget.peak_in_flight(), 1);

        budget.reset_peak();
        assert_eq!(budget.peak_in_flight(), 0);

        let permit = budget.acquire_owned(1);
        drop(permit);
        // The second interval is measured on its own, not as the max over
        // both.
        assert_eq!(budget.peak_in_flight(), 1);
    }

    /// A budget of `bytes` over `cap` tiles, discrete or integrated.
    fn capped_budget(integrated: bool, bytes: u64, cap: usize) -> Arc<VramBudget> {
        let mut budget = VramBudget::new(DeviceBudget::probed(bytes), None, integrated);
        budget.cap = cap;
        Arc::new(budget)
    }

    const LOWERED_LIMIT_CAPS: [usize; 3] = [1, 3, 32];

    #[test]
    fn lowered_limit_halves_the_live_count_and_floors_at_one() {
        for integrated in [false, true] {
            for cap in LOWERED_LIMIT_CAPS {
                for live in 1..=cap.min(6) {
                    let budget = capped_budget(integrated, 1 << 40, cap);
                    let permits: Vec<_> = (0..live).map(|_| budget.acquire_owned(1)).collect();
                    let expected = (live / 2).max(1).min(cap);
                    let retry = budget.lower_in_flight(cap);
                    let label = format!("integrated={integrated} cap={cap} live={live}");
                    assert_eq!(budget.in_flight_limit(), expected, "{label}");
                    assert_eq!(retry, expected < cap, "{label}");
                    drop(permits);
                    let reductions = budget.take_in_flight_reductions();
                    let fell = if expected < cap {
                        vec![(live, expected)]
                    } else {
                        vec![]
                    };
                    assert_eq!(reductions, fell, "{label}");
                }
            }
        }
    }

    #[test]
    fn lowered_limit_never_rises_until_the_take_restores_the_cap() {
        let budget = capped_budget(false, 1 << 40, 32);
        let permits: Vec<_> = (0..8).map(|_| budget.acquire_owned(1)).collect();
        assert!(budget.lower_in_flight(32));
        assert_eq!(budget.in_flight_limit(), 4);
        drop(permits);
        let permits: Vec<_> = (0..3).map(|_| budget.acquire_owned(1)).collect();
        assert!(budget.lower_in_flight(4));
        assert_eq!(budget.in_flight_limit(), 1);
        drop(permits);
        let one = budget.acquire_owned(1);
        assert!(
            !budget.lower_in_flight(1),
            "at the floor the tile is not retried"
        );
        assert_eq!(budget.in_flight_limit(), 1);
        drop(one);
        assert_eq!(budget.take_in_flight_reductions(), vec![(8, 4), (3, 1)]);
        assert_eq!(budget.in_flight_limit(), 32);
        assert!(budget.take_in_flight_reductions().is_empty());

        // Admission cannot put eight tiles in flight under a limit of 1, so
        // the state is set directly: a refusal with eight live tiles must not
        // read their count as a higher limit.
        let permits: Vec<_> = (0..8).map(|_| budget.acquire_owned(1)).collect();
        budget.in_flight.lock().unwrap().lowered = Some(1);
        assert!(
            budget.lower_in_flight(3),
            "a tile admitted under 3 retries at the limit of 1"
        );
        assert_eq!(
            budget.in_flight_limit(),
            1,
            "eight live tiles raise nothing"
        );
        drop(permits);
        assert!(
            budget.take_in_flight_reductions().is_empty(),
            "no step is recorded"
        );
        assert_eq!(budget.in_flight_limit(), 32);
    }

    #[test]
    fn lowered_limit_two_refusals_at_one_live_count_lower_once() {
        let budget = capped_budget(false, 1 << 40, 32);
        let permits: Vec<_> = (0..4).map(|_| budget.acquire_owned(1)).collect();
        assert!(budget.lower_in_flight(32));
        assert!(
            budget.lower_in_flight(32),
            "the second refused tile retries too"
        );
        assert_eq!(budget.in_flight_limit(), 2);
        drop(permits);
        assert_eq!(budget.take_in_flight_reductions(), vec![(4, 2)]);
    }

    #[test]
    fn lowered_limit_holds_admission_and_limit_for_and_admits_an_oversize_tile_alone() {
        let budget = capped_budget(false, 1_000, 32);
        assert_eq!(budget.limit_for(10), 32);
        let permits: Vec<_> = (0..4).map(|_| budget.acquire_owned(10)).collect();
        assert!(budget.lower_in_flight(32));
        assert_eq!(
            budget.limit_for(10),
            2,
            "limit_for never exceeds the lowered limit"
        );
        assert_eq!(budget.limit_for(2_000), 1);
        drop(permits);
        let first = budget.acquire_owned(10);
        assert!(budget.admits(10), "one live tile under a limit of 2");
        let second = budget.acquire_owned(10);
        assert!(
            !budget.admits(10),
            "the lowered count refuses a third tile that fits the bytes"
        );
        drop((first, second));
        assert!(budget.admits(5_000), "an oversize tile is admitted alone");
        budget.take_in_flight_reductions();
        let permits: Vec<_> = (0..3).map(|_| budget.acquire_owned(10)).collect();
        assert!(budget.admits(10), "the restored cap admits again");
        drop(permits);
    }

    #[test]
    fn lowered_limit_keeps_the_resident_frame_count_on_the_cap() {
        let budget = capped_budget(false, 1_000, 8);
        let before = budget.resident_frames(10, 5, 100);
        let permits: Vec<_> = (0..4).map(|_| budget.acquire_owned(10)).collect();
        assert!(budget.lower_in_flight(8));
        assert_eq!(budget.resident_frames(10, 5, 100), before);
        drop(permits);
    }
}

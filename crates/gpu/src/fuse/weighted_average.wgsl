// SPDX-License-Identifier: GPL-3.0-only
//
// The `f32` GPU twin of `focusforge_core::fuse::weighted_average::WeightedAverage`:
// `weigh` weighs a frame's score and keeps the running best, `flag_large` and
// `accumulate` mark oversized samples and add the weighted ones, `finish`
// divides. Bit 31 of a winner asks the host to finish the tile.

const HOST_FLAG: u32 = 0x80000000u;

struct Best {
    weight: f32,
    winner: u32,
}

struct Total {
    den: f32,
    count: u32,
}

struct WeighParams {
    len: u32,
    frame: u32,
    scale: f32,
    exponent: f32,
    ceiling: f32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

struct FlagParams {
    len: u32,
    spp: u32,
    limit: f32,
    _pad0: u32,
}

struct SampleParams {
    len: u32,
    spp: u32,
    _pad0: u32,
    _pad1: u32,
}

@group(0) @binding(0) var<storage, read> score: array<f32>;
@group(0) @binding(1) var<storage, read_write> weight: array<f32>;
@group(0) @binding(2) var<storage, read_write> best: array<Best>;
@group(0) @binding(3) var<storage, read_write> total: array<Total>;
@group(0) @binding(4) var<uniform> weigh_params: WeighParams;

// One invocation per pixel of one frame.
@compute @workgroup_size(64)
fn weigh(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let p = linear_index(global_id);
    if (p >= weigh_params.len) {
        return;
    }
    let s = score[p];
    if (s < 0.0) {
        weight[p] = -1.0;
        return;
    }
    var w = 0.0;
    if (s != 0.0) {
        w = pow(s * weigh_params.scale, weigh_params.exponent);
    }
    weight[p] = w;
    total[p].den = total[p].den + w;
    total[p].count = total[p].count + 1u;

    var winner = best[p].winner;
    if (w > best[p].weight) {
        best[p].weight = w;
        winner = (winner & HOST_FLAG) | weigh_params.frame;
    }
    if (s > weigh_params.ceiling) {
        winner = winner | HOST_FLAG;
    }
    best[p].winner = winner;
}

@group(0) @binding(0) var<storage, read> flag_plane: array<f32>;
@group(0) @binding(1) var<storage, read_write> flag_best: array<Best>;
@group(0) @binding(2) var<uniform> flag_params: FlagParams;

// One invocation per sample: asks for the host where a sample is at or above
// `limit` in magnitude, and where the implementation keeps comparisons on NaN
// and infinity, for those too; WGSL does not promise they are kept.
@compute @workgroup_size(64)
fn flag_large(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= flag_params.len) {
        return;
    }
    if (!(abs(flag_plane[i]) < flag_params.limit)) {
        let p = i / flag_params.spp;
        flag_best[p].winner = flag_best[p].winner | HOST_FLAG;
    }
}

@group(0) @binding(0) var<storage, read> frame_weight: array<f32>;
@group(0) @binding(1) var<storage, read> plane: array<f32>;
@group(0) @binding(2) var<storage, read_write> numerator: array<f32>;
@group(0) @binding(3) var<storage, read_write> plain_sum: array<f32>;
@group(0) @binding(4) var<uniform> accumulate_params: SampleParams;

// One invocation per sample of one frame.
@compute @workgroup_size(64)
fn accumulate(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= accumulate_params.len) {
        return;
    }
    let w = frame_weight[i / accumulate_params.spp];
    if (w < 0.0) {
        return;
    }
    let v = plane[i];
    numerator[i] = numerator[i] + w * v;
    plain_sum[i] = plain_sum[i] + v;
}

@group(0) @binding(0) var<storage, read> blend_numerator: array<f32>;
@group(0) @binding(1) var<storage, read> blend_plain_sum: array<f32>;
@group(0) @binding(2) var<storage, read> blend_total: array<Total>;
@group(0) @binding(3) var<storage, read_write> blended: array<f32>;
@group(0) @binding(4) var<uniform> finish_params: SampleParams;

// One invocation per sample: no eligible frame is zero, a positive weight sum
// is the blend, and all-zero weights are the plain mean of the eligible frames.
@compute @workgroup_size(64)
fn finish(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= finish_params.len) {
        return;
    }
    let t = blend_total[i / finish_params.spp];
    if (t.count == 0u) {
        blended[i] = 0.0;
    } else if (t.den > 0.0) {
        blended[i] = blend_numerator[i] / t.den;
    } else {
        blended[i] = blend_plain_sum[i] / f32(t.count);
    }
}

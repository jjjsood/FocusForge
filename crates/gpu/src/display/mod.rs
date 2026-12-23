// SPDX-License-Identifier: GPL-3.0-only

//! The display kernel: a 16-to-8-bit reduction with ordered dither and no
//! tone curve (`tonemap.wgsl`, the WGSL twin of
//! `focusforge_core::display::tonemap_cpu`), the display texture Slint
//! imports, and the one readback path that exists only for the parity test.
//! The only kernel in this crate that exists because of a display
//! constraint (Slint's `Rgba8Unorm`/`Rgba8UnormSrgb` texture-importer
//! contract) rather than a performance one.

pub mod preview;
pub mod readback;
pub use readback::read_display_texture;

use focusforge_core::tile::Rect;
use focusforge_core::timing::{TimingCounter, measurement_scope, record_timing};

use crate::device::GpuError;
use crate::errors::scoped_device_call;
use crate::pack::packed_len;
use crate::pipeline::{
    Pipeline, build_pipeline, entry, grid_groups, record_dispatch, storage_entry,
    storage_texture_entry, submit, uniform_entry, words_to_bytes,
};
use crate::transfer::{create_staging_buffer, create_storage_buffer, write_samples, write_with};

const WGSL_SRC: &str = concat!(include_str!("dither.wgsl"), include_str!("tonemap.wgsl"));

/// The one format Slint's texture importer accepts that this crate uses.
/// `Rgba8UnormSrgb` would linearise on sample, a second correction on
/// already display-referred material.
pub const DISPLAY_TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The usage set the display texture is created with: `STORAGE_BINDING` for
/// the kernel's write, `COPY_SRC` for [`read_display_texture`], `COPY_DST` for
/// [`DisplayRenderer::shift`], and `TEXTURE_BINDING | RENDER_ATTACHMENT`, the
/// pair `slint::Image::try_from(wgpu::Texture)` checks.
pub const DISPLAY_TEXTURE_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::from_bits_truncate(
    wgpu::TextureUsages::STORAGE_BINDING.bits()
        | wgpu::TextureUsages::TEXTURE_BINDING.bits()
        | wgpu::TextureUsages::RENDER_ATTACHMENT.bits()
        | wgpu::TextureUsages::COPY_SRC.bits()
        | wgpu::TextureUsages::COPY_DST.bits(),
);

/// The display surface: allocated once, re-used across frames, and
/// re-allocated only when the image it shows changes size. One per
/// pane -- `crates/gui/src/gpu_canvas.rs` owns two.
pub struct DisplayTexture {
    texture: wgpu::Texture,
    width: u32,
    height: u32,
}

impl DisplayTexture {
    /// Creates a new `Rgba8Unorm` texture of exactly `width x height`, with
    /// both usages `Image::try_from` checks plus this crate's own two
    /// additions.
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let extent = (width, height);
        #[cfg(feature = "gpu-tests")]
        let extent = crate::harness::refused_texture_extent(device, extent);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("focusforge-gpu-display-texture"),
            size: wgpu::Extent3d {
                width: extent.0,
                height: extent.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DISPLAY_TEXTURE_FORMAT,
            usage: DISPLAY_TEXTURE_USAGE,
            view_formats: &[],
        });
        DisplayTexture {
            texture,
            width,
            height,
        }
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

/// The kernel's uniform: 28 bytes, far under
/// `max_uniform_buffer_binding_size = 16 KiB`. Its fields are `u32`s of mixed
/// meaning, with no sample slice to view as bytes.
struct Params {
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    index_scale: u32,
    /// Only read by the `overlay` entry point; `render` leaves this at 0.
    alpha: u32,
    origin_x: u32,
    origin_y: u32,
}

impl Params {
    fn to_bytes(&self) -> Vec<u8> {
        words_to_bytes(&[
            self.width,
            self.height,
            self.samples_per_pixel,
            self.index_scale,
            self.alpha,
            self.origin_x,
            self.origin_y,
        ])
    }
}

fn tonemap_pipeline(device: &wgpu::Device) -> Pipeline {
    build_pipeline(
        device,
        WGSL_SRC,
        "focusforge-gpu-display-tonemap",
        "main",
        &[
            storage_entry(0, true),
            uniform_entry(1),
            storage_texture_entry(2),
        ],
    )
}

fn overlay_pipeline(device: &wgpu::Device) -> Pipeline {
    build_pipeline(
        device,
        WGSL_SRC,
        "focusforge-gpu-display-overlay",
        "overlay",
        &[
            storage_entry(0, true),
            uniform_entry(1),
            storage_texture_entry(2),
            storage_entry(3, true),
        ],
    )
}

/// Writes `samples` into `buffer`, re-created first if its size no longer
/// fits (see [`Retained`]; a `whole`-view write may also shrink it), packed as
/// [`write_samples`] writes them. Timed and byte-counted so every caller's
/// upload cost is attributed.
fn upload_samples_retained(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffer: &mut Retained,
    samples: &[u16],
    whole: bool,
    label: &str,
) -> Result<(), GpuError> {
    let byte_len = packed_len(samples.len());
    buffer.ensure_for(device, byte_len as u64, whole, label);
    let _scope = measurement_scope("gpu_display_upload");
    write_samples(queue, buffer.buffer(), samples)?;
    record_timing(TimingCounter::UploadBytes, byte_len as u64);
    Ok(())
}

/// Writes `colors` into `buffer`, re-created first if its size no longer
/// fits (as [`upload_samples_retained`]), one little-endian `u32` per
/// colour, `0xWWBBGGRR` -- the WGSL kernel's `overlay_colors` layout, `WW`
/// the texel's weight (`255` for an empty `weights`) -- straight into the
/// queue's staging view. The 3-to-4-byte expansion is the pack, timed and
/// byte-counted apart from the upload.
fn upload_colors_retained(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffer: &mut Retained,
    colors: &[[u8; 3]],
    weights: &[u8],
    whole: bool,
    label: &str,
) -> Result<(), GpuError> {
    debug_assert!(weights.is_empty() || weights.len() == colors.len());
    let byte_len = colors.len() * 4;
    buffer.ensure_for(device, byte_len as u64, whole, label);
    let _scope = measurement_scope("gpu_display_pack");
    write_with(queue, buffer.buffer(), byte_len, |view| {
        let (words, _) = view.into_chunks::<4>();
        words.write_iter(
            colors
                .iter()
                .enumerate()
                .map(|(i, &[r, g, b])| [r, g, b, weights.get(i).copied().unwrap_or(255)]),
        );
    })?;
    record_timing(TimingCounter::PackedBytes, byte_len as u64);
    record_timing(TimingCounter::UploadBytes, byte_len as u64);
    Ok(())
}

fn params_buffer(device: &wgpu::Device, label: &str) -> wgpu::Buffer {
    record_timing(TimingCounter::AllocationBytes, 28);
    record_timing(TimingCounter::AllocationOperations, 1);
    let size = 28;
    #[cfg(feature = "gpu-tests")]
    let size = crate::harness::refused_buffer_size(device, size);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// A storage buffer kept across calls, re-created at exactly the bytes needed
/// when `needed` exceeds the capacity. [`Self::ensure`] also re-creates it when
/// `needed` is under a quarter of the capacity, so the capacity then lies in
/// `[needed, 4 * needed]`; [`Self::ensure_for`] does so only for a whole-view
/// draw, so band draws never shrink a buffer a whole view sized.
#[derive(Default)]
pub(crate) struct Retained {
    buffer: Option<wgpu::Buffer>,
    capacity: u64,
}

impl Retained {
    pub(crate) fn ensure(&mut self, device: &wgpu::Device, needed: u64, label: &str) {
        self.ensure_with(device, needed, true, label, create_storage_buffer);
    }

    /// [`Self::ensure`], shrinking only when `whole`.
    fn ensure_for(&mut self, device: &wgpu::Device, needed: u64, whole: bool, label: &str) {
        self.ensure_with(device, needed, whole, label, create_storage_buffer);
    }

    /// [`Self::ensure`] over a `COPY_DST | MAP_READ` readback buffer.
    pub(crate) fn ensure_staging(&mut self, device: &wgpu::Device, needed: u64, label: &str) {
        self.ensure_with(device, needed, true, label, create_staging_buffer);
    }

    fn ensure_with(
        &mut self,
        device: &wgpu::Device,
        needed: u64,
        shrink: bool,
        label: &str,
        create: fn(&wgpu::Device, u64, &str) -> wgpu::Buffer,
    ) {
        let reuse = self.buffer.is_some()
            && needed <= self.capacity
            && (!shrink || needed * 4 >= self.capacity);
        if reuse {
            return;
        }
        self.buffer = Some(create(device, needed, label));
        record_timing(TimingCounter::AllocationBytes, needed);
        record_timing(TimingCounter::AllocationOperations, 1);
        self.capacity = needed;
    }

    /// Drops the buffer; the next `ensure` creates one.
    pub(crate) fn clear(&mut self) {
        self.buffer = None;
    }

    pub(crate) fn buffer(&self) -> &wgpu::Buffer {
        self.buffer
            .as_ref()
            .expect("ensure always leaves a buffer set")
    }
}

/// The display and overlay kernels' pipelines, params buffers, source
/// and source buffers, retained across calls to [`Self::render`] and
/// [`Self::render_overlay`] rather than rebuilt per frame -- one instance per
/// attached device, shared by every pane that draws through it.
pub struct DisplayRenderer {
    pipeline: Pipeline,
    params_buffer: wgpu::Buffer,
    source: Retained,
    overlay_pipeline: Pipeline,
    overlay_params: wgpu::Buffer,
    overlay_composite: Retained,
    overlay_colors: Retained,
    shift_scratch: Option<DisplayTexture>,
    /// Set when a draw failed: the next draw re-creates the params buffers
    /// and drops every retained buffer first, since a refused creation leaves
    /// an invalid buffer that only reports itself when it is used.
    stale: bool,
}

impl DisplayRenderer {
    /// Builds both pipelines and both fixed-size params buffers once; the
    /// source buffers are created lazily on the first draw, once their byte
    /// lengths are known.
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            pipeline: tonemap_pipeline(device),
            params_buffer: params_buffer(device, "focusforge-gpu-display-params"),
            source: Retained::default(),
            overlay_pipeline: overlay_pipeline(device),
            overlay_params: params_buffer(device, "focusforge-gpu-overlay-params"),
            overlay_composite: Retained::default(),
            overlay_colors: Retained::default(),
            shift_scratch: None,
            stale: false,
        }
    }

    /// Runs `draw` on this renderer inside the shared error scope, after
    /// re-creating what a failed draw left invalid.
    fn guarded(
        &mut self,
        device: &wgpu::Device,
        draw: impl FnOnce(&mut Self) -> Result<(), GpuError>,
    ) -> Result<(), GpuError> {
        let result = scoped_device_call(device, false, || {
            if self.stale {
                self.params_buffer = params_buffer(device, "focusforge-gpu-display-params");
                self.overlay_params = params_buffer(device, "focusforge-gpu-overlay-params");
                self.source.clear();
                self.overlay_composite.clear();
                self.overlay_colors.clear();
                self.shift_scratch = None;
            }
            draw(self)
        });
        self.stale = result.is_err();
        result
    }

    /// Moves every texel of `target` by `(dx, dy)` whole texels: the texel at
    /// `(x, y)` lands at `(x + dx, y + dy)`. Texels outside the overlap keep
    /// their value; a shift of a full extent or more changes nothing. The
    /// overlap goes through a retained scratch texture, since a copy inside
    /// one texture may not overlap itself; both copies run in one submission.
    pub fn shift(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        (dx, dy): (i32, i32),
    ) {
        let (width, height) = (target.width(), target.height());
        if (dx == 0 && dy == 0) || dx.unsigned_abs() >= width || dy.unsigned_abs() >= height {
            return;
        }
        let overlap = wgpu::Extent3d {
            width: width - dx.unsigned_abs(),
            height: height - dy.unsigned_abs(),
            depth_or_array_layers: 1,
        };
        if self
            .shift_scratch
            .as_ref()
            .is_none_or(|scratch| scratch.width() < width || scratch.height() < height)
        {
            self.shift_scratch = Some(DisplayTexture::new(device, width, height));
            record_timing(
                TimingCounter::AllocationBytes,
                u64::from(width) * u64::from(height) * 4,
            );
            record_timing(TimingCounter::AllocationOperations, 1);
        }
        let scratch = self
            .shift_scratch
            .as_ref()
            .expect("the scratch texture was just ensured");
        // The overlap starts where the shift moves texels away from, and lands
        // where they go.
        let (from_x, to_x) = (dx.min(0).unsigned_abs(), dx.max(0).unsigned_abs());
        let (from_y, to_y) = (dy.min(0).unsigned_abs(), dy.max(0).unsigned_abs());
        fn at(texture: &wgpu::Texture, x: u32, y: u32) -> wgpu::TexelCopyTextureInfo<'_> {
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            }
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("focusforge-gpu-display-shift"),
        });
        encoder.copy_texture_to_texture(
            at(target.texture(), from_x, from_y),
            at(scratch.texture(), 0, 0),
            overlap,
        );
        encoder.copy_texture_to_texture(
            at(scratch.texture(), 0, 0),
            at(target.texture(), to_x, to_y),
            overlap,
        );
        queue.submit(Some(encoder.finish()));
    }

    /// Runs the display kernel over the whole of `target`: see
    /// [`Self::render_rect`]. `src.len()` must equal exactly
    /// `target.width() * target.height() * samples_per_pixel`.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        src: &[u16],
        samples_per_pixel: u32,
        index_scale: u32,
    ) -> Result<(), GpuError> {
        self.render_rect(
            device,
            queue,
            target,
            full_rect(target),
            src,
            samples_per_pixel,
            index_scale,
        )
    }

    /// Runs the display kernel over `rect` of `target`; every other texel
    /// keeps its value. `src` holds the rect's rows only, exactly
    /// `rect.width * rect.height * samples_per_pixel` samples, and `rect` must
    /// lie inside `target`. Creates no `MAP_READ` buffer -- readback exists
    /// only in [`read_display_texture`].
    ///
    /// A refused allocation or upload, or a target whose creation was
    /// refused, is an `Err` and leaves `target` as it was; the next call
    /// starts from fresh buffers.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rect(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        rect: Rect,
        src: &[u16],
        samples_per_pixel: u32,
        index_scale: u32,
    ) -> Result<(), GpuError> {
        self.guarded(device, |this| {
            this.draw_rect(
                device,
                queue,
                target,
                rect,
                src,
                samples_per_pixel,
                index_scale,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rect(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        rect: Rect,
        src: &[u16],
        samples_per_pixel: u32,
        index_scale: u32,
    ) -> Result<(), GpuError> {
        let _scope = measurement_scope("gpu_display_render");
        let whole = rect == full_rect(target);
        upload_samples_retained(
            device,
            queue,
            &mut self.source,
            src,
            whole,
            "focusforge-gpu-display-src",
        )?;

        let params = Params {
            width: rect.width,
            height: rect.height,
            samples_per_pixel,
            index_scale,
            alpha: 0,
            origin_x: rect.x,
            origin_y: rect.y,
        };
        queue.write_buffer(&self.params_buffer, 0, &params.to_bytes());

        let view = target
            .texture()
            .create_view(&wgpu::TextureViewDescriptor::default());

        let _scope = measurement_scope("gpu_cpu_submit_2d");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("focusforge-gpu-display-tonemap"),
        });
        let recorded = record_dispatch(
            device,
            &mut encoder,
            &self.pipeline,
            &[
                entry(0, self.source.buffer()),
                entry(1, &self.params_buffer),
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
            ],
            grid_groups((rect.width, rect.height)),
            "focusforge-gpu-display-tonemap",
        );
        if recorded {
            submit(queue, encoder);
        }
        Ok(())
    }

    /// Blends each pixel's colour in `colors` over `composite` at `alpha` (`0`
    /// transparent, `255` opaque), scaled per pixel by `weights` (empty: `255`
    /// everywhere), into `target`: see
    /// [`Self::render_overlay_rect`]. `composite.len()` must equal
    /// `target.width() * target.height() * 3`; `colors.len()` must equal
    /// `target.width() * target.height()`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_overlay(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        composite: &[u16],
        colors: &[[u8; 3]],
        weights: &[u8],
        alpha: u8,
    ) -> Result<(), GpuError> {
        self.render_overlay_rect(
            device,
            queue,
            target,
            full_rect(target),
            composite,
            colors,
            weights,
            alpha,
        )
    }

    /// The overlay blend over `rect` of `target`, through the retained
    /// pipeline and buffers; every other texel keeps its value. `composite`
    /// (three samples per texel), `colors` and a non-empty `weights` hold the
    /// rect's rows only, and `rect` must lie inside `target`. Failure
    /// behaves as in [`Self::render_rect`].
    #[allow(clippy::too_many_arguments)]
    pub fn render_overlay_rect(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        rect: Rect,
        composite: &[u16],
        colors: &[[u8; 3]],
        weights: &[u8],
        alpha: u8,
    ) -> Result<(), GpuError> {
        self.guarded(device, |this| {
            this.draw_overlay_rect(
                device, queue, target, rect, composite, colors, weights, alpha,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_overlay_rect(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &DisplayTexture,
        rect: Rect,
        composite: &[u16],
        colors: &[[u8; 3]],
        weights: &[u8],
        alpha: u8,
    ) -> Result<(), GpuError> {
        let _scope = measurement_scope("gpu_display_render_overlay");
        let whole = rect == full_rect(target);
        upload_samples_retained(
            device,
            queue,
            &mut self.overlay_composite,
            composite,
            whole,
            "focusforge-gpu-overlay-composite",
        )
        .and_then(|()| {
            upload_colors_retained(
                device,
                queue,
                &mut self.overlay_colors,
                colors,
                weights,
                whole,
                "focusforge-gpu-overlay-colors",
            )
        })?;

        let params = Params {
            width: rect.width,
            height: rect.height,
            samples_per_pixel: 3,
            index_scale: 0,
            alpha: u32::from(alpha),
            origin_x: rect.x,
            origin_y: rect.y,
        };
        queue.write_buffer(&self.overlay_params, 0, &params.to_bytes());

        let view = target
            .texture()
            .create_view(&wgpu::TextureViewDescriptor::default());

        let _scope = measurement_scope("gpu_cpu_submit_2d");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("focusforge-gpu-display-overlay"),
        });
        let recorded = record_dispatch(
            device,
            &mut encoder,
            &self.overlay_pipeline,
            &[
                entry(0, self.overlay_composite.buffer()),
                entry(1, &self.overlay_params),
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                entry(3, self.overlay_colors.buffer()),
            ],
            grid_groups((rect.width, rect.height)),
            "focusforge-gpu-display-overlay",
        );
        if recorded {
            submit(queue, encoder);
        }
        Ok(())
    }
}

fn full_rect(target: &DisplayTexture) -> Rect {
    Rect::new(0, 0, target.width(), target.height())
}

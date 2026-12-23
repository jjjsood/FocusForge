// SPDX-License-Identifier: GPL-3.0-only

//! The compute-pipeline plumbing every kernel family builds through: the
//! `Pipeline` type, bind-group-layout-entry helpers, the bind-group entry
//! helper, the pipeline builder, the dispatch recorder with its group-count
//! helpers and `submit`, the uniform-buffer upload helper and the word packer.

use focusforge_core::timing::{
    TimingCounter, bind_group_scope, gpu_tile_stage, measurement_scope, record_timing,
};

/// One compute pipeline plus the bind group layout it was built with.
pub(crate) struct Pipeline {
    pub(crate) compute: wgpu::ComputePipeline,
    pub(crate) bind_group_layout: wgpu::BindGroupLayout,
}

fn layout_entry(binding: u32, ty: wgpu::BindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty,
        count: None,
    }
}

/// The bind-group entry binding the whole of `buffer` at `binding`.
pub(crate) fn entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

/// `words` as little-endian bytes.
pub(crate) fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub(crate) fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    layout_entry(
        binding,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    )
}

pub(crate) fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    layout_entry(
        binding,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    )
}

/// A write-only `Rgba8Unorm` storage-texture binding -- the display kernel's
/// `dst` (`crate::display`), the only kernel in this crate that writes a
/// texture rather than a buffer. `downlevel_defaults()` allows 4 storage
/// textures per stage (inherited from `defaults()`), so the device limits
/// carry this unchanged.
pub(crate) fn storage_texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    layout_entry(
        binding,
        wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
    )
}

/// Builds one [`Pipeline`]: shader module, bind group layout, pipeline
/// layout, compute pipeline. `wgsl_src` is always an `include_str!` at the
/// call site, never a string literal. Every pipeline in this crate is built
/// through this one function.
pub(crate) fn build_pipeline(
    device: &wgpu::Device,
    wgsl_src: &'static str,
    label: &str,
    entry_point: &str,
    bindings: &[wgpu::BindGroupLayoutEntry],
) -> Pipeline {
    let _scope = measurement_scope("gpu_pipeline_create");
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(wgsl_src.into()),
    });
    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: bindings,
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&bind_group_layout)],
        immediate_size: 0,
    });
    let compute = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        module: &shader,
        entry_point: Some(entry_point),
        compilation_options: Default::default(),
        cache: None,
    });
    record_timing(TimingCounter::PipelineCreations, 1);
    Pipeline {
        compute,
        bind_group_layout,
    }
}

/// The workgroup counts of a 1-D kernel over `invocations` invocations:
/// `ceil(invocations / 64)` workgroups folded into rows of 65,535, the least
/// `max_compute_workgroups_per_dimension` any device offers, so no `u32` count
/// needs more than 1,025 rows. The kernel recovers its flat index with the
/// prelude's `linear_index` and returns past its count. Above 4,294,901,760
/// invocations the trailing ones' index wraps `u32`; a storage binding never
/// holds that many.
pub(crate) fn linear_groups(invocations: u32) -> [u32; 3] {
    let groups = invocations.div_ceil(64);
    [groups.min(65_535), groups.div_ceil(65_535), 1]
}

/// The workgroup counts of a kernel with an 8 x 8 workgroup indexing
/// `(global_id.x, global_id.y)` over a `width x height` grid:
/// `ceil(width / 8) x ceil(height / 8)`, so the ceiling is per axis rather
/// than on the product.
pub(crate) fn grid_groups((width, height): (u32, u32)) -> [u32; 3] {
    [width.div_ceil(8), height.div_ceil(8), 1]
}

/// Submits `encoder`'s commands as one submission and counts it.
pub(crate) fn submit(queue: &wgpu::Queue, encoder: wgpu::CommandEncoder) -> wgpu::SubmissionIndex {
    let index = queue.submit(Some(encoder.finish()));
    record_timing(TimingCounter::CpuSubmissions, 1);
    index
}

/// Records one compute pass of `pipeline` over `entries` into `encoder`
/// without submitting it, and reports whether it did: a zero group count
/// records nothing and returns `false`.
pub(crate) fn record_dispatch(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &Pipeline,
    entries: &[wgpu::BindGroupEntry],
    [x, y, z]: [u32; 3],
    label: &str,
) -> bool {
    if x == 0 || y == 0 || z == 0 {
        return false;
    }
    crate::errors::record_dispatch(label);
    let bind_group = {
        let _scope = bind_group_scope();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &pipeline.bind_group_layout,
            entries,
        })
    };
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        timestamp_writes: None,
    });
    pass.set_pipeline(&pipeline.compute);
    pass.set_bind_group(0, &bind_group, &[]);
    pass.dispatch_workgroups(x, y, z);
    true
}

/// An empty uniform buffer of `size` bytes, for a caller that rewrites it
/// with [`crate::transfer::write_counted`] as often as it draws.
pub(crate) fn create_uniform_buffer(device: &wgpu::Device, size: u64, label: &str) -> wgpu::Buffer {
    record_timing(TimingCounter::BufferCreations, 1);
    #[cfg(feature = "gpu-tests")]
    let size = crate::harness::refused_buffer_size(device, size);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// A uniform buffer of exactly `bytes.len()` bytes: `create_buffer` +
/// `queue.write_buffer`, never `mapped_at_creation` -- every uniform buffer
/// in this crate is built this way.
pub(crate) fn upload_params(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    bytes: &[u8],
) -> wgpu::Buffer {
    let _scope = measurement_scope("gpu_param_upload");
    let _stage = gpu_tile_stage(TimingCounter::GpuTileUploadNs);
    record_timing(TimingCounter::BufferCreations, 1);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("focusforge-gpu-params"),
        size: bytes.len() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    #[cfg(feature = "gpu-tests")]
    crate::harness::forced_upload_loss();
    queue.write_buffer(&buffer, 0, bytes);
    record_timing(TimingCounter::UploadBytes, bytes.len() as u64);
    buffer
}

#[cfg(test)]
mod tests {
    use super::linear_groups;

    /// One full row of invocations: 65,535 workgroups of 64.
    const ROW: u64 = 65_535 * 64;

    #[test]
    fn linear_groups_fold() {
        let counts = [
            0,
            1,
            63,
            64,
            65_535 * 64,
            65_535 * 64 + 1,
            3344 * 3344 * 3,
            u32::MAX,
        ];
        for n in counts {
            let [x, y, z] = linear_groups(n);
            assert_eq!(z, 1, "count {n}: z");
            assert!(x <= 65_535 && y <= 65_535, "count {n}: {x} x {y} groups");
            // Every row is x workgroups wide, so flat indices run 0..launched
            // without a gap or a repeat.
            let launched = u64::from(x) * u64::from(y) * 64;
            assert!(launched >= u64::from(n), "count {n}: launches {launched}");
            assert!(
                launched - u64::from(n) < ROW,
                "count {n}: {} idle invocations",
                launched - u64::from(n)
            );
        }
        assert_eq!(linear_groups(65_535 * 64), [65_535, 1, 1]);
        assert_eq!(linear_groups(65_535 * 64 + 1), [65_535, 2, 1]);
        assert_eq!(linear_groups(0)[0], 0, "no work launches nothing");
        assert_eq!(linear_groups(u32::MAX), [65_535, 1_025, 1]);
    }
}

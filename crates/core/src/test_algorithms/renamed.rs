// SPDX-License-Identifier: GPL-3.0-only

//! A stacking algorithm that runs another one under a different id.

use crate::algorithm::{AlgorithmError, StackAlgorithm, TileCtx, TileOutput};
use crate::gpu::FuseMethod;
use crate::params::{ParamDesc, ParamValue, ParamValues};
use crate::tile::SampleFormat;
use crate::tile::plan::TileSupport;

/// `inner` under `id`: every answer is `inner`'s, so a run fuses the same
/// samples, while anything keyed on the id (the pipeline's list of paths that
/// align first) sees another method.
pub struct Renamed {
    id: &'static str,
    inner: &'static dyn StackAlgorithm,
}

impl Renamed {
    pub fn new(id: &'static str, inner: &'static dyn StackAlgorithm) -> &'static Self {
        Box::leak(Box::new(Self { id, inner }))
    }
}

impl StackAlgorithm for Renamed {
    fn id(&self) -> &str {
        self.id
    }

    fn display_name(&self) -> &str {
        self.inner.display_name()
    }

    fn params(&self) -> &[ParamDesc] {
        self.inner.params()
    }

    fn fuse(&self, ctx: &TileCtx<'_>, cfg: &ParamValues) -> Result<TileOutput, AlgorithmError> {
        self.inner.fuse(ctx, cfg)
    }

    fn fuse_f32(
        &self,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> Result<TileOutput<f32>, AlgorithmError> {
        self.inner.fuse_f32(ctx, cfg)
    }

    fn project_defaults(&self) -> &[(&'static str, ParamValue)] {
        self.inner.project_defaults()
    }

    fn tile_support(&self, cfg: &ParamValues) -> TileSupport {
        self.inner.tile_support(cfg)
    }

    fn device_method(&self, cfg: &ParamValues) -> Option<FuseMethod> {
        self.inner.device_method(cfg)
    }

    fn working_bytes_per_pixel(
        &self,
        cfg: &ParamValues,
        samples_per_pixel: u32,
        format: SampleFormat,
    ) -> u64 {
        self.inner
            .working_bytes_per_pixel(cfg, samples_per_pixel, format)
    }

    fn heat_scale(&self, cfg: &ParamValues, samples_per_pixel: u32) -> Option<f64> {
        self.inner.heat_scale(cfg, samples_per_pixel)
    }
}

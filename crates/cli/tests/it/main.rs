// SPDX-License-Identifier: GPL-3.0-only
//! Every integration test of this crate in one binary: one link instead of
//! one per file. Binaries with their own global allocator or required
//! features stay separate files under `tests/`.

#[path = "../../../core/tests/common/capture_log.rs"]
mod capture_log;
#[path = "../common/mod.rs"]
mod common;
#[path = "../../../core/tests/common/raw_dng.rs"]
mod raw_dng;

mod acceptance;
mod algorithms_cmd;
mod align_cli;
mod bundle_cli;
mod cache_cli;
mod check_update_cli;
mod cli;
mod cli_contract;
mod cli_gpu;
mod compressed_cli;
mod crash_cli;
mod crash_notice_cli;
mod diagnostics_cli;
mod export_cli;
mod export_formats;
mod groups_cli;
mod history_acceptance;
mod history_cli;
mod hot_pixels_cli;
mod info_project;
mod info_raw;
mod job_cli;
mod jpeg_input;
mod portable_mode;
mod preset_cli;
mod project_cli;
mod rail_positions;
mod retouch_cli;
mod review_cli;
mod set_args;
mod sharp_areas_cli;
mod sharpness_map_cli;
mod stack_cli;
mod stack_image;
mod stack_raw;
mod step_plan_cli;
mod synthetic_ground_truth;
mod tiff_orientation_input;

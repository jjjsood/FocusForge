// SPDX-License-Identifier: GPL-3.0-only
//! Every integration test of this crate in one binary: one link instead of
//! one per file. Binaries with their own global allocator or required
//! features stay separate files under `tests/`.

#[path = "../common/capture_log.rs"]
mod capture_log;
#[path = "../common/mod.rs"]
mod common;
#[path = "../common/raw_dng.rs"]
mod raw_dng;

mod align_algorithm;
mod align_feature_seed;
mod align_parallel;
mod align_reference_cache;
mod align_reference_stack;
mod allocator_retention;
mod auto_crop;
mod backend_consumer;
mod brush_preview;
mod capture_info;
mod checkpoint_render;
mod checkpoint_source_render;
mod checkpoint_store;
mod compressed_tiff_decode;
mod cropped_output;
mod decoded_tile_cache;
mod decoded_timing_accounting;
mod defect_repair;
mod display;
mod ecc_solver;
mod export_metadata;
mod frame_reader_trait;
mod frame_set_opener;
mod fuse_algorithms;
mod grouping;
mod gui_span_budget;
mod history_log;
mod history_round_trip;
mod hit_cap_behaviour;
mod http_release_source;
mod import_validation;
mod job_engine;
mod job_resume;
mod jpeg_frame_input;
mod laplacian_fusion;
mod pipeline;
mod project_append;
mod project_container;
mod project_format;
mod pyramid;
mod raw_decode;
mod raw_document;
mod render_state;
mod retouch_ops;
mod review_metrics;
mod save_timing;
mod sharp_areas;
mod stack_detection_scenarios;
mod stage_cache;
mod stage_timing;
mod step_plan;
mod tiff_orientation;
mod tiff_reader;
mod tiff_writer;
mod tile_scheduler;
mod timing_accounting;
mod tonemap;
mod tracing_spans;
mod warp;
mod zmap;
mod zmap_ground_truth;

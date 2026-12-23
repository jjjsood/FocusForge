// SPDX-License-Identifier: GPL-3.0-only
//! Every integration test of this crate in one binary: one link instead of
//! one per file. Binaries with their own global allocator or required
//! features stay separate files under `tests/`.

#[path = "../common/mod.rs"]
mod common;

mod analytics_overlay;
mod calculator_overlay;
mod canvas;
mod checkpoint_export;
mod checkpoint_panel;
mod controller;
mod diagnostics;
mod dialog_focus;
mod entry;
mod function_chip;
mod icons;
mod images;
mod input_map;
mod job;
mod live_stack;
mod project_file_dialogs;
mod projects_overlay;
mod settings_file;
mod settings_panel;
mod shell;
mod stack;
mod stage_view_budget;
mod storage_start;
mod tab_scroll;
mod update_check;
mod viewport;
mod window;
mod window_language;

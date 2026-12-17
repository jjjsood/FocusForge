// SPDX-License-Identifier: GPL-3.0-only

//! The start-time folder resolver: settings folder, log and crash folders,
//! the clears and the settings move, over injected folders.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use focusforge_gui::storage_settings::{self, StorageTable};
use focusforge_gui::storage_start::{
    StartFolders, StartInputs, StartOutcome, rig_folder, start_folders,
};

/// 2026-09-18T01:02:04Z, the moment a folder change is confirmed.
const SINCE: i64 = 1_789_693_324;

struct World {
    _base: tempfile::TempDir,
    root: PathBuf,
    default: PathBuf,
    data: PathBuf,
}

fn world() -> World {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().to_path_buf();
    let (default, data) = (root.join("default"), root.join("data"));
    fs::create_dir_all(&default).unwrap();
    World {
        _base: base,
        root,
        default,
        data,
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn q(path: &Path) -> String {
    toml::Value::String(path.display().to_string()).to_string()
}

fn settings(dir: &Path, text: &str) {
    write(&dir.join("settings.toml"), text);
}

fn start(w: &World) -> StartFolders {
    start_with(w, |_| {})
}

fn start_with<'a>(w: &'a World, edit: impl FnOnce(&mut StartInputs<'a>)) -> StartFolders {
    let mut inputs = StartInputs {
        explicit_config: None,
        default_config: Some(&w.default),
        data_dir: Some(&w.data),
        data_dir_pinned: false,
        read_back: |path| fs::read(path),
    };
    edit(&mut inputs);
    start_folders(&inputs)
}

fn table(dir: &Path) -> StorageTable {
    storage_settings::load(dir)
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_without_keys_is_the_default_layout_and_writes_nothing() {
    let w = world();
    let found = start(&w);
    assert_eq!(found.settings_dir.as_deref(), Some(w.default.as_path()));
    assert_eq!(found.diagnostics.log_dir, Some(w.data.join("logs")));
    assert_eq!(found.diagnostics.crash_dir, Some(w.data.join("crashes")));
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(names(&w.default), Vec::<String>::new());
    assert!(!w.data.exists(), "no key means no folder is created");
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_uses_writable_keys_also_when_not_yet_existing() {
    let w = world();
    let (logs, crashes) = (w.root.join("new/logs"), w.root.join("new/crashes"));
    settings(
        &w.default,
        &format!(
            "[storage]\nlog_folder = {}\ncrash_folder = {}\n",
            q(&logs),
            q(&crashes)
        ),
    );
    let found = start(&w);
    assert_eq!(found.diagnostics.log_dir, Some(logs.clone()));
    assert_eq!(found.diagnostics.crash_dir, Some(crashes.clone()));
    assert!(logs.is_dir() && crashes.is_dir());
    assert_eq!(found.outcomes, Vec::new());
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_falls_back_from_unwritable_folders_and_reports_them() {
    let w = world();
    let blocker = w.root.join("file");
    write(&blocker, "x");
    let (logs, crashes) = (blocker.join("logs"), blocker.join("crashes"));
    let old_logs = w.root.join("old-logs");
    write(&old_logs.join("focusforge.jsonl"), "{}");
    settings(
        &w.default,
        &format!(
            "[storage]\nlog_folder = {}\nclear_log_folder = {}\ncrash_folder = {}\n",
            q(&logs),
            q(&old_logs),
            q(&crashes)
        ),
    );
    let found = start(&w);
    assert_eq!(found.diagnostics.log_dir, Some(w.data.join("logs")));
    assert_eq!(found.diagnostics.crash_dir, Some(w.data.join("crashes")));
    assert_eq!(
        found.outcomes,
        vec![
            StartOutcome::LogFolderUnavailable {
                folder: logs.clone(),
                fallback: Some(w.data.join("logs")),
            },
            StartOutcome::CrashFolderUnavailable {
                folder: crashes,
                fallback: Some(w.data.join("crashes")),
            },
        ]
    );
    assert!(
        old_logs.join("focusforge.jsonl").is_file(),
        "nothing is deleted"
    );
    let after = table(&w.default);
    assert_eq!(after.log.clear, None, "the refused clear is dropped");
    assert_eq!(after.log.folder, Some(logs), "the setting itself stays");
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_ignores_the_keys_when_the_data_dir_is_pinned() {
    let w = world();
    let old_logs = w.root.join("old-logs");
    write(&old_logs.join("focusforge.jsonl"), "{}");
    let text = format!(
        "[storage]\nlog_folder = {}\nclear_log_folder = {}\n",
        q(&w.root.join("elsewhere")),
        q(&old_logs)
    );
    settings(&w.default, &text);
    let found = start_with(&w, |inputs| inputs.data_dir_pinned = true);
    assert_eq!(found.diagnostics.log_dir, Some(w.data.join("logs")));
    assert_eq!(found.outcomes, Vec::new());
    assert!(!w.root.join("elsewhere").exists());
    assert!(old_logs.join("focusforge.jsonl").is_file());
    assert_eq!(
        fs::read_to_string(w.default.join("settings.toml")).unwrap(),
        text
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_follows_the_portable_folders_and_a_config_dir_beats_the_pointer() {
    let w = world();
    let portable = w.root.join("portable");
    let data = focusforge_diagnostics::data_dir_in(None, Some(&portable)).unwrap();
    let config = focusforge_diagnostics::config_dir_in(None, Some(&portable)).unwrap();
    let on = start_with(&w, |inputs| {
        inputs.data_dir = Some(&data);
        inputs.default_config = Some(&config);
    });
    assert_eq!(on.settings_dir, Some(portable.join("config")));
    assert_eq!(on.diagnostics.log_dir, Some(portable.join("data/logs")));
    let off = start(&w);
    assert_eq!(off.diagnostics.log_dir, Some(w.data.join("logs")));

    let (explicit, pointed) = (w.root.join("explicit"), w.root.join("pointed"));
    fs::create_dir_all(&pointed).unwrap();
    settings(
        &w.default,
        &format!("[storage]\nsettings_folder = {}\n", q(&pointed)),
    );
    settings(
        &pointed,
        &format!(
            "[storage]\nlog_folder = {}\n",
            q(&w.root.join("from-pointer"))
        ),
    );
    settings(
        &explicit,
        &format!(
            "[storage]\nlog_folder = {}\n",
            q(&w.root.join("from-explicit"))
        ),
    );
    let flagged = start_with(&w, |inputs| inputs.explicit_config = Some(&explicit));
    assert_eq!(flagged.settings_dir, Some(explicit));
    assert_eq!(
        flagged.diagnostics.log_dir,
        Some(w.root.join("from-explicit"))
    );
    let followed = start(&w);
    assert_eq!(followed.settings_dir, Some(pointed));
    assert_eq!(
        followed.diagnostics.log_dir,
        Some(w.root.join("from-pointer"))
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_of_the_pointer_over_missing_relative_and_non_string_values() {
    let w = world();
    let gone = w.root.join("gone");
    let text = format!("[storage]\nsettings_folder = {}\n", q(&gone));
    settings(&w.default, &text);
    let missing = start(&w);
    assert_eq!(missing.settings_dir, None);
    assert_eq!(
        missing.outcomes,
        vec![StartOutcome::SettingsNotFound { folder: gone }]
    );
    assert_eq!(
        names(&w.default),
        vec!["settings.toml"],
        "nothing is written"
    );
    assert_eq!(
        fs::read_to_string(w.default.join("settings.toml")).unwrap(),
        text
    );

    for bad in ["\"relative\"", "3", "[1]"] {
        settings(&w.default, &format!("[storage]\nsettings_folder = {bad}\n"));
        let found = start(&w);
        assert_eq!(
            found.settings_dir.as_deref(),
            Some(w.default.as_path()),
            "{bad}"
        );
        assert_eq!(found.outcomes, Vec::new(), "{bad}");
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_start_resolution_of_the_rig_folder() {
    let settings_dir = Path::new("/settings");
    let flag = Path::new("/flag");
    let env = Path::new("/env");
    assert_eq!(
        rig_folder(Some(flag), Some(env), Some(settings_dir)),
        Some(flag.to_path_buf())
    );
    assert_eq!(
        rig_folder(None, Some(env), Some(settings_dir)),
        Some(env.to_path_buf())
    );
    assert_eq!(
        rig_folder(None, None, Some(settings_dir)),
        Some(settings_dir.to_path_buf())
    );
    assert_eq!(rig_folder(None, None, None), None);
}

// tier: synthetic; layer: GUI controller
#[test]
fn diagnostics_folder_clear_at_start_removes_only_focusforge_logs() {
    let w = world();
    let (old, new) = (w.root.join("old-logs"), w.root.join("new-logs"));
    for name in [
        "focusforge.jsonl",
        "focusforge.1.jsonl",
        "focusforge.jsonl.bak",
        "focusforge.x.jsonl",
        "notes.txt",
    ] {
        write(&old.join(name), "x");
    }
    write(&old.join("sub/focusforge.jsonl"), "x");
    settings(
        &w.default,
        &format!(
            "[storage]\nlog_folder = {}\nclear_log_folder = {}\n",
            q(&new),
            q(&old)
        ),
    );
    let found = start(&w);
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(
        names(&old),
        vec![
            "focusforge.jsonl.bak",
            "focusforge.x.jsonl",
            "notes.txt",
            "sub"
        ]
    );
    assert!(
        old.join("sub/focusforge.jsonl").is_file(),
        "a foreign folder stays"
    );
    let after = table(&w.default);
    assert_eq!((after.log.folder, after.log.clear), (Some(new), None));
}

fn seed_crashes(old: &Path) {
    for name in [
        "20260918T010203Z-focusforge-gui-1.json",
        "20260918T010203Z-focusforge-gui-1.reported",
        "20260918T010204Z-focusforge-gui-2.json",
        "20260918T010204Z-focusforge-gui-2.dmp",
        "20261215T120000Z-focusforge-gui-3.json",
        "notes.txt",
    ] {
        write(&old.join(name), "x");
    }
    write(&old.join("20260101T000000Z-dir.json/inner.json"), "x");
}

// tier: synthetic; layer: GUI controller
#[test]
fn diagnostics_folder_clear_at_start_moves_late_reports_and_deletes_only_earlier_ones() {
    let w = world();
    let (old, new) = (w.root.join("old-crashes"), w.root.join("new-crashes"));
    seed_crashes(&old);
    settings(
        &w.default,
        &format!(
            "[storage]\ncrash_folder = {}\nclear_crash_folder = {}\ncrash_folder_since = {SINCE}\ncrash_folder_from = {}\n",
            q(&new),
            q(&old),
            q(&old)
        ),
    );
    let found = start(&w);
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(
        names(&new),
        vec![
            "20260918T010204Z-focusforge-gui-2.dmp",
            "20260918T010204Z-focusforge-gui-2.json",
            "20261215T120000Z-focusforge-gui-3.json",
        ]
    );
    assert_eq!(names(&old), vec!["20260101T000000Z-dir.json", "notes.txt"]);
    let after = table(&w.default);
    assert_eq!(
        (after.crash.clear, after.crash_since, after.crash_from),
        (None, None, None)
    );
    assert_eq!(after.crash.folder, Some(new));
}

// tier: synthetic; layer: GUI controller
#[test]
fn diagnostics_folder_clear_at_start_under_keep_moves_late_reports_and_deletes_nothing() {
    let w = world();
    let (old, new) = (w.root.join("old-crashes"), w.root.join("new-crashes"));
    seed_crashes(&old);
    settings(
        &w.default,
        &format!(
            "[storage]\ncrash_folder = {}\ncrash_folder_since = {SINCE}\ncrash_folder_from = {}\n",
            q(&new),
            q(&old)
        ),
    );
    let found = start(&w);
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(names(&new).len(), 3);
    assert_eq!(
        names(&old),
        vec![
            "20260101T000000Z-dir.json",
            "20260918T010203Z-focusforge-gui-1.json",
            "20260918T010203Z-focusforge-gui-1.reported",
            "notes.txt",
        ]
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn diagnostics_folder_clear_at_start_with_a_refused_crash_folder_moves_and_deletes_nothing() {
    let w = world();
    let old = w.root.join("old-crashes");
    seed_crashes(&old);
    let blocker = w.root.join("file");
    write(&blocker, "x");
    settings(
        &w.default,
        &format!(
            "[storage]\ncrash_folder = {}\nclear_crash_folder = {}\ncrash_folder_since = {SINCE}\ncrash_folder_from = {}\n",
            q(&blocker.join("c")),
            q(&old),
            q(&old)
        ),
    );
    let found = start(&w);
    assert_eq!(found.outcomes.len(), 1);
    assert_eq!(names(&old).len(), 7);
    let after = table(&w.default);
    assert_eq!(
        (after.crash.clear, after.crash_since, after.crash_from),
        (None, None, None)
    );
}

#[cfg(unix)]
// tier: synthetic; layer: GUI controller
#[test]
fn diagnostics_folder_clear_at_start_reports_a_folder_it_could_not_empty_once() {
    use std::os::unix::fs::PermissionsExt;

    let w = world();
    let (old, new) = (w.root.join("old-logs"), w.root.join("new-logs"));
    write(&old.join("focusforge.jsonl"), "x");
    write(&old.join("focusforge.1.jsonl"), "x");
    settings(
        &w.default,
        &format!(
            "[storage]\nlog_folder = {}\nclear_log_folder = {}\n",
            q(&new),
            q(&old)
        ),
    );
    fs::set_permissions(&old, fs::Permissions::from_mode(0o555)).unwrap();
    let can_still_write = fs::write(old.join(".probe"), "x").is_ok();
    let found = start(&w);
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
    if can_still_write {
        eprintln!("skipped: this user writes read-only folders");
        assert_eq!(found.outcomes, Vec::new());
        return;
    }
    assert_eq!(
        found.outcomes,
        vec![StartOutcome::OldFilesNotDeleted {
            folder: old.clone()
        }]
    );
    assert_eq!(names(&old).len(), 2);
}

fn capture_files(dir: &Path, marker: &str) {
    write(&dir.join("capture-profiles/rig.toml"), marker);
    write(&dir.join("capture-drivers.toml"), marker);
}

// tier: synthetic; layer: GUI controller
#[test]
fn settings_folder_move_into_an_empty_folder_leaves_only_the_pointer_behind() {
    let w = world();
    let target = w.root.join("moved");
    let body = "[appearance]\nreduce_motion = true\n";
    settings(
        &w.default,
        &format!(
            "{body}[storage]\nmove_settings_to = {}\nlog_folder = {}\n",
            q(&target),
            q(&w.root.join("l"))
        ),
    );
    capture_files(&w.default, "mine");
    let found = start(&w);
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(found.settings_dir, Some(target.clone()));
    let moved = fs::read_to_string(target.join("settings.toml")).unwrap();
    assert!(moved.contains("reduce_motion = true"), "{moved}");
    assert_eq!(table(&target).move_settings_to, None);
    assert_eq!(table(&target).log.folder, Some(w.root.join("l")));
    assert_eq!(
        fs::read_to_string(target.join("capture-profiles/rig.toml")).unwrap(),
        "mine"
    );
    assert_eq!(
        fs::read_to_string(target.join("capture-drivers.toml")).unwrap(),
        "mine"
    );
    assert_eq!(names(&w.default), vec!["settings.toml"]);
    let pointer = fs::read_to_string(w.default.join("settings.toml")).unwrap();
    assert!(!pointer.contains("reduce_motion"), "{pointer}");
    assert_eq!(
        table(&w.default),
        StorageTable {
            settings_folder: Some(target),
            ..StorageTable::default()
        }
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn settings_folder_move_to_an_unwritable_or_mismatching_copy_keeps_every_old_file() {
    let w = world();
    let blocker = w.root.join("file");
    write(&blocker, "x");
    let body = "[appearance]\nreduce_motion = true\n";
    let pending = |target: &Path| format!("{body}[storage]\nmove_settings_to = {}\n", q(target));
    settings(&w.default, &pending(&blocker.join("t")));
    capture_files(&w.default, "mine");
    let found = start(&w);
    assert_eq!(
        found.outcomes,
        vec![StartOutcome::SettingsNotMoved {
            folder: blocker.join("t"),
            old: w.default.clone(),
        }]
    );
    assert_eq!(found.settings_dir.as_deref(), Some(w.default.as_path()));
    assert_eq!(
        table(&w.default).move_settings_to,
        None,
        "the move is dropped"
    );
    let kept = fs::read_to_string(w.default.join("settings.toml")).unwrap();
    assert!(kept.contains("reduce_motion = true"));
    assert!(w.default.join("capture-profiles/rig.toml").is_file());

    let target = w.root.join("t2");
    settings(&w.default, &pending(&target));
    let found = start_with(&w, |inputs| {
        inputs.read_back = |_| Ok::<_, io::Error>(b"different".to_vec());
    });
    assert_eq!(
        found.outcomes,
        vec![StartOutcome::SettingsNotMoved {
            folder: target.clone(),
            old: w.default.clone(),
        }]
    );
    assert_eq!(found.settings_dir.as_deref(), Some(w.default.as_path()));
    let kept = fs::read_to_string(w.default.join("settings.toml")).unwrap();
    assert!(kept.contains("reduce_motion = true"));
    assert_eq!(table(&w.default).settings_folder, None);
    assert!(w.default.join("capture-drivers.toml").is_file());
}

// tier: synthetic; layer: GUI controller
#[test]
fn settings_folder_move_into_a_folder_that_holds_settings_follows_the_choice() {
    let w = world();
    let (target, logs) = (w.root.join("holder"), w.root.join("logs"));
    let mine = |target: &Path, keep: bool| {
        format!(
            "[appearance]\nreduce_motion = true\n[storage]\nmove_settings_to = {}\nlog_folder = {}\n{}",
            q(target),
            q(&logs),
            if keep {
                "move_settings_keep_mine = true\n"
            } else {
                ""
            }
        )
    };
    let theirs = "[appearance]\nreduce_motion = false\n";

    settings(&target, theirs);
    capture_files(&target, "theirs");
    settings(&w.default, &mine(&target, false));
    capture_files(&w.default, "mine");
    let used = start(&w);
    assert_eq!(used.outcomes, Vec::new());
    let text = fs::read_to_string(target.join("settings.toml")).unwrap();
    assert!(text.contains("reduce_motion = false"), "{text}");
    assert_eq!(
        table(&target).log.folder,
        Some(logs.clone()),
        "the pending log change is carried over"
    );
    assert_eq!(table(&target).move_settings_to, None);
    assert_eq!(
        fs::read_to_string(target.join("capture-drivers.toml")).unwrap(),
        "theirs"
    );
    assert_eq!(names(&w.default), vec!["settings.toml"]);

    let w = world();
    let target = w.root.join("holder");
    settings(&target, theirs);
    capture_files(&target, "theirs");
    settings(
        &w.default,
        &mine(&target, true).replace(&q(&logs), &q(&w.root.join("l"))),
    );
    capture_files(&w.default, "mine");
    let kept = start(&w);
    assert_eq!(kept.outcomes, Vec::new());
    let text = fs::read_to_string(target.join("settings.toml")).unwrap();
    assert!(text.contains("reduce_motion = true"), "{text}");
    assert_eq!(
        fs::read_to_string(target.join("capture-drivers.toml")).unwrap(),
        "mine"
    );
    assert!(!table(&target).move_settings_keep_mine);
}

// tier: synthetic; layer: GUI controller
#[test]
fn settings_folder_move_from_a_pointed_folder_to_a_third_rewrites_the_pointer() {
    let w = world();
    let (first, third) = (w.root.join("first"), w.root.join("third"));
    settings(
        &w.default,
        &format!(
            "[storage]\nsettings_folder = {}\nmove_settings_to = {}\n",
            q(&first),
            q(&third)
        ),
    );
    settings(&first, "[appearance]\nreduce_motion = true\n");
    capture_files(&first, "first");
    write(&first.join("unrelated.txt"), "keep");
    let found = start(&w);
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(found.settings_dir, Some(third.clone()));
    assert_eq!(table(&w.default).settings_folder, Some(third.clone()));
    assert_eq!(table(&w.default).move_settings_to, None);
    assert_eq!(names(&first), vec!["unrelated.txt"]);
    assert_eq!(
        fs::read_to_string(third.join("capture-profiles/rig.toml")).unwrap(),
        "first"
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn settings_folder_move_back_to_the_default_location_leaves_the_full_file_and_no_pointer() {
    let w = world();
    let first = w.root.join("first");
    settings(
        &w.default,
        &format!(
            "[storage]\nsettings_folder = {}\nmove_settings_to = {}\n",
            q(&first),
            q(&w.default)
        ),
    );
    settings(&first, "[appearance]\nreduce_motion = true\n");
    let found = start(&w);
    assert_eq!(found.outcomes, Vec::new());
    assert_eq!(found.settings_dir.as_deref(), Some(w.default.as_path()));
    let text = fs::read_to_string(w.default.join("settings.toml")).unwrap();
    assert!(text.contains("reduce_motion = true"), "{text}");
    assert_eq!(table(&w.default), StorageTable::default());
    assert!(!first.join("settings.toml").exists());
}

// tier: synthetic; layer: GUI controller
#[test]
fn settings_folder_move_is_skipped_with_a_config_dir_and_over_a_missing_pointer() {
    let w = world();
    let (explicit, target) = (w.root.join("explicit"), w.root.join("target"));
    let text = format!("[storage]\nmove_settings_to = {}\n", q(&target));
    settings(&w.default, &text);
    fs::create_dir_all(&explicit).unwrap();
    let found = start_with(&w, |inputs| inputs.explicit_config = Some(&explicit));
    assert_eq!(found.outcomes, Vec::new());
    assert!(!target.exists());
    assert_eq!(
        fs::read_to_string(w.default.join("settings.toml")).unwrap(),
        text
    );

    let gone = w.root.join("gone");
    let text = format!(
        "[storage]\nsettings_folder = {}\nmove_settings_to = {}\n",
        q(&gone),
        q(&target)
    );
    settings(&w.default, &text);
    let found = start(&w);
    assert!(!target.exists());
    assert_eq!(
        found.outcomes,
        vec![StartOutcome::SettingsNotFound { folder: gone }]
    );
    assert_eq!(
        fs::read_to_string(w.default.join("settings.toml")).unwrap(),
        text
    );
}

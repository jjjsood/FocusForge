// SPDX-License-Identifier: GPL-3.0-only

//! A `focusforge-cli` with a `focusforge-data` folder beside it.

use std::fs;
use std::process::Command;

use crate::common::tmp_dir;

#[test]
fn a_copy_beside_focusforge_data_reads_and_writes_only_there() {
    let temp = tmp_dir("portable mode ü");
    let apps = temp.join("Focus Forge ü");
    let profiles = apps.join("focusforge-data/config/capture-profiles");
    let home = temp.join("home");
    fs::create_dir_all(&profiles).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(profiles.join("probe.toml"), "").unwrap();

    // A hard link, not a copy: a copy can still be open for writing in a
    // child another test is spawning, which makes starting it fail.
    let exe = apps.join(format!("focusforge-cli{}", std::env::consts::EXE_SUFFIX));
    fs::hard_link(env!("CARGO_BIN_EXE_focusforge-cli"), &exe).unwrap();

    let mut command = Command::new(&exe);
    command
        .args(["capture", "profile", "list"])
        .current_dir(&*temp)
        .env_remove("FOCUSFORGE_DATA_DIR")
        .env_remove("FOCUSFORGE_CONFIG_DIR");
    for variable in [
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
    ] {
        command.env(variable, &home);
    }
    let output = command.output().unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "probe");
    let log = apps.join("focusforge-data/data/logs/focusforge.jsonl");
    assert!(log.is_file(), "{} was not written", log.display());
    let left: Vec<_> = fs::read_dir(&home).unwrap().collect();
    assert!(left.is_empty(), "the profile gained {left:?}");
}

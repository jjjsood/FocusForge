// SPDX-License-Identifier: GPL-3.0-only

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // Windows gives the main thread 1 MiB, Linux and macOS 8 MiB. Building the
    // window takes more than 1 MiB of it in a debug build, and almost that in a
    // release build.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo::rustc-link-arg-bin=focusforge-gui=/STACK:8388608");
    }
}

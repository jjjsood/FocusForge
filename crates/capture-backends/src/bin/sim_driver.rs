// SPDX-License-Identifier: GPL-3.0-or-later
//! The simulator backend as an external driver, for trying the `process`
//! backend without hardware.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    focusforge_capture_backends::process::serve_simulator(&args)
}

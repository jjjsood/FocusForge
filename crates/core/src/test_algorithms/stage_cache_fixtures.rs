// SPDX-License-Identifier: GPL-3.0-only

//! Synthetic stacks and identities for the stage-cache key tests.

use std::path::PathBuf;

use crate::align::FailurePolicy;
use crate::job::{AlignIdentity, FrameFingerprint, StackFingerprint};
use crate::params::{ParamValue, ParamValues};

/// Frame `idx`'s fingerprint: a 64 x 64 RGB strip file named after its index.
pub fn sample_frame(idx: usize) -> FrameFingerprint {
    FrameFingerprint {
        path: PathBuf::from(format!("frame-{idx}.tif")),
        file_size: 1_000 + idx as u64,
        image_description: None,
        orientation: 1,
        width: 64,
        height: 64,
        samples_per_pixel: 3,
        strip_offsets: vec![8, 16],
        strip_byte_counts: vec![100, 100],
        raw_identity: None,
    }
}

/// The fingerprint of an `n`-frame synthetic stack.
pub fn sample_fingerprint(n: usize) -> StackFingerprint {
    StackFingerprint {
        frames: (0..n).map(sample_frame).collect(),
    }
}

/// An align identity for `algorithm` with one `max-iterations` parameter.
pub fn sample_identity(algorithm: &str, policy: FailurePolicy) -> AlignIdentity {
    let mut params = ParamValues::new();
    params.insert("max-iterations".to_string(), ParamValue::Int(50));
    AlignIdentity::new(algorithm, params, policy, Vec::new())
}

/// Frame `i`'s content hash in the synthetic stacks.
pub fn sample_hash(i: usize) -> Option<String> {
    Some(format!("{i:064x}"))
}

/// The content hashes of an `n`-frame synthetic stack.
pub fn sample_content(n: usize) -> Vec<String> {
    (0..n).map(|i| sample_hash(i).unwrap()).collect()
}

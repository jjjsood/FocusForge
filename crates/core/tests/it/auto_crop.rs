// SPDX-License-Identifier: GPL-3.0-only

//! Auto-crop derived from a real alignment of `fixtures/mantis-512` under the
//! strict failure policy. The identity-fallback crop of real drift is checked
//! beside the aligned run in `laplacian_fusion`; every other case lives in
//! `align::crop`'s own unit tests.

use crate::common;
use common::align::{assert_contained, open_fixture, resolved_defaults};

use focusforge_core::algorithm::AlignStatus;
use focusforge_core::align::{FailurePolicy, PyramidalEcc, Transform, align_stack, auto_crop};
use focusforge_core::params::StackContext;

/// Measured 2026-09-13 (`-- --nocapture`): under `FailurePolicy::Strict`
/// every diverged frame keeps its solver-reported best-rho transform
/// instead of falling back to identity -- frame 1's is a real similarity
/// (`scale 1.09`, rotation ~3.2 deg) and frame 7's is a larger one (`scale
/// 1.23`, rotation ~0.564 deg), both angles computed as
/// `asin(off_diagonal / scale)`, both from a divergence *after* real motion
/// was found, unlike frame 0's, which is still identity (diverged on the very
/// first Newton step). The crop shrinks further than the identity-fallback
/// case as a result: `Rect { x: 40, y: 97, width: 339, height: 355 }`. Only
/// containment is asserted: a diverged-with-motion frame's best-rho
/// transform has no bound that can be predicted in general.
#[test]
fn crop_under_strict_failure_policy_stays_inside_every_footprint() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let stack_ctx = StackContext::new(
        stack.len(),
        width,
        height,
        stack.header(0).samples_per_pixel,
    );
    let cfg = resolved_defaults(&stack_ctx);

    let alignment = align_stack(
        &PyramidalEcc,
        stack_ctx,
        &stack,
        &cfg,
        FailurePolicy::Strict,
    )
    .expect("real fixture frames register");

    assert_eq!(alignment.reference, 3, "middle of 8 frames is (8-1)/2 = 3");
    assert_eq!(alignment.frames.len(), 8);
    let reference_frame = &alignment.frames[3];
    assert_eq!(reference_frame.transform, Transform::identity());
    assert_eq!(
        reference_frame.iterations, 0,
        "the reference short-circuit reads no pixel"
    );
    // Frame 0 fails the off-centre validation; Strict reports it as it is
    // instead of substituting a match.
    assert!(
        matches!(alignment.frames[0].status, AlignStatus::Diverged(_)),
        "frame 0's own divergence must still be reported, not silently substituted: {:?}",
        alignment.frames[0]
    );
    for frame in alignment
        .frames
        .iter()
        .filter(|f| f.frame != 0 && f.frame != 3)
    {
        assert_ne!(
            frame.transform,
            Transform::identity(),
            "frame {} must not report identity against a different reference: {frame:?}",
            frame.frame
        );
    }

    let rect = auto_crop(&alignment, (width, height))
        .expect("every transform this driver produces is affine");
    eprintln!("crop_under_strict_failure_policy_stays_inside_every_footprint: crop = {rect:?}");
    for f in &alignment.frames {
        eprintln!(
            "  frame {} status={:?} fallback={} transform={:?}",
            f.frame, f.status, f.fallback, f.transform
        );
    }

    if let Some(rect) = rect {
        let transforms: Vec<Transform> = alignment.frames.iter().map(|f| f.transform).collect();
        assert_contained(rect, &transforms, (width, height));
    }
}

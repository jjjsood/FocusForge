// SPDX-License-Identifier: GPL-3.0-only

//! [`WarpingReader`]: the [`TileReader`] decorator that warps each read by
//! a per-frame transform without touching the scheduler.

use std::num::NonZeroU32;
use std::sync::{Condvar, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader, derived_read};
use crate::align::warp::{warp_cone_samples_into, warp_lattice_samples};
use crate::align::{SourceFootprint, Transform};
use crate::equalize::{Equalization, UNIT_GAIN};
use crate::job::stage_cache::{transform_from_bits, transform_to_bits};
use crate::tile::{Rect, Sample, SampleFormat};
use crate::timing::{TimingCounter, measurement_scope, record_timing};

/// A stack's alignment: every frame's reference-to-frame [`Transform`] and
/// the crop rect the fuse applied, if any. `transforms` is stored as each
/// entry's `f64::to_bits()` projection, since JSON does not round-trip
/// `f64` bit-for-bit by default.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Registration {
    #[serde(with = "transform_bits")]
    pub transforms: Vec<Transform>,
    pub crop: Option<Rect>,
    /// The brightness gains the fuse applied to each frame, `None` when
    /// equalization was off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equalization: Option<Equalization>,
}

impl Registration {
    /// Every frame's Q16 brightness gain, empty when the fuse applied none.
    pub fn gains(&self) -> &[u32] {
        self.equalization
            .as_ref()
            .map_or(&[], |e| e.gains.as_slice())
    }

    /// Frame `i`'s Q16 brightness gain, unit when the fuse applied none.
    pub fn gain(&self, i: usize) -> u32 {
        self.gains().get(i).copied().unwrap_or(UNIT_GAIN)
    }

    /// Frame `i`'s transform, [`Transform::identity`] past the end.
    pub fn transform(&self, i: usize) -> Transform {
        self.transforms
            .get(i)
            .copied()
            .unwrap_or_else(Transform::identity)
    }

    /// Every frame's transform, index == frame index, padded with
    /// [`Transform::identity`] up to `frame_count`.
    pub fn transforms(&self, frame_count: usize) -> Vec<Transform> {
        (0..frame_count).map(|i| self.transform(i)).collect()
    }

    /// The crop's top-left corner in frame coordinates, `(0, 0)` when there
    /// is no crop.
    pub fn origin(&self) -> (u32, u32) {
        self.crop.map(|r| (r.x, r.y)).unwrap_or((0, 0))
    }

    /// The composite's extent: the crop's size, or `frame` when there is no
    /// crop.
    #[cfg(feature = "test-algorithms")]
    pub fn extent(&self, frame: (u32, u32)) -> (u32, u32) {
        self.crop.map(|r| (r.width, r.height)).unwrap_or(frame)
    }
}

mod transform_bits {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{Transform, transform_from_bits, transform_to_bits};

    pub fn serialize<S: Serializer>(transforms: &[Transform], s: S) -> Result<S::Ok, S::Error> {
        let bits: Vec<[[u64; 3]; 3]> = transforms.iter().map(transform_to_bits).collect();
        bits.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Transform>, D::Error> {
        let bits: Vec<[[u64; 3]; 3]> = Vec::deserialize(d)?;
        Ok(bits.into_iter().map(transform_from_bits).collect())
    }
}

/// Every frame's transform as the alignment publishes it: one slot per frame,
/// filled once, read by any number of tile workers. [`Self::wait`] blocks until
/// the slot is filled, so a reader can start before the last transform exists.
pub struct TransformSlots {
    state: Mutex<SlotState>,
    filled: Condvar,
}

struct SlotState {
    slots: Vec<Option<Transform>>,
    /// Set once; every waiter and every later publish sees it.
    ended: Option<SlotsEnd>,
    /// Threads blocked in [`TransformSlots::wait`].
    #[cfg(test)]
    waiting: usize,
}

#[derive(Clone, Copy)]
enum SlotsEnd {
    Aborted,
    Invalidated,
}

impl TransformSlots {
    /// `len` empty slots.
    pub fn new(len: usize) -> Self {
        Self::with_slots(vec![None; len])
    }

    fn with_slots(slots: Vec<Option<Transform>>) -> Self {
        TransformSlots {
            state: Mutex::new(SlotState {
                slots,
                ended: None,
                #[cfg(test)]
                waiting: 0,
            }),
            filled: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().expect("a slot holder never panics")
    }

    /// The frame count.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.state().slots.len()
    }

    /// Fills slot `i` and wakes its waiters. Ignored once the slots were
    /// aborted or invalidated.
    pub fn publish(&self, i: usize, transform: Transform) {
        let mut state = self.state();
        if state.ended.is_none() {
            state.slots[i] = Some(transform);
            self.filled.notify_all();
        }
    }

    /// Slot `i`'s transform, blocking until it is published.
    /// [`AlgorithmError::Cancelled`] once the slots were aborted, and an error
    /// naming the rerun once they were invalidated, whichever comes first.
    pub fn wait(&self, i: usize) -> Result<Transform, AlgorithmError> {
        let mut state = self.state();
        loop {
            match state.ended {
                Some(SlotsEnd::Aborted) => return Err(AlgorithmError::Cancelled),
                Some(SlotsEnd::Invalidated) => {
                    return Err(AlgorithmError::Failed {
                        algorithm: "align".to_string(),
                        detail: "the alignment is rerunning, so its transforms were discarded"
                            .to_string(),
                    });
                }
                None => {}
            }
            if let Some(transform) = state.slots[i] {
                return Ok(transform);
            }
            #[cfg(test)]
            {
                state.waiting += 1;
            }
            state = self.filled.wait(state).expect("a slot holder never panics");
            #[cfg(test)]
            {
                state.waiting -= 1;
            }
        }
    }

    /// How many threads are blocked in [`Self::wait`].
    #[cfg(test)]
    fn waiters(&self) -> usize {
        self.state().waiting
    }

    /// Slot `i`'s transform if it is published.
    #[cfg(test)]
    pub(crate) fn get(&self, i: usize) -> Option<Transform> {
        self.state().slots[i]
    }

    /// Whether every slot is filled.
    #[cfg(test)]
    pub(crate) fn all_published(&self) -> bool {
        self.state().slots.iter().all(Option::is_some)
    }

    /// Whether any published transform is not the identity or any slot is
    /// still empty (it may turn out warped), answered under one lock.
    pub fn warped_or_pending(&self) -> bool {
        self.state()
            .slots
            .iter()
            .any(|slot| slot.is_none_or(|t| t != Transform::identity()))
    }

    /// Releases every waiter with [`AlgorithmError::Cancelled`].
    pub fn abort(&self) {
        self.end(SlotsEnd::Aborted);
    }

    /// Discards the slots: waiters fail, and later publishes are ignored.
    pub fn invalidate(&self) {
        self.end(SlotsEnd::Invalidated);
    }

    fn end(&self, end: SlotsEnd) {
        let mut state = self.state();
        state.ended.get_or_insert(end);
        self.filled.notify_all();
    }

    /// The published transforms, plus a unit translation (the hint the tile
    /// planner prices a warped frame at) while any slot is still empty.
    fn planning(&self) -> Vec<Transform> {
        let state = self.state();
        let mut transforms: Vec<Transform> = state.slots.iter().flatten().copied().collect();
        if transforms.len() < state.slots.len() {
            transforms.push(Transform::translation(1.0, 0.0));
        }
        transforms
    }
}

impl From<Vec<Transform>> for TransformSlots {
    fn from(transforms: Vec<Transform>) -> Self {
        Self::with_slots(transforms.into_iter().map(Some).collect())
    }
}

impl From<&[Transform]> for TransformSlots {
    fn from(transforms: &[Transform]) -> Self {
        transforms.to_vec().into()
    }
}

/// Where a [`WarpingReader`] takes its transforms from.
enum Transforms<'a> {
    Owned(TransformSlots),
    Published(&'a TransformSlots),
}

impl Transforms<'_> {
    fn slots(&self) -> &TransformSlots {
        match self {
            Transforms::Owned(slots) => slots,
            Transforms::Published(slots) => slots,
        }
    }
}

/// Warps every read through `inner` by a per-frame [`Transform`]
/// (reference coordinates in, `inner`'s own frame coordinates out). Index
/// `i` of `transforms` is frame `i`'s reference-to-frame transform, the
/// same convention and the same per-frame ordering
/// [`crate::align::StackAlignment::frames`] already carries.
///
/// Adds no clamping of its own: [`Transform::source_footprint`] already
/// grows by [`crate::align::KERNEL_RADIUS`] and clamps to the frame
/// (`crate::align::transform`'s module docs), returning
/// [`crate::align::SourceFootprint::Outside`] when the clamp empties the
/// interval, which the warp answers with an all-zero, all-uncovered
/// tile without reading. This decorator only ever hands `inner` an
/// already-clamped rect.
pub struct WarpingReader<'a> {
    inner: &'a dyn TileReader,
    frame: (u32, u32),
    samples_per_pixel: u32,
    /// Index == frame index.
    transforms: Transforms<'a>,
}

impl<'a> WarpingReader<'a> {
    pub fn new(
        inner: &'a dyn TileReader,
        frame: (u32, u32),
        samples_per_pixel: u32,
        transforms: Vec<Transform>,
    ) -> Self {
        WarpingReader {
            inner,
            frame,
            samples_per_pixel,
            transforms: Transforms::Owned(transforms.into()),
        }
    }

    /// A reader over transforms still being published: a read of frame `i`
    /// waits until slot `i` is filled.
    pub fn published(
        inner: &'a dyn TileReader,
        frame: (u32, u32),
        samples_per_pixel: u32,
        transforms: &'a TransformSlots,
    ) -> Self {
        WarpingReader {
            inner,
            frame,
            samples_per_pixel,
            transforms: Transforms::Published(transforms),
        }
    }
}

impl WarpingReader<'_> {
    /// A coverage [`TileReader::read`] in sample type `S`: `None` for an
    /// identity transform and for a warp that covered every pixel of `rect`,
    /// otherwise the mask the warp produced. A non-identity transform warps
    /// only `cone` (default: all of `rect`); the rest of `rect` reads as zero
    /// and covered.
    fn read_coverage<S: Sample>(
        &self,
        frame: usize,
        rect: Rect,
        cone: Option<Rect>,
        out: &mut [S],
    ) -> Result<Option<Vec<bool>>, AlgorithmError> {
        let _scope = measurement_scope("warp_read");
        let t = self.transform(frame)?;

        // Identity short-circuit: bit-identical to a direct read, because
        // the Catmull-Rom kernel is exactly `[0, 1, 0, 0]` at `t == 0`
        // (`crate::align::warp`'s module docs) -- proved by
        // `warping_reader_identity_matches_a_direct_read`
        // (`crates/core/tests/it/warp.rs`), not merely asserted here. This is
        // what keeps a `--no-align` run, and every reference-frame read
        // during an aligned one, bit-identical to a direct `TiffStack`
        // read.
        if t == Transform::identity() {
            return self.inner.read(ReadReq::plain(frame, rect), S::buf(out));
        }

        let cone = cone.unwrap_or(rect);
        let covered = warp_cone_samples_into(
            self.inner,
            frame,
            self.frame,
            self.samples_per_pixel,
            rect,
            cone,
            &t,
            out,
        )
        .map_err(|source| AlgorithmError::Failed {
            algorithm: "warp".to_string(),
            detail: source.to_string(),
        })?;
        let warped = u64::from(cone.width) * u64::from(cone.height);
        record_timing(
            TimingCounter::WarpBytes,
            warped * u64::from(self.samples_per_pixel) * std::mem::size_of::<S>() as u64,
        );
        Ok(covered)
    }

    /// An ungained [`TileReader::read`] in sample type `S`.
    fn read_warped<S: Sample>(
        &self,
        req: ReadReq,
        out: &mut [S],
    ) -> Result<Option<Vec<bool>>, AlgorithmError> {
        if req.step.get() == 1 {
            let mask = self.read_coverage(req.frame, req.rect, req.warp_cone, out)?;
            return Ok(mask.filter(|_| req.coverage));
        }
        self.read_step(req.frame, req.rect, req.step, out, |out| {
            self.inner.read(req, S::buf(out)).map(drop)
        })?;
        Ok(None)
    }

    /// A stepped read in sample type `S`: `identity` serves a unit transform
    /// from the inner reader, any other transform warps only the lattice.
    fn read_step<S: Sample>(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [S],
        identity: impl FnOnce(&mut [S]) -> Result<(), AlgorithmError>,
    ) -> Result<(), AlgorithmError> {
        let _scope = measurement_scope("warp_read");
        let t = self.transform(frame)?;
        if t == Transform::identity() {
            return identity(out);
        }
        warp_lattice_samples(
            self.inner,
            frame,
            self.frame,
            self.samples_per_pixel,
            rect,
            step,
            &t,
            out,
        )
        .map_err(|source| AlgorithmError::Failed {
            algorithm: "warp".to_string(),
            detail: source.to_string(),
        })?;
        record_timing(TimingCounter::WarpBytes, std::mem::size_of_val(out) as u64);
        Ok(())
    }

    fn transform(&self, frame: usize) -> Result<Transform, AlgorithmError> {
        let slots = self.transforms.slots();
        if frame >= slots.len() {
            return Err(AlgorithmError::FrameOutOfRange {
                frame,
                frame_count: slots.len(),
            });
        }
        slots.wait(frame)
    }

    /// The `width x height` rect centred in the frame, clamped to it.
    fn centred(&self, width: u32, height: u32) -> Rect {
        let (width, height) = (width.min(self.frame.0), height.min(self.frame.1));
        Rect::new(
            (self.frame.0 - width) / 2,
            (self.frame.1 - height) / 2,
            width,
            height,
        )
    }

    /// The inner read rect of every non-identity transform whose source
    /// footprint for `dst` lies in the frame.
    fn source_reads(&self, dst: Rect) -> Vec<Rect> {
        self.transforms
            .slots()
            .planning()
            .into_iter()
            .filter(|transform| *transform != Transform::identity())
            .filter_map(
                |transform| match transform.source_footprint(dst, self.frame) {
                    Ok(SourceFootprint::Covers { read, .. }) => Some(read),
                    _ => None,
                },
            )
            .collect()
    }
}

impl TileReader for WarpingReader<'_> {
    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }

    /// The inner reader's own scratch, or for a non-identity transform the
    /// source buffer over the footprint of a centred rect this size at the
    /// inner reader's sample width, one coverage byte per destination pixel
    /// and the inner scratch at that footprint. The warp writes into the
    /// caller's buffer, so the warped samples are not counted.
    fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
        let sample_bytes = u64::from(self.samples_per_pixel) * self.inner.sample_format().bytes();
        let dst = self.centred(width, height);
        let mask = u64::from(dst.width) * u64::from(dst.height);
        let mut largest = self.inner.read_scratch_bytes(dst.width, dst.height);
        for read in self.source_reads(dst) {
            let pixels = u64::from(read.width) * u64::from(read.height);
            let inner = self.inner.read_scratch_bytes(read.width, read.height);
            largest = largest.max(pixels * sample_bytes + mask + inner);
        }
        largest
    }

    /// The inner reader's working set over the rect, or over the widest
    /// source footprint a non-identity transform reads for a centred rect
    /// this size.
    fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
        let dst = self.centred(width, height);
        self.source_reads(dst)
            .into_iter()
            .map(|read| self.inner.read_page_cache_bytes(read.width, read.height))
            .fold(
                self.inner.read_page_cache_bytes(dst.width, dst.height),
                u64::max,
            )
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.read_coverage(frame, rect, None, out).map(drop)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.read_coverage(frame, rect, None, out).map(drop)
    }

    /// A stepped read takes the sampled lattice's source footprint once per
    /// band of rows and warps only the lattice points, instead of one
    /// full-width warped row per sampled row; under the identity transform it
    /// is the inner reader's own stepped read. Gained requests are
    /// [`derived_read`]'s.
    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        req.check()?;
        if req.gain.is_some() {
            return derived_read(self, req, out);
        }
        match out {
            ReadBuf::U16(out) => self.read_warped(req, out),
            ReadBuf::F32(out) => {
                let samples_per_pixel = self.samples_per_pixel;
                self.read_warped(
                    ReadReq {
                        samples_per_pixel,
                        ..req
                    },
                    out,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::ScopedJoinHandle;
    use std::time::{Duration, Instant};

    /// A reader serving only `f32`: a step edge from 0 to 100000 at column 6.
    struct Edge;

    impl TileReader for Edge {
        fn sample_format(&self) -> SampleFormat {
            SampleFormat::F32
        }

        fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
            Err(AlgorithmError::Failed {
                algorithm: "edge".to_string(),
                detail: "serves f32 only".to_string(),
            })
        }

        fn read_plain_f32(
            &self,
            _: usize,
            rect: Rect,
            out: &mut [f32],
        ) -> Result<(), AlgorithmError> {
            for (i, sample) in out.iter_mut().enumerate() {
                let x = rect.x + (i % rect.width as usize) as u32;
                *sample = if x < 6 { 0.0 } else { 100_000.0 };
            }
            Ok(())
        }
    }

    struct Plain;

    impl TileReader for Plain {
        fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
            Ok(())
        }
    }

    #[test]
    fn f32_warp_reader_passes_headroom_and_the_inner_format_through() {
        let shifted = Transform::similarity(1.0, 0.0, 0.5, 0.0);
        let reader = WarpingReader::new(&Edge, (13, 9), 1, vec![Transform::identity(), shifted]);
        assert_eq!(reader.sample_format(), SampleFormat::F32);
        let rect = Rect::new(0, 0, 13, 9);
        let mut straight = vec![0.0f32; 13 * 9];
        reader
            .read(ReadReq::plain(0, rect), ReadBuf::F32(&mut straight))
            .unwrap();
        assert_eq!(straight[5], 0.0);
        assert_eq!(straight[6], 100_000.0);
        let mut warped = vec![0.0f32; 13 * 9];
        let coverage = reader
            .read(ReadReq::plain(1, rect).covered(), ReadBuf::F32(&mut warped))
            .unwrap()
            .expect("the last column is past the frame");
        assert!((warped[6] - 106_250.0).abs() < 1.0, "{}", warped[6]);
        assert!(warped[4] < 0.0);
        assert!(!coverage[12]);
    }

    #[test]
    fn f32_warp_reader_scratch_counts_four_byte_samples() {
        let shifted = Transform::similarity(1.0, 0.0, 0.5, 0.0);
        let f32_reader = WarpingReader::new(&Edge, (13, 9), 1, vec![shifted]);
        let narrow = WarpingReader::new(&Plain, (13, 9), 1, vec![shifted]);
        let wide_bytes = f32_reader.read_scratch_bytes(13, 9);
        let narrow_bytes = narrow.read_scratch_bytes(13, 9);
        assert!(wide_bytes > narrow_bytes, "{wide_bytes} vs {narrow_bytes}");
    }

    fn shifted() -> Transform {
        Transform::similarity(1.1, 0.3, 2.5, -0.5)
    }

    /// Long enough that a busy host never trips it: only a reader that never
    /// blocks or a wake-up that never comes reaches it.
    const DEADLINE: Duration = Duration::from_secs(10);

    /// Returns once a thread is blocked inside [`TransformSlots::wait`]; fails
    /// if `waiter` returns without ever blocking.
    fn await_blocked<T>(slots: &TransformSlots, waiter: &ScopedJoinHandle<'_, T>) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let blocked = slots.waiters() > 0;
            assert!(
                !waiter.is_finished(),
                "the waiter returned without blocking"
            );
            if blocked {
                return;
            }
            assert!(Instant::now() < deadline, "no waiter blocked");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Joins a waiter that must have been woken; a missing wake-up fails after
    /// the deadline instead of hanging.
    fn join_woken<T>(slots: &TransformSlots, waiter: ScopedJoinHandle<'_, T>) -> T {
        let deadline = Instant::now() + DEADLINE;
        while !waiter.is_finished() {
            if Instant::now() >= deadline {
                // Frees the thread so the scope that owns it can end.
                slots.filled.notify_all();
                panic!("the blocked waiter was not woken");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        waiter.join().unwrap()
    }

    /// What a thread blocked on slot 1 gets once `end` runs.
    fn error_released_by(slots: &TransformSlots, end: fn(&TransformSlots)) -> AlgorithmError {
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| slots.wait(1));
            await_blocked(slots, &waiter);
            end(slots);
            join_woken(slots, waiter).unwrap_err()
        })
    }

    fn is_rerun(error: &AlgorithmError) -> bool {
        matches!(error, AlgorithmError::Failed { detail, .. } if detail.contains("rerun"))
    }

    #[test]
    fn transform_slots_wake_a_waiter_with_the_published_transform() {
        let slots = TransformSlots::new(4);
        let waited = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| slots.wait(2));
            await_blocked(&slots, &waiter);
            slots.publish(2, shifted());
            join_woken(&slots, waiter).unwrap()
        });
        assert_eq!(transform_to_bits(&waited), transform_to_bits(&shifted()));
        assert_eq!(slots.get(2), Some(shifted()));
        assert_eq!(slots.get(1), None);
    }

    #[test]
    fn transform_slots_published_out_of_order_wait_only_for_the_missing_one() {
        let slots = TransformSlots::new(4);
        slots.publish(3, shifted());
        slots.publish(1, Transform::identity());
        assert_eq!(slots.wait(3).unwrap(), shifted());
        assert_eq!(slots.wait(1).unwrap(), Transform::identity());
        assert!(!slots.all_published());
        assert_eq!(slots.get(2), None);
        slots.publish(0, Transform::identity());
        slots.publish(2, Transform::identity());
        assert!(slots.all_published());
        assert_eq!(slots.len(), 4);
    }

    #[test]
    fn transform_slots_abort_and_invalidate_release_their_waiters() {
        let aborted = TransformSlots::new(2);
        let error = error_released_by(&aborted, TransformSlots::abort);
        assert!(matches!(error, AlgorithmError::Cancelled), "{error:?}");

        let invalidated = TransformSlots::new(2);
        let error = error_released_by(&invalidated, TransformSlots::invalidate);
        assert!(is_rerun(&error), "{error:?}");
        invalidated.publish(1, shifted());
        assert_eq!(
            invalidated.get(1),
            None,
            "a discarded run publishes nothing"
        );
    }

    #[test]
    fn transform_slots_an_ended_slot_never_serves_its_transform() {
        let aborted = TransformSlots::new(2);
        aborted.publish(0, shifted());
        aborted.abort();
        let error = aborted.wait(0).unwrap_err();
        assert!(matches!(error, AlgorithmError::Cancelled), "{error:?}");

        let invalidated = TransformSlots::new(2);
        invalidated.publish(0, shifted());
        invalidated.invalidate();
        let error = invalidated.wait(0).unwrap_err();
        assert!(is_rerun(&error), "{error:?}");
    }

    #[test]
    fn transform_slots_warped_or_pending_answers_for_the_whole_set() {
        let identity = Transform::identity();
        assert!(!TransformSlots::from(vec![identity; 3]).warped_or_pending());
        assert!(TransformSlots::from(vec![identity, shifted()]).warped_or_pending());
        let slots = TransformSlots::new(2);
        assert!(slots.warped_or_pending(), "nothing is published yet");
        slots.publish(0, identity);
        assert!(
            slots.warped_or_pending(),
            "slot 1 may still turn out warped"
        );
        slots.publish(1, identity);
        assert!(!slots.warped_or_pending());
    }

    #[test]
    fn transform_slots_from_a_list_never_block() {
        let list = [Transform::identity(), shifted()];
        for slots in [
            TransformSlots::from(list.to_vec()),
            TransformSlots::from(&list[..]),
        ] {
            assert!(slots.all_published());
            assert!(slots.warped_or_pending());
            assert_eq!(slots.wait(1).unwrap(), shifted());
            assert_eq!(slots.len(), 2);
        }
    }

    #[test]
    fn a_published_reader_waits_for_its_frames_transform() {
        let slots = TransformSlots::new(2);
        slots.publish(0, Transform::identity());
        let reader = WarpingReader::published(&Edge, (13, 9), 1, &slots);
        let rect = Rect::new(0, 0, 13, 9);
        let warped = std::thread::scope(|scope| {
            let read = scope.spawn(|| {
                let mut out = vec![0.0f32; 13 * 9];
                reader
                    .read(ReadReq::plain(1, rect), ReadBuf::F32(&mut out))
                    .unwrap();
                out
            });
            await_blocked(&slots, &read);
            slots.publish(1, Transform::similarity(1.0, 0.0, 0.5, 0.0));
            join_woken(&slots, read)
        });
        assert!((warped[6] - 106_250.0).abs() < 1.0, "{}", warped[6]);
        assert!(warped[4] < 0.0);
    }

    #[test]
    fn a_published_reader_prices_unpublished_frames_as_warped() {
        let slots = TransformSlots::new(2);
        slots.publish(0, Transform::identity());
        let pending = WarpingReader::published(&Edge, (13, 9), 1, &slots);
        let hinted = WarpingReader::new(&Edge, (13, 9), 1, vec![Transform::translation(1.0, 0.0)]);
        let plain = WarpingReader::new(&Edge, (13, 9), 1, vec![Transform::identity()]);
        let priced = pending.read_scratch_bytes(13, 9);
        assert_eq!(priced, hinted.read_scratch_bytes(13, 9));
        assert!(priced > plain.read_scratch_bytes(13, 9));
        slots.publish(1, Transform::identity());
        assert_eq!(
            pending.read_scratch_bytes(13, 9),
            plain.read_scratch_bytes(13, 9)
        );
    }
}

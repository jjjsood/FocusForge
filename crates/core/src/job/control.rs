// SPDX-License-Identifier: GPL-3.0-only

//! [`JobControl`]: the `Arc`-shared handle a different thread uses to
//! request pause, resume or cancel, and that a caller polls for progress.
//!
//! **One flag with three states, not two independent signals**: pause and
//! cancel both leave the running `try_for_each` early, differing only in
//! the [`super::JobOutcome`] [`super::Job::run`] reports. The flag, counters
//! and clocks are atomics, so `JobControl` is `Send + Sync` by construction --
//! no `unsafe impl` anywhere in this module.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::tile::TileControl;
use crate::tile::plan::PlannedTile;

use super::JobStage;
use super::progress::JobProgress;

const RUNNING: u8 = 0;
const PAUSE_REQUESTED: u8 = 1;
const CANCEL_REQUESTED: u8 = 2;

/// `segment_start_nanos`' "no segment is executing right now" sentinel. A
/// real offset from [`JobControl::epoch`] can never reach it (it would take
/// 584 years), and a sentinel keeps the whole handle lock-free -- see
/// [`JobControl::progress`].
const NO_SEGMENT: u64 = u64::MAX;

/// `admission_cap`'s "no cap" value, the one [`TileControl::admission_cap`]
/// defaults to.
const NO_CAP: usize = usize::MAX;

/// The three states one job's control flag can be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    Running,
    PauseRequested,
    CancelRequested,
}

impl ControlState {
    fn from_u8(v: u8) -> Self {
        match v {
            RUNNING => ControlState::Running,
            PAUSE_REQUESTED => ControlState::PauseRequested,
            CANCEL_REQUESTED => ControlState::CancelRequested,
            _ => unreachable!("JobControl's state is only ever written through its own setters"),
        }
    }
}

/// `Arc`-shared control-and-progress handle for one [`super::Job`].
#[derive(Debug)]
pub struct JobControl {
    state: AtomicU8,
    units_done: AtomicUsize,
    unit_total: AtomicUsize,
    stage: AtomicU8,
    /// Running time of every segment that has already **ended**. The
    /// currently executing segment's own elapsed time is added on the fly by
    /// [`Self::running_now`], never stored here until [`Self::end_segment`].
    running_nanos: AtomicU64,
    /// Fixed reference point, so a live segment's elapsed time is expressible
    /// as two `u64` offsets rather than a lock around an `Instant`.
    epoch: Instant,
    /// Offset from [`Self::epoch`] at which the executing segment started, or
    /// [`NO_SEGMENT`] when none is executing.
    segment_start_nanos: AtomicU64,
    /// How many frames' registration has completed during the align stage --
    /// shared with the driver through [`Self::begin_align`], since the
    /// alignment side of a run credits it directly rather than through
    /// [`Self::unit_completed`].
    align_done: Arc<AtomicUsize>,
    /// The frame count a computed align stage started with; `0` until
    /// [`Self::begin_align`] is called.
    align_total: AtomicUsize,
    /// How many frames' equalization histogram is complete during the
    /// prepare stage -- shared through [`Self::begin_prepare`].
    prepare_done: Arc<AtomicUsize>,
    /// The frame count the prepare stage started with; `0` until
    /// [`Self::begin_prepare`] is called.
    prepare_total: AtomicUsize,
    /// How many RAW frames are developed into scratch during the develop
    /// stage -- shared through [`Self::begin_develop`].
    develop_done: Arc<AtomicUsize>,
    /// The frame count the develop stage started with; `0` until
    /// [`Self::begin_develop`] is called.
    develop_total: AtomicUsize,
    /// The live admission cap; [`NO_CAP`] when none is set.
    admission_cap: AtomicUsize,
    /// Whether every admission check waits until released.
    held: AtomicBool,
    /// Nanoseconds of running time every fuse-stage admission check waits
    /// for; `0` means none.
    min_running_nanos: AtomicU64,
    /// Nanoseconds after `epoch` until which the control is held, whatever
    /// [`Self::set_held`] says.
    hold_until_nanos: AtomicU64,
    /// Fuse-stage admissions allowed in all; [`NO_CAP`] when unlimited.
    unit_limit: AtomicUsize,
    /// Fuse-stage admissions granted so far.
    admitted: AtomicUsize,
}

impl JobControl {
    /// A fresh, running control with zero progress. `stage` starts at
    /// [`JobStage::Fuse`]: the job unit scope is fuse tiles only -- a caller
    /// that also drives an alignment stage calls [`Self::set_stage`] with
    /// [`JobStage::Align`] first and [`JobStage::Fuse`] again once fusion
    /// starts.
    pub fn new() -> Arc<Self> {
        Arc::new(JobControl {
            state: AtomicU8::new(RUNNING),
            units_done: AtomicUsize::new(0),
            unit_total: AtomicUsize::new(0),
            stage: AtomicU8::new(JobStage::Fuse.to_u8()),
            running_nanos: AtomicU64::new(0),
            epoch: Instant::now(),
            segment_start_nanos: AtomicU64::new(NO_SEGMENT),
            align_done: Arc::new(AtomicUsize::new(0)),
            align_total: AtomicUsize::new(0),
            prepare_done: Arc::new(AtomicUsize::new(0)),
            prepare_total: AtomicUsize::new(0),
            develop_done: Arc::new(AtomicUsize::new(0)),
            develop_total: AtomicUsize::new(0),
            admission_cap: AtomicUsize::new(NO_CAP),
            held: AtomicBool::new(false),
            min_running_nanos: AtomicU64::new(0),
            hold_until_nanos: AtomicU64::new(0),
            unit_limit: AtomicUsize::new(NO_CAP),
            admitted: AtomicUsize::new(0),
        })
    }

    /// Caps the units this job may hold in flight (fusion tiles and
    /// alignment registrations alike), floored at one so a capped run still
    /// progresses; `None` lifts the cap. Takes effect at the next admission
    /// check of either stage.
    pub fn set_admission_cap(&self, cap: Option<usize>) {
        self.admission_cap
            .store(cap.map_or(NO_CAP, |c| c.max(1)), Ordering::SeqCst);
    }

    /// While held, [`TileControl::should_stop`] waits in short slices before
    /// letting any further unit start, and returns at once on a pause or
    /// cancel; work already begun finishes. Releasing resumes where it stood.
    pub fn set_held(&self, held: bool) {
        self.held.store(held, Ordering::SeqCst);
    }

    /// Holds the control, as [`Self::set_held`] does, until `deadline`; the
    /// hold ends by itself, with nothing to release it. A later call moves
    /// the deadline, an earlier one does not shorten a hold already set.
    pub fn hold_until(&self, deadline: Instant) {
        let nanos = deadline.saturating_duration_since(self.epoch).as_nanos();
        let nanos = u64::try_from(nanos).unwrap_or(u64::MAX);
        self.hold_until_nanos.fetch_max(nanos, Ordering::SeqCst);
    }

    /// Whether the control is held, see [`Self::set_held`] and
    /// [`Self::hold_until`].
    pub fn held(&self) -> bool {
        self.held_at(Instant::now())
    }

    /// [`Self::held`] as of `now`.
    pub fn held_at(&self, now: Instant) -> bool {
        let nanos = now.saturating_duration_since(self.epoch).as_nanos();
        self.held.load(Ordering::SeqCst)
            || nanos < u128::from(self.hold_until_nanos.load(Ordering::SeqCst))
    }

    /// Holds the fuse stage until this job's running time (pauses excluded)
    /// reaches `floor`: [`TileControl::should_stop`] waits in short slices
    /// while the job is running and below it, and returns at once on a
    /// pause or cancel. The output is unchanged. `Duration::ZERO` lifts it.
    pub fn set_min_running(&self, floor: Duration) {
        let nanos = u64::try_from(floor.as_nanos()).unwrap_or(u64::MAX);
        self.min_running_nanos.store(nanos, Ordering::SeqCst);
    }

    /// Holds the fuse stage once `limit` units have been admitted:
    /// [`TileControl::should_stop`] waits in short slices before letting a
    /// further one start, and returns at once on a pause or cancel; work
    /// already begun finishes. The output is unchanged. `usize::MAX` lifts it.
    pub fn set_unit_limit(&self, limit: usize) {
        self.unit_limit.store(limit, Ordering::SeqCst);
    }

    /// The live admission cap; `usize::MAX` when none is set.
    pub fn admission_cap(&self) -> usize {
        self.admission_cap.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> ControlState {
        ControlState::from_u8(self.state.load(Ordering::SeqCst))
    }

    /// Request a pause. A no-op if the job is already paused or already has
    /// a cancel outstanding -- pause never downgrades a cancel, and pausing
    /// twice is not an error.
    ///
    /// # The pause bound
    ///
    /// Every worker tests [`Self::state`] (through
    /// [`crate::tile::TileControl::should_stop`]) at the top of every unit,
    /// before that unit counts as in flight. So once this call's store has
    /// returned, each worker already holding a unit can still finish the
    /// one it holds, but no worker can pick up another -- at most
    /// `TileScheduler::in_flight_limit()` further units complete, and
    /// exactly at most 1 when a scheduler is budgeted down to a single
    /// permit.
    ///
    /// During the align stage the unit is one frame's registration instead
    /// of one fuse tile: each align worker tests this state before it
    /// starts registering a frame, so at most one further registration per
    /// align worker completes after the store.
    pub fn pause(&self) {
        let _ = self.state.compare_exchange(
            RUNNING,
            PAUSE_REQUESTED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Request a cancel. Legal from `Running` *or* `PauseRequested` --
    /// "cancel a paused job" is one store into the same flag.
    pub fn cancel(&self) {
        self.state.store(CANCEL_REQUESTED, Ordering::SeqCst);
    }

    /// Back to `Running` -- what a resume calls before driving
    /// [`super::Job::run`] again. Idempotent: calling it while already
    /// `Running` is a no-op.
    pub fn clear(&self) {
        self.state.store(RUNNING, Ordering::SeqCst);
    }

    pub fn set_stage(&self, stage: JobStage) {
        self.stage.store(stage.to_u8(), Ordering::SeqCst);
    }

    /// Starts a computed align stage: stores `frames` as its total, restarts
    /// the counter, and hands back the shared counter the
    /// alignment driver credits as each frame's registration completes.
    pub(crate) fn begin_align(&self, frames: usize) -> Arc<AtomicUsize> {
        self.align_total.store(frames, Ordering::SeqCst);
        self.restart_align();
        Arc::clone(&self.align_done)
    }

    /// Zeroes the align counter; used when the whole stage reruns.
    pub(crate) fn restart_align(&self) {
        self.align_done.store(0, Ordering::SeqCst);
    }

    /// Starts the prepare stage: stores `units` as its total, zeroes the
    /// counter and hands back the shared counter the equalization credits
    /// once per strip read, or once per frame for a RAW source.
    pub(crate) fn begin_prepare(&self, units: usize) -> Arc<AtomicUsize> {
        self.prepare_done.store(0, Ordering::SeqCst);
        self.prepare_total.store(units, Ordering::SeqCst);
        Arc::clone(&self.prepare_done)
    }

    /// Starts the develop stage: stores `frames` as its total, zeroes the
    /// counter and hands back the shared counter the develop pass credits as
    /// each frame lands in scratch.
    pub(crate) fn begin_develop(&self, frames: usize) -> Arc<AtomicUsize> {
        self.develop_done.store(0, Ordering::SeqCst);
        self.develop_total.store(frames, Ordering::SeqCst);
        Arc::clone(&self.develop_done)
    }

    /// A plain snapshot, returned by value -- polled, never pushed.
    ///
    /// Every field is **live**: `units_done` is credited by
    /// [`TileControl::unit_completed`] as each unit finishes, so a caller
    /// polling from another thread watches the counters climb during the run
    /// rather than seeing them jump at the end of it.
    pub fn progress(&self) -> JobProgress {
        JobProgress {
            stage: JobStage::from_u8(self.stage.load(Ordering::SeqCst)),
            units_done: self.units_done.load(Ordering::SeqCst),
            unit_total: self.unit_total.load(Ordering::SeqCst),
            align_done: self.align_done.load(Ordering::SeqCst),
            align_total: self.align_total.load(Ordering::SeqCst),
            prepare_done: self.prepare_done.load(Ordering::SeqCst),
            prepare_total: self.prepare_total.load(Ordering::SeqCst),
            develop_done: self.develop_done.load(Ordering::SeqCst),
            develop_total: self.develop_total.load(Ordering::SeqCst),
        }
    }

    /// Seeds the whole job's totals -- called once, by [`super::Job::with_control`].
    /// `unit_total` never resets to a remaining count across segments:
    /// progress reads `done/total` of the *whole* job.
    pub(crate) fn set_unit_total(&self, total: usize) {
        self.unit_total.store(total, Ordering::SeqCst);
    }

    /// Starts the running clock for one segment. Paired with
    /// [`Self::end_segment`] by [`super::Job::run`], which is the only
    /// caller; between the two, the running clock that the running-time floor
    /// reads includes this segment's elapsed time so far.
    pub(crate) fn begin_segment(&self) {
        self.segment_start_nanos
            .store(self.epoch.elapsed().as_nanos() as u64, Ordering::SeqCst);
    }

    /// Folds the executing segment's own elapsed time into the accumulated
    /// total and stops the clock -- so time spent *paused* between two
    /// segments is never counted.
    pub(crate) fn end_segment(&self) {
        let start = self.segment_start_nanos.swap(NO_SEGMENT, Ordering::SeqCst);
        if start == NO_SEGMENT {
            return;
        }
        let now = self.epoch.elapsed().as_nanos() as u64;
        self.running_nanos
            .fetch_add(now.saturating_sub(start), Ordering::SeqCst);
    }

    fn running_now(&self) -> Duration {
        let accumulated = self.running_nanos.load(Ordering::SeqCst);
        let start = self.segment_start_nanos.load(Ordering::SeqCst);
        if start == NO_SEGMENT {
            return Duration::from_nanos(accumulated);
        }
        let now = self.epoch.elapsed().as_nanos() as u64;
        Duration::from_nanos(accumulated.saturating_add(now.saturating_sub(start)))
    }
}

impl TileControl for JobControl {
    fn should_stop(&self) -> bool {
        const SLICE: Duration = Duration::from_millis(50);
        let floor = Duration::from_nanos(self.min_running_nanos.load(Ordering::SeqCst));
        loop {
            if self.state() != ControlState::Running {
                return true;
            }
            if self.held() {
                std::thread::sleep(SLICE);
                continue;
            }
            let short = floor.saturating_sub(self.running_now());
            if !short.is_zero() {
                std::thread::sleep(short.min(SLICE));
                continue;
            }
            let limit = self.unit_limit.load(Ordering::SeqCst);
            let admit = |n: usize| (n < limit).then(|| n.saturating_add(1));
            if self
                .admitted
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, admit)
                .is_ok()
            {
                return false;
            }
            std::thread::sleep(SLICE);
        }
    }

    /// Credits one finished unit, from the worker that ran it or for a tile
    /// a previous process completed.
    fn unit_completed(&self, _tile: &PlannedTile) {
        self.units_done.fetch_add(1, Ordering::SeqCst);
    }

    fn admission_cap(&self) -> usize {
        self.admission_cap.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tile::plan::TilePlan;

    fn plan_512() -> TilePlan {
        TilePlan::new(512, 512, 200, 3).expect("a 512 px frame plans at tile size 200")
    }

    /// A control whose totals match `plan`.
    fn control_over(plan: &TilePlan) -> Arc<JobControl> {
        let control = JobControl::new();
        control.set_unit_total(plan.len());
        control
    }

    #[test]
    fn a_timed_hold_ends_by_itself() {
        let control = JobControl::new();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        control.hold_until(deadline);
        assert!(control.held_at(now));
        assert!(control.held_at(deadline - Duration::from_nanos(1)));
        assert!(!control.held_at(deadline), "the deadline releases it");
        control.hold_until(now);
        assert!(
            control.held_at(deadline - Duration::from_nanos(1)),
            "an earlier deadline does not shorten the hold"
        );
        control.set_held(true);
        assert!(
            control.held_at(deadline),
            "the flag holds past the deadline"
        );
    }

    #[test]
    fn a_unit_limit_holds_further_admissions_until_it_lifts() {
        let control = JobControl::new();
        control.set_unit_limit(1);
        assert!(!control.should_stop(), "the first unit is admitted");
        let (sent, received) = std::sync::mpsc::channel();
        let waiter = Arc::clone(&control);
        let second = std::thread::spawn(move || sent.send(waiter.should_stop()));
        assert!(received.recv_timeout(Duration::from_millis(200)).is_err());
        control.set_unit_limit(usize::MAX);
        assert_eq!(received.recv(), Ok(false));
        second
            .join()
            .expect("the waiter ends")
            .expect("the result is received");
        control.set_unit_limit(0);
        control.cancel();
        assert!(control.should_stop(), "a cancel ends the wait");
    }

    #[test]
    fn fresh_control_is_running_with_zero_progress() {
        let control = JobControl::new();
        assert_eq!(control.state(), ControlState::Running);
        let p = control.progress();
        assert_eq!(p.units_done, 0);
        assert_eq!(p.unit_total, 0);
    }

    #[test]
    fn an_admission_cap_floors_at_one_and_none_lifts_it() {
        let control = JobControl::new();
        assert_eq!(control.admission_cap(), usize::MAX);
        control.set_admission_cap(Some(0));
        assert_eq!(control.admission_cap(), 1);
        control.set_admission_cap(Some(8));
        assert_eq!(control.admission_cap(), 8);
        control.set_admission_cap(None);
        assert_eq!(control.admission_cap(), usize::MAX);
    }

    #[test]
    fn pause_moves_running_to_pause_requested() {
        let control = JobControl::new();
        control.pause();
        assert_eq!(control.state(), ControlState::PauseRequested);
    }

    #[test]
    fn pause_while_paused_is_a_no_op() {
        let control = JobControl::new();
        control.pause();
        control.pause();
        assert_eq!(control.state(), ControlState::PauseRequested);
    }

    #[test]
    fn pause_never_downgrades_an_outstanding_cancel() {
        let control = JobControl::new();
        control.cancel();
        control.pause();
        assert_eq!(control.state(), ControlState::CancelRequested);
    }

    #[test]
    fn cancel_from_paused_moves_straight_to_cancel_requested() {
        let control = JobControl::new();
        control.pause();
        control.cancel();
        assert_eq!(control.state(), ControlState::CancelRequested);
    }

    #[test]
    fn resume_while_running_is_a_no_op() {
        let control = JobControl::new();
        assert_eq!(control.state(), ControlState::Running);
        control.clear();
        assert_eq!(control.state(), ControlState::Running);
    }

    #[test]
    fn clear_returns_a_paused_or_cancelled_control_to_running() {
        let control = JobControl::new();
        control.pause();
        control.clear();
        assert_eq!(control.state(), ControlState::Running);

        control.cancel();
        control.clear();
        assert_eq!(control.state(), ControlState::Running);
    }

    #[test]
    fn should_stop_reflects_any_non_running_state() {
        let control = JobControl::new();
        assert!(!control.should_stop());
        control.pause();
        assert!(control.should_stop());
        control.clear();
        control.cancel();
        assert!(control.should_stop());
    }

    #[test]
    fn progress_holds_through_a_pause_a_resume_and_a_cancel() {
        let plan =
            TilePlan::new(640, 480, 160, 3).expect("a 640 x 480 frame plans at tile size 160");
        let tiles = plan.tiles();
        assert!(tiles.len() >= 7, "{} tiles", tiles.len());
        let control = control_over(&plan);
        let fraction = |p: &JobProgress| p.units_done as f64 / p.unit_total as f64;

        for tile in &tiles[..4] {
            control.unit_completed(tile);
        }
        let before = control.progress();
        assert_eq!(before.unit_total, tiles.len());
        assert_eq!(before.units_done, 4);

        control.pause();
        let paused = control.progress();
        assert_eq!(paused.units_done, before.units_done);
        assert_eq!(paused.unit_total, before.unit_total);
        assert_eq!(fraction(&paused), fraction(&before));

        control.clear();
        for tile in &tiles[4..7] {
            control.unit_completed(tile);
        }
        let resumed = control.progress();
        assert_eq!(resumed.units_done, 7);
        assert_eq!(
            resumed.unit_total,
            tiles.len(),
            "unit_total must never reset across segments"
        );

        control.cancel();
        let cancelled = control.progress();
        assert_eq!(cancelled.units_done, 7);
        assert_eq!(cancelled.unit_total, tiles.len());
        assert_eq!(fraction(&cancelled), fraction(&resumed));
    }

    #[test]
    fn begin_align_sets_the_total_and_hands_back_a_counter_progress_reads() {
        let control = JobControl::new();
        assert_eq!(control.progress().align_total, 0);

        let counter = control.begin_align(8);
        assert_eq!(control.progress().align_total, 8);
        assert_eq!(control.progress().align_done, 0);

        counter.fetch_add(3, Ordering::SeqCst);
        assert_eq!(control.progress().align_done, 3);
    }

    #[test]
    fn restart_align_zeroes_the_align_counter() {
        let control = JobControl::new();
        let counter = control.begin_align(4);
        counter.fetch_add(2, Ordering::SeqCst);
        assert_eq!(control.progress().align_done, 2);

        control.restart_align();
        let p = control.progress();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert_eq!(p.align_done, 0);
        assert_eq!(p.align_total, 4);
    }

    #[test]
    fn begin_prepare_restarts_the_counter() {
        let control = JobControl::new();
        control.begin_prepare(3).fetch_add(3, Ordering::SeqCst);
        let counter = control.begin_prepare(5);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert_eq!(control.progress().prepare_total, 5);
    }

    #[test]
    fn unit_completed_credits_one_unit_immediately() {
        let plan = plan_512();
        let tiles = plan.tiles();
        let control = control_over(&plan);

        control.unit_completed(&tiles[0]);
        let p = control.progress();
        assert_eq!(p.units_done, 1);

        control.unit_completed(&tiles[1]);
        assert_eq!(control.progress().units_done, 2);
    }

    #[test]
    fn running_grows_inside_an_open_segment_and_freezes_once_it_ends() {
        let control = JobControl::new();
        assert_eq!(
            control.running_now(),
            Duration::ZERO,
            "no segment has been opened yet"
        );

        control.begin_segment();
        let first = control.running_now();
        std::thread::sleep(Duration::from_millis(5));
        let second = control.running_now();
        assert!(
            second > first,
            "an open segment's elapsed time must be visible to a poller: {first:?} -> {second:?}"
        );

        control.end_segment();
        let frozen = control.running_now();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            control.running_now(),
            frozen,
            "a closed segment's clock must not keep running -- that is the time spent paused"
        );
    }

    #[test]
    fn a_running_floor_holds_should_stop_until_the_segment_has_run_that_long() {
        for floor_ms in [100u64, 300] {
            let control = JobControl::new();
            control.set_min_running(Duration::from_millis(floor_ms));
            control.begin_segment();
            let started = Instant::now();
            assert!(!control.should_stop());
            let held = started.elapsed();
            assert!(
                held >= Duration::from_millis(floor_ms),
                "floor {floor_ms} ms released after {held:?}"
            );
            assert!(
                held < Duration::from_millis(floor_ms + 200),
                "floor {floor_ms} ms held for {held:?}"
            );
        }
    }

    #[test]
    fn pause_and_cancel_end_a_floor_hold_promptly() {
        for cancel in [false, true] {
            let control = JobControl::new();
            control.set_min_running(Duration::from_secs(30));
            control.begin_segment();
            let held = Arc::clone(&control);
            let waiter = std::thread::spawn(move || {
                let started = Instant::now();
                (held.should_stop(), started.elapsed())
            });
            std::thread::sleep(Duration::from_millis(100));
            let signalled = Instant::now();
            if cancel {
                control.cancel();
            } else {
                control.pause();
            }
            let (stopped, _) = waiter.join().unwrap();
            let lag = signalled.elapsed();
            assert!(stopped, "a pause or cancel must make should_stop true");
            assert!(lag < Duration::from_secs(1), "released after {lag:?}");
        }
    }

    #[test]
    fn a_floor_counts_running_time_only_not_the_time_between_segments() {
        let control = JobControl::new();
        let floor = Duration::from_millis(150);
        control.set_min_running(floor);
        control.begin_segment();
        std::thread::sleep(Duration::from_millis(20));
        control.end_segment();
        // A sleep can overrun on a loaded host; the figure the floor still
        // owes is what the control itself measured.
        let ran = control.running_now();
        if ran >= floor {
            eprintln!("the first segment overran the floor ({ran:?}); nothing left to observe");
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
        control.begin_segment();
        let started = Instant::now();
        assert!(!control.should_stop());
        let held = started.elapsed();
        let owed = floor - ran;
        assert!(
            held >= owed.saturating_sub(Duration::from_millis(20)),
            "the paused gap counted toward the floor: held {held:?}, owed {owed:?}"
        );
    }

    #[test]
    fn control_handle_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<JobControl>();
        assert_send_sync::<Arc<JobControl>>();
    }
}

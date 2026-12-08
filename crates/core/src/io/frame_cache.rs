// SPDX-License-Identifier: GPL-3.0-only

//! A bounded cache of whole decoded frames for readers whose format has no
//! random access: a frame is decoded once and tiles are cut from it.
//!
//! The cache is generic over the frame it holds: JPEG keeps [`DecodedFrame`]
//! in the `u16` range, RAW keeps its own camera-linear `f32` frame.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::tile::Rect;

/// A frame the cache can hold, measured against its bound.
pub(crate) trait CachedFrame {
    /// The bytes this frame keeps alive, or `None` when the count overflows.
    fn retained_bytes(&self) -> Option<u64>;
}

/// One decoded frame, interleaved, in the pipeline's `u16` sample range.
#[derive(Debug)]
pub(crate) struct DecodedFrame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) samples_per_pixel: usize,
    pub(crate) samples: Vec<u16>,
}

/// Why a tile request cannot be served.
#[derive(Debug)]
pub(crate) enum TileFault {
    OutOfBounds { requested: Rect, frame: (u32, u32) },
    BufferSize { expected: usize, got: usize },
}

/// Why the cache cannot hand out a frame.
#[derive(Debug)]
pub(crate) enum CacheFault<E> {
    /// The bound cannot hold one frame and its decode reservation.
    TooSmall { bound: u64, required: u64 },
    /// A byte count overflowed.
    Overflow,
    /// The reader's own decode failed.
    Decode(E),
}

/// Checks that `rect` lies inside a `frame` of `(width, height)` and that
/// `out_len` is the sample count it needs.
pub(crate) fn check_tile(
    rect: Rect,
    frame: (u32, u32),
    samples_per_pixel: usize,
    out_len: usize,
) -> Result<(), TileFault> {
    let in_bounds = rect.width > 0
        && rect.height > 0
        && rect
            .x
            .checked_add(rect.width)
            .is_some_and(|right| right <= frame.0)
        && rect
            .y
            .checked_add(rect.height)
            .is_some_and(|bottom| bottom <= frame.1);
    if !in_bounds {
        return Err(TileFault::OutOfBounds {
            requested: rect,
            frame,
        });
    }
    let expected = rect.width as usize * rect.height as usize * samples_per_pixel;
    if out_len != expected {
        return Err(TileFault::BufferSize {
            expected,
            got: out_len,
        });
    }
    Ok(())
}

impl CachedFrame for DecodedFrame {
    fn retained_bytes(&self) -> Option<u64> {
        u64::try_from(self.samples.len())
            .ok()?
            .checked_mul(std::mem::size_of::<u16>() as u64)
    }
}

impl DecodedFrame {
    /// Copies the pixels of `rect` into `out`, row by row.
    pub(crate) fn copy_tile(&self, rect: Rect, out: &mut [u16]) -> Result<(), TileFault> {
        check_tile(
            rect,
            (self.width, self.height),
            self.samples_per_pixel,
            out.len(),
        )?;
        let spp = self.samples_per_pixel;
        let stride = self.width as usize * spp;
        let row_len = rect.width as usize * spp;
        for (row, source_y) in (rect.y..rect.y + rect.height).enumerate() {
            let source = source_y as usize * stride + rect.x as usize * spp;
            let destination = row * row_len;
            out[destination..destination + row_len]
                .copy_from_slice(&self.samples[source..source + row_len]);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Resident<F> {
    index: usize,
    frame: Arc<F>,
    bytes: u64,
    used_at: u64,
}

#[derive(Debug)]
struct State<F> {
    frames: Vec<Resident<F>>,
    /// Bytes held by `frames`.
    bytes: u64,
    /// Frame indices being decoded; none is in `frames`.
    in_flight: Vec<usize>,
    /// Bytes reserved by the decodes in `in_flight`.
    reserved: u64,
    clock: u64,
    #[cfg(test)]
    waiters: usize,
    /// The largest `bytes + reserved` seen at a reservation or an insert.
    #[cfg(test)]
    peak: u64,
}

impl<F> State<F> {
    /// Drops the least recently used frames until `extra` more bytes fit in
    /// `bound` next to the retained frames and the decodes in flight.
    fn make_room(&mut self, extra: u64, bound: u64) {
        while !self.fits(extra, bound) {
            let Some(oldest) = (0..self.frames.len()).min_by_key(|&at| self.frames[at].used_at)
            else {
                return;
            };
            self.bytes -= self.frames.swap_remove(oldest).bytes;
        }
    }

    fn fits(&self, extra: u64, bound: u64) -> bool {
        self.bytes
            .saturating_add(self.reserved)
            .saturating_add(extra)
            <= bound
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    #[cfg(test)]
    fn note_peak(&mut self) {
        self.peak = self.peak.max(self.bytes + self.reserved);
    }
}

/// Decoded frames keyed by frame index, evicted least recently used first.
/// Retained frames plus the reservations of decodes in flight never exceed
/// `bound` bytes.
#[derive(Debug)]
pub(crate) struct FrameCache<F = DecodedFrame> {
    bound: u64,
    state: Mutex<State<F>>,
    changed: Condvar,
}

/// A decode's index and byte reservation, released on every exit of
/// `get_or_decode`, a panic included, so waiters never hang on it.
struct InFlight<'a, F> {
    cache: &'a FrameCache<F>,
    index: usize,
    required: u64,
    held: bool,
}

impl<F> InFlight<'_, F> {
    fn release(&mut self, state: &mut State<F>) {
        state.in_flight.retain(|&index| index != self.index);
        state.reserved -= self.required;
        self.held = false;
    }
}

impl<F> Drop for InFlight<'_, F> {
    fn drop(&mut self) {
        if self.held {
            let mut state = self
                .cache
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.release(&mut state);
            self.cache.changed.notify_all();
        }
    }
}

impl<F: CachedFrame> FrameCache<F> {
    pub(crate) fn new(bound: u64) -> Self {
        Self {
            bound,
            state: Mutex::new(State {
                frames: Vec::new(),
                bytes: 0,
                in_flight: Vec::new(),
                reserved: 0,
                clock: 0,
                #[cfg(test)]
                waiters: 0,
                #[cfg(test)]
                peak: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn wait<'a>(
        &self,
        #[cfg_attr(not(test), allow(unused_mut))] mut state: MutexGuard<'a, State<F>>,
    ) -> MutexGuard<'a, State<F>> {
        #[cfg(test)]
        {
            state.waiters += 1;
        }
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut state = self
            .changed
            .wait(state)
            .expect("cache mutex is not poisoned");
        #[cfg(test)]
        {
            state.waiters -= 1;
        }
        state
    }

    /// Returns frame `index`, calling `decode` on a miss. `required` is the
    /// peak byte count of one decode, reserved until its frame is retained or
    /// its error returned. A hit waits for no decode; two readers missing the
    /// same index share one decode; a decode that does not fit next to the
    /// reservations in flight waits for one of them to finish. A frame larger
    /// than the room left after its decode is returned without being retained.
    pub(crate) fn get_or_decode<E>(
        &self,
        index: usize,
        required: u64,
        decode: impl FnOnce() -> Result<F, E>,
    ) -> Result<Arc<F>, CacheFault<E>> {
        let mut state = self.state.lock().expect("cache mutex is not poisoned");
        loop {
            let tick = state.tick();
            if let Some(resident) = state.frames.iter_mut().find(|r| r.index == index) {
                resident.used_at = tick;
                return Ok(Arc::clone(&resident.frame));
            }
            if required > self.bound {
                return Err(CacheFault::TooSmall {
                    bound: self.bound,
                    required,
                });
            }
            // Eviction frees retained frames only: it is pointless while the
            // reservations in flight alone leave no room.
            if !state.in_flight.contains(&index)
                && state.reserved.saturating_add(required) <= self.bound
            {
                state.make_room(required, self.bound);
                break;
            }
            state = self.wait(state);
        }
        state.in_flight.push(index);
        state.reserved += required;
        #[cfg(test)]
        state.note_peak();
        drop(state);
        let mut slot = InFlight {
            cache: self,
            index,
            required,
            held: true,
        };

        let decoded = Arc::new(decode().map_err(CacheFault::Decode)?);
        let retained = decoded.retained_bytes().ok_or(CacheFault::Overflow)?;
        let mut state = self.state.lock().expect("cache mutex is not poisoned");
        slot.release(&mut state);
        state.make_room(retained, self.bound);
        if state.fits(retained, self.bound) {
            let used_at = state.tick();
            state.frames.push(Resident {
                index,
                frame: Arc::clone(&decoded),
                bytes: retained,
                used_at,
            });
            state.bytes += retained;
            #[cfg(test)]
            state.note_peak();
        }
        self.changed.notify_all();
        Ok(decoded)
    }

    /// The indices of the retained frames, ascending.
    #[cfg(feature = "test-algorithms")]
    pub(crate) fn resident(&self) -> Vec<usize> {
        let state = self.state.lock().expect("cache mutex is not poisoned");
        let mut indices: Vec<usize> = state.frames.iter().map(|r| r.index).collect();
        indices.sort_unstable();
        indices
    }

    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.state
            .lock()
            .expect("cache mutex is not poisoned")
            .waiters
    }

    #[cfg(test)]
    fn peak(&self) -> u64 {
        self.state.lock().expect("cache mutex is not poisoned").peak
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    /// A frame that retains a chosen number of bytes.
    #[derive(Debug)]
    struct Probe {
        retained: u64,
    }

    impl CachedFrame for Probe {
        fn retained_bytes(&self) -> Option<u64> {
            Some(self.retained)
        }
    }

    fn probe(retained: u64) -> Result<Probe, &'static str> {
        Ok(Probe { retained })
    }

    fn wait_for_waiters(cache: &FrameCache<Probe>, count: usize) -> bool {
        let deadline = Instant::now() + WAIT;
        while cache.waiter_count() < count {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    #[test]
    fn a_hit_returns_while_another_frame_decodes() {
        let cache = FrameCache::<Probe>::new(100);
        cache
            .get_or_decode(0, 10, || probe(10))
            .expect("frame 0 decodes");
        let cache = &cache;
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        let (hit_tx, hit) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                cache
                    .get_or_decode(1, 10, || {
                        let _ = entered_tx.send(());
                        let _ = release.recv_timeout(WAIT);
                        probe(10)
                    })
                    .expect("frame 1 decodes");
            });
            entered
                .recv_timeout(WAIT)
                .expect("the decode of frame 1 starts");
            scope.spawn(move || {
                cache
                    .get_or_decode(0, 10, || probe(10))
                    .expect("frame 0 is cached");
                let _ = hit_tx.send(());
            });
            let hit_arrived = hit.recv_timeout(WAIT);
            let _ = release_tx.send(());
            assert!(
                hit_arrived.is_ok(),
                "a hit on frame 0 waited for the decode of frame 1"
            );
        });
    }

    #[test]
    fn two_frames_decode_at_once_within_the_bound() {
        let cache = FrameCache::<Probe>::new(30);
        let cache = &cache;
        let (a_in, a_seen) = mpsc::channel::<()>();
        let (b_in, b_seen) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                cache.get_or_decode(0, 10, || {
                    let _ = a_in.send(());
                    b_seen.recv_timeout(WAIT).map_err(|_| "decoded alone")?;
                    probe(10)
                })
            });
            let second = scope.spawn(move || {
                cache.get_or_decode(1, 20, || {
                    let _ = b_in.send(());
                    a_seen.recv_timeout(WAIT).map_err(|_| "decoded alone")?;
                    probe(20)
                })
            });
            first
                .join()
                .expect("first reader runs")
                .expect("frame 0 decodes while frame 1 decodes");
            second
                .join()
                .expect("second reader runs")
                .expect("frame 1 decodes while frame 0 decodes");
        });
    }

    #[test]
    fn readers_missing_one_frame_share_one_decode() {
        let cache = FrameCache::<Probe>::new(100);
        let decodes = AtomicUsize::new(0);
        let all_waiting = AtomicBool::new(false);
        let frames: Vec<Arc<Probe>> = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        cache
                            .get_or_decode(0, 10, || {
                                decodes.fetch_add(1, Ordering::SeqCst);
                                all_waiting.store(wait_for_waiters(&cache, 3), Ordering::SeqCst);
                                probe(10)
                            })
                            .expect("frame 0 is served")
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|reader| reader.join().expect("reader runs"))
                .collect()
        });
        assert!(
            all_waiting.load(Ordering::SeqCst),
            "three readers never waited on the decode in flight"
        );
        assert_eq!(decodes.load(Ordering::SeqCst), 1, "one decode for one miss");
        assert!(frames.iter().all(|frame| Arc::ptr_eq(frame, &frames[0])));

        let failed = cache.get_or_decode(1, 10, || Err("unreadable"));
        assert!(
            matches!(failed, Err(CacheFault::Decode("unreadable"))),
            "the reader that ran a failing decode gets its error, got {failed:?}"
        );
        cache
            .get_or_decode(1, 10, || {
                decodes.fetch_add(1, Ordering::SeqCst);
                probe(10)
            })
            .expect("the next reader decodes again");
        assert_eq!(decodes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_reader_waiting_for_room_keeps_the_retained_frames() {
        let cache = FrameCache::<Probe>::new(30);
        cache
            .get_or_decode(0, 10, || probe(10))
            .expect("frame 0 decodes");
        let cache = &cache;
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                cache
                    .get_or_decode(1, 20, || {
                        let _ = entered_tx.send(());
                        let _ = release.recv_timeout(WAIT);
                        probe(10)
                    })
                    .expect("frame 1 decodes");
            });
            entered
                .recv_timeout(WAIT)
                .expect("the decode of frame 1 starts");
            let waiter = scope.spawn(|| cache.get_or_decode(2, 20, || probe(10)));
            let waiting = wait_for_waiters(cache, 1);
            let mut decoded_again = false;
            let hit = cache.get_or_decode(0, 10, || {
                decoded_again = true;
                probe(10)
            });
            let _ = release_tx.send(());
            assert!(waiting, "the reader of frame 2 never waited for room");
            hit.expect("frame 0 is served");
            assert!(!decoded_again, "waiting for room evicted frame 0");
            waiter
                .join()
                .expect("the waiting reader does not panic")
                .expect("frame 2 decodes once frame 1 is retained");
        });
    }

    #[test]
    fn a_panicking_decode_releases_its_frame_and_room() {
        let cache = FrameCache::<Probe>::new(10);
        let cache = &cache;
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let panicker = scope.spawn(move || {
                catch_unwind(AssertUnwindSafe(|| {
                    cache.get_or_decode(0, 10, || -> Result<Probe, &'static str> {
                        let _ = entered_tx.send(());
                        let _ = release.recv_timeout(WAIT);
                        panic!("decode panics")
                    })
                }))
            });
            entered
                .recv_timeout(WAIT)
                .expect("the decode of frame 0 starts");
            let waiter = scope.spawn(|| cache.get_or_decode(0, 10, || probe(10)));
            let waiting = wait_for_waiters(cache, 1);
            let _ = release_tx.send(());
            assert!(waiting, "the second reader never waited on frame 0");
            assert!(panicker.join().expect("panic is caught").is_err());
            waiter
                .join()
                .expect("the waiting reader does not panic")
                .expect("the waiting reader decodes frame 0 itself");
        });
        assert!(
            cache.peak() <= 10,
            "peak {} exceeds the bound",
            cache.peak()
        );
    }

    #[test]
    fn retained_plus_in_flight_stays_within_the_bound() {
        const BOUND: u64 = 100;
        let required = |index: usize| [20, 35, 50][index % 3];
        let cache = FrameCache::<Probe>::new(BOUND);
        let cache = &cache;
        std::thread::scope(|scope| {
            for seed in 1..=8u64 {
                scope.spawn(move || {
                    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    for _ in 0..200 {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let index = (x % 6) as usize;
                        cache
                            .get_or_decode(index, required(index), || {
                                std::thread::yield_now();
                                probe(required(index) / 2)
                            })
                            .expect("a read within the bound is served");
                    }
                });
            }
        });
        let peak = cache.peak();
        assert!(
            (1..=BOUND).contains(&peak),
            "peak {peak} must be sampled and within {BOUND}"
        );
        let refused = cache.get_or_decode(9, BOUND + 1, || probe(1));
        assert!(
            matches!(
                refused,
                Err(CacheFault::TooSmall {
                    bound: BOUND,
                    required
                }) if required == BOUND + 1
            ),
            "a reservation above the bound is refused, got {refused:?}"
        );
    }

    #[test]
    fn a_one_reservation_bound_serialises_without_refusal() {
        let required = |index: usize| [50, 30, 40][index];
        let cache = FrameCache::<Probe>::new(50);
        let cache = &cache;
        let active = AtomicUsize::new(0);
        let overlapped = AtomicBool::new(false);
        let (active, overlapped) = (&active, &overlapped);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(move || {
                    for index in (0..3).cycle().take(9) {
                        cache
                            .get_or_decode(index, required(index), || {
                                if active.fetch_add(1, Ordering::SeqCst) != 0 {
                                    overlapped.store(true, Ordering::SeqCst);
                                }
                                std::thread::sleep(Duration::from_millis(1));
                                active.fetch_sub(1, Ordering::SeqCst);
                                probe(required(index))
                            })
                            .expect("a bound of one reservation serves every frame");
                    }
                });
            }
        });
        assert!(
            !overlapped.load(Ordering::SeqCst),
            "two decodes ran inside a bound of one reservation"
        );
        assert!(cache.peak() <= 50);
    }

    fn sweep_decodes(tiles: usize, frames: usize, resident: u64) -> usize {
        let cache = FrameCache::<Probe>::new(resident * 10);
        let mut decodes = 0;
        for _ in 0..tiles {
            for frame in 0..frames {
                cache
                    .get_or_decode(frame, 10, || {
                        decodes += 1;
                        probe(10)
                    })
                    .expect("frame is served");
            }
        }
        decodes
    }

    #[test]
    fn a_tile_major_sweep_keeps_resident_frames() {
        assert!(
            sweep_decodes(5, 6, 3) <= 5 * 6,
            "a sweep that does not fit decodes no more than first-in-first-out"
        );
        assert_eq!(sweep_decodes(5, 6, 6), 6, "a sweep that fits decodes once");
    }

    #[test]
    fn a_recently_read_frame_outlives_an_older_one() {
        let cache = FrameCache::<Probe>::new(20);
        let decodes = AtomicUsize::new(0);
        let read = |index: usize| {
            cache
                .get_or_decode(index, 10, || {
                    decodes.fetch_add(1, Ordering::SeqCst);
                    probe(10)
                })
                .expect("frame is served");
        };
        for index in [0, 1, 0, 2] {
            read(index);
        }
        assert_eq!(decodes.load(Ordering::SeqCst), 3);
        read(0);
        assert_eq!(decodes.load(Ordering::SeqCst), 3, "frame 0 was evicted");
        read(1);
        assert_eq!(decodes.load(Ordering::SeqCst), 4, "frame 1 was kept");
    }
}

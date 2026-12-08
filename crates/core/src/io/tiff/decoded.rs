// SPDX-License-Identifier: GPL-3.0-only

//! A TIFF frame reader backed by a bounded decoded-segment cache.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use memmap2::Mmap;

use super::super::error::TiffError;
use super::super::frame::{DevelopStore, FrameDesc, FrameError, FrameReader, develop_counts_of};
use super::super::orientation::Orientation;
use super::super::raw::{
    DecodedStore, FrameBytes, HeldFile, RawError, RawPrecision, SCRATCH_BLOCK, StoredFrame,
    develop_threads, for_each_frame, write_blocks,
};
use super::header::TiffHeader;
use super::segment::{DecodedSegment, SegmentInfo, SegmentOrigin, decode_segment, segment_layout};
#[cfg(feature = "test-algorithms")]
use super::stack::frame_paths;
use super::stack::{check_uniform, map_file};
use crate::algorithm::{AlgorithmError, TileReader};
#[cfg(feature = "test-algorithms")]
use crate::tile::Tile;
use crate::tile::{HostBudget, MemoryBound, Rect, ScratchDir, TileError};
use crate::timing::{TimingCounter, measurement_scope, record_timing};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
/// Cache counters for decoded TIFF segments.
pub struct CacheStats {
    /// Bytes reserved by resident and loading segments.
    pub resident_bytes: u64,
    /// Greatest observed resident byte count.
    pub peak_resident_bytes: u64,
    /// Number of cache hits.
    pub hits: u64,
    /// Number of cache misses that started a decode.
    pub misses: u64,
    /// Number of decode attempts.
    pub decodes: u64,
    /// Number of resident entries evicted to make room.
    pub evictions: u64,
}

#[derive(Debug)]
struct Frame {
    header: TiffHeader,
    desc: FrameDesc,
    segments: Vec<SegmentInfo>,
    map: OnceLock<Mmap>,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct Key {
    frame: usize,
    segment: usize,
}

#[derive(Debug)]
struct Entry {
    bytes: u64,
    used_at: u64,
    segment: Option<Arc<DecodedSegment>>,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<Key, Entry>,
    /// Decoded entries keyed by `used_at`, oldest first. Loading entries are
    /// absent, so eviction never reaches them.
    lru: BTreeMap<u64, Key>,
    stats: CacheStats,
    clock: u64,
    /// Entries examined while choosing eviction victims.
    #[cfg(test)]
    eviction_probes: u64,
}

#[derive(Debug, Default)]
struct SegmentCache {
    state: Mutex<CacheState>,
    changed: Condvar,
    /// Readers that are choosing an eviction victim or asleep on `changed`. A
    /// reader raises it before it first looks at a pin's reference count, so a
    /// pin dropped afterwards sees it raised and wakes the reader.
    waiters: AtomicUsize,
    #[cfg(test)]
    before_wait: Mutex<Option<Arc<std::sync::Barrier>>>,
}

/// A reader's hold on a resident segment. Eviction skips the entry while the
/// pin lives; dropping it releases the segment and, if a reader waits for
/// capacity, wakes it.
struct Pin<'a> {
    cache: &'a SegmentCache,
    segment: Option<Arc<DecodedSegment>>,
}

impl<'a> Pin<'a> {
    fn new(cache: &'a SegmentCache, segment: Arc<DecodedSegment>) -> Self {
        Self {
            cache,
            segment: Some(segment),
        }
    }

    fn segment(&self) -> &Arc<DecodedSegment> {
        self.segment.as_ref().expect("a pin holds its segment")
    }
}

impl Drop for Pin<'_> {
    fn drop(&mut self) {
        drop(self.segment.take());
        // Pairs with the fence after a waiter raises `waiters`: either that
        // reader's scan sees the released count, or this load sees the reader.
        fence(Ordering::SeqCst);
        if self.cache.waiters.load(Ordering::SeqCst) > 0 {
            // The reader holds the lock from its scan until it sleeps, so
            // taking it here puts the notification after the sleep begins.
            drop(
                self.cache
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            self.cache.changed.notify_all();
        }
    }
}

impl SegmentCache {
    fn next_tick(state: &mut CacheState) -> u64 {
        state.clock = state.clock.wrapping_add(1);
        state.clock
    }

    /// Evicts the least recently used resident entry that no reader holds.
    fn evict_one(state: &mut CacheState) -> bool {
        #[cfg(test)]
        let mut probed = 0u64;
        let candidate = state
            .lru
            .iter()
            .find(|(_, key)| {
                #[cfg(test)]
                {
                    probed += 1;
                }
                state
                    .entries
                    .get(key)
                    .and_then(|entry| entry.segment.as_ref())
                    .is_some_and(|segment| Arc::strong_count(segment) == 1)
            })
            .map(|(tick, key)| (*tick, *key));
        #[cfg(test)]
        {
            state.eviction_probes += probed;
        }
        let Some((tick, key)) = candidate else {
            return false;
        };
        state.lru.remove(&tick);
        let entry = state
            .entries
            .remove(&key)
            .expect("selected cache entry exists");
        state.stats.resident_bytes -= entry.bytes;
        state.stats.evictions += 1;
        true
    }

    /// Evicts every resident segment no reader holds.
    fn clear(&self) {
        let mut state = self.state.lock().expect("cache mutex is not poisoned");
        while Self::evict_one(&mut state) {}
    }

    /// Returns the segment pinned until the caller drops it.
    #[cfg(test)]
    fn get_or_decode(
        &self,
        key: Key,
        bytes: u64,
        capacity: u64,
        decode: impl FnOnce() -> Result<DecodedSegment, TiffError>,
    ) -> Result<Arc<DecodedSegment>, TiffError> {
        self.get_or_decode_with(key, bytes, capacity, decode, Arc::clone)
    }

    /// Runs `use_segment` on the segment with the cache lock released. The
    /// entry stays pinned, and so is not evicted, until `use_segment` returns;
    /// dropping the pin wakes a reader waiting for capacity. A hit takes the
    /// lock once, a miss twice; the decode and `use_segment` run outside it.
    fn get_or_decode_with<R>(
        &self,
        key: Key,
        bytes: u64,
        capacity: u64,
        decode: impl FnOnce() -> Result<DecodedSegment, TiffError>,
        use_segment: impl FnOnce(&Arc<DecodedSegment>) -> R,
    ) -> Result<R, TiffError> {
        let mut decode = Some(decode);
        let mut use_segment = Some(use_segment);
        'retry: loop {
            let mut state = self.state.lock().expect("cache mutex is not poisoned");
            let resident = state.entries.get(&key).map(|entry| entry.segment.is_some());
            if resident == Some(true) {
                let tick = Self::next_tick(&mut state);
                let locked = &mut *state;
                let entry = locked
                    .entries
                    .get_mut(&key)
                    .expect("resident cache entry exists");
                locked.lru.remove(&entry.used_at);
                entry.used_at = tick;
                locked.lru.insert(tick, key);
                locked.stats.hits += 1;
                record_timing(TimingCounter::CacheHits, 1);
                let pin = Pin::new(
                    self,
                    Arc::clone(entry.segment.as_ref().expect("resident segment")),
                );
                drop(state);
                return Ok(use_segment.take().expect("one use per call")(pin.segment()));
            }
            if resident == Some(false) {
                self.waiters.fetch_add(1, Ordering::SeqCst);
                state = self
                    .changed
                    .wait(state)
                    .expect("cache mutex is not poisoned");
                self.waiters.fetch_sub(1, Ordering::SeqCst);
                drop(state);
                continue 'retry;
            }
            self.waiters.fetch_add(1, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            while state.stats.resident_bytes.saturating_add(bytes) > capacity {
                if !Self::evict_one(&mut state) {
                    #[cfg(test)]
                    if let Some(barrier) = self
                        .before_wait
                        .lock()
                        .expect("test hook mutex is not poisoned")
                        .as_ref()
                        .cloned()
                    {
                        barrier.wait();
                    }
                    state = self
                        .changed
                        .wait(state)
                        .expect("cache mutex is not poisoned");
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(state);
                    continue 'retry;
                }
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
            state.stats.resident_bytes += bytes;
            state.stats.peak_resident_bytes = state
                .stats
                .peak_resident_bytes
                .max(state.stats.resident_bytes);
            state.stats.misses += 1;
            state.stats.decodes += 1;
            record_timing(TimingCounter::CacheMisses, 1);
            let tick = Self::next_tick(&mut state);
            state.entries.insert(
                key,
                Entry {
                    bytes,
                    used_at: tick,
                    segment: None,
                },
            );
            drop(state);

            let decoded = decode.take().expect("one decode per cache miss")();
            let mut state = self.state.lock().expect("cache mutex is not poisoned");
            match decoded {
                Ok(decoded) => {
                    record_timing(
                        TimingCounter::DecodedBytes,
                        decoded
                            .samples
                            .len()
                            .saturating_mul(std::mem::size_of::<u16>())
                            as u64,
                    );
                    let segment = Arc::new(decoded);
                    let tick = Self::next_tick(&mut state);
                    let locked = &mut *state;
                    let entry = locked.entries.get_mut(&key).expect("loading entry exists");
                    entry.used_at = tick;
                    entry.segment = Some(Arc::clone(&segment));
                    locked.lru.insert(tick, key);
                    let pin = Pin::new(self, segment);
                    self.changed.notify_all();
                    drop(state);
                    return Ok(use_segment.take().expect("one use per call")(pin.segment()));
                }
                Err(error) => {
                    let entry = state.entries.remove(&key).expect("loading entry exists");
                    state.stats.resident_bytes -= entry.bytes;
                    self.changed.notify_all();
                    return Err(error);
                }
            }
        }
    }

    #[cfg(feature = "test-algorithms")]
    fn stats(&self) -> CacheStats {
        self.state
            .lock()
            .expect("cache mutex is not poisoned")
            .stats
    }

    #[cfg(test)]
    fn release(&self) {
        let _state = self.state.lock().expect("cache mutex is not poisoned");
        self.changed.notify_all();
    }

    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.waiters.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn eviction_probes(&self) -> u64 {
        self.state
            .lock()
            .expect("cache mutex is not poisoned")
            .eviction_probes
    }

    #[cfg(test)]
    fn is_present(&self, key: Key) -> bool {
        self.state
            .lock()
            .expect("cache mutex is not poisoned")
            .entries
            .contains_key(&key)
    }

    #[cfg(test)]
    fn set_before_wait_barrier(&self, barrier: Arc<std::sync::Barrier>) {
        *self
            .before_wait
            .lock()
            .expect("test hook mutex is not poisoned") = Some(barrier);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    fn segment() -> DecodedSegment {
        DecodedSegment {
            origin: SegmentOrigin::Strip { y: 0 },
            stored_width: 1,
            stored_height: 1,
            valid_width: 1,
            valid_height: 1,
            samples: vec![7],
        }
    }

    fn key(segment: usize) -> Key {
        Key { frame: 0, segment }
    }

    #[test]
    fn eviction_takes_the_least_recently_used_unpinned_entry() {
        let cache = SegmentCache::default();
        let pinned = cache.get_or_decode(key(0), 1, 3, || Ok(segment())).unwrap();
        cache.get_or_decode(key(1), 1, 3, || Ok(segment())).unwrap();
        cache.get_or_decode(key(2), 1, 3, || Ok(segment())).unwrap();
        cache.get_or_decode(key(1), 1, 3, || Ok(segment())).unwrap();

        cache.get_or_decode(key(3), 1, 3, || Ok(segment())).unwrap();

        assert!(cache.is_present(key(0)), "a pinned entry is never evicted");
        assert!(cache.is_present(key(1)), "the touched entry outlives key 2");
        assert!(!cache.is_present(key(2)), "key 2 was least recently used");
        assert!(cache.is_present(key(3)));
        assert_eq!(cache.stats().evictions, 1);
        drop(pinned);
    }

    #[test]
    fn a_loading_entry_is_never_evicted() {
        let cache = Arc::new(SegmentCache::default());
        let (started_tx, started_rx) = mpsc::channel();
        let finish = Arc::new(std::sync::Barrier::new(2));
        let loading_cache = Arc::clone(&cache);
        let loading_finish = Arc::clone(&finish);
        let loader = std::thread::spawn(move || {
            loading_cache.get_or_decode(key(0), 1, 2, || {
                started_tx.send(()).unwrap();
                loading_finish.wait();
                Ok(segment())
            })
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        cache.get_or_decode(key(1), 1, 2, || Ok(segment())).unwrap();

        cache.get_or_decode(key(2), 1, 2, || Ok(segment())).unwrap();

        assert!(cache.is_present(key(0)), "the loading entry stays reserved");
        assert!(!cache.is_present(key(1)), "the resident entry made room");
        finish.wait();
        loader.join().unwrap().unwrap();
        assert_eq!(cache.stats().resident_bytes, 2);
    }

    #[test]
    fn a_miss_does_not_examine_every_resident_entry() {
        const ENTRIES: usize = 20_000;
        let cache = SegmentCache::default();
        for index in 0..ENTRIES {
            cache
                .get_or_decode(key(index), 1, ENTRIES as u64, || Ok(segment()))
                .unwrap();
        }
        assert_eq!(cache.eviction_probes(), 0);

        cache
            .get_or_decode(key(ENTRIES), 1, ENTRIES as u64, || Ok(segment()))
            .unwrap();

        assert_eq!(cache.stats().evictions, 1);
        assert_eq!(
            cache.eviction_probes(),
            1,
            "the oldest unpinned entry is found without a scan"
        );
        assert!(!cache.is_present(key(0)));
    }

    /// Whether `count` readers wait on the cache within five seconds, read
    /// without the cache lock so a reader holding it cannot hang the test.
    fn waiters_reach(cache: &SegmentCache, count: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cache.waiter_count() == count {
                return true;
            }
            std::thread::yield_now();
        }
        false
    }

    #[test]
    fn a_hit_completes_while_another_reader_copies_outside_the_lock() {
        let cache = Arc::new(SegmentCache::default());
        cache.get_or_decode(key(0), 1, 4, || Ok(segment())).unwrap();
        cache.get_or_decode(key(1), 1, 4, || Ok(segment())).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let copying_cache = Arc::clone(&cache);
        let copier = std::thread::spawn(move || {
            copying_cache
                .get_or_decode_with(
                    key(0),
                    1,
                    4,
                    || Ok(segment()),
                    |_| {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    },
                )
                .unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let hitting_cache = Arc::clone(&cache);
        let (done_tx, done_rx) = mpsc::channel();
        let hitter = std::thread::spawn(move || {
            let result = hitting_cache.get_or_decode(key(1), 1, 4, || Ok(segment()));
            done_tx.send(result.is_ok()).unwrap();
        });
        let hit = done_rx.recv_timeout(Duration::from_secs(5));
        release_tx.send(()).unwrap();
        copier.join().unwrap();
        hitter.join().unwrap();
        assert_eq!(
            hit,
            Ok(true),
            "a hit on another segment must not wait for a copy"
        );
    }

    #[test]
    fn waiter_wakes_when_an_outside_copy_releases_its_pin() {
        let cache = Arc::new(SegmentCache::default());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let copying_cache = Arc::clone(&cache);
        let copier = std::thread::spawn(move || {
            copying_cache
                .get_or_decode_with(
                    key(0),
                    1,
                    1,
                    || Ok(segment()),
                    |_| {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    },
                )
                .unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiting_cache = Arc::clone(&cache);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiting_cache.get_or_decode(key(1), 1, 1, || Ok(segment()));
            done_tx.send(result.is_ok()).unwrap();
        });
        let waiting = waiters_reach(&cache, 1);
        release_tx.send(()).unwrap();
        let finished = done_rx.recv_timeout(Duration::from_secs(5));
        copier.join().unwrap();
        waiter.join().unwrap();
        assert!(waiting, "the second read must wait for capacity");
        assert_eq!(
            finished,
            Ok(true),
            "dropping the copy's pin must wake the waiter"
        );
    }

    #[test]
    fn capacity_waiter_finishes_after_reader_releases_pin() {
        let cache = Arc::new(SegmentCache::default());
        let first = cache
            .get_or_decode(
                Key {
                    frame: 0,
                    segment: 0,
                },
                2,
                2,
                || Ok(segment()),
            )
            .unwrap();
        assert_eq!(cache.stats().resident_bytes, 2);
        let waiting_cache = Arc::clone(&cache);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiting_cache.get_or_decode(
                Key {
                    frame: 0,
                    segment: 1,
                },
                2,
                2,
                || Ok(segment()),
            );
            done_tx.send(result.is_ok()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.waiter_count() != 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            cache.waiter_count(),
            1,
            "second read must wait for capacity"
        );
        drop(first);
        cache.release();
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        waiter.join().unwrap();
    }

    #[test]
    fn release_after_capacity_check_wakes_the_waiter() {
        let cache = Arc::new(SegmentCache::default());
        let first = cache
            .get_or_decode(
                Key {
                    frame: 0,
                    segment: 0,
                },
                2,
                2,
                || Ok(segment()),
            )
            .unwrap();
        let checked_capacity = Arc::new(std::sync::Barrier::new(2));
        cache.set_before_wait_barrier(Arc::clone(&checked_capacity));
        let waiting_cache = Arc::clone(&cache);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiting_cache.get_or_decode(
                Key {
                    frame: 0,
                    segment: 1,
                },
                2,
                2,
                || Ok(segment()),
            );
            done_tx.send(result.is_ok()).unwrap();
        });
        checked_capacity.wait();
        drop(first);
        cache.release();
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        waiter.join().unwrap();
    }

    #[test]
    fn failed_load_wakes_same_key_waiter_and_releases_reservation() {
        let cache = Arc::new(SegmentCache::default());
        let (started_tx, started_rx) = mpsc::channel();
        let fail = Arc::new(std::sync::Barrier::new(2));
        let loading_cache = Arc::clone(&cache);
        let loading_fail = Arc::clone(&fail);
        let loader = std::thread::spawn(move || {
            loading_cache.get_or_decode(
                Key {
                    frame: 0,
                    segment: 0,
                },
                2,
                2,
                || {
                    started_tx.send(()).unwrap();
                    loading_fail.wait();
                    Err(TiffError::SegmentStream {
                        path: PathBuf::new(),
                        index: 0,
                    })
                },
            )
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let waiting_cache = Arc::clone(&cache);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiting_cache.get_or_decode(
                Key {
                    frame: 0,
                    segment: 0,
                },
                2,
                2,
                || Ok(segment()),
            );
            done_tx.send(result.is_ok()).unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while cache.waiter_count() != 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(cache.waiter_count(), 1, "same key must wait for the load");
        fail.wait();
        assert!(matches!(
            loader.join().unwrap(),
            Err(TiffError::SegmentStream { .. })
        ));
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        waiter.join().unwrap();
        assert_eq!(cache.stats().resident_bytes, 2);
    }
}

/// A TIFF frame set that decodes compressed strips and tiles on demand into a
/// bounded cache, or reads them from the store [`FrameReader::develop_once`]
/// decodes every frame into.
#[derive(Debug)]
pub struct DecodedTiffStack {
    frames: Vec<Frame>,
    cache: SegmentCache,
    cache_bytes: u64,
    /// The most heap one segment decode holds beyond the segment it returns:
    /// the codec's output buffer plus the samples an edge segment crops away.
    decode_scratch_bytes: u64,
    /// Every frame's upright samples, native-endian `u16`.
    store: OnceLock<DecodedStore>,
    /// Whole-frame decodes into the store per frame.
    develops: Vec<AtomicU64>,
}

impl DecodedTiffStack {
    /// Opens TIFF frames from `dir` with decoded samples bounded by
    /// `cache_bytes`.
    #[cfg(feature = "test-algorithms")]
    pub fn open(dir: impl AsRef<Path>, cache_bytes: u64) -> Result<Self, TiffError> {
        let paths = frame_paths(dir.as_ref())?;
        Self::open_files(&paths, cache_bytes)
    }

    /// Opens exactly `paths`, retaining their supplied order. `cache_bytes`
    /// is a fixed limit.
    #[cfg(feature = "test-algorithms")]
    pub fn open_files(paths: &[PathBuf], cache_bytes: u64) -> Result<Self, TiffError> {
        Self::open_files_bounded(paths, cache_bytes, MemoryBound::Limit { divisor: 1 })
    }

    /// Opens exactly `paths`; `bounded_by` says what limited `cache_bytes`,
    /// for the refusal text.
    pub(crate) fn open_files_bounded(
        paths: &[PathBuf],
        cache_bytes: u64,
        bounded_by: MemoryBound,
    ) -> Result<Self, TiffError> {
        if paths.is_empty() {
            return Err(TiffError::NoFrames {
                path: PathBuf::new(),
            });
        }
        let mut frames: Vec<Frame> = Vec::with_capacity(paths.len());
        let mut required = None;
        let mut decode_scratch_bytes = 0u64;
        for path in paths {
            let file = File::open(path).map_err(|source| TiffError::Io {
                path: path.clone(),
                source,
            })?;
            let header = TiffHeader::parse(path, &file)?;
            if let Some(first) = frames.first() {
                check_uniform(&first.header, &header)?;
            }
            let segments = segment_layout(&header)?;
            for segment in &segments {
                decode_scratch_bytes = decode_scratch_bytes
                    .max(super::segment::decode_scratch_bytes(&header, *segment)?);
                // The decode buffers a whole stored segment before it crops,
                // so the cache must be able to hold that much.
                let bytes = stored_segment_bytes(&header, *segment)?;
                if required
                    .as_ref()
                    .is_none_or(|(_, largest)| bytes > *largest)
                {
                    required = Some((path.clone(), bytes));
                }
            }
            frames.push(Frame {
                desc: FrameDesc::from(&header),
                header,
                segments,
                map: OnceLock::new(),
            });
        }
        let (path, required) = required.expect("nonempty validated TIFF has a segment");
        if cache_bytes < required {
            return Err(TiffError::DecodedCacheTooSmall {
                path,
                bound: cache_bytes,
                required,
                bounded_by,
            });
        }
        Ok(Self {
            develops: frames.iter().map(|_| AtomicU64::new(0)).collect(),
            frames,
            cache: SegmentCache::default(),
            cache_bytes,
            decode_scratch_bytes,
            store: OnceLock::new(),
        })
    }

    /// Opens exactly `paths` with the cache share of an already-capped host
    /// budget.
    #[cfg(feature = "test-algorithms")]
    pub fn open_files_with_budget(
        paths: &[PathBuf],
        budget: HostBudget,
    ) -> Result<Self, TiffError> {
        let shares = budget.partition_for_decoded_cache();
        Self::open_files_bounded(paths, shares.cache.bytes(), shares.cache_bound())
    }

    /// Number of frames in the opened set.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether the opened set has no frames.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Shared dimensions of every frame.
    pub fn dimensions(&self) -> (u32, u32) {
        self.frames[0].header.upright_dimensions()
    }

    /// Current decoded-segment cache counters.
    #[cfg(feature = "test-algorithms")]
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Reads a rectangle into a new tile allocation.
    #[cfg(feature = "test-algorithms")]
    pub fn read_tile(&self, frame: usize, rect: Rect) -> Result<Tile, TiffError> {
        let header = self.frame(frame)?;
        let len = expected_len(rect, header.header.samples_per_pixel)?;
        let mut samples = vec![0; len];
        self.read_tile_into(frame, rect, &mut samples)?;
        Ok(Tile {
            rect,
            samples_per_pixel: header.header.samples_per_pixel,
            samples,
        })
    }

    /// Reads `rect` into `out` without allocating a whole-frame buffer.
    pub fn read_tile_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [u16],
    ) -> Result<(), TiffError> {
        let _scope = measurement_scope("decoded_tiff_read");
        let frame_data = self.frame(frame)?;
        validate_rect(&frame_data.header, rect)?;
        let expected = expected_len(rect, frame_data.header.samples_per_pixel)?;
        if out.len() != expected {
            return Err(TiffError::BufferSize {
                expected,
                got: out.len(),
            });
        }
        let header = &frame_data.header;
        if let Some(store) = self.store.get() {
            let spp = header.samples_per_pixel as usize;
            let line = rect.width as usize * spp;
            return store.frames[frame]
                .read_runs(rect, |row, column, bytes| {
                    let start = row * line + column * spp;
                    let run = &mut out[start..start + bytes.len() / 2];
                    for (sample, pair) in run.iter_mut().zip(bytes.chunks_exact(2)) {
                        *sample = u16::from_ne_bytes([pair[0], pair[1]]);
                    }
                })
                .map_err(|error| match error {
                    RawError::Scratch { path, source } => TiffError::Io { path, source },
                    other => TiffError::Io {
                        path: header.path.clone(),
                        source: std::io::Error::other(other),
                    },
                });
        }
        let orientation = Orientation::from_exif(header.orientation);
        let stored_dims = (header.width, header.height);
        let stored = orientation.stored_rect(rect, stored_dims.0, stored_dims.1);
        let spp = header.samples_per_pixel as usize;
        for (index, info) in frame_data.segments.iter().copied().enumerate() {
            let (x, y) = segment_xy(info.origin);
            if !intersects(stored, x, y, info.valid_width, info.valid_height) {
                continue;
            }
            let bytes = segment_bytes(&frame_data.header, info)?;
            self.cache.get_or_decode_with(
                Key {
                    frame,
                    segment: index,
                },
                bytes,
                self.cache_bytes,
                || {
                    let map = Self::mapping(frame_data)?;
                    decode_segment(&frame_data.header, map, info, index)
                },
                |segment| {
                    if orientation == Orientation::Upright {
                        copy_intersection(rect, x, y, segment, spp, out);
                    } else {
                        copy_oriented(orientation, rect, stored_dims, (x, y), segment, spp, out);
                    }
                },
            )?;
        }
        Ok(())
    }

    fn frame(&self, index: usize) -> Result<&Frame, TiffError> {
        self.frames.get(index).ok_or(TiffError::FrameIndex {
            index,
            count: self.frames.len(),
        })
    }

    fn mapping(frame: &Frame) -> Result<&Mmap, TiffError> {
        if let Some(map) = frame.map.get() {
            return Ok(map);
        }
        let map = map_file(&frame.header.path)?;
        Ok(frame.map.get_or_init(|| map))
    }

    /// Bytes one upright frame's `u16` samples take.
    fn frame_bytes(frame: &Frame) -> Result<u64, TiffError> {
        let (width, height) = frame.header.upright_dimensions();
        u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(u64::from(frame.header.samples_per_pixel)))
            .and_then(|samples| samples.checked_mul(2))
            .ok_or_else(|| TiffError::SegmentLayout {
                path: frame.header.path.clone(),
                detail: "decoded frame byte length overflows",
            })
    }

    /// Bytes every frame occupies in the store.
    fn store_bytes(&self) -> Result<u64, TiffError> {
        self.frames.iter().try_fold(0u64, |total, frame| {
            total
                .checked_add(Self::frame_bytes(frame)?)
                .ok_or_else(|| TiffError::SegmentLayout {
                    path: frame.header.path.clone(),
                    detail: "decoded stack byte length overflows",
                })
        })
    }

    /// Peak bytes one frame's pass into the store holds: the upright frame,
    /// one block row of its bytes and one segment decode.
    fn develop_reservation(&self) -> Result<u64, TiffError> {
        self.frames.iter().try_fold(0u64, |largest, frame| {
            let bytes = Self::frame_bytes(frame)?;
            let height = u64::from(frame.header.upright_dimensions().1);
            let band = bytes / height.max(1) * height.min(SCRATCH_BLOCK as u64);
            let required = bytes
                .checked_add(band)
                .and_then(|sum| sum.checked_add(self.decode_scratch_bytes))
                .ok_or_else(|| TiffError::SegmentLayout {
                    path: frame.header.path.clone(),
                    detail: "decoded frame reservation overflows",
                })?;
            Ok(largest.max(required))
        })
    }

    /// Reads frame `index` whole and writes its upright samples to
    /// `<dir>/<index>.u16`, or to an owned buffer when `dir` is `None`.
    fn store_frame(&self, index: usize, dir: Option<&Path>) -> Result<StoredFrame, TiffError> {
        let header = &self.frames[index].header;
        let (width, height) = header.upright_dimensions();
        let whole = Rect::new(0, 0, width, height);
        let spp = header.samples_per_pixel as usize;
        let mut samples = vec![0u16; expected_len(whole, header.samples_per_pixel)?];
        self.read_tile_into(index, whole, &mut samples)?;
        let width = width as usize;
        let bytes = match dir {
            Some(dir) => {
                let path = dir.join(format!("{index}.u16"));
                let fault = |source| TiffError::Io {
                    path: path.clone(),
                    source,
                };
                let mut file = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .map_err(fault)?;
                write_upright(&mut file, &samples, width, spp).map_err(fault)?;
                FrameBytes::File {
                    file: HeldFile::hold(file),
                    path,
                }
            }
            None => {
                let mut buffer = Vec::with_capacity(samples.len() * 2);
                write_upright(&mut buffer, &samples, width, spp)
                    .expect("writing to a vector cannot fail");
                FrameBytes::Memory(buffer.into_boxed_slice())
            }
        };
        self.develops[index].fetch_add(1, Ordering::Relaxed);
        Ok(StoredFrame {
            bytes,
            precision: RawPrecision::default(),
            pixel_bytes: spp * 2,
            width,
            height: height as usize,
            means: [0.0; 3],
            monochrome: false,
        })
    }
}

/// Writes `samples`, `width` pixels of `spp` samples per row, to `out` in
/// store block order, one block row of native-endian bytes at a time.
fn write_upright(
    out: &mut impl std::io::Write,
    samples: &[u16],
    width: usize,
    spp: usize,
) -> std::io::Result<()> {
    let line = width * spp;
    let mut band = Vec::with_capacity(line * SCRATCH_BLOCK * 2);
    for rows in samples.chunks(line * SCRATCH_BLOCK) {
        band.clear();
        band.extend(rows.iter().flat_map(|sample| sample.to_ne_bytes()));
        write_blocks(out, &band, width, spp * 2)?;
    }
    Ok(())
}

/// A scratch directory `root` could not hold, as a TIFF I/O failure.
fn scratch_error(root: &Path, error: TileError) -> TiffError {
    match error {
        TileError::Scratch { path, source } => TiffError::Io { path, source },
        other => TiffError::Io {
            path: root.to_path_buf(),
            source: std::io::Error::other(other),
        },
    }
}

impl FrameReader for DecodedTiffStack {
    fn len(&self) -> usize {
        DecodedTiffStack::len(self)
    }

    fn dimensions(&self) -> (u32, u32) {
        DecodedTiffStack::dimensions(self)
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        &self.frames[index].desc
    }

    fn develop_counts(&self) -> Option<Vec<u64>> {
        Some(develop_counts_of(&self.develops))
    }

    fn develop_scratch_bytes(&self) -> Result<u64, AlgorithmError> {
        Ok(self.store_bytes().map_err(FrameError::from)?)
    }

    /// `None` when `budget` cannot hold the decoded cache share and one
    /// frame's pass beside it, so reads stay on the cache.
    fn develop_store(
        &self,
        budget: HostBudget,
        workers: usize,
        tile_share: u64,
    ) -> Result<Option<DevelopStore>, AlgorithmError> {
        let required = self.develop_reservation().map_err(FrameError::from)?;
        let Some(room) = budget
            .bytes()
            .checked_sub(self.cache_bytes)
            .filter(|room| *room >= required)
        else {
            return Ok(None);
        };
        let threads = develop_threads(workers, room, required, self.frames.len());
        let frames = self.store_bytes().map_err(FrameError::from)?;
        let peak = (threads as u64)
            .saturating_mul(required)
            .saturating_add(self.cache_bytes)
            .max(tile_share);
        Ok(Some(
            if frames
                .checked_add(peak)
                .is_some_and(|needed| needed <= budget.bytes())
            {
                DevelopStore::Memory
            } else {
                DevelopStore::ScratchFile
            },
        ))
    }

    /// Reads every frame once through the segment cache, in parallel, into
    /// `store`: scratch files in a directory under `scratch_root` that lives
    /// as long as this reader, or buffers owned by it. At most `workers`
    /// frames overlap, and no more than what `budget` left after the cache
    /// share holds reservations for. The frames are published together, the
    /// cache is emptied, and a reader that already has a store keeps it.
    fn develop_once(
        &self,
        scratch_root: &Path,
        store: DevelopStore,
        budget: HostBudget,
        workers: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
        developed: &AtomicUsize,
    ) -> Result<usize, AlgorithmError> {
        if self.store.get().is_some() {
            return Ok(0);
        }
        let required = self.develop_reservation().map_err(FrameError::from)?;
        let threads = develop_threads(
            workers,
            budget.bytes().saturating_sub(self.cache_bytes),
            required,
            self.frames.len(),
        );
        let dir = match store {
            DevelopStore::Memory => None,
            DevelopStore::ScratchFile => Some(
                ScratchDir::create_in(scratch_root)
                    .map_err(|error| FrameError::from(scratch_error(scratch_root, error)))?,
            ),
        };
        let dir_path = dir.as_ref().map(ScratchDir::path);
        let slots: Vec<OnceLock<StoredFrame>> =
            self.frames.iter().map(|_| OnceLock::new()).collect();
        for_each_frame(slots.len(), threads, cancelled, |index| {
            let stored = self
                .store_frame(index, dir_path)
                .map_err(FrameError::from)?;
            slots[index]
                .set(stored)
                .expect("each frame is taken by one worker");
            developed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        let frames = slots
            .into_iter()
            .map(|slot| {
                slot.into_inner()
                    .expect("a pass that succeeded stored every frame")
            })
            .collect();
        let _ = self.store.set(DecodedStore { frames, _dir: dir });
        self.cache.clear();
        Ok(threads)
    }
}

impl TileReader for DecodedTiffStack {
    fn read_scratch_bytes(&self, _width: u32, _height: u32) -> u64 {
        self.decode_scratch_bytes
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        DecodedTiffStack::read_tile_into(self, frame, rect, out)
            .map_err(crate::io::FrameError::from)
            .map_err(AlgorithmError::from)
    }
}

fn stored_segment_bytes(header: &TiffHeader, info: SegmentInfo) -> Result<u64, TiffError> {
    u64::from(info.stored_width)
        .checked_mul(u64::from(info.stored_height))
        .and_then(|bytes| bytes.checked_mul(u64::from(header.samples_per_pixel)))
        .and_then(|bytes| bytes.checked_mul(2))
        .ok_or_else(|| TiffError::SegmentLayout {
            path: header.path.clone(),
            detail: "stored segment byte length overflows",
        })
}

fn segment_bytes(header: &TiffHeader, info: SegmentInfo) -> Result<u64, TiffError> {
    u64::from(info.valid_width)
        .checked_mul(u64::from(info.valid_height))
        .and_then(|bytes| bytes.checked_mul(u64::from(header.samples_per_pixel)))
        .and_then(|bytes| bytes.checked_mul(2))
        .ok_or_else(|| TiffError::SegmentLayout {
            path: header.path.clone(),
            detail: "decoded segment byte length overflows",
        })
}

fn expected_len(rect: Rect, spp: u32) -> Result<usize, TiffError> {
    usize::try_from(
        u64::from(rect.width)
            .checked_mul(u64::from(rect.height))
            .and_then(|len| len.checked_mul(u64::from(spp)))
            .ok_or(TiffError::BufferSize {
                expected: usize::MAX,
                got: 0,
            })?,
    )
    .map_err(|_| TiffError::BufferSize {
        expected: usize::MAX,
        got: 0,
    })
}

fn validate_rect(header: &TiffHeader, rect: Rect) -> Result<(), TiffError> {
    let (width, height) = header.upright_dimensions();
    let in_bounds = rect.width > 0
        && rect.height > 0
        && rect.x.checked_add(rect.width).is_some_and(|x| x <= width)
        && rect.y.checked_add(rect.height).is_some_and(|y| y <= height);
    if in_bounds {
        Ok(())
    } else {
        Err(TiffError::OutOfBounds {
            path: header.path.clone(),
            requested: rect,
            frame: (width, height),
        })
    }
}

fn segment_xy(origin: SegmentOrigin) -> (u32, u32) {
    match origin {
        SegmentOrigin::Strip { y } => (0, y),
        SegmentOrigin::Tile { x, y } => (x, y),
    }
}

fn intersects(rect: Rect, x: u32, y: u32, width: u32, height: u32) -> bool {
    rect.x < x + width && x < rect.x + rect.width && rect.y < y + height && y < rect.y + rect.height
}

fn copy_intersection(
    rect: Rect,
    x: u32,
    y: u32,
    segment: &DecodedSegment,
    spp: usize,
    out: &mut [u16],
) {
    let start_x = rect.x.max(x);
    let end_x = (rect.x + rect.width).min(x + segment.valid_width);
    let start_y = rect.y.max(y);
    let end_y = (rect.y + rect.height).min(y + segment.valid_height);
    let mut copied_bytes = 0u64;
    for source_y in start_y..end_y {
        let source =
            ((source_y - y) as usize * segment.valid_width as usize + (start_x - x) as usize) * spp;
        let destination = ((source_y - rect.y) as usize * rect.width as usize
            + (start_x - rect.x) as usize)
            * spp;
        let len = (end_x - start_x) as usize * spp;
        out[destination..destination + len].copy_from_slice(&segment.samples[source..source + len]);
        copied_bytes += len.saturating_mul(std::mem::size_of::<u16>()) as u64;
    }
    // One record per segment, not per row.
    if start_y < end_y {
        record_timing(TimingCounter::CopyBytes, copied_bytes);
        record_timing(TimingCounter::CopyOperations, u64::from(end_y - start_y));
    }
}

/// Writes the part of the `upright` tile that the segment at `origin` holds
/// into `out`, in display order, and records the stored rows it read the way
/// [`copy_intersection`] does.
fn copy_oriented(
    orientation: Orientation,
    upright: Rect,
    stored_dims: (u32, u32),
    origin: (u32, u32),
    segment: &DecodedSegment,
    spp: usize,
    out: &mut [u16],
) {
    let segment_rect = Rect::new(
        origin.0,
        origin.1,
        segment.valid_width,
        segment.valid_height,
    );
    orientation.fill_upright(
        &segment.samples,
        segment_rect,
        upright,
        stored_dims,
        spp,
        out,
    );
    let wanted = orientation.stored_rect(upright, stored_dims.0, stored_dims.1);
    let width =
        (wanted.x + wanted.width).min(origin.0 + segment.valid_width) - wanted.x.max(origin.0);
    let height =
        (wanted.y + wanted.height).min(origin.1 + segment.valid_height) - wanted.y.max(origin.1);
    let bytes = u64::from(width) * u64::from(height) * (spp * std::mem::size_of::<u16>()) as u64;
    record_timing(TimingCounter::CopyBytes, bytes);
    record_timing(TimingCounter::CopyOperations, u64::from(height));
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! A [`FrameSource`] over one polled directory. A file is yielded once, after
//! its size held across two polls and the reader can use it (a TIFF with
//! every strip or tile inside the file, a RAW file that opens). One still
//! unusable `settle` after its size stopped changing is never yielded;
//! [`FrameSource::take_rejected`] reports it with the reader's error.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use focusforge_core::io::{
    RAW_EXTENSIONS, TiffHeader, has_extension, is_frame_path, open_frame_set,
};
use focusforge_core::tile::HostBudget;

use crate::{CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities};

/// Memory a RAW open may assume; opening reads the file's metadata only.
const RAW_OPEN_BUDGET: u64 = 256 << 20;

/// Where to watch and how.
#[derive(Debug, Clone)]
pub struct FolderWatchConfig {
    /// The directory to watch; subdirectories are not entered.
    pub dir: PathBuf,
    /// Time between two looks at the directory.
    pub poll: Duration,
    /// How long a file whose size stopped changing may stay unreadable
    /// before it is rejected.
    pub settle: Duration,
    /// Mark the files already in the directory at `start` as done without
    /// opening them, and queue one [`Rejected`] naming the directory and their
    /// count. A file marked before is not counted again.
    pub skip_existing: bool,
}

/// A file that never became readable, or one the source refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub path: PathBuf,
    /// The reader's error text.
    pub reason: String,
}

struct Candidate {
    size: u64,
    stable_since: Instant,
    /// Polls that saw `size`, counting the one that first did.
    polls: u32,
}

#[derive(Default)]
struct State {
    running: bool,
    epoch: u64,
    last_poll: Option<Instant>,
    candidates: HashMap<PathBuf, Candidate>,
    /// Yielded or rejected: never looked at again.
    done: HashSet<PathBuf>,
    ready: VecDeque<Frame>,
    rejected: Vec<Rejected>,
}

/// See the module docs.
pub struct FolderWatch {
    config: FolderWatchConfig,
    state: Mutex<State>,
}

impl FolderWatch {
    pub fn new(config: FolderWatchConfig) -> Self {
        Self {
            config,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("watch state is never poisoned")
    }

    fn poll(&self, state: &mut State) -> Result<(), CaptureError> {
        let entries = fs::read_dir(&self.config.dir).map_err(|e| {
            CaptureError::new(
                ErrorKind::NotConnected,
                format!("{}: {e}", self.config.dir.display()),
            )
        })?;
        let mut seen: Vec<(PathBuf, u64)> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| is_watched(path) && !state.done.contains(path))
            .filter_map(|path| {
                let meta = fs::metadata(&path).ok()?;
                meta.is_file().then_some((path, meta.len()))
            })
            .collect();
        seen.sort();
        let now = Instant::now();
        let present: HashSet<&PathBuf> = seen.iter().map(|(path, _)| path).collect();
        state.candidates.retain(|path, _| present.contains(path));

        for (path, size) in seen {
            let candidate = state.candidates.entry(path.clone()).or_insert(Candidate {
                size,
                stable_since: now,
                polls: 0,
            });
            if candidate.size != size {
                *candidate = Candidate {
                    size,
                    stable_since: now,
                    polls: 0,
                };
            }
            candidate.polls += 1;
            if candidate.polls < 2 {
                continue;
            }
            let stable_for = now.duration_since(candidate.stable_since);
            match check_complete(&path, size) {
                Ok(()) => {
                    state.candidates.remove(&path);
                    state.done.insert(path.clone());
                    state.ready.push_back(Frame {
                        path,
                        captured_at: None,
                    });
                }
                Err(reason) if stable_for >= self.config.settle => {
                    state.candidates.remove(&path);
                    state.done.insert(path.clone());
                    state.rejected.push(Rejected { path, reason });
                }
                Err(_) => {}
            }
        }
        state.last_poll = Some(now);
        Ok(())
    }
}

impl FrameSource for FolderWatch {
    fn capabilities(&self) -> FrameSourceCapabilities {
        FrameSourceCapabilities::default()
    }

    fn start(&self) -> Result<(), CaptureError> {
        let dir = &self.config.dir;
        if !dir.is_dir() {
            return Err(CaptureError::new(
                ErrorKind::NotConnected,
                format!("{} is not a directory", dir.display()),
            ));
        }
        let mut state = self.lock();
        state.running = true;
        state.epoch += 1;
        state.last_poll = None;
        state.candidates.clear();
        state.ready.clear();
        if self.config.skip_existing {
            let existing: Vec<PathBuf> = fs::read_dir(dir)
                .map_err(|e| {
                    CaptureError::new(ErrorKind::NotConnected, format!("{}: {e}", dir.display()))
                })?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| is_watched(path) && path.is_file() && !state.done.contains(path))
                .collect();
            if !existing.is_empty() {
                let count = existing.len();
                state.done.extend(existing);
                let reason = if count == 1 {
                    "1 file was already in the folder and is ignored".to_string()
                } else {
                    format!("{count} files were already in the folder and are ignored")
                };
                state.rejected.push(Rejected {
                    path: dir.clone(),
                    reason,
                });
            }
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), CaptureError> {
        let mut state = self.lock();
        state.running = false;
        state.epoch += 1;
        Ok(())
    }

    /// The files rejected since the last call, oldest first.
    fn take_rejected(&self) -> Vec<Rejected> {
        std::mem::take(&mut self.lock().rejected)
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let deadline = Instant::now() + timeout;
        let epoch = {
            let state = self.lock();
            if !state.running {
                return Err(CaptureError::new(
                    ErrorKind::Stopped,
                    "the folder watch is not running",
                ));
            }
            state.epoch
        };
        loop {
            let wait = {
                let mut state = self.lock();
                if !state.running || state.epoch != epoch {
                    return Err(CaptureError::new(
                        ErrorKind::Stopped,
                        "the folder watch was stopped",
                    ));
                }
                let due = state.last_poll.map_or(Duration::ZERO, |at| {
                    self.config.poll.saturating_sub(at.elapsed())
                });
                if due.is_zero() {
                    self.poll(&mut state)?;
                }
                if let Some(frame) = state.ready.pop_front() {
                    return Ok(frame);
                }
                state.last_poll.map_or(Duration::ZERO, |at| {
                    self.config.poll.saturating_sub(at.elapsed())
                })
            };
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(CaptureError::new(
                    ErrorKind::NoFrameArrived,
                    format!("no frame within {timeout:?}"),
                ));
            };
            thread::sleep(wait.min(left));
        }
    }
}

/// Whether `path` names a file the watch treats as a frame: a TIFF or a RAW file.
pub fn is_watched(path: &Path) -> bool {
    is_frame_path(path) || has_extension(path, RAW_EXTENSIONS)
}

/// Whether the reader can use the whole file; the error is the reason it
/// cannot yet.
fn check_complete(path: &Path, size: u64) -> Result<(), String> {
    if has_extension(path, RAW_EXTENSIONS) {
        return open_frame_set(&[path.to_path_buf()], HostBudget::explicit(RAW_OPEN_BUDGET))
            .map(drop)
            .map_err(|e| e.to_string());
    }
    let header = TiffHeader::open(path).map_err(|e| e.to_string())?;
    let end = header
        .strip_offsets
        .iter()
        .zip(&header.strip_byte_counts)
        .chain(header.tile_offsets.iter().zip(&header.tile_byte_counts))
        .map(|(offset, count)| offset.saturating_add(*count))
        .max()
        .unwrap_or(0);
    if end > size {
        return Err(format!(
            "image data ends at byte {end}, past the file's {size} bytes"
        ));
    }
    Ok(())
}

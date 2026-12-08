// SPDX-License-Identifier: GPL-3.0-only
//! The `folder` frames part: frames a camera's own upload (FTP, Wi-Fi sync,
//! card reader) leaves in a local folder. With `match_by_time` on (the default)
//! a settled file is handed on only when its EXIF capture time matches the shot
//! just fired; every other file is refused with its reason. With it off, every
//! file that appears after the watch started is a new frame: the files that
//! are there together go to the shots in order of capture time (the file's
//! modified time when it has none), one file per shot, with no offset,
//! tolerance, late or duplicate check. A capture time reads the camera's wall
//! clock as UTC, a modified time is a true instant, so a batch mixing both
//! orders only roughly. Files already in the folder at the start are never
//! used. The drop folder is only read: a handed-on file is copied into the
//! session's folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use focusforge_capture::folder_watch::{FolderWatch, FolderWatchConfig, Rejected};
use focusforge_capture::second_axis::free_name;
use focusforge_capture::{CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities};
use focusforge_core::io::{parse_exif_datetime, read_source_metadata};

use crate::rows::parse::{bad, flag_by_value};
use crate::rows::{self, KindSettings};
use crate::{OpenContext, OpenError, PartDevices};

const TAG_EXPOSURE_TIME: u16 = 33434;
const TAG_DATE_TIME_ORIGINAL: u16 = 36867;
const TAG_SUB_SEC_TIME_ORIGINAL: u16 = 37521;

const DEFAULT_TOLERANCE_S: f64 = 1.5;
const DEFAULT_POLL_S: f64 = 0.1;
const DEFAULT_SETTLE_S: f64 = 10.0;
/// Bound of the offset row. A camera whose clock was never set reads years
/// away from this computer, and the connection test stores what it measures, so
/// the row and the parser accept any finite offset.
const OFFSET_RANGE_S: f64 = 1.0e10;
const KEYS: &str = "dir, match_by_time, clock_offset_s, tolerance_s, poll_s, settle_s";

/// The folder rows. The offset and tolerance rows apply to time matching, so
/// they are left out when `current` switches it off.
pub(crate) fn settings(current: &toml::Table) -> KindSettings {
    let matching = current
        .get("match_by_time")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    let mut kind = KindSettings::new("Camera upload folder");
    kind.settings = vec![
        rows::folder(
            "dir",
            "Upload folder",
            "The folder the camera's uploads land in. It is only read.",
            true,
            "",
        ),
        rows::flag(
            "match_by_time",
            "Match frames by capture time",
            "On: a file counts for a shot only when its capture time fits the shot. \
             Off: every new file in the folder is a frame, taken in time order.",
            true,
        ),
        rows::real(
            "clock_offset_s",
            "Camera clock offset (s)",
            "The camera's clock minus this computer's. The connection test measures it \
             and stores it here.",
            (-OFFSET_RANGE_S, OFFSET_RANGE_S, 0.001),
            0.0,
        ),
        rows::seconds(
            "tolerance_s",
            "Time tolerance",
            "How far a file's capture time may be from the shot's expected time.",
            Duration::from_secs_f64(DEFAULT_TOLERANCE_S),
        ),
        rows::seconds(
            "poll_s",
            "Check folder every",
            "Time between two looks at the folder.",
            Duration::from_secs_f64(DEFAULT_POLL_S),
        ),
        rows::seconds(
            "settle_s",
            "Max wait for a locked file",
            "How long a file that stopped growing may stay unreadable before it is refused.",
            Duration::from_secs_f64(DEFAULT_SETTLE_S),
        ),
    ];
    if !matching {
        kind.settings
            .retain(|row| !matches!(row.id.as_str(), "clock_offset_s" | "tolerance_s"));
    }
    kind
}

#[derive(Debug, Clone, PartialEq)]
struct FolderConfig {
    dir: PathBuf,
    match_by_time: bool,
    /// Absent until the connection test measured it.
    clock_offset_s: Option<f64>,
    tolerance_s: f64,
    poll: Duration,
    settle: Duration,
}

fn number(key: &str, value: &toml::Value) -> Result<f64, OpenError> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|i| i as f64))
        .filter(|n| n.is_finite())
        .ok_or_else(|| bad(key, format!("expected a number, found {value}")))
}

fn positive(key: &str, value: &toml::Value) -> Result<f64, OpenError> {
    let seconds = number(key, value)?;
    if seconds > 0.0 {
        Ok(seconds)
    } else {
        Err(bad(key, "expected seconds above zero"))
    }
}

pub(crate) fn check_settings(settings: &toml::Table) -> Result<(), OpenError> {
    parse_settings(settings).map(drop)
}

fn parse_settings(settings: &toml::Table) -> Result<FolderConfig, OpenError> {
    let mut dir = None;
    let mut match_by_time = true;
    let mut clock_offset_s = None;
    let (mut tolerance_s, mut poll_s, mut settle_s) =
        (DEFAULT_TOLERANCE_S, DEFAULT_POLL_S, DEFAULT_SETTLE_S);
    for (key, value) in settings {
        match key.as_str() {
            "dir" => {
                dir = Some(PathBuf::from(
                    value.as_str().filter(|d| !d.is_empty()).ok_or_else(|| {
                        bad(key, format!("expected a folder path, found {value}"))
                    })?,
                ));
            }
            "match_by_time" => match_by_time = flag_by_value(key, value)?,
            "clock_offset_s" => {
                clock_offset_s = Some(number(key, value)?);
            }
            "tolerance_s" => tolerance_s = positive(key, value)?,
            "poll_s" => poll_s = positive(key, value)?,
            "settle_s" => settle_s = positive(key, value)?,
            _ => return Err(bad(key, format!("unknown setting; known: {KEYS}"))),
        }
    }
    let seconds = |key, n| {
        Duration::try_from_secs_f64(n).map_err(|_| bad(key, "expected a finite number of seconds"))
    };
    Ok(FolderConfig {
        dir: dir.ok_or_else(|| bad("dir", "required: the folder the camera's uploads land in"))?,
        match_by_time,
        clock_offset_s,
        tolerance_s,
        poll: seconds("poll_s", poll_s)?,
        settle: seconds("settle_s", settle_s)?,
    })
}

/// Starts watching the folder the settings name. It serves frames only.
pub(crate) fn open(settings: &toml::Table, ctx: &OpenContext) -> Result<PartDevices, OpenError> {
    let config = parse_settings(settings)?;
    if !config.dir.is_dir() {
        return Err(OpenError::Device(CaptureError::new(
            ErrorKind::NotConnected,
            format!("{} is not a folder", config.dir.display()),
        )));
    }
    let watch = FolderWatch::new(FolderWatchConfig {
        dir: config.dir.clone(),
        poll: config.poll,
        settle: config.settle,
        skip_existing: true,
    });
    let source = Folder {
        watch,
        out_dir: ctx.out_dir.to_path_buf(),
        state: Mutex::new(State {
            clock_offset_s: config.clock_offset_s,
            ..State::default()
        }),
        config,
    };
    Ok((None, Arc::new(source)))
}

/// A fired shot: when, in seconds since the epoch on this computer's clock.
#[derive(Debug, Clone, Copy)]
struct Shot {
    at: f64,
    served: bool,
}

#[derive(Default)]
struct State {
    shots: Vec<Shot>,
    /// The offset in force: the setting, then what [`FrameSource::set_clock_offset`] set.
    clock_offset_s: Option<f64>,
    /// With time matching off: files taken off the watch, not yet handed on,
    /// by their ordering time.
    pending: Vec<(f64, PathBuf)>,
    rejected: Vec<Rejected>,
}

struct Folder {
    watch: FolderWatch,
    config: FolderConfig,
    out_dir: PathBuf,
    state: Mutex<State>,
}

/// What the capture time of a file says about it.
enum Verdict {
    /// Serve the file; the shot it answers, none for the connection test.
    Serve(Option<usize>),
    Refuse(String),
}

impl Folder {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("folder state is never poisoned")
    }

    /// Moves what the watch itself refused (unreadable files, the count of
    /// files already present) into the part's list, keeping arrival order.
    fn absorb(&self) {
        let watched = self.watch.take_rejected();
        self.lock().rejected.extend(watched);
    }

    fn judge(&self, shots: &[Shot], offset_s: Option<f64>, taken: f64, exposure: f64) -> Verdict {
        let Some(last) = shots.last() else {
            return Verdict::Serve(None);
        };
        let offset = offset_s.unwrap_or(0.0);
        let half = self.config.tolerance_s + exposure;
        let matched = shots
            .iter()
            .rposition(|shot| (taken - (shot.at + offset)).abs() <= half);
        match matched {
            None => {
                let hint = if offset_s.is_none() {
                    "; the clock offset is not measured; run the connection test"
                } else {
                    ""
                };
                let (taken, expected) = clocks(taken, last.at + offset);
                Verdict::Refuse(format!(
                    "captured at {taken}, outside {expected} ± {half:.3} s{hint}"
                ))
            }
            Some(i) if shots[i].served => Verdict::Refuse(format!(
                "duplicate of the shot fired at {}",
                clocks(shots[i].at, taken).0
            )),
            Some(i) if i + 1 != shots.len() => Verdict::Refuse(format!(
                "late for the shot fired at {}",
                clocks(shots[i].at, taken).0
            )),
            Some(i) => Verdict::Serve(Some(i)),
        }
    }

    /// With time matching off: the earliest of the files that are there
    /// together, handed on whatever its time says.
    fn next_in_order(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let mut found = Vec::new();
        if self.lock().pending.is_empty() {
            found.push(self.watch.next_frame(timeout)?);
        }
        while let Ok(frame) = self.watch.next_frame(Duration::ZERO) {
            found.push(frame);
        }
        self.absorb();
        let mut state = self.lock();
        state.pending.extend(
            found
                .into_iter()
                .map(|frame| (ordering_time(&frame.path), frame.path)),
        );
        let first = (0..state.pending.len())
            .min_by(|&a, &b| {
                state.pending[a]
                    .partial_cmp(&state.pending[b])
                    .expect("finite times")
            })
            .expect("a frame was found or already pending");
        let (_, path) = state.pending.remove(first);
        drop(state);
        Ok(Frame {
            path: self.deliver(&path)?,
            captured_at: None,
        })
    }

    /// Copies `from` into the session folder through a `.partial` name.
    fn deliver(&self, from: &Path) -> Result<PathBuf, CaptureError> {
        let name = from.file_name().expect("a watched path names a file");
        let fail = |e: std::io::Error| {
            CaptureError::new(
                ErrorKind::FrameNotStored,
                format!("{}: {e}", from.display()),
            )
        };
        fs::create_dir_all(&self.out_dir).map_err(fail)?;
        let to = free_name(&self.out_dir, name);
        let mut partial = to.clone().into_os_string();
        partial.push(".partial");
        let partial = PathBuf::from(partial);
        let copied = fs::copy(from, &partial).and_then(|_| fs::rename(&partial, &to));
        if let Err(e) = copied {
            let _ = fs::remove_file(&partial);
            return Err(fail(e));
        }
        Ok(to)
    }
}

impl FrameSource for Folder {
    fn capabilities(&self) -> FrameSourceCapabilities {
        FrameSourceCapabilities {
            reports_capture_time: self.config.match_by_time,
            can_request_capture: false,
        }
    }

    fn start(&self) -> Result<(), CaptureError> {
        {
            // Shots and waiting files belong to the session before this one.
            let mut state = self.lock();
            state.shots.clear();
            state.pending.clear();
        }
        self.watch.start()
    }

    fn stop(&self) -> Result<(), CaptureError> {
        self.watch.stop()
    }

    /// Only matching by time keeps a late file from the next shot.
    fn ties_frames_to_shots(&self) -> bool {
        self.config.match_by_time
    }

    fn fired(&self, at: SystemTime) {
        self.lock().shots.push(Shot {
            at: epoch_seconds(at),
            served: false,
        });
    }

    fn set_clock_offset(&self, seconds: f64) {
        self.lock().clock_offset_s = Some(seconds);
    }

    fn untimed_frame_note(&self) -> Option<&'static str> {
        (!self.config.match_by_time)
            .then_some("no capture time was reported, so no clock offset is measured")
    }

    fn take_rejected(&self) -> Vec<Rejected> {
        self.absorb();
        std::mem::take(&mut self.lock().rejected)
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        if !self.config.match_by_time {
            return self.next_in_order(timeout);
        }
        let deadline = Instant::now() + timeout;
        let mut refused: Vec<String> = Vec::new();
        loop {
            self.absorb();
            let left = deadline.saturating_duration_since(Instant::now());
            let frame = match self.watch.next_frame(left) {
                Ok(frame) => frame,
                Err(e) if e.kind == ErrorKind::NoFrameArrived => {
                    self.absorb();
                    let detail = if refused.is_empty() {
                        format!("no frame within {timeout:?}")
                    } else {
                        format!(
                            "no matching file within {timeout:?}; refused meanwhile: {}",
                            refused.join("; ")
                        )
                    };
                    return Err(CaptureError::new(ErrorKind::NoFrameArrived, detail));
                }
                Err(e) => return Err(e),
            };
            let verdict = match capture_time(&frame.path) {
                None => Verdict::Refuse(
                    "no capture time: the file has no readable DateTimeOriginal".to_string(),
                ),
                Some((taken, exposure)) => {
                    let (shots, offset) = {
                        let state = self.lock();
                        (state.shots.clone(), state.clock_offset_s)
                    };
                    match self.judge(&shots, offset, taken, exposure) {
                        Verdict::Serve(shot) => {
                            let path = self.deliver(&frame.path)?;
                            if let Some(i) = shot {
                                self.lock().shots[i].served = true;
                            }
                            return Ok(Frame {
                                path,
                                captured_at: Some(
                                    UNIX_EPOCH + Duration::from_secs_f64(taken.max(0.0)),
                                ),
                            });
                        }
                        refusal => refusal,
                    }
                }
            };
            if let Verdict::Refuse(reason) = verdict {
                refused.push(format!(
                    "{} ({reason})",
                    frame.path.file_name().unwrap_or_default().to_string_lossy()
                ));
                self.lock().rejected.push(Rejected {
                    path: frame.path,
                    reason,
                });
            }
        }
    }
}

/// When the file was taken, for ordering: its capture time, else its modified
/// time, else the start of time.
fn ordering_time(path: &Path) -> f64 {
    capture_time(path).map_or_else(
        || {
            fs::metadata(path)
                .and_then(|m| m.modified())
                .map_or(0.0, epoch_seconds)
        },
        |(taken, _)| taken,
    )
}

fn epoch_seconds(at: SystemTime) -> f64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs_f64(),
        Err(before) => -before.duration().as_secs_f64(),
    }
}

/// `HH:MM:SS.mmm` of two instants for a reason the user reads, each led by its
/// `YYYY-MM-DD` when they fall on different days.
fn clocks(first: f64, second: f64) -> (String, String) {
    const DAY_MS: i64 = 86_400_000;
    let [first, second] = [first, second].map(|s| (s * 1000.0).round() as i64);
    let dated = first.div_euclid(DAY_MS) != second.div_euclid(DAY_MS);
    let text = |ms: i64| match jiff::Timestamp::from_millisecond(ms) {
        Ok(at) if dated => at.strftime("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        // The time of day alone: undated, or past the calendar's range.
        _ => jiff::Timestamp::from_millisecond(ms.rem_euclid(DAY_MS))
            .expect("a time of day is within the calendar's range")
            .strftime("%H:%M:%S%.3f")
            .to_string(),
    };
    (text(first), text(second))
}

/// The file's capture time in seconds (the camera's wall clock read as UTC,
/// sub-seconds included) and its exposure time in seconds; `None` without a
/// readable DateTimeOriginal.
fn capture_time(path: &Path) -> Option<(f64, f64)> {
    let metadata = read_source_metadata(path);
    let find = |tag: u16| {
        metadata
            .exif
            .iter()
            .chain(&metadata.ifd0)
            .find(|entry| entry.tag == tag)
    };
    let ascii = |tag: u16| -> Option<&str> {
        let entry = find(tag)?;
        std::str::from_utf8(entry.value.split(|&b| b == 0).next()?).ok()
    };
    let whole = parse_exif_datetime(ascii(TAG_DATE_TIME_ORIGINAL)?)?.epoch_seconds as f64;
    let fraction = ascii(TAG_SUB_SEC_TIME_ORIGINAL)
        .map(str::trim)
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|digits| format!("0.{digits}").parse::<f64>().ok())
        .unwrap_or(0.0);
    let exposure = find(TAG_EXPOSURE_TIME)
        .filter(|entry| entry.value.len() >= 8)
        .map(|entry| {
            let word = |at: usize| {
                f64::from(u32::from_le_bytes(
                    entry.value[at..at + 4].try_into().expect("four bytes"),
                ))
            };
            (word(0), word(4))
        })
        .filter(|(_, d)| *d > 0.0)
        .map_or(0.0, |(n, d)| n / d);
    Some((whole + fraction, exposure))
}

#[cfg(test)]
mod tests {
    use super::clocks;

    #[test]
    fn clocks_lead_with_the_date_only_when_the_days_differ() {
        for (first, second, expected) in [
            (0.0, 0.0, ("00:00:00.000", "00:00:00.000")),
            (3_723.004, 86_399.999, ("01:02:03.004", "23:59:59.999")),
            (
                -0.0015,
                0.0,
                ("1969-12-31 23:59:59.998", "1970-01-01 00:00:00.000"),
            ),
            (
                86_399.999_6,
                0.0,
                ("1970-01-02 00:00:00.000", "1970-01-01 00:00:00.000"),
            ),
            (
                1_700_000_000.25,
                1_700_086_400.5,
                ("2023-11-14 22:13:20.250", "2023-11-15 22:13:20.500"),
            ),
            // Past the calendar's range only the time of day is left.
            (1e15, 0.0, ("01:46:40.000", "1970-01-01 00:00:00.000")),
            (-1e15, 0.0, ("22:13:20.000", "1970-01-01 00:00:00.000")),
        ] {
            let (a, b) = clocks(first, second);
            assert_eq!((a.as_str(), b.as_str()), expected, "{first} {second}");
        }
    }
}

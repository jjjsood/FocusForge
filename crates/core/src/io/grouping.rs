// SPDX-License-Identifier: GPL-3.0-only

//! Grouping a directory of frames into stacks -- **proposed**, never
//! decided silently.
//!
//! Two signals and one precedence rule:
//!
//! 1. **Directory structure partitions first.** Every frame-bearing
//!    directory under the root is its own partition. A hand-sorted tree is
//!    therefore never re-joined, and never re-cut across directories.
//! 2. **Capture signals only subdivide within one directory.** Timed frames
//!    sort into capture order and each adjacent pair is judged by sequence
//!    marks, device, exposure, focus reset, file number, rhythm and
//!    [`GROUP_GAP`], in turn. Every cut is a [`Boundary`] with its reason.
//!
//! The two signals cannot contradict each other by construction rather than
//! by a tie-break.
//!
//! In-camera composites and one-frame cuts group apart, per directory and
//! format. [`Confidence`]: shot numbers 1 to N are `Confident`; a skipped
//! number, or untimed frames beside timed ones, are `Unsure`.
//!
//! Nothing here reads a pixel: the rule reads directory entries and TIFF
//! header tags only. Pixel-content grouping -- sharpness or similarity
//! clustering -- is excluded.
//!
//! [`propose`] is a plain library function over `std` types, with no CLI
//! type in its signature: a GUI "add project" flow consumes this same
//! rule on the same directories rather than inventing a second one.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::error::TiffError;
use super::frame_set::format_name;
use super::{BodyId, CaptureInfo, SequenceKind, SequenceMark, all_frame_paths, capture_info};
use crate::project::capture_log;

/// The longest pause one stack spans: frames further apart than this are cut
/// whatever their pace, unless the camera marks them as one sequence.
///
/// Within the 61-frame reference stack 58 of the 60 inter-frame gaps are 0 s
/// and the largest is 1 s.
///
/// It gets no flag. `--groups` is the override; a second knob for the same
/// fact would only duplicate it.
pub const GROUP_GAP: Duration = Duration::from_secs(60);

/// How deep the walk descends before giving up. Insurance against a symlink
/// cycle, not a real limit: no plausible frame tree is 32 levels deep.
const MAX_DEPTH: usize = 32;

/// Which signal produced a group -- reported, so the user can account for
/// every boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSignal {
    /// The directory it sits in, alone: no frame in it carries a usable
    /// capture time.
    Directory,
    /// A neighbour rule cut this group out of its directory's frames.
    CaptureTime,
    /// Both signals agree: the directory holds exactly one timed stack.
    Both,
    /// Frames with no readable capture time among timed siblings. They form
    /// their own group and never join a timed one, as with a result file
    /// sitting beside its own sources.
    Untimed,
    /// A RAW partition with no readable capture time.
    RawDirectory,
    /// A RAW partition cut by the neighbour rules.
    RawCaptureTime,
    /// A RAW partition with one timed stack.
    RawBoth,
    /// Untimed RAW frames beside timed RAW frames.
    RawUntimed,
    /// A JPEG partition with no readable capture time.
    JpegDirectory,
    /// A JPEG partition cut by the neighbour rules.
    JpegCaptureTime,
    /// A JPEG partition with one timed stack.
    JpegBoth,
    /// Untimed JPEG frames beside timed JPEG frames.
    JpegUntimed,
    /// A TIFF partition with no readable capture time.
    TiffDirectory,
    /// A TIFF partition cut by the neighbour rules.
    TiffCaptureTime,
    /// A TIFF partition with one timed stack.
    TiffBoth,
    /// Untimed TIFF frames beside timed TIFF frames.
    TiffUntimed,
    /// A capture log beside the frames covers every one of them: the folder
    /// is one group in rail order, however far apart the capture times are.
    CaptureLog,
    /// The frames the camera combined from several shots.
    CameraComposite,
    /// The frames the neighbour rules each left on their own.
    Singles,
    /// A group a grouping file changed from what was proposed.
    GroupsFile,
}

impl GroupSignal {
    /// The word the printed proposal uses.
    pub fn label(self) -> &'static str {
        match self {
            GroupSignal::Directory => "directory",
            GroupSignal::CaptureTime => "capture-time",
            GroupSignal::Both => "directory+capture-time",
            GroupSignal::Untimed => "untimed",
            GroupSignal::RawDirectory => "raw/directory",
            GroupSignal::RawCaptureTime => "raw/capture-time",
            GroupSignal::RawBoth => "raw/directory+capture-time",
            GroupSignal::RawUntimed => "raw/untimed",
            GroupSignal::JpegDirectory => "jpeg/directory",
            GroupSignal::JpegCaptureTime => "jpeg/capture-time",
            GroupSignal::JpegBoth => "jpeg/directory+capture-time",
            GroupSignal::JpegUntimed => "jpeg/untimed",
            GroupSignal::TiffDirectory => "tiff/directory",
            GroupSignal::TiffCaptureTime => "tiff/capture-time",
            GroupSignal::TiffBoth => "tiff/directory+capture-time",
            GroupSignal::TiffUntimed => "tiff/untimed",
            GroupSignal::CaptureLog => "capture-log",
            GroupSignal::CameraComposite => "composite",
            GroupSignal::Singles => "singles",
            GroupSignal::GroupsFile => "groups-file",
        }
    }

    /// `kind` is a [`format_name`].
    fn with_format(self, kind: &str) -> Self {
        match (kind, self) {
            ("RAW", Self::Directory) => Self::RawDirectory,
            ("RAW", Self::CaptureTime) => Self::RawCaptureTime,
            ("RAW", Self::Both) => Self::RawBoth,
            ("RAW", Self::Untimed) => Self::RawUntimed,
            ("JPEG", Self::Directory) => Self::JpegDirectory,
            ("JPEG", Self::CaptureTime) => Self::JpegCaptureTime,
            ("JPEG", Self::Both) => Self::JpegBoth,
            ("JPEG", Self::Untimed) => Self::JpegUntimed,
            ("TIFF", Self::Directory) => Self::TiffDirectory,
            ("TIFF", Self::CaptureTime) => Self::TiffCaptureTime,
            ("TIFF", Self::Both) => Self::TiffBoth,
            ("TIFF", Self::Untimed) => Self::TiffUntimed,
            (_, signal) => signal,
        }
    }
}

/// One frame's `DateTimeOriginal`, as seconds and as the text it was read
/// from.
///
/// `text` is kept verbatim because the printed proposal shows the boundary
/// times, and a re-rendered timestamp would be a second spelling of the same
/// fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTime {
    pub epoch_seconds: i64,
    pub text: String,
    /// Milliseconds past `epoch_seconds`, from `SubSecTimeOriginal`.
    pub sub_millis: Option<u16>,
}

/// How sure the proposal is that a group is one stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// A complete camera sequence, an in-camera composite, a capture log or
    /// the user's own choice.
    Confident,
    Likely,
    /// A shot is missing from the sequence, or the frames carry no capture
    /// time where their neighbours do.
    Unsure,
}

impl Confidence {
    /// The level as one lowercase word.
    pub fn label(self) -> &'static str {
        match self {
            Confidence::Confident => "confident",
            Confidence::Likely => "likely",
            Confidence::Unsure => "unsure",
        }
    }
}

/// The camera sequence a group's frames belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupSequence {
    pub kind: SequenceKind,
    /// The lowest shot number in the group; `None` when the camera records
    /// none.
    pub first: Option<u32>,
    /// The highest shot number in the group.
    pub last: Option<u32>,
    /// How many shots the sequence has, where the camera records it.
    pub total: Option<u32>,
}

/// One proposed stack.
#[derive(Debug, Clone)]
pub struct Group {
    /// Readable, derived, and unique across the proposal -- a group without
    /// a name cannot have an output path.
    pub name: String,
    /// The directory its frames were enumerated from.
    pub dir: PathBuf,
    /// In rail order when a capture log covers every frame, in capture order
    /// for a timed stack or singles, else bytewise by file name.
    pub frames: Vec<PathBuf>,
    pub signal: GroupSignal,
    pub first_time: Option<CaptureTime>,
    pub last_time: Option<CaptureTime>,
    pub confidence: Confidence,
    /// `None` unless the frames the camera marked share one sequence kind.
    pub sequence: Option<GroupSequence>,
}

impl Group {
    /// The kind of capture the group holds.
    pub fn kind_label(&self) -> &'static str {
        match (self.signal, self.sequence) {
            (GroupSignal::CameraComposite, _) => "in-camera stacked",
            (GroupSignal::Singles, _) => "singles",
            (_, Some(sequence)) => sequence.kind.label(),
            (_, None) => "manual",
        }
    }

    /// [`Self::kind_label`], with the shot numbers of a camera sequence where
    /// the camera records them.
    pub fn badge(&self) -> String {
        let kind = self.kind_label();
        let shots = match self.signal {
            GroupSignal::CameraComposite | GroupSignal::Singles => None,
            _ => self.sequence.and_then(|s| s.first.zip(s.last)),
        };
        match shots {
            Some((first, last)) => format!("{kind} {first}-{last}"),
            None => kind.to_string(),
        }
    }
}

impl CaptureInfo {
    /// An exposure time as cameras write it: `1/250 s`, `0.4 s`, `30 s`.
    pub fn shutter_text(seconds: f32) -> String {
        let denominator = seconds.recip();
        if seconds > 0.0
            && seconds <= 0.5
            && (denominator - denominator.round()).abs() < 0.01 * denominator
        {
            format!("1/{} s", denominator.round())
        } else {
            format!("{} s", (seconds * 10.0).round() / 10.0)
        }
    }

    /// A focus distance: `0.42 m`, or `inf`.
    pub fn focus_text(metres: f32) -> String {
        if metres.is_infinite() {
            "inf".to_string()
        } else {
            format!("{metres:.2} m")
        }
    }
}

/// A cut between two frames of one directory, and the rule that made it.
#[derive(Debug, Clone, PartialEq)]
pub struct Boundary {
    /// The last frame ahead of the cut.
    pub after: PathBuf,
    /// The first frame behind the cut.
    pub next: PathBuf,
    pub reason: SplitReason,
}

/// The rule that separates two neighbouring frames and the values that fired
/// it: `before` from the frame ahead of the cut, `after` from the one behind.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitReason {
    /// The camera started another sequence. `before` is `None` when the frame
    /// ahead belongs to none.
    CameraSequence {
        before: Option<SequenceMark>,
        after: SequenceMark,
    },
    /// Another body, lens or focal length.
    Device(DeviceChange),
    /// Another aperture, or ISO or exposure time more than 1 EV apart.
    Exposure(ExposureChange),
    /// The focus distance jumped back against the stack's direction.
    FocusReset { before_m: f32, after_m: f32 },
    /// The camera's file numbering is not consecutive.
    FileNumber { before: u32, after: u32 },
    /// A pause far longer than the pace of the frames around it.
    Rhythm { gap: Duration, pace: Duration },
    /// A pause longer than [`GROUP_GAP`].
    Cap { gap: Duration },
}

/// The rule and the values that fired it, as one line of English.
impl fmt::Display for SplitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitReason::CameraSequence { before, after } => {
                let kind = after.kind.label();
                match before {
                    Some(before) if before.kind != after.kind => {
                        write!(f, "{} -> {kind}", before.kind.label())
                    }
                    _ => match after.index {
                        Some(shot) => write!(f, "new {kind} (shot {shot})"),
                        None => write!(f, "new {kind}"),
                    },
                }
            }
            SplitReason::Device(DeviceChange::Body { before, after }) => {
                // Many models repeat the make.
                let name = |body: &BodyId| {
                    if body.model.starts_with(&body.make) {
                        body.model.clone()
                    } else {
                        format!("{} {}", body.make, body.model).trim().to_string()
                    }
                };
                let (mut a, mut b) = (name(before), name(after));
                // Two bodies of one model differ only by serial number.
                if a == b {
                    for (text, body) in [(&mut a, before), (&mut b, after)] {
                        if let Some(serial) = &body.serial {
                            *text = format!("{text} #{serial}");
                        }
                    }
                }
                write!(f, "body {a} -> {b}")
            }
            SplitReason::Device(DeviceChange::Lens { before, after }) => {
                write!(f, "lens {before} -> {after}")
            }
            SplitReason::Device(DeviceChange::FocalLength {
                before_mm,
                after_mm,
            }) => write!(f, "focal length {before_mm} mm -> {after_mm} mm"),
            SplitReason::Exposure(ExposureChange::Aperture { before, after }) => {
                write!(f, "aperture f/{before} -> f/{after}")
            }
            SplitReason::Exposure(ExposureChange::Iso { before, after }) => {
                write!(f, "ISO {before} -> {after}")
            }
            SplitReason::Exposure(ExposureChange::ExposureTime { before_s, after_s }) => write!(
                f,
                "shutter {} -> {}",
                CaptureInfo::shutter_text(*before_s),
                CaptureInfo::shutter_text(*after_s)
            ),
            SplitReason::FocusReset { before_m, after_m } => write!(
                f,
                "focus {} -> {} (reset)",
                CaptureInfo::focus_text(*before_m),
                CaptureInfo::focus_text(*after_m)
            ),
            SplitReason::FileNumber { before, after } => {
                write!(f, "file number {before:04} -> {after:04}")
            }
            SplitReason::Rhythm { gap, pace } => write!(
                f,
                "{:.1} s pause after {:.2} s pace",
                gap.as_secs_f64(),
                pace.as_secs_f64()
            ),
            SplitReason::Cap { gap } => write!(
                f,
                "over {} s ({} s pause)",
                GROUP_GAP.as_secs(),
                gap.as_millis().div_ceil(1_000)
            ),
        }
    }
}

/// What differs about the camera across a [`SplitReason::Device`] cut.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceChange {
    Body { before: BodyId, after: BodyId },
    Lens { before: String, after: String },
    FocalLength { before_mm: f32, after_mm: f32 },
}

/// What differs about the exposure across a [`SplitReason::Exposure`] cut.
#[derive(Debug, Clone, PartialEq)]
pub enum ExposureChange {
    Aperture { before: f32, after: f32 },
    Iso { before: u32, after: u32 },
    ExposureTime { before_s: f32, after_s: f32 },
}

/// What [`propose`] proposes: an ordered list of named groups plus the cuts
/// between them.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub root: PathBuf,
    pub groups: Vec<Group>,
    pub gap: Duration,
    /// `true` when at least one frame carried a readable capture time. When
    /// `false` the whole proposal rests on directory structure alone, and
    /// the printed proposal says so rather than leaving the reader to infer
    /// it from the absence of times.
    pub time_signal_available: bool,
    /// Every subdirectory the walk descended into but read no frames from --
    /// a thumbnails or export subdirectory, or one past the walk's own depth
    /// limit.
    /// Reported rather than swallowed, so the CLI and a GUI entry path never
    /// disagree about the same run.
    pub skipped: Vec<PathBuf>,
    /// Every frame the walk read a capture time from, `None` for an untimed
    /// one, so a caller can show per-frame times without reading a header
    /// again.
    pub capture_times: HashMap<PathBuf, Option<CaptureTime>>,
    /// Every cut the neighbour rules made, in proposal order.
    pub boundaries: Vec<Boundary>,
    /// The capture signals of every proposed frame, without the MakerNote
    /// bytes, so a caller never reads a header again.
    pub infos: HashMap<PathBuf, CaptureInfo>,
}

/// Propose a grouping of every frame under `root`.
///
/// Header tags and directory entries only -- never a tile, never a pixel.
///
/// Walks depth-first, calling [`all_frame_paths`] at each directory: its
/// `NoFrames` is the **negative answer** ("no stack here"), so a thumbnails
/// or export subdirectory is skipped rather than aborting the walk. Any
/// other [`TiffError`] does abort. `all_frame_paths` also redirects a directory
/// holding a `frames/` subdirectory to that subdirectory, so the committed
/// fixture layout proposes one group for `fixtures/mantis-512`, not two.
///
/// Within one directory, timed frames are ordered by
/// `(second, sub-millisecond, file number, file name)`, and each group keeps
/// that order, so a file counter rolling over from 9999 to 0001 stays in
/// shooting order.
///
/// A frame whose capture time is absent, unparseable or whose header cannot
/// be read at all is **untimed**: it groups by directory instead, and says
/// so through [`GroupSignal`]. A `root` with no frame-bearing directory
/// anywhere below it is `Err(TiffError::NoFrames)`, the same refusal a plain
/// single-stack run over an empty directory already produces.
pub fn propose(root: &Path) -> Result<Proposal, TiffError> {
    propose_with_progress(root, |_, _| {})
}

/// [`propose`], reporting through `progress(frames_read, frame_total)` on
/// every capture-time read -- what a large stack's caller drives a loading
/// indicator from. `frame_total` is known once the directory walk itself
/// finishes, before the first report; `propose` delegates here with a no-op
/// observer, so it keeps its own signature and cost.
pub fn propose_with_progress(
    root: &Path,
    mut progress: impl FnMut(usize, usize),
) -> Result<Proposal, TiffError> {
    let mut dirs = Vec::new();
    let mut skipped = Vec::new();
    collect_frame_dirs(root, 0, &mut dirs, &mut skipped)?;

    let frame_total: usize = dirs.iter().map(|(_, frames)| frames.len()).sum();
    let mut frames_read = 0usize;

    let mut groups = Vec::new();
    let mut time_signal_available = false;
    let mut capture_times = HashMap::new();
    let mut boundaries = Vec::new();
    let mut infos = HashMap::new();
    for (dir, frames) in dirs {
        let partitions: Vec<(&str, Vec<PathBuf>)> = ["RAW", "JPEG", "TIFF"]
            .into_iter()
            .map(|kind| {
                let of_kind = frames.iter().filter(|path| format_name(path) == kind);
                (kind, of_kind.cloned().collect::<Vec<_>>())
            })
            .filter(|(_, frames)| !frames.is_empty())
            .collect();
        let mixed = partitions.len() > 1;
        for (kind, frames) in partitions {
            let read: Vec<CaptureInfo> = frames
                .iter()
                .map(|p| {
                    let mut info = capture_info(p);
                    info.maker_note = None;
                    frames_read += 1;
                    progress(frames_read, frame_total);
                    info
                })
                .collect();
            let timed: Vec<Option<CaptureTime>> =
                read.iter().map(|info| info.time.clone()).collect();
            if timed.iter().any(Option::is_some) {
                time_signal_available = true;
            }
            capture_times.extend(frames.iter().cloned().zip(timed.iter().cloned()));
            infos.extend(frames.iter().cloned().zip(read.iter().cloned()));
            if let Some(ordered) = capture_log::rail_order(&frames) {
                let (first_time, last_time) = time_span(read.iter());
                groups.push(Group {
                    name: String::new(),
                    dir: dir.clone(),
                    frames: ordered,
                    signal: GroupSignal::CaptureLog,
                    first_time,
                    last_time,
                    confidence: Confidence::Confident,
                    sequence: None,
                });
                continue;
            }
            let (mut partition_groups, cuts) = group_one_directory(&dir, &frames, &read);
            boundaries.extend(cuts);
            if mixed {
                for group in &mut partition_groups {
                    group.signal = group.signal.with_format(kind);
                }
            }
            groups.extend(partition_groups);
        }
    }

    if groups.is_empty() {
        return Err(TiffError::NoFrames {
            path: root.to_path_buf(),
        });
    }

    assign_names(&mut groups);

    Ok(Proposal {
        root: root.to_path_buf(),
        groups,
        gap: GROUP_GAP,
        time_signal_available,
        skipped,
        capture_times,
        boundaries,
        infos,
    })
}

/// One named group over exactly the frames given -- no directory scan, no
/// capture-time signal, `signal: GroupSignal::Directory` and no times
/// either way. The GUI's "Open as one" answer and a multi-file drop both
/// build a group this way rather than assembling one by hand: a `Group`
/// built outside `core` would be grouping vocabulary the CLI has no
/// counterpart for.
pub fn one_group(dir: &Path, frames: Vec<PathBuf>) -> Group {
    let mut group = Group {
        name: String::new(),
        dir: dir.to_path_buf(),
        frames,
        signal: GroupSignal::Directory,
        first_time: None,
        last_time: None,
        confidence: Confidence::Confident,
        sequence: None,
    };
    assign_names(std::slice::from_mut(&mut group));
    group
}

/// Depth-first, bytewise by directory name, so a proposal is deterministic.
/// A directory that `all_frame_paths` resolved through its own `frames/`
/// subdirectory does not also get that subdirectory walked -- otherwise the
/// fixture layout would propose the same frames twice. `skipped` collects
/// every directory the walk gave up on silently: a `NoFrames` directory, or
/// one past [`MAX_DEPTH`].
fn collect_frame_dirs(
    dir: &Path,
    depth: usize,
    out: &mut Vec<(PathBuf, Vec<PathBuf>)>,
    skipped: &mut Vec<PathBuf>,
) -> Result<(), TiffError> {
    if depth > MAX_DEPTH {
        skipped.push(dir.to_path_buf());
        return Ok(());
    }

    match all_frame_paths(dir) {
        Ok(frames) => {
            let self_contained = dir.join("frames").is_dir();
            out.push((dir.to_path_buf(), frames));
            // A directory holding a `frames/` subdirectory **is** one stack
            // -- that is what `all_frame_paths` means by redirecting into it --
            // so its other subdirectories are that stack's own baggage
            // (`golden/`, `export/`), never further stacks. Walking them
            // would propose `fixtures/mantis-512/golden` as a second group
            // and break the single-stack equivalence property outright.
            if self_contained {
                return Ok(());
            }
        }
        // "Not a stack here", not a failure: the walk continues. Reported
        // only past the root (`depth > 0`) -- the root itself is routinely
        // a pure container of frame-bearing subdirectories (the very shape
        // the ambiguous-folder question exists for), and flagging *it* as
        // "skipped" on every such folder would make the notice fire on the
        // ordinary case rather than the exceptional one.
        Err(TiffError::NoFrames { .. }) => {
            if depth > 0 {
                skipped.push(dir.to_path_buf());
            }
        }
        Err(err) => return Err(err),
    }

    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        // A directory that cannot be listed at the top level is a real
        // failure; deeper down it was already listed to be found.
        Err(source) => {
            return Err(TiffError::Io {
                path: dir.to_path_buf(),
                source,
            });
        }
    };
    let mut subdirs: Vec<PathBuf> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    for subdir in subdirs {
        collect_frame_dirs(&subdir, depth + 1, out, skipped)?;
    }
    Ok(())
}

/// Header-only read of one frame's capture time. A frame whose header will
/// not parse at all is untimed rather than fatal: grouping is not the
/// validator, and the run over that group reports the real error when it
/// opens the stack.
pub fn capture_time(path: &Path) -> Option<CaptureTime> {
    capture_info(path).time
}

/// `SubSecTimeOriginal`, the decimal fraction of a second, as milliseconds:
/// its first three digits. `None` for anything but digits and trailing spaces.
pub(crate) fn parse_sub_seconds(text: &str) -> Option<u16> {
    let digits = text.trim_end_matches(' ');
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    format!("{digits:0<3}")[..3].parse().ok()
}

/// Strict `"YYYY:MM:DD HH:MM:SS"` -- the 19-byte EXIF form -- to seconds since
/// the Unix epoch, `None` on any deviation.
///
/// No date crate: the only operation the rule needs is a difference in
/// seconds, and `None` is already a first-class outcome. Timestamps are compared as
/// naive local time; `OffsetTimeOriginal` (36880) is ignored because a
/// constant offset cancels inside a difference.
pub fn parse_exif_datetime(text: &str) -> Option<CaptureTime> {
    let bytes = text.as_bytes();
    if bytes.len() != 19 {
        return None;
    }
    for (i, b) in bytes.iter().enumerate() {
        let ok = match i {
            4 | 7 => *b == b':',
            10 => *b == b' ',
            13 | 16 => *b == b':',
            _ => b.is_ascii_digit(),
        };
        if !ok {
            return None;
        }
    }
    let num = |from: usize, to: usize| -> i64 { text[from..to].parse::<i64>().unwrap_or(0) };
    let (year, month, day) = (num(0, 4), num(5, 7), num(8, 10));
    let (hour, minute, second) = (num(11, 13), num(14, 16), num(17, 19));
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(CaptureTime {
        epoch_seconds: days * 86_400 + hour * 3_600 + minute * 60 + second,
        text: text.to_string(),
        sub_millis: None,
    })
}

/// Days since 1970-01-01 for a proleptic Gregorian date -- Howard Hinnant's
/// `days_from_civil`, the standard branch-free form.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// One directory's frames of one format: the stacks the neighbour rules cut,
/// then the composites, the singles and the untimed frames; with it the cuts.
/// Names are left empty here and assigned across the whole proposal by
/// [`assign_names`], which is the only place that can see a collision.
fn group_one_directory(
    dir: &Path,
    frames: &[PathBuf],
    infos: &[CaptureInfo],
) -> (Vec<Group>, Vec<Boundary>) {
    // Composites leave ahead of the neighbour rules, which therefore never see
    // them.
    let (composites, rest): (Members, Members) = frames
        .iter()
        .zip(infos)
        .partition(|(_, info)| info.composite);
    let (timed, mut untimed): (Members, Members) =
        rest.into_iter().partition(|(_, info)| info.time.is_some());

    let group = |members: &[Member], signal, confidence| {
        let (first_time, last_time) = time_span(members.iter().map(|&(_, info)| info));
        Group {
            name: String::new(),
            dir: dir.to_path_buf(),
            frames: members.iter().map(|&(path, _)| path.clone()).collect(),
            signal,
            first_time,
            last_time,
            confidence,
            sequence: None,
        }
    };

    let mut groups = Vec::new();
    let mut singles = Vec::new();
    let mut boundaries = Vec::new();
    if timed.is_empty() {
        if !untimed.is_empty() {
            let whole = std::mem::take(&mut untimed);
            groups.push(group(&whole, GroupSignal::Directory, Confidence::Likely));
        }
    } else {
        let (chunks, cuts) = split_timed(timed);
        boundaries = cuts;
        let split = chunks.len() > 1;
        // Both signals agree exactly when the directory resolves to one stack:
        // one timed chunk and nothing untimed beside it.
        let signal = if !split && untimed.is_empty() {
            GroupSignal::Both
        } else {
            GroupSignal::CaptureTime
        };
        for chunk in chunks {
            if split && chunk.len() == 1 {
                singles.extend(chunk);
            } else {
                let (sequence, confidence) = camera_record(&chunk);
                groups.push(Group {
                    sequence,
                    ..group(&chunk, signal, confidence)
                });
            }
        }
    }

    for (members, signal, confidence) in [
        (
            composites,
            GroupSignal::CameraComposite,
            Confidence::Confident,
        ),
        (singles, GroupSignal::Singles, Confidence::Likely),
        (untimed, GroupSignal::Untimed, Confidence::Unsure),
    ] {
        if !members.is_empty() {
            groups.push(group(&members, signal, confidence));
        }
    }

    (groups, boundaries)
}

/// The earliest and latest capture time among `infos`.
fn time_span<'a>(
    infos: impl Iterator<Item = &'a CaptureInfo> + Clone,
) -> (Option<CaptureTime>, Option<CaptureTime>) {
    let times = infos.filter_map(|info| info.time.as_ref());
    let order = |time: &&CaptureTime| (time.epoch_seconds, time.sub_millis);
    (
        times.clone().min_by_key(order).cloned(),
        times.max_by_key(order).cloned(),
    )
}

/// The camera sequence of one stack's frames, and how sure its shot numbers
/// make the stack: complete from 1, or a number skipped.
fn camera_record(stack: &[Member]) -> (Option<GroupSequence>, Confidence) {
    let marks: Vec<SequenceMark> = stack.iter().filter_map(|(_, info)| info.sequence).collect();
    let mut shots: Vec<u32> = marks.iter().filter_map(|mark| mark.index).collect();
    shots.sort_unstable();
    let confidence = if shots.windows(2).any(|pair| pair[1] - pair[0] > 1) {
        Confidence::Unsure
    } else if shots.iter().copied().eq(1..=stack.len() as u32) {
        Confidence::Confident
    } else {
        Confidence::Likely
    };
    let sequence = marks
        .first()
        .filter(|first| marks.iter().all(|mark| mark.kind == first.kind))
        .map(|first| GroupSequence {
            kind: first.kind,
            first: shots.first().copied(),
            last: shots.last().copied(),
            total: first.total,
        });
    (sequence, confidence)
}

/// One frame of a partition and what its header says.
type Member<'a> = (&'a PathBuf, &'a CaptureInfo);
type Members<'a> = Vec<Member<'a>>;

/// Timed frames of one partition, in capture order, cut into stacks.
type Chunks<'a> = Vec<Members<'a>>;

/// Sorts timed frames into capture order and runs the neighbour rules over
/// every adjacent pair, returning the stacks and one [`Boundary`] per cut.
fn split_timed(mut timed: Members) -> (Chunks, Vec<Boundary>) {
    timed.sort_by_key(|&(path, info)| {
        let time = time_of(info);
        (
            time.epoch_seconds,
            time.sub_millis,
            info.file_number,
            path.file_name(),
        )
    });

    let mut chunks = Vec::new();
    let mut boundaries = Vec::new();
    let mut start = 0;
    for i in 1..timed.len() {
        if let Some(reason) = split_reason(&timed, start, i) {
            boundaries.push(Boundary {
                after: timed[i - 1].0.clone(),
                next: timed[i].0.clone(),
                reason,
            });
            chunks.push(timed[start..i].to_vec());
            start = i;
        }
    }
    chunks.push(timed[start..].to_vec());
    (chunks, boundaries)
}

fn time_of(info: &CaptureInfo) -> &CaptureTime {
    info.time.as_ref().expect("only timed frames are split")
}

/// Whether frame `i` starts a new stack, the running one having begun at
/// `start`. The rules are asked in order and the first answer wins; each
/// abstains when a frame lacks the value it compares.
fn split_reason(timed: &[(&PathBuf, &CaptureInfo)], start: usize, i: usize) -> Option<SplitReason> {
    let (before, after) = (timed[i - 1].1, timed[i].1);
    match camera_sequence(before.sequence, after.sequence) {
        Sequence::Cut(reason) => return Some(reason),
        Sequence::Join => return None,
        Sequence::Abstain => {}
    }
    device_change(before, after)
        .map(SplitReason::Device)
        .or_else(|| exposure_change(before, after).map(SplitReason::Exposure))
        .or_else(|| focus_reset(&timed[start..i], after))
        .or_else(|| file_number_gap(before, after))
        .or_else(|| rhythm_break(timed, start, i))
        .or_else(|| {
            let gap = Duration::from_millis(gap_ms(before, after).0);
            (gap > GROUP_GAP).then_some(SplitReason::Cap { gap })
        })
}

/// What the camera's own sequence marks say about a pair. `Join` is final:
/// no later rule cuts two frames of one sequence.
enum Sequence {
    Cut(SplitReason),
    Join,
    Abstain,
}

fn camera_sequence(before: Option<SequenceMark>, after: Option<SequenceMark>) -> Sequence {
    let Some(after) = after else {
        return Sequence::Abstain;
    };
    let cut = Sequence::Cut(SplitReason::CameraSequence { before, after });
    if after.index == Some(1) || before.is_some_and(|before| before.kind != after.kind) {
        return cut;
    }
    match (before.and_then(|before| before.index), after.index) {
        (Some(before), Some(after)) if after > before => Sequence::Join,
        (Some(_), Some(_)) => cut,
        _ => Sequence::Abstain,
    }
}

fn device_change(before: &CaptureInfo, after: &CaptureInfo) -> Option<DeviceChange> {
    // An empty make or model is one the frame does not name.
    let differ = |a: &str, b: &str| !a.is_empty() && !b.is_empty() && a != b;
    if let (Some(a), Some(b)) = (&before.body, &after.body)
        && (differ(&a.make, &b.make)
            || differ(&a.model, &b.model)
            || a.serial
                .as_ref()
                .zip(b.serial.as_ref())
                .is_some_and(|(a, b)| a != b))
    {
        return Some(DeviceChange::Body {
            before: a.clone(),
            after: b.clone(),
        });
    }
    if let (Some(a), Some(b)) = (&before.lens, &after.lens)
        && a != b
    {
        return Some(DeviceChange::Lens {
            before: a.clone(),
            after: b.clone(),
        });
    }
    let (before_mm, after_mm) = before.focal_length.zip(after.focal_length)?;
    (before_mm != after_mm).then_some(DeviceChange::FocalLength {
        before_mm,
        after_mm,
    })
}

fn exposure_change(before: &CaptureInfo, after: &CaptureInfo) -> Option<ExposureChange> {
    // The margin keeps a ratio of exactly 2 from rounding above it. Zero is
    // no reading.
    let over_one_ev = |a: f64, b: f64| a.min(b) > 0.0 && a.max(b) > a.min(b) * 2.0001;
    if let Some((before, after)) = before.f_number.zip(after.f_number)
        && before != after
    {
        return Some(ExposureChange::Aperture { before, after });
    }
    if let Some((before, after)) = before.iso.zip(after.iso)
        && over_one_ev(before.into(), after.into())
    {
        return Some(ExposureChange::Iso { before, after });
    }
    let (before_s, after_s) = before.exposure_s.zip(after.exposure_s)?;
    over_one_ev(before_s.into(), after_s.into())
        .then_some(ExposureChange::ExposureTime { before_s, after_s })
}

/// A focus step opposite to the direction the running stack has taken. Equal
/// readings neither set nor break the direction.
fn focus_reset(stack: &[(&PathBuf, &CaptureInfo)], after: &CaptureInfo) -> Option<SplitReason> {
    let step = |a: f32, b: f32| a.partial_cmp(&b).filter(|order| order.is_ne());
    let before_m = stack.last()?.1.focus_distance_m?;
    let after_m = after.focus_distance_m?;
    let next = step(before_m, after_m)?;
    let mut readings = stack.iter().filter_map(|(_, info)| info.focus_distance_m);
    let first = readings.next()?;
    let direction = readings.find_map(|reading| step(first, reading))?;
    (next != direction).then_some(SplitReason::FocusReset { before_m, after_m })
}

/// File numbers are four digits, so 9999 is followed by 0001, or by 0000
/// where they are the tail of a longer counter.
fn file_number_gap(before: &CaptureInfo, after: &CaptureInfo) -> Option<SplitReason> {
    let (before, after) = before.file_number.zip(after.file_number)?;
    let consecutive = after == before || after == before + 1 || (before == 9999 && after <= 1);
    (!consecutive).then_some(SplitReason::FileNumber { before, after })
}

/// Milliseconds between two frames, and the shortest pause rhythm may cut at.
/// Sub-seconds count only when both frames carry them.
fn gap_ms(before: &CaptureInfo, after: &CaptureInfo) -> (u64, u64) {
    let (before, after) = (time_of(before), time_of(after));
    let seconds = (after.epoch_seconds - before.epoch_seconds) * 1_000;
    match (before.sub_millis, after.sub_millis) {
        (Some(a), Some(b)) => (
            (seconds + i64::from(b) - i64::from(a)).unsigned_abs(),
            1_500,
        ),
        _ => (seconds.unsigned_abs(), 3_000),
    }
}

/// A gap above both the floor and eight times the pace: the median of the
/// running stack's last five gaps or, while it holds one frame, of the five
/// that follow the judged one.
fn rhythm_break(timed: &[(&PathBuf, &CaptureInfo)], start: usize, i: usize) -> Option<SplitReason> {
    const PACE_GAPS: usize = 5;
    let around = if i - start > 1 {
        &timed[start.max(i.saturating_sub(PACE_GAPS + 1))..i]
    } else {
        &timed[i..timed.len().min(i + PACE_GAPS + 1)]
    };
    let mut gaps: Vec<u64> = around
        .windows(2)
        .map(|pair| gap_ms(pair[0].1, pair[1].1).0)
        .collect();
    gaps.sort_unstable();
    // Twice the median, so the mean of two middle gaps stays exact.
    let doubled = gaps.get(gaps.len().checked_sub(1)? / 2)? + gaps.get(gaps.len() / 2)?;
    let (gap, floor) = gap_ms(timed[i - 1].1, timed[i].1);
    (2 * gap > (2 * floor).max(8 * doubled)).then_some(SplitReason::Rhythm {
        gap: Duration::from_millis(gap),
        pace: Duration::from_micros(doubled * 500),
    })
}

/// Names every group, then disambiguates, in three ordered rules: a
/// basename range; on collision the directory's basename in front; on a
/// remaining collision a `-2`, `-3` suffix. All three are visible in the
/// printed proposal, so no disambiguation is silent.
fn assign_names(groups: &mut [Group]) {
    for group in groups.iter_mut() {
        group.name = basename_range(&group.frames, &group.dir);
    }

    let colliding: Vec<String> = duplicates(groups);
    for group in groups.iter_mut() {
        if colliding.contains(&group.name) {
            let dir_name = dir_basename(&group.dir);
            if !dir_name.is_empty() && !group.name.starts_with(&format!("{dir_name}-")) {
                group.name = format!("{dir_name}-{}", group.name);
            }
        }
    }

    let colliding: Vec<String> = duplicates(groups);
    let mut seen: Vec<String> = Vec::new();
    for group in groups.iter_mut() {
        if colliding.contains(&group.name) {
            let base = group.name.clone();
            let mut n = 1;
            let mut candidate = base.clone();
            while seen.contains(&candidate) {
                n += 1;
                candidate = format!("{base}-{n}");
            }
            group.name = candidate;
        }
        seen.push(group.name.clone());
    }
}

fn duplicates(groups: &[Group]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, group) in groups.iter().enumerate() {
        if groups
            .iter()
            .enumerate()
            .any(|(j, other)| j != i && other.name == group.name)
            && !out.contains(&group.name)
        {
            out.push(group.name.clone());
        }
    }
    out
}

/// `20260829-IMG_9800` … `20260829-IMG_9860` -> `20260829-IMG_9800-9860`.
/// A one-frame group is its stem. Stems sharing no prefix at all -- the
/// mixed-camera case -- fall back to the directory's own basename, since a
/// name glued from two unrelated strings is worse than no range.
fn basename_range(frames: &[PathBuf], dir: &Path) -> String {
    let stem = |p: &PathBuf| -> String {
        p.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let Some(first) = frames.first().map(&stem) else {
        return dir_basename(dir);
    };
    let last = frames.last().map(&stem).unwrap_or_default();
    if frames.len() == 1 || first == last {
        return first;
    }
    let prefix_len = first
        .bytes()
        .zip(last.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    if prefix_len == 0 {
        return dir_basename(dir);
    }
    // The common prefix must not cut a *number* in half:
    // `20260829-IMG_9800` and `20260829-IMG_9860` share `20260829-IMG_98`,
    // and naming the range `20260829-IMG_9800-60` reads as nonsense. Back
    // the prefix out of the digit run so the range reads
    // `20260829-IMG_9800-9860` instead.
    let bytes = last.as_bytes();
    let mut prefix_len = prefix_len;
    if bytes.get(prefix_len).is_some_and(u8::is_ascii_digit) {
        while prefix_len > 0 && bytes[prefix_len - 1].is_ascii_digit() {
            prefix_len -= 1;
        }
    }
    if prefix_len == 0 {
        return dir_basename(dir);
    }
    // Byte-count prefixes can land inside a multi-byte character; only a
    // char boundary is a legal split.
    let prefix_len = (0..=prefix_len)
        .rev()
        .find(|n| last.is_char_boundary(*n))
        .unwrap_or(0);
    let suffix = &last[prefix_len..];
    if suffix.is_empty() {
        first
    } else {
        format!("{first}-{suffix}")
    }
}

fn dir_basename(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_exact_reference_form() {
        let parsed = parse_exif_datetime("2026:08:29 18:42:41").expect("the reference form parses");
        assert_eq!(parsed.text, "2026:08:29 18:42:41");
        // 2026-08-29 18:42:41 UTC, cross-checked against
        // `date -u -d '2026-08-29 18:42:41' +%s`.
        assert_eq!(parsed.epoch_seconds, 1_788_028_961);
    }

    #[test]
    fn a_one_second_difference_is_one_second() {
        let a = parse_exif_datetime("2026:08:29 18:42:41").unwrap();
        let b = parse_exif_datetime("2026:08:29 18:42:43").unwrap();
        assert_eq!(b.epoch_seconds - a.epoch_seconds, 2);
    }

    #[test]
    fn refuses_a_truncated_or_non_numeric_timestamp() {
        assert_eq!(parse_exif_datetime("2026:08:29 18:42"), None);
        assert_eq!(parse_exif_datetime("2026:08:29 18:42:4"), None);
        assert_eq!(parse_exif_datetime("2026:08:29T18:42:41"), None);
        assert_eq!(parse_exif_datetime("20xx:08:29 18:42:41"), None);
        assert_eq!(parse_exif_datetime(""), None);
        assert_eq!(parse_exif_datetime("2026:13:29 18:42:41"), None);
    }

    use crate::io::SequenceKind::{self, Burst, FocusBracket};

    #[test]
    fn kind_label_is_the_badge_without_shot_numbers() {
        use GroupSignal::*;

        let signals = [
            Directory,
            CaptureTime,
            Both,
            Untimed,
            RawDirectory,
            RawCaptureTime,
            RawBoth,
            RawUntimed,
            TiffDirectory,
            TiffCaptureTime,
            TiffBoth,
            TiffUntimed,
            CaptureLog,
            CameraComposite,
            Singles,
            GroupsFile,
        ];
        let sequences = [
            (None, "manual"),
            (Some(FocusBracket), "focus bracket"),
            (Some(Burst), "burst"),
            (Some(SequenceKind::ProCapture), "Pro Capture"),
            (Some(SequenceKind::ExposureBracket), "exposure bracket"),
        ];
        for signal in signals {
            for (kind, word) in sequences {
                for shots in [None, Some((2, 9))] {
                    let group = Group {
                        name: String::new(),
                        dir: PathBuf::new(),
                        frames: Vec::new(),
                        signal,
                        first_time: None,
                        last_time: None,
                        confidence: Confidence::Likely,
                        sequence: kind.map(|kind| GroupSequence {
                            kind,
                            first: shots.map(|(first, _)| first),
                            last: shots.map(|(_, last)| last),
                            total: None,
                        }),
                    };
                    let (label, numbered) = match signal {
                        CameraComposite => ("in-camera stacked", false),
                        Singles => ("singles", false),
                        _ => (word, kind.is_some() && shots.is_some()),
                    };
                    let case = format!("{signal:?} {kind:?} {shots:?}");
                    assert_eq!(group.kind_label(), label, "{case}");
                    let badge = if numbered {
                        format!("{label} 2-9")
                    } else {
                        label.to_string()
                    };
                    assert_eq!(group.badge(), badge, "{case}");
                }
            }
        }
    }

    #[test]
    fn split_reason_text_names_each_rule_and_both_values() {
        let mark = |kind, index| SequenceMark {
            kind,
            index: Some(index),
            total: None,
        };
        let body = |model: &str, serial: &str| BodyId {
            make: "Acme".to_string(),
            model: model.to_string(),
            serial: Some(serial.to_string()),
        };
        let sequence = |before, after| SplitReason::CameraSequence { before, after };
        let device = SplitReason::Device;
        let exposure = SplitReason::Exposure;
        for (reason, text) in [
            (
                sequence(None, mark(FocusBracket, 1)),
                "new focus bracket (shot 1)",
            ),
            (
                sequence(Some(mark(FocusBracket, 9)), mark(FocusBracket, 4)),
                "new focus bracket (shot 4)",
            ),
            (
                sequence(Some(mark(Burst, 7)), mark(SequenceKind::ProCapture, 1)),
                "burst -> Pro Capture",
            ),
            (
                sequence(
                    Some(mark(SequenceKind::ExposureBracket, 3)),
                    mark(FocusBracket, 1),
                ),
                "exposure bracket -> focus bracket",
            ),
            (
                device(DeviceChange::Body {
                    before: body("One", "11"),
                    after: body("Two", "22"),
                }),
                "body Acme One -> Acme Two",
            ),
            (
                device(DeviceChange::Body {
                    before: body("One", "11"),
                    after: body("One", "22"),
                }),
                "body Acme One #11 -> Acme One #22",
            ),
            (
                device(DeviceChange::Lens {
                    before: "35mm F2".to_string(),
                    after: "105mm F4".to_string(),
                }),
                "lens 35mm F2 -> 105mm F4",
            ),
            (
                device(DeviceChange::FocalLength {
                    before_mm: 12.5,
                    after_mm: 150.0,
                }),
                "focal length 12.5 mm -> 150 mm",
            ),
            (
                exposure(ExposureChange::Aperture {
                    before: 1.8,
                    after: 11.0,
                }),
                "aperture f/1.8 -> f/11",
            ),
            (
                exposure(ExposureChange::Iso {
                    before: 64,
                    after: 1600,
                }),
                "ISO 64 -> 1600",
            ),
            (
                exposure(ExposureChange::ExposureTime {
                    before_s: 1.0 / 3.0,
                    after_s: 1.0 / 2000.0,
                }),
                "shutter 1/3 s -> 1/2000 s",
            ),
            (
                exposure(ExposureChange::ExposureTime {
                    before_s: 0.4,
                    after_s: 2.5,
                }),
                "shutter 0.4 s -> 2.5 s",
            ),
            (
                SplitReason::FocusReset {
                    before_m: f32::INFINITY,
                    after_m: 0.254,
                },
                "focus inf -> 0.25 m (reset)",
            ),
            (
                SplitReason::FileNumber {
                    before: 7,
                    after: 4321,
                },
                "file number 0007 -> 4321",
            ),
            (rhythm(7_500, 250), "7.5 s pause after 0.25 s pace"),
            (
                SplitReason::Cap {
                    gap: Duration::from_secs(95),
                },
                "over 60 s (95 s pause)",
            ),
        ] {
            assert_eq!(reason.to_string(), text, "{reason:?}");
        }
    }

    /// A frame shot `seconds` after the epoch, without sub-seconds.
    fn whole(seconds: i64) -> CaptureInfo {
        CaptureInfo {
            time: Some(CaptureTime {
                epoch_seconds: seconds,
                text: String::new(),
                sub_millis: None,
            }),
            ..CaptureInfo::default()
        }
    }

    /// A frame shot `millis` after the epoch, carrying sub-seconds.
    fn precise(millis: i64) -> CaptureInfo {
        let mut info = whole(millis / 1_000);
        info.time.as_mut().expect("`whole` sets a time").sub_millis = Some((millis % 1_000) as u16);
        info
    }

    fn marked(
        mut info: CaptureInfo,
        kind: SequenceKind,
        index: impl Into<Option<u32>>,
    ) -> CaptureInfo {
        info.sequence = Some(SequenceMark {
            kind,
            index: index.into(),
            total: None,
        });
        info
    }

    fn numbered(mut info: CaptureInfo, number: u32) -> CaptureInfo {
        info.file_number = Some(number);
        info
    }

    /// Every cut over `infos`, as the position of the frame it falls after.
    /// Names ascend with position.
    fn cuts(infos: &[CaptureInfo]) -> Vec<(usize, SplitReason)> {
        let paths: Vec<PathBuf> = (0..infos.len())
            .map(|i| PathBuf::from(format!("{i:03}")))
            .collect();
        let (chunks, boundaries) = split_timed(paths.iter().zip(infos).collect());
        assert_eq!(chunks.len(), boundaries.len() + 1, "one boundary per cut");
        assert_eq!(chunks.concat().len(), infos.len(), "no frame is lost");
        boundaries
            .into_iter()
            .map(|boundary| {
                let after = paths.iter().position(|p| *p == boundary.after);
                (after.expect("a boundary names a frame"), boundary.reason)
            })
            .collect()
    }

    fn rhythm(gap_ms: u64, pace_ms: u64) -> SplitReason {
        SplitReason::Rhythm {
            gap: Duration::from_millis(gap_ms),
            pace: Duration::from_millis(pace_ms),
        }
    }

    #[test]
    fn capture_order_sorts_by_second_sub_ms_file_number_then_name() {
        let frames = [
            ("a", whole(11)),
            ("b", numbered(precise(10_500), 2)),
            ("e", numbered(precise(10_200), 9)),
            ("d", numbered(precise(10_500), 1)),
            ("c", numbered(precise(10_500), 1)),
            ("g", whole(10)),
            ("f", whole(10)),
        ];
        let paths: Vec<PathBuf> = frames.iter().map(|(n, _)| PathBuf::from(n)).collect();
        let infos = frames.iter().map(|(_, info)| info);
        let (chunks, _) = split_timed(paths.iter().zip(infos).collect());
        let order: Vec<&str> = chunks
            .concat()
            .iter()
            .map(|(p, _)| p.to_str().expect("ASCII names"))
            .collect();
        assert_eq!(order, ["f", "g", "e", "c", "d", "b", "a"]);
    }

    #[test]
    fn camera_sequence_cuts_on_restart_and_kind_change() {
        let mark = |kind, index| SequenceMark {
            kind,
            index: Some(index),
            total: None,
        };
        let sequence = |before, after| SplitReason::CameraSequence { before, after };

        // Two brackets within one second: name order keeps the shooting order.
        let brackets: Vec<CaptureInfo> = (1..=15)
            .chain(1..=15)
            .map(|i| marked(whole(100), FocusBracket, i))
            .collect();
        assert_eq!(
            cuts(&brackets),
            [(
                14,
                sequence(Some(mark(FocusBracket, 15)), mark(FocusBracket, 1))
            )]
        );

        let kind = [
            marked(whole(0), Burst, 3),
            marked(whole(1), FocusBracket, 4),
        ];
        assert_eq!(
            cuts(&kind),
            [(0, sequence(Some(mark(Burst, 3)), mark(FocusBracket, 4)))]
        );

        let first_shot = [whole(0), marked(whole(1), FocusBracket, 1)];
        assert_eq!(
            cuts(&first_shot),
            [(0, sequence(None, mark(FocusBracket, 1)))]
        );

        for index in [5, 4] {
            let back = [
                marked(whole(0), FocusBracket, 5),
                marked(whole(1), FocusBracket, index),
            ];
            let expected = sequence(Some(mark(FocusBracket, 5)), mark(FocusBracket, index));
            assert_eq!(cuts(&back), [(0, expected)], "shot {index} after shot 5");
        }

        // A frame without a mark next to a marked one is no change of kind.
        let unmarked = [
            marked(whole(0), FocusBracket, 2),
            whole(1),
            marked(whole(2), FocusBracket, 4),
        ];
        assert_eq!(cuts(&unmarked), []);
    }

    #[test]
    fn a_mark_without_shot_number_never_joins() {
        let run =
            |from: i64, kind| (0..4).map(move |i| marked(precise(from + i * 200), kind, None));
        let same_kind: Vec<_> = run(0, FocusBracket)
            .chain(run(5_600, FocusBracket))
            .collect();
        assert_eq!(cuts(&same_kind), [(3, rhythm(5_000, 200))]);

        let kinds: Vec<_> = run(0, FocusBracket).chain(run(800, Burst)).collect();
        let found = cuts(&kinds);
        assert!(
            matches!(found[..], [(3, SplitReason::CameraSequence { .. })]),
            "{found:?}"
        );
    }

    #[test]
    fn one_camera_sequence_is_never_cut_by_a_pause() {
        let bracket: Vec<_> = (1..=12)
            .map(|i| {
                let pause = if i > 6 { 90 } else { 0 };
                marked(whole(i64::from(i) + pause), FocusBracket, i)
            })
            .collect();
        assert_eq!(cuts(&bracket), []);
    }

    #[test]
    fn a_forward_index_jump_joins() {
        // Shot 7 is missing, from the sequence and from the file numbers, and
        // a pause falls in its place.
        let bracket: Vec<_> = (1..=6)
            .chain(8..=15)
            .map(|i| {
                let pause = if i > 6 { 90 } else { 0 };
                let info = marked(whole(i64::from(i) + pause), FocusBracket, i);
                numbered(info, 100 + i)
            })
            .collect();
        assert_eq!(cuts(&bracket), []);
    }

    #[test]
    fn device_and_exposure_changes_cut_at_their_limits() {
        let base = || CaptureInfo {
            body: Some(BodyId {
                make: "OM".into(),
                model: "OM-1".into(),
                serial: Some("1".into()),
            }),
            lens: Some("60mm Macro".into()),
            focal_length: Some(60.0),
            f_number: Some(4.0),
            exposure_s: Some(1.0 / 100.0),
            iso: Some(200),
            ..whole(0)
        };
        let reason = |change: &dyn Fn(&mut CaptureInfo)| {
            let mut after = base();
            change(&mut after);
            cuts(&[base(), after]).pop().map(|(_, reason)| reason)
        };
        let body = base().body.expect("the base frame has a body");

        for change in [
            |b: &mut BodyId| b.make = "Canon".into(),
            |b: &mut BodyId| b.model = "OM-5".into(),
            |b: &mut BodyId| b.serial = Some("2".into()),
        ] {
            let mut other = body.clone();
            change(&mut other);
            assert_eq!(
                reason(&|i| i.body = Some(other.clone())),
                Some(SplitReason::Device(DeviceChange::Body {
                    before: body.clone(),
                    after: other.clone(),
                }))
            );
        }
        let unnumbered = BodyId {
            serial: None,
            ..body.clone()
        };
        assert_eq!(reason(&|i| i.body = Some(unnumbered.clone())), None);
        assert_eq!(
            reason(&|i| i.lens = Some("90mm Macro".into())),
            Some(SplitReason::Device(DeviceChange::Lens {
                before: "60mm Macro".into(),
                after: "90mm Macro".into(),
            }))
        );
        assert_eq!(
            reason(&|i| i.focal_length = Some(61.0)),
            Some(SplitReason::Device(DeviceChange::FocalLength {
                before_mm: 60.0,
                after_mm: 61.0,
            }))
        );
        assert_eq!(
            reason(&|i| i.f_number = Some(8.0)),
            Some(SplitReason::Exposure(ExposureChange::Aperture {
                before: 4.0,
                after: 8.0,
            }))
        );
        for iso in [100, 400] {
            assert_eq!(reason(&|i| i.iso = Some(iso)), None, "ISO {iso} is 1 EV");
        }
        for iso in [99, 401] {
            assert_eq!(
                reason(&|i| i.iso = Some(iso)),
                Some(SplitReason::Exposure(ExposureChange::Iso {
                    before: 200,
                    after: iso,
                }))
            );
        }
        for seconds in [1.0 / 50.0, 1.0 / 200.0] {
            assert_eq!(reason(&|i| i.exposure_s = Some(seconds)), None);
        }
        assert_eq!(
            reason(&|i| i.exposure_s = Some(1.0 / 49.0)),
            Some(SplitReason::Exposure(ExposureChange::ExposureTime {
                before_s: 1.0 / 100.0,
                after_s: 1.0 / 49.0,
            }))
        );
    }

    #[test]
    fn a_focus_reset_cuts_once() {
        let run = |distances: &[f32]| {
            let infos: Vec<_> = distances
                .iter()
                .zip(0..)
                .map(|(&m, i)| CaptureInfo {
                    focus_distance_m: Some(m),
                    ..whole(i)
                })
                .collect();
            cuts(&infos)
        };
        let reset = |before_m, after_m| SplitReason::FocusReset { before_m, after_m };
        assert_eq!(
            run(&[0.20, 0.22, 0.24, 0.20, 0.22, 0.24]),
            [(2, reset(0.24, 0.20))]
        );
        assert_eq!(run(&[0.20, 0.22, 0.24, 0.26]), []);
        assert_eq!(run(&[0.24, 0.24, 0.22, 0.22, 0.20]), []);
        assert_eq!(run(&[0.24, 0.24, 0.22, 0.23]), [(2, reset(0.22, 0.23))]);
        assert_eq!(run(&[0.5, 2.0, f32::INFINITY, f32::INFINITY]), []);
    }

    #[test]
    fn file_number_gap_cuts_but_rollover_does_not() {
        let run = |numbers: &[u32]| {
            let infos: Vec<_> = numbers
                .iter()
                .zip(0..)
                .map(|(&n, i)| numbered(whole(i), n))
                .collect();
            cuts(&infos)
        };
        let number = |before, after| SplitReason::FileNumber { before, after };
        assert_eq!(run(&[10, 11, 13, 14]), [(1, number(11, 13))]);
        assert_eq!(run(&[40, 41, 7]), [(1, number(41, 7))]);
        assert_eq!(run(&[9998, 9999, 1, 2]), []);
        // Four digits of a longer counter pass through zero.
        assert_eq!(run(&[9999, 0, 1]), []);
    }

    #[test]
    fn rhythm_cuts_only_above_eight_times_the_pace_and_the_floor() {
        let at = |times: &[i64]| cuts(&times.iter().map(|&t| precise(t)).collect::<Vec<_>>());

        assert_eq!(
            at(&[0, 50, 100, 150, 4_150, 4_200]),
            [(3, rhythm(4_000, 50))]
        );
        assert_eq!(at(&[0, 8_000, 16_000, 24_000, 54_000, 62_000]), []);
        // 8 x 500 ms.
        assert_eq!(at(&[0, 500, 1_000, 5_000]), []);
        assert_eq!(at(&[0, 500, 1_000, 5_001]), [(2, rhythm(4_001, 500))]);
        // An even count takes the mean of the two middle gaps, 450 ms.
        assert_eq!(at(&[0, 400, 900, 4_500]), []);
        assert_eq!(at(&[0, 400, 900, 4_501]), [(2, rhythm(3_601, 450))]);
        // Only the last five gaps set the pace: six slow ones come before.
        assert_eq!(
            at(&[
                0, 9_000, 18_000, 27_000, 36_000, 45_000, 54_000, 54_100, 54_200, 54_300, 54_400,
                54_500, 56_001
            ]),
            [(11, rhythm(1_501, 100))]
        );
        // The floor with sub-seconds.
        assert_eq!(at(&[0, 50, 1_550]), []);
        assert_eq!(at(&[0, 50, 1_551]), [(1, rhythm(1_501, 50))]);
        // The floor without.
        let at_whole = |times: &[i64]| cuts(&times.iter().map(|&t| whole(t)).collect::<Vec<_>>());
        assert_eq!(at_whole(&[0, 0, 3]), []);
        assert_eq!(at_whole(&[0, 0, 4]), [(1, rhythm(4_000, 0))]);
        // One frame without sub-seconds is enough for the coarser floor.
        assert_eq!(cuts(&[precise(0), precise(50), whole(2)]), []);
    }

    #[test]
    fn a_one_frame_group_takes_the_pace_that_follows() {
        let infos: Vec<_> = [0, 20, 40, 60, 61, 62, 63, 64, 65]
            .iter()
            .map(|&t| whole(t))
            .collect();
        assert_eq!(
            cuts(&infos),
            [
                (0, rhythm(20_000, 1_000)),
                (1, rhythm(20_000, 1_000)),
                (2, rhythm(20_000, 1_000)),
            ]
        );
        assert_eq!(cuts(&[whole(0), whole(5)]), []);
    }

    #[test]
    fn gaps_over_sixty_seconds_cut_unless_one_sequence_joins() {
        assert_eq!(cuts(&[whole(0), whole(60)]), []);
        let cap = SplitReason::Cap {
            gap: Duration::from_secs(61),
        };
        assert_eq!(cuts(&[whole(0), whole(61)]), [(0, cap)]);
        let joined = [
            marked(whole(0), FocusBracket, 1),
            marked(whole(61), FocusBracket, 2),
        ];
        assert_eq!(cuts(&joined), []);
    }

    #[test]
    fn a_rule_abstains_when_either_frame_lacks_its_value() {
        let full = |seconds: u32| {
            let mut info = marked(whole(seconds.into()), FocusBracket, None);
            info.body = Some(BodyId {
                make: "OM".into(),
                model: "OM-1".into(),
                serial: None,
            });
            info.lens = Some("60mm Macro".into());
            info.focal_length = Some(60.0);
            info.f_number = Some(4.0);
            info.exposure_s = Some(0.01);
            info.iso = Some(200);
            info.focus_distance_m = Some(1.0 - seconds as f32 / 100.0);
            numbered(info, 500 + seconds)
        };
        let infos = [
            full(0),
            full(1),
            whole(2),
            full(3),
            whole(4),
            whole(5),
            whole(15),
            whole(16),
            whole(200),
        ];
        let found = cuts(&infos);
        assert!(
            matches!(
                found[..],
                [
                    (5, SplitReason::Rhythm { .. }),
                    (7, SplitReason::Rhythm { .. })
                ]
            ),
            "{found:?}"
        );
        let apart = cuts(&[whole(0), whole(200)]);
        assert!(
            matches!(apart[..], [(0, SplitReason::Cap { .. })]),
            "{apart:?}"
        );
        // A zero ISO or exposure time is no reading.
        let read = CaptureInfo {
            iso: Some(200),
            exposure_s: Some(0.01),
            ..whole(0)
        };
        let zero = CaptureInfo {
            iso: Some(0),
            exposure_s: Some(0.0),
            ..whole(1)
        };
        assert_eq!(cuts(&[read, zero]), []);
    }

    #[test]
    fn a_basename_range_reads_as_a_range() {
        let dir = Path::new("/card");
        let frames: Vec<PathBuf> = ["20260829-IMG_9800.tif", "20260829-IMG_9860.tif"]
            .iter()
            .map(|n| dir.join(n))
            .collect();
        assert_eq!(basename_range(&frames, dir), "20260829-IMG_9800-9860");
    }

    #[test]
    fn stems_with_no_common_prefix_fall_back_to_the_directory() {
        let dir = Path::new("/card/subject-a");
        let frames: Vec<PathBuf> = ["alpha.tif", "zulu.tif"]
            .iter()
            .map(|n| dir.join(n))
            .collect();
        assert_eq!(basename_range(&frames, dir), "subject-a");
    }

    #[test]
    fn one_group_names_and_stamps_the_given_frames_as_a_directory_signal_group() {
        let dir = Path::new("/card");
        let frames: Vec<PathBuf> = ["20260829-IMG_9800.tif", "20260829-IMG_9860.tif"]
            .iter()
            .map(|n| dir.join(n))
            .collect();
        let group = one_group(dir, frames.clone());
        assert_eq!(group.frames, frames);
        assert_eq!(group.name, "20260829-IMG_9800-9860");
        assert_eq!(group.signal, GroupSignal::Directory);
        assert!(group.first_time.is_none() && group.last_time.is_none());
    }
}

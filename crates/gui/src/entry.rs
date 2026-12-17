// SPDX-License-Identifier: GPL-3.0-only

//! A folder becomes projects: classifying what a picker, a drop or `--open`
//! handed in, and turning it into one or more per-tab projects.
//!
//! Plain Rust, no `use slint::` -- the one module in the crate that names
//! `focusforge_core::io::grouping` / `focusforge_core::project`, the way
//! `crate::gpu_canvas` is the one naming `wgpu` and `crate::bridge` the one
//! naming `winit`. The two entrances (the picker, the drop route) and
//! `--open` all resolve through `classify` and `open` so they cannot
//! diverge.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use focusforge_core::io::{
    CaptureTime, Confidence, Group, GroupSignal, JPEG_EXTENSIONS, TiffError, TiffHeader,
    all_frame_paths, classify_header, has_extension, is_frame_path, one_group, open_frame_set,
    propose_with_progress,
};
use focusforge_core::params::StackContext;
use focusforge_core::project::{
    Opened as CoreOpened, PROJECT_EXTENSION, PendingProject, Project, SourceRef, check_sources,
    source_hash,
};
use focusforge_core::tile::HostBudget;

use crate::texts::{Text, TextKey};
// Re-exported so `controller.rs` can carry a `Proposal` in its own
// pending-question state without naming `focusforge_core` itself.
pub use focusforge_core::io::Proposal;
// Re-exported so `main.rs` can build sample refusals without naming
// `focusforge_core` itself.
pub use focusforge_core::project::ProjectError;
// Re-exported so `picker.rs` filters on the same RAW set `classify` uses.
pub(crate) use focusforge_core::io::RAW_EXTENSIONS;

/// What a set of paths (a picker result, a drop gesture, `--open`'s single
/// argument) resolves to, before any grouping question is asked.
#[derive(Debug, Clone)]
pub enum OpenTarget {
    /// A directory to propose a grouping over.
    Folder(PathBuf),
    /// Exactly the frames given, from one common directory, sorted by file
    /// name -- a picked or dropped file set. No sibling scan: the chosen
    /// files *are* the project.
    Frames { dir: PathBuf, frames: Vec<PathBuf> },
    /// A saved `*.ffp` to reopen.
    Project(PathBuf),
}

/// The one grouping question's two answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAs {
    OneProject,
    NProjects,
}

/// What the one grouping question needs to render itself. Carries no
/// grouping vocabulary of its own -- "stacks" and "frames", never "groups":
/// no string in the shell reads `group`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupingQuestion {
    pub root: PathBuf,
    /// Each stack's frame count, in the order the stacks open.
    pub stack_sizes: Vec<usize>,
    /// Each stack's capture kind, in the same order.
    pub kinds: Vec<&'static str>,
    pub project_count: usize,
    /// The stacks hold more than one kind of frame (camera RAW, JPEG, TIFF),
    /// so they cannot open as one project.
    pub mixed_kinds: bool,
}

/// One tab's project state: not yet fused, or reopened from a saved `.ffp`.
/// `Opened` is boxed so a `Vec<ProjectTab>` growth never copies a
/// `Project` (its file handle, record index and pending write) inline.
pub enum GuiProject {
    Unsaved(Group),
    Opened(Box<Project>),
}

/// What a successful open produced: the projects it opened (one or more
/// tabs) plus any subfolders the walk skipped -- reported, not silently
/// dropped.
pub struct Opened {
    pub projects: Vec<GuiProject>,
    pub skipped: Vec<PathBuf>,
    /// The capture time of every frame a folder walk already read, `None`
    /// for an untimed one; empty for an open that walks no folder.
    pub capture_times: HashMap<PathBuf, Option<CaptureTime>>,
    /// The folder whose proposed stacks `projects` are, unchanged; `None` for
    /// any other open.
    pub proposal_root: Option<PathBuf>,
}

/// A saved project blocked by a fingerprint mismatch: the [`PendingProject`]
/// core produced, the `.ffp` path, its file name and its recorded sources.
/// `pending` is `None` only on the cheap echo handed back once the state
/// has moved the original in; [`Self::proceed`] is called only on that
/// original.
pub struct PendingOpen {
    pending: Option<PendingProject>,
    pub path: PathBuf,
    pub file_name: String,
    /// The manifest's own recorded sources -- `PendingProject` exposes none
    /// of its manifest, only its mismatch, so `Find frames…` on this
    /// dialog verifies against this copy instead ([`verify_folder`]).
    pub sources: Vec<SourceRef>,
}

/// A project file's name with its extension, as both source dialogs show it.
pub(crate) fn project_file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl PendingOpen {
    fn new(path: PathBuf, pending: PendingProject) -> Self {
        let file_name = project_file_name(&path);
        let sources = pending.sources().to_vec();
        PendingOpen {
            pending: Some(pending),
            path,
            file_name,
            sources,
        }
    }

    /// How many frames the project was recorded over.
    pub fn frame_count(&self) -> usize {
        self.sources.len()
    }

    /// A cheap echo of `self`, carrying no live [`PendingProject`] -- what
    /// the controller hands back once it has moved the real one into its
    /// own state.
    pub(crate) fn echo(&self) -> Self {
        PendingOpen {
            pending: None,
            path: self.path.clone(),
            file_name: self.file_name.clone(),
            sources: self.sources.clone(),
        }
    }

    /// Accepts the mismatch and opens the project unchanged.
    pub fn proceed(self) -> GuiProject {
        GuiProject::Opened(Box::new(
            self.pending
                .expect("proceed is only called on the state-held pending mismatch")
                .proceed(),
        ))
    }
}

/// The four shapes opening a path set can take. `Question` carries the
/// [`Proposal`] behind it alongside the question's own rendering summary,
/// so the controller can answer it later without re-walking the directory
/// (`pending: Option<(GroupingQuestion, Proposal)>`).
pub enum OpenOutcome {
    Opened(Opened),
    Question(GroupingQuestion, Proposal),
    /// A saved project whose source content no longer matches the
    /// fingerprint it was recorded with -- blocked until the mismatch is
    /// resolved. Boxed: a live [`Project`] dwarfs every other variant.
    Mismatch(Box<PendingOpen>),
    Refused(EntryError),
}

/// Every way the entry path can refuse. The window words [`EntryError::text`];
/// `Display` is the same refusal in English, for the log.
#[derive(Debug, thiserror::Error)]
pub enum EntryError {
    /// Names the formats read. The sentence is the refusal dialog's whole
    /// body; the dialog's button offers the way out.
    #[error("No TIFF, JPEG or RAW images in this folder.")]
    NoReadableFrames { path: PathBuf },
    /// Any other failure reading the folder's frames.
    #[error("{source}")]
    Read {
        path: PathBuf,
        // Boxed: `TiffError` is larger on Windows, where an `OsString` is 32 bytes.
        #[source]
        source: Box<TiffError>,
    },
    /// A path with the project extension that will not open as a project,
    /// its message worded for the actual cause rather than one fixed
    /// sentence for every failure.
    #[error("{}", refusal_message(source))]
    ProjectRefused {
        path: PathBuf,
        #[source]
        source: ProjectError,
    },
    /// Nothing this entry path recognises: not a folder, not a `.ffp`, not
    /// TIFF, JPEG or camera RAW frames.
    #[error("Not a stack folder or a FocusForge project.")]
    Unreadable { path: PathBuf },
    /// A file set holding more than one kind of frame; `kinds` names them.
    #[error("These files mix {kinds}. A stack is one kind of file.")]
    MixedKinds {
        path: PathBuf,
        kinds: String,
        key: TextKey,
    },
    /// A file set spread over several folders.
    #[error("These files are in different folders. A stack's frames share one folder.")]
    SeveralFolders { path: PathBuf },
    /// A TIFF frame no reader here can open, found by its header when the
    /// folder or file set is opened. `path` is what the refusal's Projects
    /// card is made for: the opened folder, or the refused file of a file
    /// set.
    #[error("{}", unreadable_frame_message(name, cause))]
    UnreadableFrame {
        path: PathBuf,
        name: String,
        cause: Box<TiffError>,
    },
}

/// [`EntryError::ProjectRefused`]'s own cause text: one sentence per group
/// of [`ProjectError`] causes, none naming a zip entry, a blob, a delta or a
/// snapshot -- the user is told what is wrong, not how the container is
/// laid out. Every cause this match does not name falls back to the
/// damaged-history sentence.
fn refusal_message(source: &ProjectError) -> String {
    match source {
        ProjectError::NotAProject { .. } => "This file is not a FocusForge project.".to_string(),
        ProjectError::Truncated { .. } => "The project file is incomplete.".to_string(),
        ProjectError::Io { source, .. } => format!("The project file can't be read: {source}"),
        _ => "The project file is damaged.".to_string(),
    }
}

/// [`EntryError::UnreadableFrame`]'s sentence for the frame `name`: its name,
/// what is wrong in the user's words and the way out -- no tag, field or magic
/// number, and not the folder's path.
fn unreadable_frame_message(name: &str, err: &TiffError) -> String {
    match err {
        TiffError::BigTiff { .. } => format!(
            "{name} is a BigTIFF file, which FocusForge cannot read. Save the frames as standard TIFF and open them again."
        ),
        TiffError::UnsupportedDecoded { .. } | TiffError::SegmentLayout { .. } => format!(
            "{name} uses a TIFF layout FocusForge cannot read. Save the frames as standard 8- or 16-bit TIFF and open them again."
        ),
        TiffError::NotATiff { .. } | TiffError::BadMagic { .. } => {
            format!("{name} is not a TIFF file, though its name says so.")
        }
        TiffError::Io { source, .. } => format!("{name} could not be read: {source}."),
        _ => format!("{name} is damaged."),
    }
}

/// Reads the header of every TIFF in `frames` -- never its pixels -- and
/// refuses at the first one the frame-set opener would refuse by header.
/// The refusal's card is made for `card`, or for the refused file itself.
fn probe_tiff_frames<'a>(
    frames: impl IntoIterator<Item = &'a PathBuf>,
    card: Option<&Path>,
) -> Result<(), EntryError> {
    for file in frames
        .into_iter()
        .filter(|file| FrameKind::of(file) == Some(FrameKind::Tiff))
    {
        if let Err(err) = TiffHeader::open(file).and_then(|header| classify_header(&header)) {
            return Err(EntryError::UnreadableFrame {
                path: card.unwrap_or(file).to_path_buf(),
                name: crate::images::file_name(file),
                cause: Box::new(err),
            });
        }
    }
    Ok(())
}

/// Why an additive import refused, each carrying an already-rendered
/// toast message -- the blocked-add toast is a plain string, never a card
/// or a dialog.
#[derive(Debug, thiserror::Error)]
pub enum ImportRefused {
    /// Nothing in the import resolves to a folder or a TIFF, JPEG or camera
    /// RAW frame.
    #[error("No TIFF, JPEG or RAW images to add")]
    NoFrames { path: PathBuf },
    /// The import and the active tab's frames hold more than one kind of
    /// frame; `kinds` names them.
    #[error("Cannot mix {kinds} in one stack")]
    MixedKinds { kinds: String, key: TextKey },
    /// The active tab is not in Stacking mode.
    #[error("Switch to Stacking to add images")]
    NotStacking,
    /// The active tab's own job is running.
    #[error("Adding images waits for the run to finish")]
    JobRunning,
    /// A previous import scan on this tab has not settled yet.
    #[error("Still checking the last images added")]
    StillChecking,
}

impl EntryError {
    /// The refusal dialog's body; `Display` words the same refusal in English
    /// for the log.
    pub fn text(&self) -> Text {
        match self {
            Self::NoReadableFrames { .. } => Text::new(TextKey::NoReadableFrames),
            Self::Read { source, .. } => Text::plain(source.to_string()),
            Self::ProjectRefused { source, .. } => match source {
                ProjectError::NotAProject { .. } => Text::new(TextKey::ProjectNotAProject),
                ProjectError::Truncated { .. } => Text::new(TextKey::ProjectIncomplete),
                ProjectError::Io { source, .. } => {
                    Text::new(TextKey::ProjectIo).value(source.to_string())
                }
                _ => Text::new(TextKey::ProjectDamaged),
            },
            Self::Unreadable { .. } => Text::new(TextKey::NotAStackOrProject),
            Self::MixedKinds { key, .. } => Text::new(*key),
            Self::SeveralFolders { .. } => Text::new(TextKey::SeveralFolders),
            Self::UnreadableFrame { name, cause, .. } => {
                let text = |key| Text::new(key).value(name.as_str());
                match cause.as_ref() {
                    TiffError::BigTiff { .. } => text(TextKey::FrameBigTiff),
                    TiffError::UnsupportedDecoded { .. } | TiffError::SegmentLayout { .. } => {
                        text(TextKey::FrameLayout)
                    }
                    TiffError::NotATiff { .. } | TiffError::BadMagic { .. } => {
                        text(TextKey::FrameNotTiff)
                    }
                    TiffError::Io { source, .. } => {
                        text(TextKey::FrameIo).value(source.to_string())
                    }
                    _ => text(TextKey::FrameDamaged),
                }
            }
        }
    }
}

impl ImportRefused {
    /// The toast's text; `Display` words the same refusal in English for the
    /// log.
    pub fn text(&self) -> Text {
        Text::new(match self {
            Self::NoFrames { .. } => TextKey::NoImagesToAdd,
            Self::MixedKinds { key, .. } => *key,
            Self::NotStacking => TextKey::SwitchToStacking,
            Self::JobRunning => TextKey::AddingWaitsForRun,
            Self::StillChecking => TextKey::StillCheckingImages,
        })
    }
}

/// The kind of a frame file, told by extension alone. Variant order is the
/// order kinds are named in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FrameKind {
    Raw,
    Jpeg,
    Tiff,
}

impl FrameKind {
    /// `None` for anything that is not a frame, including the TIFF files a
    /// stack writes next to its sources.
    fn of(path: &Path) -> Option<Self> {
        if has_extension(path, RAW_EXTENSIONS) {
            Some(Self::Raw)
        } else if has_extension(path, JPEG_EXTENSIONS) {
            Some(Self::Jpeg)
        } else if is_frame_path(path) {
            Some(Self::Tiff)
        } else {
            None
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Raw => "camera RAW",
            Self::Jpeg => "JPEG",
            Self::Tiff => "TIFF",
        }
    }

    /// The keys for a set that holds these two or three kinds: the blocked
    /// import's toast and the refused open's dialog body.
    fn mix_keys(kinds: &BTreeSet<Self>) -> (TextKey, TextKey) {
        use TextKey::*;
        let has = |kind| kinds.contains(&kind);
        match (has(Self::Raw), has(Self::Jpeg), has(Self::Tiff)) {
            (true, true, true) => (CannotMixRawJpegTiff, MixedRawJpegTiff),
            (true, true, false) => (CannotMixRawJpeg, MixedRawJpeg),
            (true, false, _) => (CannotMixRawTiff, MixedRawTiff),
            (false, ..) => (CannotMixJpegTiff, MixedJpegTiff),
        }
    }

    /// "camera RAW and TIFF", "camera RAW, JPEG and TIFF".
    fn list(kinds: &BTreeSet<Self>) -> String {
        let names: Vec<_> = kinds.iter().map(|kind| kind.name()).collect();
        match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => names.join(""),
        }
    }
}

/// `paths` against the working folder, `..` kept (Windows resolves it) and symlinks not followed:
/// the spelling a saved project records, which a tab's frames must equal. A
/// path that cannot be made absolute (the empty one) stays as given and is
/// refused by the caller's own checks.
fn absolute_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .map(|path| std::path::absolute(path).unwrap_or_else(|_| path.clone()))
        .collect()
}

/// The one place the two entrances and `--open` agree on what a path set
/// means. Every path it returns is absolute.
///
/// - Exactly one directory -> [`OpenTarget::Folder`].
/// - One file whose extension is [`PROJECT_EXTENSION`] -> [`OpenTarget::Project`].
/// - One or more files that are all TIFF frames ([`is_frame_path`]), all
///   JPEG or all camera RAW -> [`OpenTarget::Frames`], sorted by file name as
///   a folder open sorts, their common parent as `dir`. A set mixing kinds is
///   [`EntryError::MixedKinds`]; one without a common parent is
///   [`EntryError::SeveralFolders`] -- a project has one directory by
///   construction ([`Group::dir`]).
/// - Anything else -> [`EntryError::Unreadable`].
pub fn classify(paths: &[PathBuf]) -> Result<OpenTarget, EntryError> {
    let paths = absolute_paths(paths);
    if let [only] = paths.as_slice() {
        if only.is_dir() {
            return Ok(OpenTarget::Folder(only.clone()));
        }
        if only.is_file() && has_project_extension(only) {
            return Ok(OpenTarget::Project(only.clone()));
        }
    }

    let first = paths.first().cloned().unwrap_or_default();
    let kinds: Option<BTreeSet<FrameKind>> = paths
        .iter()
        .map(|p| p.is_file().then(|| FrameKind::of(p)).flatten())
        .collect();
    if let Some(kinds) = kinds.filter(|kinds| !kinds.is_empty()) {
        if kinds.len() > 1 {
            return Err(EntryError::MixedKinds {
                path: first,
                kinds: FrameKind::list(&kinds),
                key: FrameKind::mix_keys(&kinds).1,
            });
        }
        let dir = first.parent();
        if paths.iter().any(|p| p.parent() != dir) {
            return Err(EntryError::SeveralFolders { path: first });
        }
        let dir = dir.map(Path::to_path_buf).unwrap_or_default();
        let mut frames = paths;
        frames.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        return Ok(OpenTarget::Frames { dir, frames });
    }

    Err(EntryError::Unreadable { path: first })
}

/// Whether `path` ends in the project extension, in any case; the disk is
/// not consulted.
pub fn has_project_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(PROJECT_EXTENSION))
}

/// Whether `paths` is exactly one saved project -- the one shape an
/// additive drop routes through the ordinary open path rather than adding
/// to the active tab, matching [`classify`]'s own single-project case.
pub fn is_lone_project(paths: &[PathBuf]) -> bool {
    matches!(paths, [only] if only.is_file() && has_project_extension(only))
}

/// Expands an import's paths into frame files: directories through
/// [`all_frame_paths`] (the scan a folder open uses), files that are TIFF,
/// JPEG or camera RAW frames; parent directories may differ. Any other path
/// refuses the whole import, as does a result that, together with the
/// active tab's `existing` frames, holds more than one kind of frame. Every
/// frame returned is absolute.
pub fn expand_import(
    paths: &[PathBuf],
    existing: &[PathBuf],
) -> Result<Vec<PathBuf>, ImportRefused> {
    let paths = absolute_paths(paths);
    let mut frames = Vec::new();
    for path in &paths {
        if path.is_dir() {
            let found = all_frame_paths(path)
                .map_err(|_| ImportRefused::NoFrames { path: path.clone() })?;
            frames.extend(found);
        } else if path.is_file() && FrameKind::of(path).is_some() {
            frames.push(path.clone());
        } else {
            return Err(ImportRefused::NoFrames { path: path.clone() });
        }
    }
    let mut seen = HashSet::new();
    frames.retain(|p| seen.insert(p.clone()));
    if frames.is_empty() {
        return Err(ImportRefused::NoFrames {
            path: paths.first().cloned().unwrap_or_default(),
        });
    }
    let kinds: BTreeSet<FrameKind> = frames
        .iter()
        .chain(existing)
        .filter_map(|p| FrameKind::of(p))
        .collect();
    if kinds.len() > 1 {
        return Err(ImportRefused::MixedKinds {
            kinds: FrameKind::list(&kinds),
            key: FrameKind::mix_keys(&kinds).0,
        });
    }
    Ok(frames)
}

/// Splits `incoming` by content hash into `(add, replace)`; `replace` pairs
/// the matching frame's index in `existing` with the incoming path. A file
/// that fails to hash is always added.
pub fn diff_import(
    existing: &[PathBuf],
    incoming: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<(usize, PathBuf)>) {
    let mut existing_by_hash: HashMap<String, usize> = HashMap::new();
    for (i, frame) in existing.iter().enumerate() {
        if let Ok((_, hash)) = source_hash(frame, None) {
            existing_by_hash.entry(hash).or_insert(i);
        }
    }
    let mut add = Vec::new();
    let mut replace = Vec::new();
    let mut seen = HashSet::new();
    for path in incoming {
        match source_hash(&path, None) {
            Ok((_, hash)) if seen.insert(hash.clone()) => match existing_by_hash.get(&hash) {
                Some(&position) => replace.push((position, path)),
                None => add.push(path),
            },
            Ok(_) => {} // a repeat of an already-seen incoming file's content
            Err(_) => add.push(path),
        }
    }
    (add, replace)
}

/// Resolves one [`OpenTarget`] into an [`OpenOutcome`], reporting
/// `progress(frames_read, frame_total)` as it goes -- the caller's worker
/// thread is what turns this into a loading indicator's ticks.
///
/// `Folder` proposes a grouping over `dir`, reading one frame header per
/// report; one group opens straight through, more than one raises the one
/// question. `Frames` and `Project` each report exactly once, already
/// done. `Frames` builds its project from exactly the files given, no
/// sibling scan. `Project` reopens a saved `.ffp`. `Folder` and `Frames`
/// refuse, before any question and with no progress of their own, a TIFF
/// frame whose header the frame-set opener refuses.
pub fn open(target: OpenTarget, mut progress: impl FnMut(usize, usize)) -> OpenOutcome {
    match target {
        OpenTarget::Folder(dir) => match propose_with_progress(&dir, &mut progress) {
            Ok(proposal) => {
                if let Err(refused) =
                    probe_tiff_frames(proposal.groups.iter().flat_map(|g| &g.frames), Some(&dir))
                {
                    return OpenOutcome::Refused(refused);
                }
                if proposal.groups.len() == 1 {
                    OpenOutcome::Opened(Opened {
                        projects: proposal
                            .groups
                            .into_iter()
                            .map(GuiProject::Unsaved)
                            .collect(),
                        skipped: proposal.skipped,
                        capture_times: proposal.capture_times,
                        proposal_root: Some(proposal.root),
                    })
                } else {
                    let question = GroupingQuestion {
                        stack_sizes: proposal.groups.iter().map(|g| g.frames.len()).collect(),
                        kinds: proposal.groups.iter().map(|g| g.kind_label()).collect(),
                        project_count: proposal.groups.len(),
                        root: proposal.root.clone(),
                        mixed_kinds: proposal
                            .groups
                            .iter()
                            .flat_map(|g| &g.frames)
                            .filter_map(|p| FrameKind::of(p))
                            .collect::<BTreeSet<_>>()
                            .len()
                            > 1,
                    };
                    OpenOutcome::Question(question, proposal)
                }
            }
            Err(TiffError::NoFrames { path }) => {
                OpenOutcome::Refused(EntryError::NoReadableFrames { path })
            }
            Err(source) => OpenOutcome::Refused(EntryError::Read {
                path: dir,
                source: Box::new(source),
            }),
        },
        OpenTarget::Frames { dir, frames } => {
            if let Err(refused) = probe_tiff_frames(&frames, None) {
                return OpenOutcome::Refused(refused);
            }
            progress(frames.len(), frames.len());
            OpenOutcome::Opened(Opened {
                projects: vec![GuiProject::Unsaved(one_group(&dir, frames))],
                skipped: Vec::new(),
                capture_times: HashMap::new(),
                proposal_root: None,
            })
        }
        OpenTarget::Project(path) => {
            progress(1, 1);
            match Project::open_checked(&path) {
                Ok(CoreOpened::Ready(project)) => OpenOutcome::Opened(Opened {
                    projects: vec![GuiProject::Opened(Box::new(project))],
                    skipped: Vec::new(),
                    capture_times: HashMap::new(),
                    proposal_root: None,
                }),
                Ok(CoreOpened::NeedsChoice(pending)) => {
                    OpenOutcome::Mismatch(Box::new(PendingOpen::new(path, pending)))
                }
                Err(source) => OpenOutcome::Refused(EntryError::ProjectRefused { path, source }),
            }
        }
    }
}

/// Answers the one grouping question against the [`Proposal`] [`open`]
/// raised it with. `OneProject` folds every group's frames, in proposal
/// order, into one project; `NProjects` opens each group as its own tab.
/// Both clear the question's own vocabulary: the caller never sees a
/// [`Group`] again after this call, only [`GuiProject`]s.
pub fn answer_question(proposal: &Proposal, answer: OpenAs) -> Opened {
    let projects = match answer {
        OpenAs::OneProject => {
            let frames: Vec<PathBuf> = proposal
                .groups
                .iter()
                .flat_map(|g| g.frames.iter().cloned())
                .collect();
            vec![GuiProject::Unsaved(one_group(&proposal.root, frames))]
        }
        OpenAs::NProjects => proposal
            .groups
            .iter()
            .cloned()
            .map(GuiProject::Unsaved)
            .collect(),
    };
    Opened {
        projects,
        skipped: proposal.skipped.clone(),
        capture_times: proposal.capture_times.clone(),
        proposal_root: (answer == OpenAs::NProjects).then(|| proposal.root.clone()),
    }
}

/// A frame's upright width, height and samples per pixel from core's
/// frame-set opener, whatever the frame kind; `None` if unreadable. The
/// budget is unbounded: no tile is read, and a finite one would make the
/// opener refuse a large single-strip TIFF at open.
fn first_frame_geometry(path: &Path) -> Option<(u32, u32, u32)> {
    let set = open_frame_set(&[path.to_path_buf()], HostBudget::explicit(u64::MAX)).ok()?;
    let frame = set.reader.frame(0);
    Some((frame.width, frame.height, frame.samples_per_pixel))
}

/// The first frame's upright width, height and samples per pixel, from
/// [`project_frames`]: the one read behind a tab's stack context and image
/// size. `None` for a frame-less project or an unreadable frame.
pub(crate) fn tab_geometry(project: &GuiProject) -> Option<(u32, u32, u32)> {
    first_frame_geometry(project_frames(project).first()?)
}

#[cfg(feature = "test-hooks")]
/// A tab's [`StackContext`], without a composite: an [`GuiProject::Unsaved`]
/// tab reads its first frame's geometry (`tab_geometry`) plus the
/// group's own frame count; a reopened [`GuiProject::Opened`] reads its first
/// recorded source's geometry, or the sealed composite plane's when that frame
/// is unreadable. Cached once by
/// `ProjectTab::new`, never re-read on every settings-panel resolve. `None`
/// for an unreadable or frame-less group, which `propose`/`one_group` never
/// actually produce but a future caller must not panic on.
pub fn tab_stack_context(project: &GuiProject) -> Option<StackContext> {
    stack_context_from(project, tab_geometry(project))
}

/// A tab's [`StackContext`] over a `geometry` [`tab_geometry`] already read.
pub(crate) fn stack_context_from(
    project: &GuiProject,
    geometry: Option<(u32, u32, u32)>,
) -> Option<StackContext> {
    match project {
        GuiProject::Unsaved(group) => {
            let (width, height, samples_per_pixel) = geometry?;
            Some(StackContext::new(
                group.frames.len(),
                width,
                height,
                samples_per_pixel,
            ))
        }
        GuiProject::Opened(project) => {
            let composite = &project.manifest().composite;
            // The crop shrinks the composite below the frames the run read,
            // and the run's stored values were planned for the frames.
            let (width, height, samples_per_pixel) = geometry.unwrap_or((
                composite.width,
                composite.height,
                composite.samples_per_pixel,
            ));
            Some(StackContext::new(
                composite.frame_count as usize,
                width,
                height,
                samples_per_pixel,
            ))
        }
    }
}

/// A tab's own frame list, in frame order: the group's own `frames` for an
/// [`GuiProject::Unsaved`] tab; for a reopened [`GuiProject::Opened`] one,
/// its manifest's recorded sources mapped through [`Project::source_path`].
/// What a re-fuse assembles its request from.
pub fn project_frames(project: &GuiProject) -> Vec<PathBuf> {
    match project {
        GuiProject::Unsaved(group) => group.frames.clone(),
        GuiProject::Opened(project) => project
            .manifest()
            .sources
            .iter()
            .map(|source| project.source_path(source))
            .collect(),
    }
}

#[cfg(feature = "test-hooks")]
/// A tab's own source-frame size, upright, read from the first frame
/// (`first_frame_geometry`, any frame kind) -- always the frames' own
/// extent, never the sealed composite's (possibly cropped) one, for a fresh
/// group and for a reopened project alike.
pub fn tab_image_size(project: &GuiProject) -> Option<(u32, u32)> {
    let (width, height, _) = tab_geometry(project)?;
    Some((width, height))
}

/// A tab's frame count: the group's own frame count pre-fuse, the sealed
/// composite's recorded one once opened.
pub fn tab_frame_count(project: &GuiProject) -> u32 {
    match project {
        GuiProject::Unsaved(group) => group.frames.len() as u32,
        GuiProject::Opened(project) => project.manifest().composite.frame_count,
    }
}

/// A tab's title: the group's own derived name pre-fuse, the project
/// file's own stem once opened -- a saved project has no [`Group`] to name
/// it from any more.
pub fn tab_title(project: &GuiProject) -> String {
    match project {
        GuiProject::Unsaved(group) => group.name.clone(),
        GuiProject::Opened(project) => project_title(project.path()),
    }
}

/// The name a saved project at `path` shows: the file's stem.
pub fn project_title(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// A fresh `Unsaved` project over `frames`, named `name` inside `dir` and
/// carrying no capture-time signal of its own -- what "New project
/// instead" opens: the same frames a frame-set-change warning was about to
/// touch, with no checkpoint of their own.
pub fn duplicate_as_unsaved(dir: PathBuf, name: String, frames: Vec<PathBuf>) -> GuiProject {
    GuiProject::Unsaved(Group {
        name,
        dir,
        frames,
        signal: GroupSignal::Directory,
        first_time: None,
        last_time: None,
        confidence: Confidence::Confident,
        sequence: None,
    })
}

/// `folder`'s own candidate path for `source`, by recorded file name -- the
/// one place a located folder's file names are joined against.
fn candidate_path(source: &SourceRef, folder: &Path) -> PathBuf {
    let name = Path::new(&source.path)
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&source.path));
    folder.join(name)
}

/// Why a located folder was refused: how many of `total` sources it could
/// not find at all, and how many it found but whose content no longer
/// hashes to what was recorded.
pub struct LocateRefused {
    pub missing: usize,
    pub changed: usize,
    pub total: usize,
}

impl LocateRefused {
    /// The refused-locate sentence, preferring the changed count when both
    /// are nonzero -- a same-named but different file is a stronger signal
    /// than one simply missing.
    pub fn text(&self) -> Text {
        let (key, found) = if self.changed > 0 {
            (TextKey::LocateChanged, self.changed)
        } else {
            (TextKey::LocateMissing, self.missing)
        };
        Text::new(key).value(self.total.to_string()).count(found)
    }
}

/// What a `Find frames…` resolution verifies against: the pending
/// mismatch's own recorded sources, or an already-open tab's -- named by
/// its own stable id, never a strip index that a close or reorder can
/// shift out from under a verification still running on its own thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocateTarget {
    Mismatch,
    Tab(u64),
}

/// Reopens `path` without hashing its head's Z-Map and relocates its
/// sources to `folder` -- what a verified `Find frames…` resolution
/// applies to a pending mismatch: a folder [`verify_folder`] accepted
/// matches the project's own recorded content, only at a different
/// location, so nothing is recorded as a mismatch.
pub fn reopen_relocated(path: &Path, folder: PathBuf) -> Option<GuiProject> {
    let mut project = Project::open_unhashed(path).ok()?;
    project.relocate_sources(folder);
    Some(GuiProject::Opened(Box::new(project)))
}

/// Verifies `folder` against `sources` by content hash
/// ([`check_sources`]) -- never by file name alone, so a folder holding
/// same-named but different frames is refused rather than silently
/// accepted. `Ok` only once every source resolves and hashes unchanged,
/// giving back each source's own path inside `folder`, in source order.
pub fn verify_folder(sources: &[SourceRef], folder: &Path) -> Result<Vec<PathBuf>, LocateRefused> {
    let total = sources.len();
    let check =
        check_sources(sources, |s| candidate_path(s, folder)).map_err(|_| LocateRefused {
            missing: total,
            changed: 0,
            total,
        })?;
    if check.unresolved.is_empty() && check.changed.is_empty() {
        Ok(sources.iter().map(|s| candidate_path(s, folder)).collect())
    } else {
        Err(LocateRefused {
            missing: check.unresolved.len(),
            changed: check.changed.len(),
            total,
        })
    }
}

/// How many of `project`'s sources this open cannot resolve to a file on
/// disk, out of how many it has in total -- the honest, counted fact behind
/// the missing-sources card and dialog.
pub fn missing_sources(project: &Project) -> (usize, usize) {
    (
        project.unresolved_sources().count(),
        project.manifest().sources.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texts::english;

    #[test]
    fn a_mixed_kind_refusal_reads_the_same_in_the_window_and_the_log() {
        for files in [
            &["a.cr3", "b.jpg"][..],
            &["a.cr3", "b.tif"],
            &["a.jpg", "b.tif"],
            &["a.cr3", "b.jpg", "c.tif"],
        ] {
            let kinds: BTreeSet<_> = files
                .iter()
                .filter_map(|file| FrameKind::of(Path::new(file)))
                .collect();
            assert_eq!(kinds.len(), files.len(), "{files:?}");
            let refused = ImportRefused::MixedKinds {
                kinds: FrameKind::list(&kinds),
                key: FrameKind::mix_keys(&kinds).0,
            };
            assert_eq!(english(&refused.text()), refused.to_string(), "{files:?}");
        }
    }

    #[test]
    fn every_entry_refusal_reads_the_same_in_the_window_and_the_log() {
        let path = PathBuf::from("/shoot");
        let io = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "{0} denied");
        let project = |source| EntryError::ProjectRefused {
            path: path.clone(),
            source,
        };
        let frame = |cause| EntryError::UnreadableFrame {
            path: path.clone(),
            name: "{0} \u{dc}bersicht.tif".to_string(),
            cause: Box::new(cause),
        };
        let mut refusals = vec![
            EntryError::NoReadableFrames { path: path.clone() },
            EntryError::Read {
                path: path.clone(),
                source: Box::new(TiffError::BigTiff { path: path.clone() }),
            },
            project(ProjectError::NotAProject { path: path.clone() }),
            project(ProjectError::Truncated { path: path.clone() }),
            project(ProjectError::Io {
                path: path.clone(),
                source: io(),
            }),
            project(ProjectError::MissingEntry {
                path: path.clone(),
                entry: "x".into(),
            }),
            EntryError::Unreadable { path: path.clone() },
            EntryError::SeveralFolders { path: path.clone() },
            frame(TiffError::BigTiff { path: path.clone() }),
            frame(TiffError::UnsupportedDecoded {
                path: path.clone(),
                field: "f",
                value: "v".into(),
            }),
            frame(TiffError::SegmentLayout {
                path: path.clone(),
                detail: "d",
            }),
            frame(TiffError::NotATiff {
                path: path.clone(),
                mark: *b"xx",
            }),
            frame(TiffError::BadMagic {
                path: path.clone(),
                magic: 1,
            }),
            frame(TiffError::Io {
                path: path.clone(),
                source: io(),
            }),
            frame(TiffError::FrameIndex { index: 1, count: 0 }),
        ];
        for files in [
            &["a.cr3", "b.jpg"][..],
            &["a.cr3", "b.tif"],
            &["a.jpg", "b.tif"],
            &["a.cr3", "b.jpg", "c.tif"],
        ] {
            let kinds: BTreeSet<_> = files
                .iter()
                .filter_map(|file| FrameKind::of(Path::new(file)))
                .collect();
            refusals.push(EntryError::MixedKinds {
                path: path.clone(),
                kinds: FrameKind::list(&kinds),
                key: FrameKind::mix_keys(&kinds).1,
            });
        }
        for refusal in refusals {
            assert_eq!(english(&refusal.text()), refusal.to_string(), "{refusal:?}");
        }
    }
}

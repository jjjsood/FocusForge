// SPDX-License-Identifier: GPL-3.0-only

//! The native folder/file picker. [`crate::picker::request`] runs the blocking
//! `rfd::FileDialog` on its own thread and delivers the answer on the event
//! loop, so the window keeps repainting while the dialog is up. macOS keeps
//! the blocking call on the main thread, which AppKit requires and which
//! keeps slint-ui/slint#12437 (macOS-only, an async dialog left open during
//! a drag) away.
//!
//! rfd 0.17.2's own risk
//! (<https://github.com/PolyMeilex/rfd/issues/320>): a cancelled dialog and
//! "no dialog backend available" both return `None` here. Either way
//! nothing opens and the empty state stays on screen.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::entry::RAW_EXTENSIONS;
use crate::job::{ExportFormat, JPEG_EXTENSIONS, TIFF_EXTENSIONS};
use crate::texts::{Text, TextKey};

/// The words one dialog opens with, in the window's language.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DialogWords {
    pub title: String,
    /// The file type filter names, in the order the filters are added.
    pub filters: Vec<String>,
}

/// A dialog titled as `words` say, each filter name over the extension list
/// at the same position.
fn worded<E: ToString>(words: &DialogWords, extensions: &[&[E]]) -> rfd::FileDialog {
    words.filters.iter().zip(extensions).fold(
        rfd::FileDialog::new().set_title(&words.title),
        |dialog, (name, extensions)| dialog.add_filter(name, extensions),
    )
}

/// Opens the OS folder picker. `None` on cancel (or a missing dialog
/// backend, rfd#320).
pub fn pick_entry(words: &DialogWords) -> Option<PathBuf> {
    worded::<&str>(words, &[]).pick_folder()
}

/// `folder` or, while that does not exist, its nearest existing parent.
fn nearest_folder(folder: &Path) -> Option<&Path> {
    folder.ancestors().find(|path| path.is_dir())
}

/// [`pick_entry`], opening in `folder` or, while that does not exist, its
/// nearest existing parent.
pub fn pick_folder_at(folder: &Path, words: &DialogWords) -> Option<PathBuf> {
    let dialog = worded::<&str>(words, &[]);
    match nearest_folder(folder) {
        Some(start) => dialog.set_directory(start),
        None => dialog,
    }
    .pick_folder()
}

/// Opens the OS file picker filtered to `.ffp` -- reopening a saved
/// project.
pub fn pick_project(words: &DialogWords) -> Option<PathBuf> {
    worded(words, &[&["ffp"]]).pick_file()
}

static SAVE_FOLDER: OnceLock<PathBuf> = OnceLock::new();

/// Sends every later project save and image export to `dir`, under its
/// proposed file name, with no dialog. Set once per process; a second call
/// is ignored.
pub fn set_save_folder(dir: PathBuf) {
    let _ = SAVE_FOLDER.set(dir);
}

/// `proposed`'s file name inside the save folder; `None` when no save folder
/// is set.
pub fn in_save_folder(proposed: &Path) -> Option<PathBuf> {
    Some(SAVE_FOLDER.get()?.join(proposed.file_name()?))
}

/// Opens the OS save dialog filtered to `.ffp`, starting at `proposed`'s
/// directory and name. A chosen name without the extension gets it, since
/// GTK's dialog does not add it. `None` on cancel (or a missing dialog
/// backend, rfd#320). A set save folder answers without a dialog.
pub fn pick_save_project(proposed: &Path, words: &DialogWords) -> Option<PathBuf> {
    if let Some(path) = in_save_folder(proposed) {
        return Some(path);
    }
    let mut dialog = worded(words, &[&["ffp"]]);
    if let Some(dir) = proposed.parent() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = proposed.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }
    let path = dialog.save_file()?;
    if path.extension().is_some_and(|ext| ext == "ffp") {
        Some(path)
    } else {
        let mut name = path.file_name()?.to_os_string();
        name.push(".ffp");
        Some(path.with_file_name(name))
    }
}

/// Opens the OS save dialog filtered to `format`, starting at `proposed`'s
/// directory and name -- the export modal's own destination picker,
/// mirroring [`pick_save_project`]. A chosen name that does not carry one
/// of the format's extensions gets the preferred one appended. `None` on
/// cancel (or a missing dialog backend, rfd#320). A set save folder answers
/// without a dialog.
pub fn pick_save_image(
    proposed: &Path,
    format: ExportFormat,
    words: &DialogWords,
) -> Option<PathBuf> {
    if let Some(path) = in_save_folder(proposed) {
        return Some(path);
    }
    let mut dialog = worded(words, &[format.extensions()]);
    if let Some(dir) = proposed.parent() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = proposed.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }
    ensure_extension(dialog.save_file()?, format)
}

/// `path` unchanged when it already carries one of `format`'s extensions
/// (case-insensitive), the preferred one appended to its file name
/// otherwise.
fn ensure_extension(path: PathBuf, format: ExportFormat) -> Option<PathBuf> {
    if ExportFormat::from_extension(&path) == Some(format) {
        Some(path)
    } else {
        let mut name = path.file_name()?.to_os_string();
        name.push(".");
        name.push(format.extension());
        Some(path.with_file_name(name))
    }
}

/// Opens the OS file picker, multi-select, on every supported image, with
/// TIFF images, JPEG images and camera RAW as narrower filters -- the
/// `Images` panel's Add path. `None` on cancel (or a missing dialog backend,
/// rfd#320), the same as its two siblings.
pub fn pick_frames(words: &DialogWords) -> Option<Vec<PathBuf>> {
    with_frame_filters(words).pick_files()
}

/// `extensions` in lower and upper case: portal filters are case-sensitive
/// globs, and camera files often carry upper-case extensions.
fn both_cases(extensions: &[&str]) -> Vec<String> {
    extensions
        .iter()
        .flat_map(|ext| [ext.to_string(), ext.to_uppercase()])
        .collect()
}

/// The extension lists of the files the entry path reads as frames: all of
/// them first, since Linux and Windows dialogs open on the first filter, then
/// one per kind.
fn frame_filters() -> [Vec<String>; 4] {
    [
        both_cases(&[TIFF_EXTENSIONS, JPEG_EXTENSIONS, RAW_EXTENSIONS].concat()),
        both_cases(TIFF_EXTENSIONS),
        both_cases(JPEG_EXTENSIONS),
        both_cases(RAW_EXTENSIONS),
    ]
}

fn with_frame_filters(words: &DialogWords) -> rfd::FileDialog {
    worded(words, &frame_filters().each_ref().map(Vec::as_slice))
}

/// Opens the OS file picker, multi-select, on every supported image, with
/// TIFF images, JPEG images and camera RAW as narrower filters -- the empty
/// state's `Open…`. `None` on cancel (or a missing dialog backend, rfd#320).
pub fn pick_images(words: &DialogWords) -> Option<Vec<PathBuf>> {
    with_frame_filters(words).pick_files()
}

/// Which dialog [`request`] opens.
#[derive(Debug, Clone, PartialEq)]
pub enum DialogRequest {
    /// The folder picker.
    Entry,
    /// The folder picker, starting at the proposed folder.
    FolderAt(PathBuf),
    /// The `.ffp` file picker.
    Project,
    /// The multi-select frame picker, opening on TIFF, JPEG and camera RAW
    /// together.
    Frames,
    /// The multi-select picker that starts a project, opening on TIFF, JPEG
    /// and camera RAW together.
    Images,
    /// The project save dialog, starting at the proposed path.
    SaveProject(PathBuf),
    /// The image export dialog, starting at the proposed path.
    SaveImage(PathBuf, ExportFormat),
}

impl DialogRequest {
    /// The catalog texts of the dialog's title and of its filter names, in the
    /// order the filters are added.
    pub(crate) fn texts(&self) -> (Text, Vec<Text>) {
        let (title, filters): (TextKey, &[TextKey]) = match self {
            Self::Entry | Self::FolderAt(_) => (TextKey::DialogChooseFolder, &[]),
            Self::Project => (TextKey::DialogOpenProject, &[TextKey::FilterProject]),
            Self::SaveProject(_) => (TextKey::SaveProject, &[TextKey::FilterProject]),
            Self::Frames => (TextKey::DialogAddFrames, FRAME_FILTER_KEYS),
            Self::Images => (TextKey::DialogOpenImages, FRAME_FILTER_KEYS),
            Self::SaveImage(_, format) => {
                let filter =
                    Text::new(TextKey::FilterFormatImage).value(format.id().to_uppercase());
                return (Text::new(TextKey::DialogExportImage), vec![filter]);
            }
        };
        (
            Text::new(title),
            filters.iter().map(|&key| Text::new(key)).collect(),
        )
    }
}

/// The names of [`frame_filters`]' lists, in their order.
const FRAME_FILTER_KEYS: &[TextKey] = &[
    TextKey::FilterAllImages,
    TextKey::FilterTiff,
    TextKey::FilterJpeg,
    TextKey::FilterRaw,
];

/// A dialog's answer: `None` on cancel, otherwise the chosen paths -- one
/// for every kind but [`DialogRequest::Frames`] and [`DialogRequest::Images`].
pub type DialogAnswer = Option<Vec<PathBuf>>;

type Continuation = Box<dyn FnOnce(DialogAnswer)>;

thread_local! {
    /// The open dialog's continuation, on the thread that asked.
    static OPEN_DIALOG: RefCell<Option<Continuation>> = const { RefCell::new(None) };
}

fn run(request: DialogRequest, words: DialogWords) -> DialogAnswer {
    let one = |path: Option<PathBuf>| path.map(|path| vec![path]);
    let words = &words;
    match request {
        DialogRequest::Entry => one(pick_entry(words)),
        DialogRequest::FolderAt(folder) => one(pick_folder_at(&folder, words)),
        DialogRequest::Project => one(pick_project(words)),
        DialogRequest::Frames => pick_frames(words),
        DialogRequest::Images => pick_images(words),
        DialogRequest::SaveProject(proposed) => one(pick_save_project(&proposed, words)),
        DialogRequest::SaveImage(proposed, format) => {
            one(pick_save_image(&proposed, format, words))
        }
    }
}

/// Opens `request`'s dialog with `words` and later calls `answer` on the event
/// loop with the result. `false` -- and nothing opens -- while another dialog
/// is open.
pub fn request(
    request: DialogRequest,
    words: DialogWords,
    answer: impl FnOnce(DialogAnswer) + 'static,
) -> bool {
    let dispatch = if cfg!(target_os = "macos") {
        Dispatch::Inline
    } else {
        Dispatch::Thread
    };
    request_with(request, words, answer, dispatch, run, |deliver| {
        // The loop only refuses once it has stopped; no one is left to answer.
        let _ = slint::invoke_from_event_loop(deliver);
    })
}

/// Where a dialog runs.
enum Dispatch {
    Inline,
    Thread,
}

/// [`request`] with the dialog runner and the event-loop hand-off supplied.
/// The caller picks where `run` executes: on the calling thread, answering
/// before the call returns, or on a spawned thread whose answer `post` hands
/// back; `post` must make the closure it is given run on the calling thread.
fn request_with(
    request: DialogRequest,
    words: DialogWords,
    answer: impl FnOnce(DialogAnswer) + 'static,
    dispatch: Dispatch,
    run: impl FnOnce(DialogRequest, DialogWords) -> DialogAnswer + Send + 'static,
    post: impl FnOnce(Box<dyn FnOnce() + Send>) + Send + 'static,
) -> bool {
    if OPEN_DIALOG.with(|slot| slot.borrow().is_some()) {
        return false;
    }
    OPEN_DIALOG.with(|slot| *slot.borrow_mut() = Some(Box::new(answer)));
    // The slot empties before the continuation runs, so it may ask again.
    fn deliver(answer: DialogAnswer) {
        let continuation = OPEN_DIALOG.with(|slot| slot.borrow_mut().take());
        if let Some(continuation) = continuation {
            continuation(answer);
        }
    }
    match dispatch {
        Dispatch::Inline => deliver(run(request, words)),
        Dispatch::Thread => {
            let spawned = std::thread::Builder::new()
                .name("file-dialog".into())
                .spawn(move || {
                    let answer = run(request, words);
                    post(Box::new(move || deliver(answer)));
                });
            if spawned.is_err() {
                deliver(None);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_extension_follows_each_format() {
        let cases = [
            ("/o/a", ExportFormat::Png, "/o/a.png"),
            ("/o/a", ExportFormat::Jpeg, "/o/a.jpg"),
            ("/o/a.TIFF", ExportFormat::Tiff, "/o/a.TIFF"),
            ("/o/a.PNG", ExportFormat::Png, "/o/a.PNG"),
            ("/o/a.JPEG", ExportFormat::Jpeg, "/o/a.JPEG"),
            ("/o/a.jpg", ExportFormat::Jpeg, "/o/a.jpg"),
            ("/o/x.png", ExportFormat::Tiff, "/o/x.png.tif"),
            ("/o/x.jpg", ExportFormat::Png, "/o/x.jpg.png"),
            ("/o/x.tif", ExportFormat::Jpeg, "/o/x.tif.jpg"),
        ];
        for (given, format, expected) in cases {
            assert_eq!(
                ensure_extension(PathBuf::from(given), format),
                Some(PathBuf::from(expected)),
                "{given} under {format:?}"
            );
        }
    }

    #[test]
    fn frame_filters_open_on_every_frame_extension() {
        let filters = frame_filters();
        let first = &filters[0];
        assert_eq!(
            first[0], "tif",
            "Windows takes the default extension from it"
        );
        let mut offered: Vec<&str> = first.iter().map(String::as_str).collect();
        offered.sort_unstable();
        let mut expected: Vec<String> = [TIFF_EXTENSIONS, JPEG_EXTENSIONS, RAW_EXTENSIONS]
            .into_iter()
            .flatten()
            .flat_map(|ext| [ext.to_string(), ext.to_uppercase()])
            .collect();
        expected.sort_unstable();
        expected.dedup();
        assert_eq!(offered, expected, "each frame extension exactly once");
        assert!(!offered.contains(&"png") && !offered.contains(&"PNG"));
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn frame_filters_follow_the_union_with_one_per_kind() {
        for request in [DialogRequest::Frames, DialogRequest::Images] {
            let (_, names) = request.texts();
            let keys: Vec<TextKey> = names.iter().map(|name| name.key).collect();
            assert_eq!(
                keys,
                [
                    TextKey::FilterAllImages,
                    TextKey::FilterTiff,
                    TextKey::FilterJpeg,
                    TextKey::FilterRaw,
                ],
                "{request:?}"
            );
        }
        assert_eq!(
            frame_filters()[1..],
            [
                both_cases(TIFF_EXTENSIONS),
                both_cases(JPEG_EXTENSIONS),
                both_cases(RAW_EXTENSIONS),
            ]
        );
    }

    #[test]
    fn ensure_extension_appends_only_when_missing() {
        assert_eq!(
            ensure_extension(PathBuf::from("/out/mantis"), ExportFormat::Tiff),
            Some(PathBuf::from("/out/mantis.tif"))
        );
        assert_eq!(
            ensure_extension(PathBuf::from("/out/mantis.tif"), ExportFormat::Tiff),
            Some(PathBuf::from("/out/mantis.tif"))
        );
        assert_eq!(
            ensure_extension(PathBuf::from("/out/mantis.TIFF"), ExportFormat::Tiff),
            Some(PathBuf::from("/out/mantis.TIFF"))
        );
        assert_eq!(
            ensure_extension(PathBuf::from("/out/mantis.png"), ExportFormat::Tiff),
            Some(PathBuf::from("/out/mantis.png.tif"))
        );
    }

    type Posted = Box<dyn FnOnce() + Send>;

    /// The answer the fake runner gives for `request`: two paths for
    /// `Frames` and `Images`, none for the saves, one path otherwise.
    fn fake_answer(request: &DialogRequest) -> Option<Vec<PathBuf>> {
        match request {
            DialogRequest::Entry => Some(vec![PathBuf::from("/pick/folder")]),
            DialogRequest::FolderAt(folder) => Some(vec![folder.join("picked")]),
            DialogRequest::Project => Some(vec![PathBuf::from("/pick/a.ffp")]),
            DialogRequest::Frames | DialogRequest::Images => {
                Some(vec![PathBuf::from("/f/1.tif"), PathBuf::from("/f/2.tif")])
            }
            DialogRequest::SaveProject(_) | DialogRequest::SaveImage(..) => None,
        }
    }

    fn all_requests() -> Vec<DialogRequest> {
        vec![
            DialogRequest::Entry,
            DialogRequest::FolderAt(PathBuf::from("/shoots")),
            DialogRequest::Project,
            DialogRequest::Frames,
            DialogRequest::Images,
            DialogRequest::SaveProject(PathBuf::from("/p/a.ffp")),
            DialogRequest::SaveImage(PathBuf::from("/p/a.png"), ExportFormat::Png),
        ]
    }

    /// Words whose title and filter name `request`.
    fn words_for(request: &DialogRequest) -> DialogWords {
        DialogWords {
            title: format!("{request:?}"),
            filters: vec![format!("files of {request:?}")],
        }
    }

    #[test]
    fn folder_dialog_starts_at_the_nearest_existing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        for (folder, start) in [
            (dir.path().to_path_buf(), dir.path()),
            (dir.path().join("not/made/yet"), dir.path()),
            (file.join("under"), dir.path()),
        ] {
            assert_eq!(nearest_folder(&folder), Some(start), "{folder:?}");
        }
        assert_eq!(nearest_folder(Path::new("")), None);
    }

    #[test]
    fn image_filters_list_each_extension_in_both_cases() {
        assert_eq!(both_cases(&["tif", "tiff"]), ["tif", "TIF", "tiff", "TIFF"]);
    }

    #[test]
    fn dialog_request_returns_before_the_answer() {
        for request in all_requests() {
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let (post_tx, post_rx) = std::sync::mpsc::channel::<Posted>();
            let got = std::rc::Rc::new(std::cell::RefCell::new(None));
            let sink = got.clone();
            let expected = fake_answer(&request);
            let accepted = request_with(
                request.clone(),
                words_for(&request),
                move |answer| *sink.borrow_mut() = Some(answer),
                Dispatch::Thread,
                move |asked, words| {
                    assert_eq!(words, words_for(&asked));
                    assert_eq!(std::thread::current().name(), Some("file-dialog"));
                    gate.recv().expect("the test releases the dialog");
                    fake_answer(&asked)
                },
                move |closure| post_tx.send(closure).expect("the test holds the receiver"),
            );
            assert!(accepted, "{request:?} was accepted");
            assert!(
                got.borrow().is_none(),
                "{request:?}: nothing answered while the dialog is open"
            );
            release.send(()).unwrap();
            let posted = post_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the answer is posted");
            assert!(
                got.borrow().is_none(),
                "{request:?}: posting is not delivering"
            );
            posted();
            assert_eq!(*got.borrow(), Some(expected), "{request:?}");
        }
    }

    #[test]
    fn second_dialog_request_is_ignored_while_one_is_open() {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let (post_tx, post_rx) = std::sync::mpsc::channel::<Posted>();
        let first = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = first.clone();
        assert!(request_with(
            DialogRequest::Entry,
            DialogWords::default(),
            move |answer| sink.borrow_mut().push(answer),
            Dispatch::Thread,
            move |asked, _| {
                assert_eq!(std::thread::current().name(), Some("file-dialog"));
                gate.recv().unwrap();
                fake_answer(&asked)
            },
            move |closure| post_tx.send(closure).unwrap(),
        ));
        let accepted = request_with(
            DialogRequest::Project,
            DialogWords::default(),
            |_| panic!("the ignored request's continuation never runs"),
            Dispatch::Thread,
            |_, _| panic!("the ignored request's dialog never opens"),
            |_| panic!("the ignored request posts nothing"),
        );
        assert!(!accepted);
        release.send(()).unwrap();
        post_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()();
        assert_eq!(*first.borrow(), vec![fake_answer(&DialogRequest::Entry)]);

        let third = std::rc::Rc::new(std::cell::RefCell::new(None));
        let sink = third.clone();
        let (post_tx, post_rx) = std::sync::mpsc::channel::<Posted>();
        assert!(request_with(
            DialogRequest::Frames,
            DialogWords::default(),
            move |answer| *sink.borrow_mut() = Some(answer),
            Dispatch::Thread,
            |asked, _| fake_answer(&asked),
            move |closure| post_tx.send(closure).unwrap(),
        ));
        post_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()();
        assert_eq!(*third.borrow(), Some(fake_answer(&DialogRequest::Frames)));
    }

    #[test]
    fn inline_dispatch_answers_before_returning() {
        for request in all_requests() {
            let (ran_on, ran_rx) = std::sync::mpsc::channel();
            let got = std::rc::Rc::new(std::cell::RefCell::new(None));
            let sink = got.clone();
            let again = std::rc::Rc::new(std::cell::Cell::new(false));
            let asked_again = again.clone();
            let expected = fake_answer(&request);
            let accepted = request_with(
                request.clone(),
                words_for(&request),
                move |answer| {
                    *sink.borrow_mut() = Some(answer);
                    asked_again.set(request_with(
                        DialogRequest::Entry,
                        DialogWords::default(),
                        |_| {},
                        Dispatch::Inline,
                        |_, _| None,
                        |_| panic!("an inline dialog posts nothing"),
                    ));
                },
                Dispatch::Inline,
                move |asked, words| {
                    assert_eq!(words, words_for(&asked));
                    ran_on.send(std::thread::current().id()).unwrap();
                    fake_answer(&asked)
                },
                |_| panic!("an inline dialog posts nothing"),
            );
            assert!(accepted, "{request:?} was accepted");
            assert_eq!(*got.borrow(), Some(expected), "{request:?}: answered");
            assert_eq!(ran_rx.try_recv(), Ok(std::thread::current().id()));
            assert!(again.get(), "{request:?}: the continuation may ask again");
        }
    }
}

// SPDX-License-Identifier: GPL-3.0-only

//! `capture-log.ndjson`: the per-frame rail position log a capture run writes
//! beside its frames. One JSON object per line, appended in shot order. The
//! first line is a `run` record holding the target positions; every later
//! line is a `shot` record. Positions are integer nanometres.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::manifest::{SecondAxisValue, SourceCapture};

/// File name of the log inside a capture folder.
pub const CAPTURE_LOG: &str = "capture-log.ndjson";

/// Format version of the `run` record.
pub const CAPTURE_LOG_VERSION: u32 = 1;

/// Where a logged position comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionProvenance {
    /// The controller reports where the axis is.
    Read,
    /// The backend sums the steps it commanded. The position is an estimate:
    /// missed steps are invisible, and a move "arrives" when its commanded
    /// travel time has elapsed.
    #[default]
    Counted,
}

/// One completed shot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShotRecord {
    /// Index into the target list of the shot's own pass: the run's for the
    /// main pass, the pass's re-shoot list for a re-shoot pass.
    pub index: usize,
    /// 0 for the main pass, n for re-shoot pass n.
    pub pass: u32,
    pub target_nm: i64,
    pub reported_nm: i64,
    pub provenance: PositionProvenance,
    pub unix_ms: u64,
    /// File name of the frame the shot delivered, if a frame source did.
    pub frame: Option<String>,
    /// Where the second axis stood for this shot, when the run had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_axis: Option<SecondAxisValue>,
}

/// One line of the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum CaptureRecord {
    Run { version: u32, targets_nm: Vec<i64> },
    Shot(ShotRecord),
}

/// A parsed log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureLog {
    pub targets_nm: Vec<i64>,
    /// In file order.
    pub shots: Vec<ShotRecord>,
    /// Bytes up to and including the last complete line; anything after is a
    /// torn write.
    pub intact_len: u64,
}

/// Why a log could not be read.
#[derive(Debug, thiserror::Error)]
pub enum CaptureLogError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{}: line {line}: {message}", path.display())]
    Line {
        path: PathBuf,
        line: usize,
        message: String,
    },
    #[error("{}: the log does not start with a run record", path.display())]
    MissingRun { path: PathBuf },
}

/// Reads the log at `path`. A last line without its newline is a torn write
/// and is ignored; any other line that does not parse is refused.
pub fn read(path: &Path) -> Result<CaptureLog, CaptureLogError> {
    let bytes = std::fs::read(path).map_err(|source| CaptureLogError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let intact_len = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let line_error = |line: usize, message: String| CaptureLogError::Line {
        path: path.to_path_buf(),
        line,
        message,
    };
    let mut targets_nm = None;
    let mut shots = Vec::new();
    for (number, line) in bytes[..intact_len]
        .split_inclusive(|&b| b == b'\n')
        .enumerate()
    {
        let record: CaptureRecord =
            serde_json::from_slice(line).map_err(|e| line_error(number + 1, e.to_string()))?;
        match (record, &targets_nm) {
            (
                CaptureRecord::Run {
                    version,
                    targets_nm: t,
                },
                None,
            ) => {
                if version != CAPTURE_LOG_VERSION {
                    return Err(line_error(
                        number + 1,
                        format!("unsupported log version {version}"),
                    ));
                }
                targets_nm = Some(t);
            }
            (CaptureRecord::Run { .. }, Some(_)) => {
                return Err(line_error(number + 1, "a second run record".to_string()));
            }
            (CaptureRecord::Shot(shot), Some(_)) => shots.push(shot),
            (CaptureRecord::Shot(_), None) => {
                return Err(CaptureLogError::MissingRun {
                    path: path.to_path_buf(),
                });
            }
        }
    }
    let targets_nm = targets_nm.ok_or_else(|| CaptureLogError::MissingRun {
        path: path.to_path_buf(),
    })?;
    Ok(CaptureLog {
        targets_nm,
        shots,
        intact_len: intact_len as u64,
    })
}

/// What the logs beside a list of frames say about them.
#[derive(Debug, Clone, Default)]
pub struct FrameMatch {
    /// One entry per frame, in the order given.
    pub captures: Vec<Option<SourceCapture>>,
    pub warnings: Vec<CaptureLogWarning>,
}

/// Where a capture log and its folder disagree. None of these stops a stack.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CaptureLogWarning {
    /// The log cannot be parsed; none of its folder's frames get a position.
    #[error("{0}; no rail positions stored")]
    Unreadable(Arc<CaptureLogError>),
    /// A frame of the list has no entry in the log.
    #[error("{}: no entry for frame {frame}; it is stored without a rail position", log.display())]
    NotLogged { log: PathBuf, frame: String },
    /// An entry names a file the log's folder does not hold.
    #[error("{}: names frame {frame}, which is not in the folder", log.display())]
    MissingFrame { log: PathBuf, frame: String },
}

/// The last shot logged for each frame file name; shots without a frame are
/// skipped.
fn shots_by_frame(log: &CaptureLog) -> BTreeMap<&str, &ShotRecord> {
    log.shots
        .iter()
        .filter_map(|shot| Some((shot.frame.as_deref()?, shot)))
        .collect()
}

fn folder_of(frame: &Path) -> &Path {
    frame.parent().unwrap_or(Path::new(""))
}

/// Matches `frames` to the shots of the `capture-log.ndjson` beside them, by
/// file name. A folder without a log contributes nothing and no warning.
pub fn match_frames(frames: &[PathBuf]) -> FrameMatch {
    let mut folders: BTreeMap<&Path, Vec<usize>> = BTreeMap::new();
    for (index, frame) in frames.iter().enumerate() {
        folders.entry(folder_of(frame)).or_default().push(index);
    }
    let mut matched = FrameMatch {
        captures: vec![None; frames.len()],
        warnings: Vec::new(),
    };
    for (folder, indices) in folders {
        let log_path = folder.join(CAPTURE_LOG);
        if !log_path.is_file() {
            continue;
        }
        let log = match read(&log_path) {
            Ok(log) => log,
            Err(error) => {
                matched
                    .warnings
                    .push(CaptureLogWarning::Unreadable(Arc::new(error)));
                continue;
            }
        };
        let shots = shots_by_frame(&log);
        for index in indices {
            let name = frames[index]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match shots.get(name.as_str()) {
                Some(shot) => {
                    matched.captures[index] = Some(SourceCapture {
                        position_nm: shot.reported_nm,
                        provenance: shot.provenance,
                        second_axis: shot.second_axis.clone(),
                    });
                }
                None => matched.warnings.push(CaptureLogWarning::NotLogged {
                    log: log_path.clone(),
                    frame: name,
                }),
            }
        }
        for name in shots.keys().filter(|name| !folder.join(name).is_file()) {
            matched.warnings.push(CaptureLogWarning::MissingFrame {
                log: log_path.clone(),
                frame: (*name).to_string(),
            });
        }
    }
    matched
}

/// `frames` sorted by logged rail position in the run's direction, or `None`
/// unless one readable log beside them has an entry for every frame. The sort
/// is stable: frames at one position, and the main pass among a re-shot
/// frame's neighbours, keep the order given.
pub fn rail_order(frames: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let folder = folder_of(frames.first()?);
    if frames.iter().any(|frame| folder_of(frame) != folder) {
        return None;
    }
    let log = read(&folder.join(CAPTURE_LOG)).ok()?;
    let shots = shots_by_frame(&log);
    let mut keyed: Vec<(i64, &PathBuf)> = frames
        .iter()
        .map(|frame| {
            let shot = shots.get(frame.file_name()?.to_str()?)?;
            Some((shot.reported_nm, frame))
        })
        .collect::<Option<_>>()?;
    let descending = matches!(
        (log.targets_nm.first(), log.targets_nm.last()),
        (Some(first), Some(last)) if last < first
    );
    keyed.sort_by(|a, b| {
        if descending {
            b.0.cmp(&a.0)
        } else {
            a.0.cmp(&b.0)
        }
    });
    Some(keyed.into_iter().map(|(_, frame)| frame.clone()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(index: usize) -> CaptureRecord {
        CaptureRecord::Shot(ShotRecord {
            index,
            pass: 0,
            target_nm: 100_000 * index as i64,
            reported_nm: 100_000 * index as i64 + 3,
            provenance: PositionProvenance::Counted,
            unix_ms: 1_700_000_000_000 + index as u64,
            frame: index
                .is_multiple_of(2)
                .then(|| format!("frame-{index:04}.tif")),
            second_axis: None,
        })
    }

    fn run() -> CaptureRecord {
        CaptureRecord::Run {
            version: CAPTURE_LOG_VERSION,
            targets_nm: vec![0, 100_000, 200_000],
        }
    }

    fn lines(records: &[CaptureRecord]) -> String {
        records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect()
    }

    fn write(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CAPTURE_LOG);
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn capture_log_round_trips_the_written_records() {
        let text = lines(&[run(), shot(0), shot(1), shot(2)]);
        let (_dir, path) = write(&text);
        let log = read(&path).unwrap();
        assert_eq!(log.targets_nm, vec![0, 100_000, 200_000]);
        assert_eq!(log.shots.len(), 3);
        assert_eq!(CaptureRecord::Shot(log.shots[1].clone()), shot(1));
        assert_eq!(log.shots[2].frame.as_deref(), Some("frame-0002.tif"));
        assert_eq!(log.intact_len, text.len() as u64);
    }

    #[test]
    fn capture_log_record_shape_is_tagged_and_flat() {
        let json = serde_json::to_string(&shot(1)).unwrap();
        assert_eq!(
            json,
            r#"{"record":"shot","index":1,"pass":0,"target_nm":100000,"reported_nm":100003,"provenance":"counted","unix_ms":1700000000001,"frame":null}"#
        );
        assert_eq!(
            serde_json::to_string(&run()).unwrap(),
            r#"{"record":"run","version":1,"targets_nm":[0,100000,200000]}"#
        );
    }

    #[test]
    fn capture_log_ignores_a_torn_last_line() {
        let whole = lines(&[run(), shot(0)]);
        let torn = serde_json::to_string(&shot(1)).unwrap();
        let (_dir, path) = write(&format!("{whole}{}", &torn[..torn.len() / 2]));
        let log = read(&path).unwrap();
        assert_eq!(log.shots.len(), 1);
        assert_eq!(log.intact_len, whole.len() as u64);
    }

    #[test]
    fn capture_log_ignores_a_complete_line_missing_its_newline() {
        let whole = lines(&[run(), shot(0)]);
        let unterminated = serde_json::to_string(&shot(1)).unwrap();
        let (_dir, path) = write(&format!("{whole}{unterminated}"));
        assert_eq!(read(&path).unwrap().shots.len(), 1);
    }

    #[test]
    fn capture_log_refuses_a_bad_line_in_the_middle_by_line_number() {
        let text = format!(
            "{}not json\n{}",
            lines(&[run(), shot(0)]),
            lines(&[shot(1)])
        );
        let (_dir, path) = write(&text);
        match read(&path) {
            Err(CaptureLogError::Line { line, .. }) => assert_eq!(line, 3),
            other => panic!("expected a line error, got {other:?}"),
        }
    }

    #[test]
    fn capture_log_refuses_a_log_without_a_run_record() {
        for text in [String::new(), lines(&[shot(0)]), "\n".to_string()] {
            let (_dir, path) = write(&text);
            assert!(
                matches!(
                    read(&path),
                    Err(CaptureLogError::MissingRun { .. } | CaptureLogError::Line { .. })
                ),
                "{text:?}"
            );
        }
        let (_dir, path) = write(&lines(&[shot(0)]));
        assert!(matches!(
            read(&path),
            Err(CaptureLogError::MissingRun { .. })
        ));
    }

    #[test]
    fn capture_log_refuses_a_second_run_record_and_an_unknown_version() {
        let (_dir, path) = write(&lines(&[run(), run()]));
        assert!(matches!(
            read(&path),
            Err(CaptureLogError::Line { line: 2, .. })
        ));
        let (_dir, path) = write("{\"record\":\"run\",\"version\":2,\"targets_nm\":[]}\n");
        assert!(matches!(
            read(&path),
            Err(CaptureLogError::Line { line: 1, .. })
        ));
    }

    #[test]
    fn capture_log_reports_a_missing_file_as_io() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            read(&dir.path().join(CAPTURE_LOG)),
            Err(CaptureLogError::Io { .. })
        ));
    }

    fn named_shot(frame: &str, reported_nm: i64, provenance: PositionProvenance) -> CaptureRecord {
        CaptureRecord::Shot(ShotRecord {
            index: 0,
            pass: 0,
            target_nm: reported_nm,
            reported_nm,
            provenance,
            unix_ms: 0,
            frame: Some(frame.to_string()),
            second_axis: None,
        })
    }

    fn folder_with(
        frames: &[&str],
        records: &[CaptureRecord],
    ) -> (tempfile::TempDir, Vec<PathBuf>) {
        let (dir, _) = write(&lines(records));
        let paths = frames
            .iter()
            .map(|name| {
                std::fs::write(dir.path().join(name), b"x").unwrap();
                dir.path().join(name)
            })
            .collect();
        (dir, paths)
    }

    #[test]
    fn match_frames_pairs_each_frame_with_its_own_shot() {
        use PositionProvenance::{Counted, Read};
        let (_dir, frames) = folder_with(
            &["a.tif", "b.tif"],
            &[
                run(),
                named_shot("b.tif", 7, Read),
                named_shot("a.tif", 3, Counted),
                named_shot("a.tif", 4, Counted),
            ],
        );
        let matched = match_frames(&frames);
        assert!(matched.warnings.is_empty());
        let positions: Vec<_> = matched
            .captures
            .iter()
            .map(|c| c.as_ref().map(|c| (c.position_nm, c.provenance)))
            .collect();
        assert_eq!(positions, vec![Some((4, Counted)), Some((7, Read))]);
    }

    #[test]
    fn match_frames_warns_on_unlogged_and_missing_frames() {
        use PositionProvenance::Counted;
        let (dir, frames) = folder_with(
            &["a.tif", "b.tif"],
            &[
                run(),
                named_shot("a.tif", 3, Counted),
                named_shot("99.tif", 9, Counted),
            ],
        );
        let matched = match_frames(&frames);
        assert!(matched.captures[0].is_some() && matched.captures[1].is_none());
        let log = dir.path().join(CAPTURE_LOG);
        assert!(matches!(
            matched.warnings.as_slice(),
            [
                CaptureLogWarning::NotLogged { log: l1, frame: f1 },
                CaptureLogWarning::MissingFrame { log: l2, frame: f2 },
            ] if l1 == &log && f1 == "b.tif" && l2 == &log && f2 == "99.tif"
        ));
    }

    #[test]
    fn match_frames_stores_nothing_for_an_unreadable_log_and_skips_a_missing_one() {
        let (dir, frames) = folder_with(&["a.tif"], &[run()]);
        std::fs::write(dir.path().join(CAPTURE_LOG), "not json\n").unwrap();
        let matched = match_frames(&frames);
        assert_eq!(matched.captures, vec![None]);
        assert!(matches!(
            matched.warnings.as_slice(),
            [CaptureLogWarning::Unreadable(e)] if matches!(**e, CaptureLogError::Line { line: 1, .. })
        ));

        let bare = tempfile::tempdir().unwrap();
        let matched = match_frames(&[bare.path().join("a.tif")]);
        assert_eq!(matched.captures, vec![None]);
        assert!(matched.warnings.is_empty());
    }

    #[test]
    fn second_axis_from_log() {
        use PositionProvenance::Counted;
        let at = |frame: &str, value: i64| {
            let CaptureRecord::Shot(mut shot) = named_shot(frame, 5, Counted) else {
                unreachable!()
            };
            shot.second_axis = Some(SecondAxisValue {
                value,
                unit: "degrees".to_string(),
            });
            CaptureRecord::Shot(shot)
        };
        let (_dir, frames) = folder_with(
            &["a.tif", "b.tif"],
            &[run(), at("a.tif", 90), named_shot("b.tif", 6, Counted)],
        );
        let matched = match_frames(&frames);
        assert!(matched.warnings.is_empty());
        let values: Vec<_> = matched
            .captures
            .iter()
            .map(|c| c.as_ref().unwrap().second_axis.clone())
            .collect();
        assert_eq!(
            values,
            [
                Some(SecondAxisValue {
                    value: 90,
                    unit: "degrees".to_string()
                }),
                None
            ]
        );
        let line = serde_json::to_string(&at("a.tif", -45)).unwrap();
        assert!(
            line.contains(r#""second_axis":{"value":-45,"unit":"degrees"}"#),
            "{line}"
        );
        assert!(
            !serde_json::to_string(&named_shot("b.tif", 6, Counted))
                .unwrap()
                .contains("second_axis")
        );
    }

    #[test]
    fn rail_order_needs_every_frame_logged() {
        use PositionProvenance::Counted;
        let (_dir, frames) = folder_with(
            &["a.tif", "b.tif", "c.tif"],
            &[
                run(),
                named_shot("a.tif", 0, Counted),
                named_shot("b.tif", 200_000, Counted),
                named_shot("c.tif", 100_000, Counted),
            ],
        );
        let names = |paths: Vec<PathBuf>| -> Vec<String> {
            paths
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            names(rail_order(&frames).unwrap()),
            ["a.tif", "c.tif", "b.tif"]
        );
        assert_eq!(
            rail_order(&frames[..2]).map(names).unwrap(),
            ["a.tif", "b.tif"]
        );
        std::fs::write(frames[0].parent().unwrap().join("d.tif"), b"x").unwrap();
        let mut more = frames.clone();
        more.push(frames[0].with_file_name("d.tif"));
        assert_eq!(rail_order(&more), None);
        assert_eq!(rail_order(&[]), None);
    }
}

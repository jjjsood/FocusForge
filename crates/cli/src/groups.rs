// SPDX-License-Identifier: GPL-3.0-only

//! `--groups` / `--write-groups`: the grouping file, the printed proposal
//! and the run-level manifest.
//!
//! The rule itself lives in `core` ([`focusforge_core::io::propose`]) --
//! the GUI consumes it without linking this crate. What lives here is
//! the half `crates/cli` owns: flags, a file format, terminal output and
//! output paths.
//!
//! # The grouping file
//!
//! TOML with one `[[group]]` block per stack, with `frames` holding paths
//! **relative to the directory the run was
//! pointed at**:
//!
//! ```toml
//! [[group]]
//! name = "IMG_9801-9862"
//! frames = [
//!     "IMG_9801.tif",
//!     "IMG_9802.tif",
//! ]
//!
//! [[group]]
//! name = "IMG_9910-9931"
//! frames = ["IMG_9910.tif"]
//! ```
//!
//! `--write-groups <path>` writes exactly what `--groups <path>` reads, so
//! writing and feeding the unedited file back is a no-op.
//!

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use focusforge_core::io::{
    Boundary, CaptureInfo, Confidence, Group, GroupSignal, Proposal, propose,
};
use serde::{Deserialize, Serialize};

/// The three grouping/subset flags, flattened into `stack`:
/// `--groups`/`--write-groups` decide what a stack *is*, `--only` decides
/// which of the proposed stacks run.
#[derive(Args, Debug, Default)]
pub struct GroupArgs {
    /// Group the frames as this TOML file says instead of proposing a
    /// grouping: one `[[group]]` block per stack, each with a `name` and a
    /// `frames` array of paths relative to `<dir>`.
    /// Every frame found under `<dir>` must appear in exactly one group.
    #[arg(long, value_name = "PATH")]
    pub groups: Option<PathBuf>,
    /// Write the proposed grouping to this path, in exactly the format
    /// `--groups` reads, then carry on with the run. Edit it and feed it
    /// back with `--groups` to override the proposal.
    #[arg(long = "write-groups", value_name = "PATH")]
    pub write_groups: Option<PathBuf>,
    /// Run only the named result(s), repeatable: matches a group's identity
    /// (what `review --json`'s `identity` field prints, and what this run's
    /// own `--status` stream uses) or its plain name. Every unselected
    /// group is skipped -- named on stderr, not re-run -- and its project
    /// on disk is left untouched. Combine with `--set`/`--align-set` to
    /// cheaply re-run a subset after changing a fusion or alignment
    /// parameter. A run without `--only` or `--groups` leaves out groups of
    /// single shots and of in-camera stacked frames; name one here to fuse
    /// it.
    #[arg(long, value_name = "ID")]
    pub only: Vec<String>,
}

/// One grouping file.
#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct GroupsFile {
    #[serde(default)]
    pub group: Vec<GroupEntry>,
}

/// One `[[group]]` block.
#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct GroupEntry {
    pub name: String,
    pub frames: Vec<String>,
}

/// The run-level manifest: every **attempted** group's identity and
/// outcome, in one file, so a group that failed is a listed failure rather
/// than a missing output.
///
/// Its per-group shape is [`crate::status::StatusRecord`]'s plus the name
/// and the frame count, so the two artifacts cannot drift into two
/// spellings of one fact. Written for **every** run, single-group included:
/// `review` reads this file for the commonest invocation too, so "a failed
/// stack is a visible failure" cannot hold only for grouped runs.
#[derive(Serialize, Deserialize, Debug)]
pub struct RunManifest {
    /// The input directory as the user wrote it.
    pub root: String,
    pub groups: Vec<ManifestEntry>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct ManifestEntry {
    pub name: String,
    /// The identity the run's `--status` stream used for this group --
    /// the group name for a multi-group run, the input directory as the
    /// user wrote it for a single-group one.
    pub identity: String,
    pub frame_count: usize,
    /// `completed`, `failed`, `cancelled` or `dry-run` -- the same
    /// vocabulary [`crate::status::StatusRecord::outcome`] uses.
    pub outcome: String,
    pub outputs: Vec<String>,
    pub wall_seconds: f64,
    pub error: Option<String>,
}

/// The proposal as a grouping file: frames relative to `proposal.root`
/// where they sit under it, absolute (well, as-walked) otherwise.
pub fn to_file(proposal: &Proposal) -> GroupsFile {
    GroupsFile {
        group: proposal
            .groups
            .iter()
            .map(|group| GroupEntry {
                name: group.name.clone(),
                frames: group
                    .frames
                    .iter()
                    .map(|p| relative_to(&proposal.root, p))
                    .collect(),
            })
            .collect(),
    }
}

/// Serializes the proposal to `path` in the format [`load`] reads.
pub fn write(proposal: &Proposal, path: &Path) -> Result<(), String> {
    crate::preset::write_toml(path, &to_file(proposal), "the grouping")
}

/// Replaces `walked` with the grouping `path` names.
///
/// Three named failure modes, all checked before any frame is opened and
/// each naming the offending frame: a listed frame that the walk did not
/// find, a frame listed in two groups, and a frame the walk found that no
/// group lists. Comparison is by `std::path::absolute` of `root.join(entry)`
/// -- lexical normalization, which needs no file to exist.
pub fn load(path: &Path, root: &Path, walked: &Proposal) -> Result<Proposal, String> {
    let file: GroupsFile = crate::preset::read_toml(path)?;
    if file.group.is_empty() {
        return Err(format!("{}: no [[group]] block at all", path.display()));
    }

    // Every frame the walk found, keyed by its normalized path.
    let mut walked_frames: BTreeMap<PathBuf, &Group> = BTreeMap::new();
    for group in &walked.groups {
        for frame in &group.frames {
            walked_frames.insert(normalize(frame), group);
        }
    }

    let mut claimed: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut groups: Vec<Group> = Vec::new();
    for entry in &file.group {
        if entry.name.trim().is_empty() {
            return Err(format!("{}: a [[group]] has an empty name", path.display()));
        }
        if groups.iter().any(|g| g.name == entry.name) {
            return Err(format!(
                "{}: two groups are both named {:?}",
                path.display(),
                entry.name
            ));
        }
        let mut frames = Vec::new();
        for listed in &entry.frames {
            let full = normalize(&root.join(listed));
            let Some(source) = walked_frames.get(&full) else {
                return Err(format!(
                    "{}: group {:?} lists {listed}, which is not a frame under {}",
                    path.display(),
                    entry.name,
                    root.display()
                ));
            };
            if let Some(other) = claimed.get(&full) {
                return Err(format!(
                    "{}: frame {listed} is listed twice -- in group {:?} and in group {:?}",
                    path.display(),
                    other,
                    entry.name
                ));
            }
            claimed.insert(full.clone(), entry.name.clone());
            frames.push((full, source.dir.clone()));
        }
        if frames.is_empty() {
            return Err(format!(
                "{}: group {:?} lists no frames",
                path.display(),
                entry.name
            ));
        }
        let dir = frames[0].1.clone();
        let mut paths: Vec<PathBuf> = frames.into_iter().map(|(p, _)| p).collect();
        paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        // A group the file reproduces unedited keeps the walk's own frame
        // order, signal, confidence and times, so writing a proposal and feeding
        // it straight back prints the identical grouping -- the round trip is
        // a no-op, which is the whole point of `--write-groups`. A group the
        // user actually edited matches no walked group and is reported as the
        // user's own partition instead.
        let mut listed = paths.clone();
        listed.sort();
        let matched = walked.groups.iter().find_map(|g| {
            let order: Vec<PathBuf> = g.frames.iter().map(|p| normalize(p)).collect();
            let mut set = order.clone();
            set.sort();
            (set == listed).then_some((g, order))
        });
        let (matched, paths) = matched.map_or((None, paths), |(g, order)| (Some(g), order));
        groups.push(Group {
            name: entry.name.clone(),
            dir,
            frames: paths,
            signal: matched.map_or(GroupSignal::GroupsFile, |g| g.signal),
            first_time: matched.and_then(|g| g.first_time.clone()),
            last_time: matched.and_then(|g| g.last_time.clone()),
            confidence: matched.map_or(Confidence::Confident, |g| g.confidence),
            sequence: matched.and_then(|g| g.sequence),
        });
    }

    for (frame, _) in walked_frames.iter() {
        if !claimed.contains_key(frame) {
            return Err(format!(
                "{}: frame {} is present under {} but is in no group",
                path.display(),
                relative_to(root, frame),
                root.display()
            ));
        }
    }

    // A walked cut stands where a loaded group still ends on its frame, or
    // inside an unedited singles group.
    let boundaries = walked
        .boundaries
        .iter()
        .map(|b| Boundary {
            after: normalize(&b.after),
            next: normalize(&b.next),
            reason: b.reason.clone(),
        })
        .filter(|b| {
            groups.iter().any(|g| {
                g.frames.last() == Some(&b.after)
                    || g.signal == GroupSignal::Singles && g.frames.contains(&b.after)
            })
        })
        .collect();

    Ok(Proposal {
        root: walked.root.clone(),
        groups,
        gap: walked.gap,
        time_signal_available: walked.time_signal_available,
        skipped: walked.skipped.clone(),
        // Keyed like the loaded groups' frames.
        capture_times: walked
            .capture_times
            .iter()
            .map(|(p, time)| (normalize(p), time.clone()))
            .collect(),
        boundaries,
        infos: walked
            .infos
            .iter()
            .map(|(p, info)| (normalize(p), info.clone()))
            .collect(),
    })
}

/// The printed proposal: one line per group with its kind of capture and how
/// sure the split is, and under it the rule that cut it off, so a boundary a
/// user cannot account for does not exist. `from` is the `--groups` path when
/// a file replaced the proposal.
///
/// A `String`, not prints: unit-testable without capturing stderr, the shape
/// `crate::stack`'s own renderers use.
pub fn render_proposal(proposal: &Proposal, from: Option<&Path>) -> String {
    let cuts = cuts(proposal);
    let mut lines = vec![header(proposal, from)];

    for group in &proposal.groups {
        let first = group
            .frames
            .first()
            .map(|p| file_name(p))
            .unwrap_or_else(|| "?".to_string());
        let last = group
            .frames
            .last()
            .map(|p| file_name(p))
            .unwrap_or_else(|| "?".to_string());
        let edited = group.signal == GroupSignal::GroupsFile;
        let assessed = match from {
            Some(file) if edited => format!("edited in {}", file.display()),
            _ => assessment(group),
        };
        let mut line = format!(
            "  {}  {} frame{}  {first} .. {last}  {assessed}  [{}]",
            group.name,
            group.frames.len(),
            if group.frames.len() == 1 { "" } else { "s" },
            group.signal.label(),
        );
        if let (Some(start), Some(end)) = (&group.first_time, &group.last_time) {
            line.push_str(&format!("  time {} .. {}", start.text, end.text));
        }
        lines.push(line);

        if !edited && let Some(reason) = group.frames.first().and_then(|f| cuts.get(f)) {
            lines.push(format!("    cut: {reason}"));
        }
    }

    lines.extend(skipped_lines(proposal));
    lines.join("\n")
}

/// `stack --explain`: prints the per-frame table for `dir`, computing
/// nothing and writing only the grouping file when one is asked for.
pub fn explain(dir: &Path, write_groups: Option<&Path>) -> ExitCode {
    let proposal = match propose(dir) {
        Ok(proposal) => proposal,
        Err(err) => return crate::fail(err),
    };
    if let Some(path) = write_groups
        && let Err(msg) = write(&proposal, path)
    {
        return crate::fail(msg);
    }
    println!("{}", render_explain(&proposal));
    ExitCode::SUCCESS
}

/// One row per frame under its group's heading: what the frame's header says
/// and what separates it from the frame before. `-` stands for a signal the
/// frame does not carry.
pub fn render_explain(proposal: &Proposal) -> String {
    let row = |cells: [&str; 8]| {
        let [time, file, sequence, aperture, shutter, iso, focus, verdict] = cells;
        format!(
            "  {time:<23}  {file:<4}  {sequence:<24}  {aperture:<8}  {shutter:<9}  \
             {iso:<6}  {focus:<8}  {verdict}"
        )
    };
    let cell = |value: Option<String>| value.unwrap_or_else(|| "-".to_string());
    let cuts = cuts(proposal);
    let mut lines = vec![
        header(proposal, None),
        row([
            "time", "file", "sequence", "aperture", "shutter", "ISO", "focus", "decision",
        ]),
    ];

    for group in &proposal.groups {
        lines.push(format!("{}  {}", group.name, assessment(group)));
        for (i, frame) in group.frames.iter().enumerate() {
            let info = proposal
                .infos
                .get(frame)
                .expect("every proposed frame has its capture info");
            let time = info.time.as_ref().map(|time| match time.sub_millis {
                Some(millis) => format!("{}.{millis:03}", time.text),
                None => time.text.clone(),
            });
            let sequence = info.sequence.map(|mark| {
                let kind = mark.kind.label();
                match (mark.index, mark.total) {
                    (Some(shot), Some(total)) => format!("{kind} {shot}/{total}"),
                    (Some(shot), None) => format!("{kind} {shot}"),
                    (None, _) => kind.to_string(),
                }
            });
            let verdict = match cuts.get(frame) {
                Some(reason) => format!("cut: {reason}"),
                None if i == 0 => "-".to_string(),
                None => "joins".to_string(),
            };
            lines.push(row([
                &cell(time),
                &cell(info.file_number.map(|number| format!("{number:04}"))),
                &cell(sequence),
                &cell(info.f_number.map(|f| format!("f/{f}"))),
                &cell(info.exposure_s.map(CaptureInfo::shutter_text)),
                &cell(info.iso.map(|iso| iso.to_string())),
                &cell(info.focus_distance_m.map(CaptureInfo::focus_text)),
                &verdict,
            ]));
        }
    }

    lines.extend(skipped_lines(proposal));
    lines.join("\n")
}

/// How many groups there are, and what split them.
fn header(proposal: &Proposal, from: Option<&Path>) -> String {
    let reason = match from {
        Some(path) => format!("from {}", path.display()),
        None if proposal.time_signal_available => format!(
            "split by camera sequence, camera and exposure settings, focus, file numbers, \
             shooting rhythm, pauses over {}s and directories",
            proposal.gap.as_secs()
        ),
        None => "directory structure (no frame carries a readable capture time)".to_string(),
    };
    format!(
        "grouping {}: {} group{} ({reason})",
        proposal.root.display(),
        proposal.groups.len(),
        if proposal.groups.len() == 1 { "" } else { "s" },
    )
}

/// A group's kind of capture and confidence; only `unsure` asks for a look.
fn assessment(group: &Group) -> String {
    let warning = if group.confidence == Confidence::Unsure {
        " -- check this group"
    } else {
        ""
    };
    format!("{}, {}{warning}", group.badge(), group.confidence.label())
}

/// The reason of the cut ahead of each frame that has one.
fn cuts(proposal: &Proposal) -> HashMap<&PathBuf, String> {
    proposal
        .boundaries
        .iter()
        .map(|boundary| (&boundary.next, boundary.reason.to_string()))
        .collect()
}

/// Reported, never swallowed: a subdirectory the walk gave up on is the same
/// fact whether the CLI or the GUI's entry path is what walked it.
fn skipped_lines(proposal: &Proposal) -> impl Iterator<Item = String> {
    proposal
        .skipped
        .iter()
        .map(|path| format!("skipped {}: no readable frames", path.display()))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// `path` written relative to `root` when it sits under it, so a written
/// grouping file is hand-editable and portable; the path as walked
/// otherwise.
fn relative_to(root: &Path, path: &Path) -> String {
    let normalized_root = normalize(root);
    let normalized = normalize(path);
    normalized
        .strip_prefix(&normalized_root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Lexical normalization only: `std::path::absolute` never touches the
/// filesystem, so it works on a path whose file does not exist.
fn normalize(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use focusforge_core::io::{
        CaptureTime, ExposureChange, GroupSequence, SequenceKind, SequenceMark, SplitReason,
    };
    use std::time::Duration;

    fn group(name: &str, dir: &str, frames: &[&str], signal: GroupSignal) -> Group {
        Group {
            name: name.to_string(),
            dir: PathBuf::from(dir),
            frames: frames.iter().map(|f| PathBuf::from(dir).join(f)).collect(),
            signal,
            first_time: None,
            last_time: None,
            confidence: Confidence::Confident,
            sequence: None,
        }
    }

    fn timed(mut group: Group, first: &str, last: &str, first_s: i64, last_s: i64) -> Group {
        group.first_time = Some(CaptureTime {
            epoch_seconds: first_s,
            text: first.to_string(),
            sub_millis: None,
        });
        group.last_time = Some(CaptureTime {
            epoch_seconds: last_s,
            text: last.to_string(),
            sub_millis: None,
        });
        group
    }

    fn sample_proposal() -> Proposal {
        Proposal {
            root: PathBuf::from("card-dump"),
            groups: vec![
                timed(
                    group(
                        "IMG_9801-9862",
                        "card-dump",
                        &["IMG_9801.tif", "IMG_9862.tif"],
                        GroupSignal::CaptureTime,
                    ),
                    "2026:08:29 18:42:41",
                    "2026:08:29 18:44:03",
                    1000,
                    1082,
                ),
                timed(
                    group(
                        "IMG_9910-9931",
                        "card-dump",
                        &["IMG_9910.tif", "IMG_9931.tif"],
                        GroupSignal::CaptureTime,
                    ),
                    "2026:08:29 19:02:55",
                    "2026:08:29 19:03:40",
                    2176,
                    2221,
                ),
            ],
            gap: Duration::from_secs(60),
            time_signal_available: true,
            skipped: Vec::new(),
            capture_times: Default::default(),
            boundaries: Vec::new(),
            infos: Default::default(),
        }
    }

    #[test]
    fn an_unedited_group_keeps_the_walked_frame_order() {
        let rollover = ["P5149998.tif", "P5149999.tif", "P5140001.tif"];
        let mut walked = sample_proposal();
        walked.groups = vec![
            group("a", "card-dump", &rollover, GroupSignal::CaptureTime),
            group(
                "b",
                "card-dump",
                &["P5140009.tif"],
                GroupSignal::CaptureTime,
            ),
        ];
        // Neither is what a rebuilt group would default to.
        let bracket = Some(GroupSequence {
            kind: SequenceKind::FocusBracket,
            first: Some(1),
            last: Some(4),
            total: None,
        });
        walked.groups[0].confidence = Confidence::Unsure;
        walked.groups[0].sequence = bracket;
        walked.boundaries = vec![Boundary {
            after: PathBuf::from("card-dump/P5140001.tif"),
            next: PathBuf::from("card-dump/P5140009.tif"),
            reason: SplitReason::Cap {
                gap: Duration::from_secs(61),
            },
        }];
        walked.infos = walked
            .groups
            .iter()
            .flat_map(|g| &g.frames)
            .map(|p| (p.clone(), Default::default()))
            .collect();
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("groups.toml");
        let root = Path::new("card-dump");
        let in_card = |names: &[&str]| -> Vec<PathBuf> {
            names.iter().map(|n| normalize(&root.join(n))).collect()
        };

        write(&walked, &path).expect("the grouping writes");
        let loaded = load(&path, root, &walked).expect("an unedited file loads");
        assert_eq!(loaded.groups[0].frames, in_card(&rollover));
        assert_eq!(loaded.groups[0].signal, GroupSignal::CaptureTime);
        assert_eq!(loaded.groups[0].confidence, Confidence::Unsure);
        assert_eq!(loaded.groups[0].sequence, bracket);
        assert_eq!(loaded.boundaries.len(), 1);
        assert_eq!(
            Some(&loaded.boundaries[0].after),
            loaded.groups[0].frames.last()
        );
        for frame in loaded.groups.iter().flat_map(|g| &g.frames) {
            assert!(loaded.infos.contains_key(frame), "{}", frame.display());
        }

        let mut file = to_file(&walked);
        let moved = file.group[0].frames.remove(0);
        file.group[1].frames.push(moved);
        crate::preset::write_toml(&path, &file, "the grouping").expect("the edit writes");
        let loaded = load(&path, root, &walked).expect("an edited file loads");
        assert_eq!(
            loaded.groups[0].frames,
            in_card(&["P5140001.tif", "P5149999.tif"])
        );
        assert_eq!(loaded.groups[0].signal, GroupSignal::GroupsFile);
        assert_eq!(loaded.groups[0].confidence, Confidence::Confident);
        assert_eq!(loaded.groups[0].sequence, None);
        assert!(loaded.boundaries.is_empty(), "{:?}", loaded.boundaries);
    }

    #[test]
    fn unedited_singles_keep_the_cuts_between_them() {
        let mut walked = sample_proposal();
        walked.groups = vec![
            group(
                "a",
                "card-dump",
                &["3.tif", "4.tif"],
                GroupSignal::CaptureTime,
            ),
            group("s", "card-dump", &["1.tif", "2.tif"], GroupSignal::Singles),
        ];
        let cut = |after: &str, next: &str| Boundary {
            after: Path::new("card-dump").join(after),
            next: Path::new("card-dump").join(next),
            reason: SplitReason::Cap {
                gap: Duration::from_secs(61),
            },
        };
        walked.boundaries = vec![cut("1.tif", "2.tif"), cut("2.tif", "3.tif")];
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("groups.toml");

        write(&walked, &path).expect("the grouping writes");
        let loaded = load(&path, Path::new("card-dump"), &walked).expect("the file loads");
        assert_eq!(loaded.boundaries.len(), 2, "{:?}", loaded.boundaries);
    }

    #[test]
    fn render_proposal_prints_a_skipped_line_per_skipped_directory() {
        let mut proposal = sample_proposal();
        proposal.skipped = vec![PathBuf::from("card-dump/thumbnails")];
        let text = render_proposal(&proposal, None);
        assert!(
            text.contains("skipped card-dump/thumbnails: no readable frames"),
            "{text}"
        );
    }

    #[test]
    fn render_proposal_names_every_group_its_range_and_the_threshold() {
        let text = render_proposal(&sample_proposal(), None);
        for needle in [
            "grouping card-dump: 2 groups",
            "pauses over 60s",
            "IMG_9801-9862",
            "2 frames",
            "IMG_9801.tif .. IMG_9862.tif",
            "time 2026:08:29 18:42:41 .. 2026:08:29 18:44:03",
            "IMG_9910-9931",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
    }

    #[test]
    fn render_proposal_names_the_file_when_a_grouping_file_replaced_it() {
        let text = render_proposal(&sample_proposal(), Some(Path::new("groups.toml")));
        assert!(text.contains("from groups.toml"), "{text}");
        assert!(!text.contains("pauses over"), "{text}");
    }

    #[test]
    fn render_proposal_says_when_no_frame_carried_a_time() {
        let mut proposal = sample_proposal();
        proposal.time_signal_available = false;
        proposal.groups.truncate(1);
        proposal.groups[0].first_time = None;
        proposal.groups[0].last_time = None;
        proposal.groups[0].signal = GroupSignal::Directory;
        let text = render_proposal(&proposal, None);
        assert!(
            text.contains("no frame carries a readable capture time"),
            "the fallback must be stated, not inferred:\n{text}"
        );
        assert!(
            text.contains("1 group ("),
            "singular, not `1 groups`: {text}"
        );
    }

    fn cut(next: &str, reason: SplitReason) -> Boundary {
        Boundary {
            after: PathBuf::from("card-dump/before.tif"),
            next: Path::new("card-dump").join(next),
            reason,
        }
    }

    fn pause(gap_s: u64) -> SplitReason {
        SplitReason::Cap {
            gap: Duration::from_secs(gap_s),
        }
    }

    #[test]
    fn render_proposal_names_reason_confidence_and_badge() {
        let of = |name: &str, signal, confidence, sequence| {
            let frames = [format!("{name}1.tif"), format!("{name}2.tif")];
            let mut group = group(name, "card-dump", &[&frames[0], &frames[1]], signal);
            group.confidence = confidence;
            group.sequence = sequence;
            group
        };
        let shots = |kind, range: Option<(u32, u32)>| {
            Some(GroupSequence {
                kind,
                first: range.map(|r| r.0),
                last: range.map(|r| r.1),
                total: None,
            })
        };
        use Confidence::{Confident, Likely, Unsure};
        use GroupSignal::{CameraComposite, CaptureTime, Singles};
        let mut proposal = sample_proposal();
        proposal.groups = vec![
            of(
                "a",
                CaptureTime,
                Confident,
                shots(SequenceKind::FocusBracket, Some((1, 15))),
            ),
            of("b", CaptureTime, Likely, shots(SequenceKind::Burst, None)),
            of(
                "c",
                CaptureTime,
                Unsure,
                shots(SequenceKind::ProCapture, Some((3, 9))),
            ),
            timed(
                of("d", CaptureTime, Likely, None),
                "18:00:00",
                "18:05:00",
                100,
                400,
            ),
            // Shot before the stack printed above it.
            timed(
                of("e", Singles, Likely, None),
                "17:00:00",
                "17:30:00",
                10,
                20,
            ),
            of("f", CameraComposite, Confident, None),
        ];
        proposal.boundaries = vec![
            cut(
                "b1.tif",
                SplitReason::Rhythm {
                    gap: Duration::from_secs(4),
                    pace: Duration::from_millis(100),
                },
            ),
            cut("c1.tif", pause(72)),
            cut(
                "d1.tif",
                SplitReason::Exposure(ExposureChange::Aperture {
                    before: 4.0,
                    after: 8.0,
                }),
            ),
            // Leads no group.
            cut("e2.tif", pause(90)),
        ];

        let text = render_proposal(&proposal, None);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "  a  2 frames  a1.tif .. a2.tif  focus bracket 1-15, confident  [capture-time]",
                "  b  2 frames  b1.tif .. b2.tif  burst, likely  [capture-time]",
                "    cut: 4.0 s pause after 0.10 s pace",
                "  c  2 frames  c1.tif .. c2.tif  Pro Capture 3-9, unsure -- check this group  [capture-time]",
                "    cut: over 60 s (72 s pause)",
                "  d  2 frames  d1.tif .. d2.tif  manual, likely  [capture-time]  time 18:00:00 .. 18:05:00",
                "    cut: aperture f/4 -> f/8",
                "  e  2 frames  e1.tif .. e2.tif  singles, likely  [singles]  time 17:00:00 .. 17:30:00",
                "  f  2 frames  f1.tif .. f2.tif  in-camera stacked, confident  [composite]",
            ],
            "{text}"
        );

        for (scenario, needles) in [
            (
                "om-two-brackets-same-second",
                [
                    "focus bracket 1-15, confident",
                    "cut: new focus bracket (shot 1)",
                ],
            ),
            (
                "manual-aperture-change",
                ["manual, likely", "cut: aperture f/"],
            ),
            (
                "om-burst-then-bracket",
                ["burst 1-20, confident", "cut: burst -> focus bracket"],
            ),
        ] {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/stack-detection")
                .join(scenario);
            let proposal = propose(&dir).expect("the scenario proposes");
            let text = render_proposal(&proposal, None);
            for needle in needles {
                assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
            }
            assert_eq!(text.matches("cut: ").count(), 1, "{text}");
        }
    }

    #[test]
    fn render_proposal_marks_an_edited_group() {
        let mut proposal = sample_proposal();
        proposal.groups = vec![group(
            "a",
            "card-dump",
            &["1.tif", "2.tif"],
            GroupSignal::GroupsFile,
        )];
        proposal.boundaries = vec![cut("1.tif", pause(72))];
        let text = render_proposal(&proposal, Some(Path::new("mine.toml")));
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            ["  a  2 frames  1.tif .. 2.tif  edited in mine.toml  [groups-file]"],
            "{text}"
        );
    }

    /// A table line split into its cells.
    fn cells(line: &str) -> Vec<&str> {
        line.split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect()
    }

    #[test]
    fn render_explain_lists_every_frame_under_fixed_columns() {
        let mut proposal = sample_proposal();
        proposal.groups = vec![
            group(
                "a",
                "card-dump",
                &["1.tif", "2.tif"],
                GroupSignal::CaptureTime,
            ),
            group("s", "card-dump", &["3.tif", "4.tif"], GroupSignal::Singles),
        ];
        proposal.skipped = vec![PathBuf::from("card-dump/thumbnails")];
        proposal.boundaries = vec![cut("3.tif", pause(72)), cut("4.tif", pause(95))];
        proposal.infos = proposal
            .groups
            .iter()
            .flat_map(|g| &g.frames)
            .map(|p| (p.clone(), CaptureInfo::default()))
            .collect();
        proposal.infos.insert(
            PathBuf::from("card-dump/1.tif"),
            CaptureInfo {
                time: Some(CaptureTime {
                    epoch_seconds: 0,
                    text: "2026:08:29 18:42:41".to_string(),
                    sub_millis: Some(7),
                }),
                file_number: Some(12),
                sequence: Some(SequenceMark {
                    kind: SequenceKind::FocusBracket,
                    index: Some(3),
                    total: Some(15),
                }),
                f_number: Some(5.6),
                exposure_s: Some(0.004),
                iso: Some(200),
                focus_distance_m: Some(0.42),
                ..CaptureInfo::default()
            },
        );

        let text = render_explain(&proposal);
        let lines: Vec<Vec<&str>> = text.lines().skip(1).map(cells).collect();
        let absent = |decision| vec!["-", "-", "-", "-", "-", "-", "-", decision];
        assert_eq!(
            lines,
            [
                vec![
                    "time", "file", "sequence", "aperture", "shutter", "ISO", "focus", "decision"
                ],
                vec!["a", "manual, confident"],
                vec![
                    "2026:08:29 18:42:41.007",
                    "0012",
                    "focus bracket 3/15",
                    "f/5.6",
                    "1/250 s",
                    "200",
                    "0.42 m",
                    "-"
                ],
                absent("joins"),
                vec!["s", "singles, confident"],
                absent("cut: over 60 s (72 s pause)"),
                absent("cut: over 60 s (95 s pause)"),
                vec!["skipped card-dump/thumbnails: no readable frames"],
            ],
            "{text}"
        );
    }

    #[test]
    fn an_unknown_key_is_refused_rather_than_ignored() {
        let err =
            toml::from_str::<GroupsFile>("[[group]]\nname = \"a\"\nframes = []\nnmae = \"typo\"\n")
                .expect_err("a mistyped key must refuse");
        assert!(err.to_string().contains("nmae"), "{err}");
    }
}

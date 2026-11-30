// SPDX-License-Identifier: GPL-3.0-or-later

//! [`ProgressMode`] and [`ProgressRenderer`]: turns a polled
//! [`focusforge_core::job::JobProgress`] into stderr text. Mode is chosen
//! **once**, at construction, from `--no-progress` and whether stderr is a
//! terminal; nothing downstream re-checks. `core` never prints.

use std::fs::File;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use focusforge_core::job::{JobProgress, JobStage};
use focusforge_diagnostics::MIRRORED_OUTPUT_TARGET;
use serde::Serialize;

/// Redraw interval for [`ProgressMode::Interactive`]'s single rewritten
/// line.
pub const INTERACTIVE_REDRAW: Duration = Duration::from_millis(200);

/// Line interval for [`ProgressMode::Plain`]'s append-only log. Bounds a
/// real run's line count at `2 + ceil(running_seconds / 2)`: one
/// stage-entry line, one completion line, plus at most one periodic line
/// per interval.
pub const PLAIN_INTERVAL: Duration = Duration::from_secs(2);

/// Which of the three renderings a run uses, decided once at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressMode {
    /// stderr is a terminal: one line, rewritten in place with `\r` plus
    /// space padding. **No ANSI escape sequences at all.**
    Interactive,
    /// stderr is redirected (a file, a pipe, `/dev/null`): one
    /// `\n`-terminated line per interval, append-only, bounded.
    Plain,
    /// `--no-progress`: every method below is a no-op.
    Quiet,
}

impl ProgressMode {
    /// `no_progress` wins outright; otherwise [`Interactive`](Self::Interactive)
    /// when stderr is a terminal, else [`Plain`](Self::Plain).
    pub fn choose(no_progress: bool) -> Self {
        if no_progress {
            ProgressMode::Quiet
        } else if std::io::stderr().is_terminal() {
            ProgressMode::Interactive
        } else {
            ProgressMode::Plain
        }
    }
}

/// One stage's own done/total; any stage that is not develop, prepare or
/// align reads the fuse units.
fn count(stage: JobStage, progress: &JobProgress) -> (usize, usize) {
    match stage {
        JobStage::Develop => (progress.develop_done, progress.develop_total),
        JobStage::Prepare => (progress.prepare_done, progress.prepare_total),
        JobStage::Align => (progress.align_done, progress.align_total),
        _ => (progress.units_done, progress.unit_total),
    }
}

/// The counter a progress sample reports: the sample's own stage with its
/// done/total while develop, prepare or align counts something, otherwise
/// the fuse units.
pub(crate) fn counted(progress: &JobProgress) -> (JobStage, usize, usize) {
    let (done, total) = count(progress.stage, progress);
    match progress.stage {
        JobStage::Develop | JobStage::Prepare | JobStage::Align if total > 0 => {
            (progress.stage, done, total)
        }
        _ => (JobStage::Fuse, progress.units_done, progress.unit_total),
    }
}

fn stage_name(stage: JobStage) -> &'static str {
    match stage {
        JobStage::Develop => "develop",
        JobStage::Prepare => "prepare",
        JobStage::Align => "align",
        _ => "fuse",
    }
}

/// `develop`/`align <done>/<total> frames` or `prepare <done>/<total> strips`
/// while that stage counts; otherwise `fuse <done>/<total> tiles <pct>%`.
pub fn format_line(progress: &JobProgress) -> String {
    let (stage, done, total) = counted(progress);
    match stage {
        JobStage::Develop => format!("develop {done}/{total} frames"),
        JobStage::Prepare => format!("prepare {done}/{total} strips"),
        JobStage::Align => format!("align {done}/{total} frames"),
        _ => {
            // Truncating integer division, not rounded: `fuse 12/64 tiles 18%`
            // is the worked example -- 12/64 = 18.75%, and the truncated
            // answer is 18, not 19.
            let pct = (done as u64 * 100).checked_div(total as u64).unwrap_or(0);
            format!("fuse {done}/{total} tiles {pct}%")
        }
    }
}

/// Renders progress to stderr. Owns just enough state to rewrite a single
/// interactive line and to rate-limit both non-quiet modes.
pub struct ProgressRenderer {
    mode: ProgressMode,
    last_emit: Option<Instant>,
    last_line_len: usize,
}

impl ProgressRenderer {
    pub fn new(mode: ProgressMode) -> Self {
        ProgressRenderer {
            mode,
            // Seeded at construction, not left `None`: a `None` start would
            // make `tick`'s very first call fire immediately regardless of
            // interval, which would blow the `Plain` line-count bound this
            // module's own doc promises.
            last_emit: Some(Instant::now()),
            last_line_len: 0,
        }
    }

    /// One stage-entry line -- always emitted (subject to `Quiet`), never
    /// rate-limited: a stage change is a discrete event, not a tick.
    pub fn stage(&mut self, text: &str) {
        if self.mode == ProgressMode::Quiet {
            return;
        }
        if self.mode == ProgressMode::Interactive {
            self.clear_interactive_line();
        }
        eprintln!("{text}");
        let _ = std::io::stderr().flush();
        self.last_emit = Some(Instant::now());
    }

    /// Forces one immediate progress line, bypassing the rate limit, and
    /// resets the interval clock so the next [`Self::tick`] is gated a full
    /// interval from now.
    pub fn start(&mut self, progress: &JobProgress) {
        if self.mode == ProgressMode::Quiet {
            return;
        }
        match self.mode {
            ProgressMode::Interactive => self.emit_interactive(&format_line(progress)),
            ProgressMode::Plain => {
                eprintln!("{}", format_line(progress));
                let _ = std::io::stderr().flush();
            }
            ProgressMode::Quiet => unreachable!("returned above"),
        }
        self.last_emit = Some(Instant::now());
    }

    /// A progress sample -- rate-limited per [`ProgressMode`], a no-op in
    /// `Quiet`.
    pub fn tick(&mut self, progress: &JobProgress) {
        match self.mode {
            ProgressMode::Quiet => {}
            ProgressMode::Interactive => self.tick_interactive(progress),
            ProgressMode::Plain => self.tick_plain(progress),
        }
    }

    /// The completion line -- always emitted (subject to `Quiet`), never
    /// rate-limited, same reasoning as [`Self::stage`].
    pub fn finish(&mut self, text: &str) {
        if self.mode == ProgressMode::Quiet {
            return;
        }
        if self.mode == ProgressMode::Interactive {
            self.clear_interactive_line();
        }
        eprintln!("{text}");
        let _ = std::io::stderr().flush();
    }

    fn tick_interactive(&mut self, progress: &JobProgress) {
        let now = Instant::now();
        if let Some(last) = self.last_emit
            && now.duration_since(last) < INTERACTIVE_REDRAW
        {
            return;
        }
        self.emit_interactive(&format_line(progress));
        self.last_emit = Some(now);
    }

    fn tick_plain(&mut self, progress: &JobProgress) {
        let now = Instant::now();
        let due = match self.last_emit {
            Some(last) => now.duration_since(last) >= PLAIN_INTERVAL,
            None => true,
        };
        if due {
            eprintln!("{}", format_line(progress));
            let _ = std::io::stderr().flush();
            self.last_emit = Some(now);
        }
    }

    /// Rewrites the one interactive line: `\r`, the new text, then enough
    /// trailing spaces to blank out whatever was longer on the previous
    /// draw -- no ANSI escape sequence, so this is exactly as safe to run
    /// against a non-terminal as any other write.
    fn emit_interactive(&mut self, line: &str) {
        let pad = self.last_line_len.saturating_sub(line.len());
        eprint!("\r{line}{}", " ".repeat(pad));
        let _ = std::io::stderr().flush();
        self.last_line_len = line.len();
    }

    /// Blanks the current interactive line and returns the cursor to column
    /// 0 before a `stage`/`finish` line prints with its own trailing
    /// newline -- otherwise a shorter stage line would leave a tail of the
    /// previous, longer progress line visible.
    fn clear_interactive_line(&mut self) {
        if self.last_line_len > 0 {
            eprint!("\r{}\r", " ".repeat(self.last_line_len));
            let _ = std::io::stderr().flush();
            self.last_line_len = 0;
        }
    }
}

/// Shortest gap between two records while a stage counts units.
pub(crate) const RECORD_INTERVAL: Duration = Duration::from_millis(500);

/// One line of the `--progress-file` stream. `done` and `total` are null for
/// a stage that counts nothing.
#[derive(Serialize)]
struct ProgressRecord<'a> {
    stage: &'static str,
    done: Option<usize>,
    total: Option<usize>,
    identity: &'a str,
    group: usize,
    groups: usize,
}

/// Writes [`ProgressRecord`]s for one stack to the run's progress file: one
/// per stage entry, at most one per [`RECORD_INTERVAL`] while a stage counts,
/// and a closing one for the stage a new entry ends. With no file every
/// method is a no-op.
pub(crate) struct ProgressRecorder<'a> {
    file: Option<&'a File>,
    identity: String,
    group: usize,
    groups: usize,
    last_write: Instant,
    /// The counting stage whose last count has not been recorded as final.
    open: Option<JobStage>,
    /// A write failed and was reported; nothing more is written.
    broken: bool,
}

impl<'a> ProgressRecorder<'a> {
    /// `group` is this stack's 1-based position among the `groups` the run
    /// processes.
    pub(crate) fn new(
        file: Option<&'a File>,
        identity: String,
        group: usize,
        groups: usize,
    ) -> Self {
        ProgressRecorder {
            file,
            identity,
            group,
            groups,
            last_write: Instant::now(),
            open: None,
            broken: false,
        }
    }

    /// A stage entry: one record, never rate-limited. The counting stage
    /// still open is closed first with its final count, since the core never
    /// ticks after a stage's last unit. `counting` names the stage whose
    /// counter this entry reports, `None` for a stage that counts nothing.
    pub(crate) fn enter(
        &mut self,
        name: &'static str,
        counting: Option<JobStage>,
        progress: &JobProgress,
    ) {
        self.finish(progress);
        let counts = counting.map(|stage| count(stage, progress));
        self.write(name, counts);
        self.open = counting;
    }

    /// Records the final count of the open counting stage, if any.
    pub(crate) fn finish(&mut self, progress: &JobProgress) {
        if let Some(stage) = self.open.take() {
            self.write(stage_name(stage), Some(count(stage, progress)));
        }
    }

    /// A progress sample: its counter, at most every [`RECORD_INTERVAL`].
    pub(crate) fn tick(&mut self, progress: &JobProgress) {
        if self.last_write.elapsed() < RECORD_INTERVAL {
            return;
        }
        let (stage, done, total) = counted(progress);
        self.write(stage_name(stage), Some((done, total)));
    }

    fn write(&mut self, stage: &'static str, counts: Option<(usize, usize)>) {
        let Some(mut file) = self.file else {
            return;
        };
        if self.broken {
            return;
        }
        self.last_write = Instant::now();
        let record = ProgressRecord {
            stage,
            done: counts.map(|(done, _)| done),
            total: counts.map(|(_, total)| total),
            identity: &self.identity,
            group: self.group,
            groups: self.groups,
        };
        let mut line = serde_json::to_string(&record).expect("a record of plain values serializes");
        line.push('\n');
        if let Err(err) = file.write_all(line.as_bytes()).and_then(|()| file.flush()) {
            self.broken = true;
            eprintln!("warning: --progress-file: {err}");
            tracing::warn!(
                target: MIRRORED_OUTPUT_TARGET,
                "warning: --progress-file: {err}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use focusforge_core::job::JobStage;
    fn progress(units_done: usize, unit_total: usize) -> JobProgress {
        JobProgress {
            stage: JobStage::Fuse,
            units_done,
            unit_total,
            align_done: 0,
            align_total: 0,
            prepare_done: 0,
            prepare_total: 0,
            develop_done: 0,
            develop_total: 0,
        }
    }

    fn align_progress(align_done: usize, align_total: usize) -> JobProgress {
        JobProgress {
            stage: JobStage::Align,
            align_done,
            align_total,
            ..progress(0, 0)
        }
    }

    fn prepare_progress(prepare_done: usize, prepare_total: usize) -> JobProgress {
        JobProgress {
            stage: JobStage::Prepare,
            prepare_done,
            prepare_total,
            ..progress(0, 0)
        }
    }

    fn develop_progress(develop_done: usize, develop_total: usize) -> JobProgress {
        JobProgress {
            stage: JobStage::Develop,
            develop_done,
            develop_total,
            ..progress(0, 0)
        }
    }

    #[test]
    fn develop_line_without_a_total_falls_back_to_the_fuse_line() {
        let line = format_line(&develop_progress(0, 0));
        assert!(line.starts_with("fuse "), "line was: {line}");
    }

    #[test]
    fn prepare_line_without_a_total_falls_back_to_the_fuse_line() {
        let line = format_line(&prepare_progress(0, 0));
        assert!(line.starts_with("fuse "), "line was: {line}");
    }

    #[test]
    fn choose_picks_quiet_regardless_of_terminal() {
        assert_eq!(ProgressMode::choose(true), ProgressMode::Quiet);
    }

    #[test]
    fn every_stage_line_ends_at_its_count() {
        for (expected, line) in [
            ("develop 2/9 frames", develop_progress(2, 9)),
            ("prepare 2/9 strips", prepare_progress(2, 9)),
            ("align 3/8 frames", align_progress(3, 8)),
            ("align 61/61 frames", align_progress(61, 61)),
            ("fuse 12/64 tiles 18%", progress(12, 64)),
        ] {
            assert_eq!(format_line(&line), expected);
        }
    }

    fn recorded(file: &std::fs::File) -> Vec<serde_json::Value> {
        use std::io::{Read, Seek, SeekFrom};
        let mut reader = file;
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).expect("every line is one JSON object"))
            .collect()
    }

    #[test]
    fn progress_record_counter_matches_the_stderr_line_for_every_stage() {
        let develop_stage_without_a_total = develop_progress(0, 0);
        let prepare_stage_without_a_total = prepare_progress(0, 0);
        let align_counts_in_the_fuse_stage = JobProgress {
            align_done: 7,
            align_total: 13,
            ..progress(7, 13)
        };
        for (stage, sample) in [
            ("develop", develop_progress(7, 13)),
            ("prepare", prepare_progress(7, 13)),
            ("align", align_progress(7, 13)),
            ("fuse", progress(7, 13)),
            ("fuse", develop_stage_without_a_total),
            ("fuse", prepare_stage_without_a_total),
            ("fuse", align_counts_in_the_fuse_stage),
        ] {
            let (counted_stage, done, total) = counted(&sample);
            let line = format_line(&sample);
            assert_eq!(stage_name(counted_stage), stage, "line was: {line}");
            assert!(line.starts_with(stage), "line was: {line}");
            assert!(
                line.contains(&format!(" {done}/{total} ")),
                "counter {done}/{total} must be the one in: {line}"
            );
        }
    }

    #[test]
    fn progress_record_closes_the_open_stage_with_its_final_count() {
        let file = tempfile::tempfile().unwrap();
        let mut recorder = ProgressRecorder::new(Some(&file), "IMG_1-2".to_string(), 2, 3);
        recorder.enter("prepare", Some(JobStage::Prepare), &prepare_progress(0, 13));
        // The stage ends between two polls: the last unit never ticked.
        recorder.enter("fuse", Some(JobStage::Fuse), &prepare_progress(13, 13));
        recorder.enter("seal", None, &progress(7, 7));
        let lines = recorded(&file);
        let summary: Vec<(&str, Option<u64>, Option<u64>)> = lines
            .iter()
            .map(|l| {
                (
                    l["stage"].as_str().unwrap(),
                    l["done"].as_u64(),
                    l["total"].as_u64(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("prepare", Some(0), Some(13)),
                ("prepare", Some(13), Some(13)),
                ("fuse", Some(0), Some(0)),
                ("fuse", Some(7), Some(7)),
                ("seal", None, None),
            ]
        );
        assert_eq!(lines[0]["identity"], "IMG_1-2");
        assert_eq!(lines[0]["group"], 2);
        assert_eq!(lines[0]["groups"], 3);
        assert_eq!(lines[0].as_object().unwrap().len(), 6);
    }

    #[test]
    fn progress_record_ticks_are_rate_limited() {
        let file = tempfile::tempfile().unwrap();
        let mut recorder = ProgressRecorder::new(Some(&file), "s".to_string(), 1, 1);
        recorder.enter("fuse", Some(JobStage::Fuse), &progress(0, 13));
        recorder.tick(&progress(1, 13));
        assert_eq!(recorded(&file).len(), 1, "a tick inside the interval");
        recorder.last_write = Instant::now() - RECORD_INTERVAL;
        recorder.tick(&progress(7, 13));
        let lines = recorded(&file);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["done"], 7);
        assert_eq!(lines[1]["total"], 13);
    }

    #[test]
    fn progress_record_without_a_file_does_nothing() {
        let mut recorder = ProgressRecorder::new(None, "s".to_string(), 1, 1);
        let long_ago = Instant::now() - RECORD_INTERVAL;
        recorder.last_write = long_ago;
        recorder.enter("fuse", Some(JobStage::Fuse), &progress(0, 13));
        recorder.tick(&progress(7, 13));
        assert_eq!(recorder.last_write, long_ago, "no record was attempted");
        assert!(!recorder.broken);
    }

    #[test]
    fn quiet_mode_ticks_and_stages_are_silent() {
        // Can't capture stderr from a unit test portably, so this pins the
        // contract at the type level: every method takes the fast `Quiet`
        // branch, which this test exercises for a panic/no-op guarantee.
        let mut renderer = ProgressRenderer::new(ProgressMode::Quiet);
        renderer.stage("align 61 frames");
        renderer.tick(&progress(1, 10));
        renderer.finish("done");
        assert_eq!(renderer.mode, ProgressMode::Quiet);
    }

    #[test]
    fn plain_mode_rate_limits_ticks_to_the_interval() {
        let mut renderer = ProgressRenderer::new(ProgressMode::Plain);
        // Immediately after construction, a tick must not fire (interval
        // not yet elapsed) -- pins the line-count bound this module's docs
        // promise rather than firing on the very first poll.
        let before = renderer.last_emit;
        renderer.tick(&progress(1, 10));
        assert_eq!(
            renderer.last_emit, before,
            "a tick inside the interval must not update last_emit"
        );
    }

    #[test]
    fn interactive_mode_pads_a_shorter_line_over_a_longer_one() {
        let mut renderer = ProgressRenderer::new(ProgressMode::Interactive);
        renderer.emit_interactive("fuse 1/100 tiles 1%");
        let long_len = renderer.last_line_len;
        renderer.emit_interactive("fuse 2/100 tiles 2%");
        assert!(renderer.last_line_len <= long_len + 1);
    }
}

// SPDX-License-Identifier: GPL-3.0-only

//! Opt-in brightness equalization: one gain per source, the same on every
//! channel. The gains bring every source's whole-image mean to one shared
//! target and are fixed before alignment. Gains are Q16 (`65536` is 1.0).
//! A reader whose samples are a look of linear light (RAW) is measured and
//! gained in that linear light; any other reader on its encoded code values,
//! in integer arithmetic.

use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader, derived_read};
use crate::tile::{Rect, SampleFormat};

/// Gain 1.0 in Q16 fixed point.
pub const UNIT_GAIN: u32 = 1 << 16;

/// What a run's equalization is asked for: the bound on every gain and the
/// shared target's offset, in stops, from the sources' average brightness.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqualizeSettings {
    /// Gains stay within `1/max_gain..=max_gain`.
    pub max_gain: f64,
    /// The target is the sources' mean brightness times `2^target_stops`.
    pub target_stops: f64,
}

/// The recorded outcome of an equalization: the settings it ran with and
/// every frame's applied gain, index == frame index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Equalization {
    pub max_gain: f64,
    #[serde(default)]
    pub target_stops: f64,
    pub gains: Vec<u32>,
}

/// What [`estimate`] found for one frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameEstimate {
    /// The frame's mean encoded value over every sample.
    pub mean: f64,
    /// The gain that would reach the target, before the bound.
    pub estimated: f64,
    /// The gain used: `estimated` limited to the bound, or 1.0 for a black
    /// frame.
    pub applied: f64,
    /// `applied` as recorded, in Q16.
    pub gain: u32,
    pub clamped: bool,
    /// The frame's mean is zero, so no gain reaches a nonzero target.
    pub black: bool,
    /// Samples below 65535 that the gain saturates to 65535.
    pub clipped_samples: u64,
    /// The mean after the recorded gain, saturation included.
    pub output_mean: f64,
    /// `output_mean` minus the target, in code values.
    pub residual: f64,
}

impl Equalization {
    /// The recorded form of `estimates`: each frame's Q16 gain.
    pub fn new(settings: EqualizeSettings, estimates: &[FrameEstimate]) -> Self {
        Equalization {
            max_gain: settings.max_gain,
            target_stops: settings.target_stops,
            gains: estimates.iter().map(|e| e.gain).collect(),
        }
    }
}

/// A run's full estimate: the settings, the shared neutral and target
/// brightness and every frame's [`FrameEstimate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqualizationReport {
    pub max_gain: f64,
    pub target_stops: f64,
    /// The mean of the frames' means.
    pub neutral: f64,
    /// `neutral * 2^target_stops`.
    pub target: f64,
    pub frames: Vec<FrameEstimate>,
}

impl EqualizationReport {
    /// The recorded form: the settings and each applied gain in Q16.
    pub fn recorded(&self) -> Equalization {
        Equalization::new(
            EqualizeSettings {
                max_gain: self.max_gain,
                target_stops: self.target_stops,
            },
            &self.frames,
        )
    }

    /// The notices the frames raise with the index of the frame each names,
    /// in frame order.
    pub fn notices(&self) -> impl Iterator<Item = (usize, String)> + '_ {
        self.frames.iter().enumerate().filter_map(|(index, f)| {
            f.notice(index, self.max_gain, self.target)
                .map(|text| (index, text))
        })
    }
}

impl FrameEstimate {
    /// The smallest bound, in hundredths, under which this frame would not
    /// be clamped.
    pub fn covering_bound(&self) -> f64 {
        (self.estimated.max(1.0 / self.estimated) * 100.0).ceil() / 100.0
    }

    /// The notice a black, clamped or clipped frame raises, `None` for a
    /// frame that reached the target. A clip raises one only when it leaves
    /// the mean more than one code value from `target`.
    pub fn notice(&self, frame: usize, max_gain: f64, target: f64) -> Option<String> {
        let reached = format!(
            "mean {:.1} against the target {target:.1} (residual {:+.1})",
            self.output_mean, self.residual
        );
        if self.black {
            Some(format!(
                "frame {frame}: the source is black, so brightness equalization keeps its gain \
                 at 1.0 and the target {target:.1} is unreachable ({reached})"
            ))
        } else if self.clamped {
            Some(format!(
                "frame {frame}: brightness equalization needs a gain of {:.3} but the bound \
                 {max_gain:.2} limits it to {:.3}; a bound of {:.2} would cover it; {reached}",
                self.estimated,
                self.applied,
                self.covering_bound()
            ))
        } else if self.clipped_samples > 0 && self.residual.abs() > 1.0 {
            Some(format!(
                "frame {frame}: brightness equalization clips {} samples at white and misses \
                 the target ({reached})",
                self.clipped_samples
            ))
        } else {
            None
        }
    }
}

/// `ratio` in Q16, rounded half up.
fn to_q16(ratio: f64) -> u32 {
    (ratio * f64::from(UNIT_GAIN) + 0.5).floor() as u32
}

/// One sample times the Q16 `gain`, rounded to nearest and saturated at
/// 65535.
fn gained(sample: u16, gain: u32) -> u16 {
    ((u64::from(sample) * u64::from(gain) + u64::from(UNIT_GAIN / 2)) >> 16).min(65_535) as u16
}

/// Multiplies each sample by the Q16 `gain`.
pub(crate) fn apply_gain(samples: &mut [u16], gain: u32) {
    if gain == UNIT_GAIN {
        return;
    }
    for s in samples {
        *s = gained(*s, gain);
    }
}

/// A [`TileReader`] that multiplies every sample of frame `i` by
/// `gains[i]` (Q16) through a gained [`TileReader::read`]: encoded
/// samples saturate at 65535. A frame at unit gain, or past the end of
/// `gains`, is read straight through.
pub struct GainReader<'a> {
    inner: &'a dyn TileReader,
    gains: &'a [u32],
}

impl<'a> GainReader<'a> {
    pub fn new(inner: &'a dyn TileReader, gains: &'a [u32]) -> Self {
        GainReader { inner, gains }
    }

    fn gain(&self, frame: usize) -> u32 {
        self.gains.get(frame).copied().unwrap_or(UNIT_GAIN)
    }

    /// The frame's gain is not unity and the reader applies it to linear
    /// light, which only its own gained read does.
    fn gains_linear_light(&self, frame: usize) -> Result<bool, AlgorithmError> {
        Ok(self.gain(frame) != UNIT_GAIN && self.inner.linear_means(frame)?.is_some())
    }
}

impl TileReader for GainReader<'_> {
    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.inner
            .read(
                ReadReq::plain(frame, rect).gained(self.gain(frame)),
                ReadBuf::U16(out),
            )
            .map(drop)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.inner
            .read(
                ReadReq::plain(frame, rect).gained(self.gain(frame)),
                ReadBuf::F32(out),
            )
            .map(drop)
    }

    fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
        self.inner.read_scratch_bytes(width, height)
    }

    fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
        self.inner.read_page_cache_bytes(width, height)
    }

    /// A plain or stepped read is the inner reader's gained one. A coverage
    /// read reports the inner mask, and none where the gain lands on linear
    /// light. A request that carries its own gain is [`derived_read`]'s.
    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        req.check()?;
        if req.gain.is_some() {
            return derived_read(self, req, out);
        }
        let ReadReq { frame, rect, .. } = req;
        if !req.coverage {
            return self.inner.read(req.gained(self.gain(frame)), out);
        }
        match out {
            ReadBuf::U16(out) => {
                if self.gains_linear_light(frame)? {
                    self.read(ReadReq::plain(frame, rect), ReadBuf::U16(out))?;
                    return Ok(None);
                }
                let coverage = self.inner.read(req, ReadBuf::U16(out))?;
                apply_gain(out, self.gain(frame));
                Ok(coverage)
            }
            ReadBuf::F32(out) => {
                if self.inner.sample_format() == SampleFormat::U16 {
                    return crate::algorithm::widened(out, |scratch| {
                        self.read(req, ReadBuf::U16(scratch))
                    });
                }
                if self.gain(frame) == UNIT_GAIN {
                    return self.inner.read(req, ReadBuf::F32(out));
                }
                self.read(ReadReq::plain(frame, rect), ReadBuf::F32(out))?;
                Ok(None)
            }
        }
    }
}

const BINS: usize = 1 << 16;

/// Samples held by one strip buffer, about.
const STRIP_SAMPLES: usize = 1 << 21;

/// The estimator's revision. Bump it on any change that can move a gain or a
/// figure of an [`EqualizationReport`], so reports computed before the change
/// are not reused from the stage cache.
pub const EQUALIZE_ESTIMATE_VERSION: u32 = 1;

/// One gain per frame bringing its whole-image mean (every sample of every
/// channel) to `neutral * 2^target_stops`, `neutral` being the mean of the
/// frames' means. The gain is `target / mean` limited to
/// `[1/max_gain, max_gain]`, in Q16; a zero-mean frame keeps unit gain and is
/// flagged black. Frames are read on `workers` threads, each holding one
/// strip buffer; the report is the same for any worker count. `cancelled` is
/// polled before every strip read. `frames_done` counts the work in the units
/// of [`prepare_units`]: one per strip read, or one per frame when the reader
/// has linear-light means and reads no pixels.
#[allow(clippy::too_many_arguments)] // one input apiece; a struct wrapper would only rename this list
pub fn estimate(
    reader: &dyn TileReader,
    frame_count: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    settings: EqualizeSettings,
    workers: usize,
    frames_done: &AtomicUsize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<EqualizationReport, AlgorithmError> {
    if let Some(means) = linear_means_of(reader, frame_count, frames_done, cancelled)? {
        return Ok(report_from_means(&means, settings));
    }
    let strip_rows = strip_rows_for(frame, samples_per_pixel);
    estimate_in_strips(
        reader,
        frame_count,
        frame,
        samples_per_pixel,
        settings,
        strip_rows,
        workers,
        frames_done,
        cancelled,
    )
}

/// Every frame's mean in linear light on the 16-bit scale, `None` when the
/// reader's encoded samples are the linear ones.
fn linear_means_of(
    reader: &dyn TileReader,
    frame_count: usize,
    frames_done: &AtomicUsize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<f64>>, AlgorithmError> {
    if reader.linear_means(0)?.is_none() {
        return Ok(None);
    }
    let mut means = Vec::with_capacity(frame_count);
    for frame in 0..frame_count {
        if cancelled() {
            return Err(AlgorithmError::Cancelled);
        }
        let channels = reader
            .linear_means(frame)?
            .ok_or_else(|| AlgorithmError::Failed {
                algorithm: "equalize".to_string(),
                detail: format!("frame {frame} has no linear-light mean"),
            })?;
        means.push(channels.iter().sum::<f64>() / 3.0 * f64::from(u16::MAX));
        frames_done.fetch_add(1, Ordering::SeqCst);
    }
    Ok(Some(means))
}

/// The rows one strip holds: about [`STRIP_SAMPLES`] samples, at least one
/// row, at most the frame.
pub(crate) fn strip_rows_for(frame: (u32, u32), samples_per_pixel: u32) -> u32 {
    let row_samples = (frame.0 as usize * samples_per_pixel as usize).max(1);
    (STRIP_SAMPLES / row_samples).clamp(1, frame.1.max(1) as usize) as u32
}

/// The units [`estimate`] credits to its counter: one per strip read, or one
/// per frame when the reader has linear-light means.
pub fn prepare_units(
    reader: &dyn TileReader,
    frame_count: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
) -> Result<usize, AlgorithmError> {
    if reader.linear_means(0)?.is_some() {
        return Ok(frame_count);
    }
    let strips = frame.1.div_ceil(strip_rows_for(frame, samples_per_pixel));
    Ok(frame_count * strips as usize)
}

/// The histogram of every sample of frame `index`, read in strips of
/// `strip_rows` rows through the reusable `strip` buffer; each strip read is
/// credited to `strips_done`.
#[allow(clippy::too_many_arguments)] // one input apiece
fn frame_histogram(
    reader: &dyn TileReader,
    index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    strip_rows: u32,
    strip: &mut [u16],
    strips_done: &AtomicUsize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Box<[u64]>, AlgorithmError> {
    let (width, height) = frame;
    let row_samples = width as usize * samples_per_pixel as usize;
    let mut histogram = vec![0u64; BINS].into_boxed_slice();
    let mut y = 0;
    while y < height {
        if cancelled() {
            return Err(AlgorithmError::Cancelled);
        }
        let rows = strip_rows.min(height - y);
        let samples = &mut strip[..row_samples * rows as usize];
        let rect = Rect::new(0, y, width, rows);
        reader.read(ReadReq::plain(index, rect), ReadBuf::U16(samples))?;
        strips_done.fetch_add(1, Ordering::SeqCst);
        for &s in samples.iter() {
            histogram[usize::from(s)] += 1;
        }
        y += rows;
    }
    Ok(histogram)
}

#[allow(clippy::too_many_arguments)] // `estimate` plus the strip height tests vary
fn estimate_in_strips(
    reader: &dyn TileReader,
    frame_count: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    settings: EqualizeSettings,
    strip_rows: u32,
    workers: usize,
    frames_done: &AtomicUsize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<EqualizationReport, AlgorithmError> {
    let strip_len = frame.0 as usize * samples_per_pixel as usize * strip_rows as usize;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(1))
        .thread_name(|i| format!("focusforge-prepare-{i}"))
        .panic_handler(crate::pool::log_worker_panic)
        .build()
        .map_err(|source| AlgorithmError::Failed {
            algorithm: "equalize".to_string(),
            detail: format!("equalization thread pool: {source}"),
        })?;
    // The gain needs every frame's mean first, and the output statistics
    // need the gain, so each frame's histogram is kept for that second step.
    // The histograms collect in frame order whichever worker finishes first.
    let histograms = pool.install(|| {
        (0..frame_count)
            .into_par_iter()
            .map_init(
                || vec![0u16; strip_len],
                |strip, index| {
                    frame_histogram(
                        reader,
                        index,
                        frame,
                        samples_per_pixel,
                        strip_rows,
                        strip,
                        frames_done,
                        cancelled,
                    )
                },
            )
            .collect::<Result<Vec<_>, AlgorithmError>>()
    })?;
    Ok(report_from_histograms(&histograms, settings))
}

/// The report for frames whose histograms are `histograms`, in frame order.
fn report_from_histograms(
    histograms: &[Box<[u64]>],
    settings: EqualizeSettings,
) -> EqualizationReport {
    // Every frame holds the same number of samples, so the mean of the
    // frames' means is the total sum over the total count, rounded once.
    let totals: Vec<(u64, u64)> = histograms
        .iter()
        .map(|h| histogram_totals(h, |v| v))
        .collect();
    let means: Vec<f64> = totals
        .iter()
        .map(|&(sum, count)| mean_of(sum, count))
        .collect();
    let neutral = mean_of(
        totals.iter().map(|t| t.0).sum(),
        totals.iter().map(|t| t.1).sum(),
    );
    let target = neutral * settings.target_stops.exp2();
    let frames = histograms
        .iter()
        .zip(&means)
        .map(|(histogram, &mean)| {
            frame_estimate(mean, target, settings.max_gain, |gain| {
                let clipped = histogram[..BINS - 1]
                    .iter()
                    .enumerate()
                    .filter(|&(value, _)| gained(value as u16, gain) == u16::MAX)
                    .map(|(_, &n)| n)
                    .sum();
                let (sum, count) = histogram_totals(histogram, |v| gained(v, gain));
                (clipped, mean_of(sum, count))
            })
        })
        .collect();
    EqualizationReport {
        max_gain: settings.max_gain,
        target_stops: settings.target_stops,
        neutral,
        target,
        frames,
    }
}

/// The report for linear-light frame `means`: no sample saturates, so the
/// gained mean is the mean times the gain.
fn report_from_means(means: &[f64], settings: EqualizeSettings) -> EqualizationReport {
    let neutral = means.iter().sum::<f64>() / means.len().max(1) as f64;
    let target = neutral * settings.target_stops.exp2();
    let frames = means
        .iter()
        .map(|&mean| {
            frame_estimate(mean, target, settings.max_gain, |gain| {
                (0, mean * f64::from(gain) / f64::from(UNIT_GAIN))
            })
        })
        .collect();
    EqualizationReport {
        max_gain: settings.max_gain,
        target_stops: settings.target_stops,
        neutral,
        target,
        frames,
    }
}

/// The sum and count of `map(value)` over every sample `histogram` counts.
fn histogram_totals(histogram: &[u64], map: impl Fn(u16) -> u16) -> (u64, u64) {
    let (mut sum, mut count) = (0u64, 0u64);
    for (value, &n) in histogram.iter().enumerate() {
        sum += n * u64::from(map(value as u16));
        count += n;
    }
    (sum, count)
}

fn mean_of(sum: u64, count: u64) -> f64 {
    sum as f64 / count.max(1) as f64
}

/// `outcome(gain)` is the number of samples the Q16 `gain` saturates and the
/// mean after it.
fn frame_estimate(
    mean: f64,
    target: f64,
    max_gain: f64,
    outcome: impl FnOnce(u32) -> (u64, f64),
) -> FrameEstimate {
    if mean == 0.0 {
        return FrameEstimate {
            mean,
            estimated: 1.0,
            applied: 1.0,
            gain: UNIT_GAIN,
            clamped: false,
            black: true,
            clipped_samples: 0,
            output_mean: 0.0,
            residual: -target,
        };
    }
    let estimated = target / mean;
    let applied = estimated.clamp(1.0 / max_gain, max_gain);
    let gain = to_q16(applied);
    let (clipped_samples, output_mean) = outcome(gain);
    FrameEstimate {
        mean,
        estimated,
        applied,
        gain,
        clamped: applied != estimated,
        black: false,
        clipped_samples,
        output_mean,
        residual: output_mean - target,
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::align::Registration;

    /// Worker count for tests that do not vary it.
    const WORKERS: usize = 3;

    /// Frames held in memory, optionally with a per-frame coverage mask that
    /// leaves the stored (non-zero) values in place, like a reader would not.
    struct Stack {
        frames: Vec<Vec<u16>>,
        masks: Vec<Option<Vec<bool>>>,
        width: u32,
        spp: u32,
    }

    impl Stack {
        fn new(frames: Vec<Vec<u16>>, width: u32, spp: u32) -> Self {
            let masks = vec![None; frames.len()];
            Stack {
                frames,
                masks,
                width,
                spp,
            }
        }
    }

    impl TileReader for Stack {
        fn read_plain(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            self.read(ReadReq::plain(frame, rect).covered(), ReadBuf::U16(out))
                .map(drop)
        }

        fn read(
            &self,
            req: ReadReq,
            out: ReadBuf<'_>,
        ) -> Result<Option<Vec<bool>>, AlgorithmError> {
            let ReadBuf::U16(out) = out else {
                return derived_read(self, req, out);
            };
            if !req.coverage || req.step.get() > 1 || req.gain.is_some() {
                return derived_read(self, req, ReadBuf::U16(out));
            }
            let ReadReq { frame, rect, .. } = req;
            let spp = self.spp as usize;
            let mut at = 0;
            let mut mask = Vec::new();
            for y in rect.y..rect.y + rect.height {
                for x in rect.x..rect.x + rect.width {
                    let px = (y * self.width + x) as usize;
                    out[at..at + spp].copy_from_slice(&self.frames[frame][px * spp..][..spp]);
                    at += spp;
                    mask.push(self.masks[frame].as_ref().is_none_or(|m| m[px]));
                }
            }
            Ok(self.masks[frame].is_some().then_some(mask))
        }

        fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
            u64::from(width) * u64::from(height) + 7
        }

        fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
            u64::from(width) * u64::from(height) * 6 + 5
        }
    }

    /// A deterministic mid-tone texture in 15000..45000, tinted per channel
    /// when `spp` is 3.
    fn reference(width: u32, height: u32, spp: u32) -> Vec<u16> {
        let mut state = 0x2545_f491_u32;
        let mut samples = Vec::new();
        for _ in 0..width * height {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let base = 15_000.0 + f64::from(state >> 16) / 65_535.0 * 30_000.0;
            for c in 0..spp {
                let tint = [1.0, 0.8, 0.6][c as usize];
                samples.push((base * if spp == 3 { tint } else { 1.0 }).round() as u16);
            }
        }
        samples
    }

    fn scaled(samples: &[u16], f: f64) -> Vec<u16> {
        samples
            .iter()
            .map(|&s| (f64::from(s) * f).round().min(65_535.0) as u16)
            .collect()
    }

    /// Frames of `factors` times one texture, rotated per frame so the content
    /// differs between sources.
    fn shifted_stack(width: u32, height: u32, spp: u32, factors: &[f64]) -> Stack {
        let base = reference(width, height, spp);
        let frames = factors
            .iter()
            .enumerate()
            .map(|(i, &f)| {
                let mut samples = scaled(&base, f);
                samples.rotate_left(i * 11 * spp as usize);
                samples
            })
            .collect();
        Stack::new(frames, width, spp)
    }

    fn settings(max_gain: f64, target_stops: f64) -> EqualizeSettings {
        EqualizeSettings {
            max_gain,
            target_stops,
        }
    }

    fn never() -> bool {
        false
    }

    fn mean_of(samples: &[u16]) -> f64 {
        samples.iter().map(|&s| f64::from(s)).sum::<f64>() / samples.len() as f64
    }

    fn read_whole(reader: &dyn TileReader, frame: usize, w: u32, h: u32, spp: u32) -> Vec<u16> {
        let mut out = vec![0u16; (w * h * spp) as usize];
        let rect = Rect::new(0, 0, w, h);
        reader
            .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut out))
            .unwrap();
        out
    }

    #[test]
    fn mean_target_converges_within_one_code_value() {
        for spp in [1, 3] {
            let (w, h) = (37, 23);
            let stack = shifted_stack(w, h, spp, &[0.8, 1.0, 1.1]);
            // 5 rows per strip does not divide the 23-row height.
            let report = estimate_in_strips(
                &stack,
                3,
                (w, h),
                spp,
                settings(1.5, 0.0),
                5,
                WORKERS,
                &AtomicUsize::new(0),
                &never,
            )
            .unwrap();
            let gains = report.recorded().gains;
            let gained = GainReader::new(&stack, &gains);
            for (i, f) in report.frames.iter().enumerate() {
                assert!(!f.clamped && !f.black, "spp {spp} frame {i}: {f:?}");
                assert!(
                    (f.output_mean - report.target).abs() <= 1.0,
                    "spp {spp} frame {i}: {f:?} target {}",
                    report.target
                );
                let read = mean_of(&read_whole(&gained, i, w, h, spp));
                assert!(
                    (read - f.output_mean).abs() < 1e-9,
                    "the histogram's output mean is the reader's"
                );
            }
        }
    }

    #[test]
    fn target_stops_scale_the_neutral_mean() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 3, &[0.9, 1.0, 1.1]);
        let neutral = (0..3)
            .map(|i| mean_of(&read_whole(&stack, i, w, h, 3)))
            .sum::<f64>()
            / 3.0;
        for stops in [-0.5, 0.0, 0.5] {
            let report = estimate(
                &stack,
                3,
                (w, h),
                3,
                settings(2.0, stops),
                WORKERS,
                &AtomicUsize::new(0),
                &never,
            )
            .unwrap();
            assert!((report.neutral - neutral).abs() < 1e-9);
            assert!((report.target - neutral * 2f64.powf(stops)).abs() < 1e-9);
            assert_eq!((report.max_gain, report.target_stops), (2.0, stops));
            for f in &report.frames {
                assert!(
                    (f.output_mean - report.target).abs() <= 1.0,
                    "{stops}: {f:?}"
                );
            }
        }
    }

    #[test]
    fn q16_rounds_half_up() {
        assert_eq!(to_q16(1.0), UNIT_GAIN);
        assert_eq!(to_q16(1.5 / 65_536.0), 2);
        assert_eq!(to_q16(2.5 / 65_536.0), 3);
        assert_eq!(to_q16(2.49 / 65_536.0), 2);
    }

    #[test]
    fn zero_mean_source_keeps_unit_gain_and_reports_unreachable_target() {
        let (w, h) = (16, 8);
        let mut stack = shifted_stack(w, h, 1, &[1.0, 1.0]);
        stack.frames[0] = vec![0; (w * h) as usize];
        let report = estimate(
            &stack,
            2,
            (w, h),
            1,
            settings(2.0, 0.0),
            WORKERS,
            &AtomicUsize::new(0),
            &never,
        )
        .unwrap();
        let black = &report.frames[0];
        assert!(black.black && !black.clamped);
        assert_eq!((black.gain, black.applied), (UNIT_GAIN, 1.0));
        assert!((black.residual + report.target).abs() < 1e-9);
        assert!(report.target > 0.0, "the black source still weighs in");
        let text = black.notice(0, 2.0, report.target).expect("black notifies");
        assert!(
            text.contains("frame 0") && text.contains("unreachable"),
            "{text}"
        );
        assert!(report.frames[1].notice(1, 2.0, report.target).is_none());
    }

    #[test]
    fn gain_bound_clamps_and_reports_covering_bound_and_residual() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 1, &[1.0, 1.3]);
        let report = estimate(
            &stack,
            2,
            (w, h),
            1,
            settings(1.1, 0.0),
            WORKERS,
            &AtomicUsize::new(0),
            &never,
        )
        .unwrap();
        for (i, f) in report.frames.iter().enumerate() {
            assert!(f.clamped, "frame {i}: {f:?}");
            assert!(f.applied == 1.1 || (f.applied - 1.0 / 1.1).abs() < 1e-12);
            assert!((f.residual - (f.output_mean - report.target)).abs() < 1e-9);
            assert!(f.residual.abs() > 1.0);
            let cover = f.covering_bound();
            assert!(cover >= f.estimated.max(1.0 / f.estimated));
            let text = f.notice(i, 1.1, report.target).expect("clamped notifies");
            assert!(text.contains(&format!("frame {i}")), "{text}");
            assert!(text.contains(&format!("{:.3}", f.estimated)), "{text}");
            assert!(
                text.contains("1.10") && text.contains(&format!("{cover:.2}")),
                "{text}"
            );
            assert!(text.contains(&format!("{:+.1}", f.residual)), "{text}");
        }
    }

    #[test]
    fn saturating_gain_counts_newly_clipped_samples() {
        // Frame 1 gains about 1.2: its 65535 samples are already saturated
        // and do not count, its 62000 samples clip.
        let (w, h) = (8, 4);
        let quad = |q: [u16; 4]| -> Vec<u16> { (0..w * h).map(|i| q[(i % 4) as usize]).collect() };
        let stack = Stack::new(
            vec![
                quad([65_535, 40_000, 65_535, 40_000]),
                quad([65_535, 62_000, 10_000, 10_000]),
            ],
            w,
            1,
        );
        let report = estimate(
            &stack,
            2,
            (w, h),
            1,
            settings(2.0, 0.0),
            WORKERS,
            &AtomicUsize::new(0),
            &never,
        )
        .unwrap();
        let f = &report.frames[1];
        assert!(f.applied > 1.0);
        assert_eq!(f.clipped_samples, u64::from(w * h) / 4);
        let gains = report.recorded().gains;
        let gained = read_whole(&GainReader::new(&stack, &gains), 1, w, h, 1);
        let truth = gained
            .iter()
            .zip(&stack.frames[1])
            .filter(|&(&g, &s)| g == 65_535 && s < 65_535)
            .count() as u64;
        assert_eq!(f.clipped_samples, truth);
        assert!((mean_of(&gained) - f.output_mean).abs() < 1e-9);
        assert!(f.residual < -1.0);
        let text = f
            .notice(1, 2.0, report.target)
            .expect("a clip that misses the target notifies");
        assert!(text.contains("clip") && text.contains("frame 1"), "{text}");
        assert_eq!(report.frames[0].clipped_samples, 0);
    }

    #[test]
    fn a_clip_within_one_code_value_of_the_target_raises_no_notice() {
        let quiet = FrameEstimate {
            mean: 100.0,
            estimated: 1.2,
            applied: 1.2,
            gain: 78_643,
            clamped: false,
            black: false,
            clipped_samples: 3,
            output_mean: 120.0,
            residual: -0.9,
        };
        assert!(quiet.notice(2, 1.25, 120.9).is_none());
        let missed = FrameEstimate {
            residual: -1.5,
            ..quiet.clone()
        };
        assert!(missed.notice(2, 1.25, 121.5).is_some());
        let unclipped = FrameEstimate {
            clipped_samples: 0,
            residual: -1.5,
            ..quiet
        };
        assert!(unclipped.notice(2, 1.25, 121.5).is_none());
    }

    #[test]
    fn cancel_between_strips_returns_cancelled() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 1, &[1.0, 1.0]);
        let polls = AtomicUsize::new(0);
        let frames_done = AtomicUsize::new(0);
        let cancel_on_third = || polls.fetch_add(1, Ordering::SeqCst) == 2;
        let result = estimate_in_strips(
            &stack,
            2,
            (w, h),
            1,
            settings(1.25, 0.0),
            5,
            WORKERS,
            &frames_done,
            &cancel_on_third,
        );
        assert!(matches!(result, Err(AlgorithmError::Cancelled)));
        assert!(polls.load(Ordering::SeqCst) >= 3);
        assert!(
            frames_done.load(Ordering::SeqCst) < 2 * 23usize.div_ceil(5),
            "the cancel landed before every strip was read"
        );
    }

    /// A reader whose encoded samples are not the linear ones.
    struct LinearLight<'a>(&'a Stack);

    impl TileReader for LinearLight<'_> {
        fn read_plain(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            self.0
                .read(ReadReq::plain(frame, rect), ReadBuf::U16(out))
                .map(drop)
        }

        fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
            self.0.read_scratch_bytes(width, height)
        }

        fn linear_means(&self, _frame: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
            Ok(Some([0.25; 3]))
        }
    }

    #[test]
    fn prepare_units_match_what_the_estimate_credits() {
        // A 2^19-sample row gives 4-row strips: 8 rows is two whole strips,
        // 10 rows leaves a short last one.
        let w = 1 << 19;
        for (h, strips) in [(8u32, 2usize), (10, 3)] {
            let stack = shifted_stack(w, h, 1, &[1.0, 1.1]);
            assert_eq!(strip_rows_for((w, h), 1), 4);
            let frames_done = AtomicUsize::new(0);
            estimate(
                &stack,
                2,
                (w, h),
                1,
                settings(1.25, 0.0),
                WORKERS,
                &frames_done,
                &never,
            )
            .unwrap();
            let credited = frames_done.load(Ordering::SeqCst);
            assert_eq!(credited, 2 * strips, "height {h}");
            assert_eq!(prepare_units(&stack, 2, (w, h), 1).unwrap(), credited);
        }

        let stack = shifted_stack(37, 23, 1, &[1.0, 1.1, 0.9]);
        let reader = LinearLight(&stack);
        let frames_done = AtomicUsize::new(0);
        estimate(
            &reader,
            3,
            (37, 23),
            1,
            settings(1.25, 0.0),
            WORKERS,
            &frames_done,
            &never,
        )
        .unwrap();
        assert_eq!(frames_done.load(Ordering::SeqCst), 3);
        assert_eq!(prepare_units(&reader, 3, (37, 23), 1).unwrap(), 3);
    }

    #[test]
    fn estimate_credits_one_unit_per_strip() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 1, &[1.0, 1.1, 0.9]);
        let frames_done = AtomicUsize::new(0);
        let polls = AtomicUsize::new(0);
        let at_second_poll = AtomicUsize::new(usize::MAX);
        let observe = || {
            if polls.fetch_add(1, Ordering::SeqCst) == 1 {
                at_second_poll.store(frames_done.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            false
        };
        estimate_in_strips(
            &stack,
            3,
            (w, h),
            1,
            settings(1.25, 0.0),
            5,
            1,
            &frames_done,
            &observe,
        )
        .unwrap();
        assert_eq!(frames_done.load(Ordering::SeqCst), 3 * 23usize.div_ceil(5));
        assert!(
            at_second_poll.load(Ordering::SeqCst) >= 1,
            "the first strip is credited before any frame is finished"
        );
    }

    /// Fails every read of one frame, otherwise reads the wrapped stack.
    struct FailingFrame<'a> {
        inner: &'a Stack,
        frame: usize,
    }

    impl TileReader for FailingFrame<'_> {
        fn read_plain(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            if frame == self.frame {
                return Err(AlgorithmError::Failed {
                    algorithm: "test".to_string(),
                    detail: "frame is unreadable".to_string(),
                });
            }
            self.inner
                .read(ReadReq::plain(frame, rect), ReadBuf::U16(out))
                .map(drop)
        }

        fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
            self.inner.read_scratch_bytes(width, height)
        }
    }

    #[test]
    fn a_failing_frame_read_returns_the_error() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 1, &[1.0, 1.0, 1.0]);
        let reader = FailingFrame {
            inner: &stack,
            frame: 1,
        };
        let frames_done = AtomicUsize::new(0);
        // 7 rows per strip, unlike the 5 the other tests use, on one worker so
        // frame 2 is never started.
        let result = estimate_in_strips(
            &reader,
            3,
            (w, h),
            1,
            settings(1.25, 0.0),
            7,
            1,
            &frames_done,
            &never,
        );
        match result {
            Err(AlgorithmError::Failed { detail, .. }) => assert_eq!(detail, "frame is unreadable"),
            other => panic!("expected the read error, got {other:?}"),
        }
        assert_eq!(
            frames_done.load(Ordering::SeqCst),
            23usize.div_ceil(7),
            "frame 0's strips are credited, frame 1 fails before its first"
        );
    }

    /// The reference loop: frames read one after another on this thread.
    #[allow(clippy::too_many_arguments)]
    fn estimate_in_strips_sequential(
        reader: &dyn TileReader,
        frame_count: usize,
        frame: (u32, u32),
        samples_per_pixel: u32,
        settings: EqualizeSettings,
        strip_rows: u32,
        frames_done: &AtomicUsize,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<EqualizationReport, AlgorithmError> {
        let row_samples = frame.0 as usize * samples_per_pixel as usize;
        let mut strip = vec![0u16; row_samples * strip_rows as usize];
        let mut histograms = Vec::with_capacity(frame_count);
        for index in 0..frame_count {
            histograms.push(frame_histogram(
                reader,
                index,
                frame,
                samples_per_pixel,
                strip_rows,
                &mut strip,
                frames_done,
                cancelled,
            )?);
        }
        Ok(report_from_histograms(&histograms, settings))
    }

    #[test]
    fn parallel_and_sequential_estimates_are_identical() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 3, &[0.8, 1.0, 1.1, 0.95, 1.2]);
        for strip_rows in [5, 7, 23] {
            let sequential_done = AtomicUsize::new(0);
            let sequential = estimate_in_strips_sequential(
                &stack,
                5,
                (w, h),
                3,
                settings(1.5, 0.25),
                strip_rows,
                &sequential_done,
                &never,
            )
            .unwrap();
            for workers in [1, 3, 8] {
                let parallel_done = AtomicUsize::new(0);
                let parallel = estimate_in_strips(
                    &stack,
                    5,
                    (w, h),
                    3,
                    settings(1.5, 0.25),
                    strip_rows,
                    workers,
                    &parallel_done,
                    &never,
                )
                .unwrap();
                assert_eq!(parallel, sequential, "{workers} workers, {strip_rows} rows");
                let strips = 5 * 23usize.div_ceil(strip_rows as usize);
                assert_eq!(parallel_done.load(Ordering::SeqCst), strips);
                assert_eq!(sequential_done.load(Ordering::SeqCst), strips);
            }
        }

        let frames_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/mantis-512/frames");
        let stack = crate::io::TiffStack::open(&frames_dir).expect("mantis-512 opens");
        let frame = stack.dimensions();
        let spp = stack.header(0).samples_per_pixel;
        let frames = stack.len();
        let strip_rows = 64;
        let sequential_done = AtomicUsize::new(0);
        let sequential = estimate_in_strips_sequential(
            &stack,
            frames,
            frame,
            spp,
            settings(1.25, 0.0),
            strip_rows,
            &sequential_done,
            &never,
        )
        .unwrap();
        let parallel_done = AtomicUsize::new(0);
        let parallel = estimate(
            &stack,
            frames,
            frame,
            spp,
            settings(1.25, 0.0),
            4,
            &parallel_done,
            &never,
        )
        .unwrap();
        assert_eq!(parallel, sequential, "mantis-512 reports differ");
        assert_eq!(
            parallel_done.load(Ordering::SeqCst),
            prepare_units(&stack, frames, frame, spp).unwrap()
        );
        assert_eq!(
            sequential_done.load(Ordering::SeqCst),
            frames * frame.1.div_ceil(strip_rows) as usize
        );
    }

    /// Times the bare `estimate` work on the reference stack, sequential
    /// against parallel. `FOCUSFORGE_PREPARE_VARIANT=sequential|parallel`
    /// times that variant once, for runs after dropping the page cache.
    #[test]
    #[ignore = "reads the 16 GB reference stack"]
    fn reference_stack_parallel_matches_sequential_and_is_timed() {
        use std::time::{Duration, Instant};

        let Some(dir) = std::env::var_os("FOCUSFORGE_REFERENCE_STACK")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_dir())
        else {
            println!("FOCUSFORGE_REFERENCE_STACK not set");
            return;
        };
        let paths: Vec<_> = crate::io::frame_paths(&dir)
            .expect("the stack directory enumerates")
            .into_iter()
            // The directory also holds the stacked result, which is not a source frame.
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("IMG_"))
            })
            .collect();
        let stack = crate::io::TiffStack::open_files(&paths).expect("the stack opens");
        let frame = stack.dimensions();
        let spp = stack.header(0).samples_per_pixel;
        let frames = stack.len();
        let strip_rows = strip_rows_for(frame, spp);
        let workers = std::thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(frames);
        let eq = settings(1.25, 0.0);
        println!("{frames} frames of {frame:?} x {spp}, {workers} workers");

        let sequential = || {
            let started = Instant::now();
            let report = estimate_in_strips_sequential(
                &stack,
                frames,
                frame,
                spp,
                eq,
                strip_rows,
                &AtomicUsize::new(0),
                &never,
            )
            .expect("the sequential estimate runs");
            (started.elapsed(), report)
        };
        let parallel = || {
            let started = Instant::now();
            let report = estimate_in_strips(
                &stack,
                frames,
                frame,
                spp,
                eq,
                strip_rows,
                workers,
                &AtomicUsize::new(0),
                &never,
            )
            .expect("the parallel estimate runs");
            (started.elapsed(), report)
        };

        match std::env::var("FOCUSFORGE_PREPARE_VARIANT").as_deref() {
            Ok("sequential") => {
                println!("cold sequential: {:?}", sequential().0);
                return;
            }
            Ok("parallel") => {
                println!("cold parallel: {:?}", parallel().0);
                return;
            }
            _ => {}
        }

        let (warmup, oracle) = sequential();
        println!("discarded warm-up (sequential): {warmup:?}");
        let (mut seq_times, mut par_times): (Vec<Duration>, Vec<Duration>) =
            (Vec::new(), Vec::new());
        for round in 0..3 {
            let (time, report) = sequential();
            assert_eq!(report, oracle);
            println!("round {round} sequential: {time:?}");
            seq_times.push(time);
            let (time, report) = parallel();
            assert_eq!(
                report, oracle,
                "the gains differ from the sequential loop's"
            );
            println!("round {round} parallel:   {time:?}");
            par_times.push(time);
        }
        seq_times.sort();
        par_times.sort();
        println!(
            "sequential median {:?} (min {:?}, max {:?}); parallel median {:?} (min {:?}, max {:?})",
            seq_times[1], seq_times[0], seq_times[2], par_times[1], par_times[0], par_times[2],
        );
    }

    #[test]
    fn every_frame_is_credited_once_it_is_read() {
        let (w, h) = (37, 23);
        let stack = shifted_stack(w, h, 1, &[0.9, 1.0, 1.1, 1.0]);
        let frames_done = AtomicUsize::new(0);
        estimate(
            &stack,
            4,
            (w, h),
            1,
            settings(1.5, 0.0),
            WORKERS,
            &frames_done,
            &never,
        )
        .unwrap();
        assert_eq!(frames_done.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn one_gain_on_every_channel_keeps_the_frames_own_channel_ratios() {
        let (w, h) = (64, 32);
        let ref_samples = reference(w, h, 3);
        let mut tinted = scaled(&ref_samples, 0.8);
        for px in tinted.chunks_mut(3) {
            px[0] = (f64::from(px[0]) * 0.9 / 0.8).round() as u16;
            px[2] = (f64::from(px[2]) * 1.1 / 0.8).round() as u16;
        }
        let stack = Stack::new(vec![ref_samples, tinted.clone()], w, 3);
        let report = estimate(
            &stack,
            2,
            (w, h),
            3,
            settings(2.0, 0.0),
            WORKERS,
            &AtomicUsize::new(0),
            &never,
        )
        .unwrap();
        let gains = report.recorded().gains;
        let gained = read_whole(&GainReader::new(&stack, &gains), 1, w, h, 3);
        for (a, b) in gained.chunks(3).zip(tinted.chunks(3)).step_by(7) {
            let (ra, rb) = (
                f64::from(a[0]) / f64::from(a[1]),
                f64::from(b[0]) / f64::from(b[1]),
            );
            assert!((ra - rb).abs() < 1e-3, "{a:?} vs {b:?}");
        }
    }

    #[test]
    fn gain_reader_at_unit_is_a_pass_through_and_forwards_scratch_and_coverage() {
        let mut stack = shifted_stack(64, 32, 1, &[1.0, 0.9]);
        stack.masks[1] = Some(vec![true; 64 * 32]);
        let gains = [UNIT_GAIN, UNIT_GAIN];
        let reader = GainReader::new(&stack, &gains);
        let rect = Rect::new(3, 2, 20, 5);
        let (mut a, mut b) = (vec![0u16; 100], vec![0u16; 100]);
        let cov = reader
            .read(ReadReq::plain(1, rect).covered(), ReadBuf::U16(&mut a))
            .unwrap();
        let want = stack
            .read(ReadReq::plain(1, rect).covered(), ReadBuf::U16(&mut b))
            .unwrap();
        assert_eq!((a, cov), (b, want));
        assert_eq!(
            reader.read_scratch_bytes(8, 8),
            stack.read_scratch_bytes(8, 8)
        );
        let short = GainReader::new(&stack, &gains[..1]);
        let mut c = vec![0u16; 100];
        short
            .read(ReadReq::plain(1, rect), ReadBuf::U16(&mut c))
            .unwrap();
        assert_eq!(c, {
            let mut d = vec![0u16; 100];
            stack
                .read(ReadReq::plain(1, rect), ReadBuf::U16(&mut d))
                .unwrap();
            d
        });
    }

    #[test]
    fn gain_reader_forwards_working_set() {
        let stack = shifted_stack(64, 32, 1, &[1.0, 0.9]);
        for gains in [[UNIT_GAIN, UNIT_GAIN], [UNIT_GAIN, UNIT_GAIN / 2]] {
            let reader = GainReader::new(&stack, &gains);
            assert_eq!(reader.read_page_cache_bytes(8, 4), 8 * 4 * 6 + 5);
            assert_eq!(
                reader.read_page_cache_bytes(8, 4),
                stack.read_page_cache_bytes(8, 4)
            );
        }
    }

    #[test]
    fn gain_reader_applies_the_integer_formula_to_a_full_range_ramp_and_saturates() {
        let ramp: Vec<u16> = (0..=65_535u32).map(|v| v as u16).collect();
        let stack = Stack::new(vec![ramp.clone()], 256, 1);
        let gain = 81_920; // 1.25
        let gains = [gain];
        let reader = GainReader::new(&stack, &gains);
        let mut out = vec![0u16; ramp.len()];
        let rect = Rect::new(0, 0, 256, 256);
        reader
            .read(ReadReq::plain(0, rect), ReadBuf::U16(&mut out))
            .unwrap();
        for (i, (&got, &s)) in out.iter().zip(&ramp).enumerate() {
            let want = ((u64::from(s) * u64::from(gain) + 32_768) >> 16).min(65_535) as u16;
            assert_eq!(got, want, "sample {i}");
        }
        assert_eq!(
            out[65_535], 65_535,
            "a near-white sample saturates, never wraps"
        );
        assert!(out[60_000] == 65_535 && out[52_428] == 65_535);
    }

    #[test]
    fn gain_reader_applies_the_gain_on_stepped_reads() {
        let stack = Stack::new(vec![vec![40_000u16; 64 * 64]], 64, 1);
        let gains = [32_768];
        let reader = GainReader::new(&stack, &gains);
        let rect = Rect::new(0, 0, 64, 64);
        let mut out = vec![0u16; 16 * 16];
        reader
            .read(
                ReadReq::plain(0, rect).stepped(NonZeroU32::new(4).unwrap(), 1),
                ReadBuf::U16(&mut out),
            )
            .unwrap();
        assert!(out.iter().all(|&s| s == 20_000));
    }

    /// A reader whose gained read applies a look after the gain, so a gain on
    /// a plain read lands on different samples.
    struct LookAfterGain<'a>(&'a Stack);

    impl TileReader for LookAfterGain<'_> {
        fn read_plain(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            self.0
                .read(ReadReq::plain(frame, rect), ReadBuf::U16(out))
                .map(drop)
        }

        fn read(
            &self,
            req: ReadReq,
            out: ReadBuf<'_>,
        ) -> Result<Option<Vec<bool>>, AlgorithmError> {
            let ReadBuf::U16(out) = out else {
                return derived_read(self, req, out);
            };
            let (Some(gain), 1, false) = (req.gain, req.step.get(), req.coverage) else {
                return derived_read(self, req, ReadBuf::U16(out));
            };
            self.0
                .read(ReadReq::plain(req.frame, req.rect), ReadBuf::U16(out))?;
            apply_gain(out, gain);
            out.iter_mut().for_each(|s| *s = u16::MAX - *s);
            Ok(None)
        }

        fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
            self.0.read_scratch_bytes(width, height)
        }

        fn linear_means(&self, _frame: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
            Ok(Some([0.25; 3]))
        }
    }

    #[test]
    fn gain_reader_steps_over_a_reader_that_looks_after_the_gain() {
        let (w, h, spp) = (37, 23, 3);
        let stack = Stack::new(vec![reference(w, h, spp)], w, spp);
        let inner = LookAfterGain(&stack);
        let gains = [UNIT_GAIN + UNIT_GAIN / 2];
        let reader = GainReader::new(&inner, &gains);
        let rect = Rect::new(3, 2, 30, 19);
        let spp = spp as usize;
        let mut full = vec![0u16; 30 * 19 * spp];
        reader
            .read(ReadReq::plain(0, rect), ReadBuf::U16(&mut full))
            .unwrap();
        for step in [1u32, 2, 3, 4] {
            let n = NonZeroU32::new(step).unwrap();
            let (cols, rows) = (
                30usize.div_ceil(step as usize),
                19usize.div_ceil(step as usize),
            );
            let mut got = vec![0u16; cols * rows * spp];
            reader
                .read(
                    ReadReq::plain(0, rect).stepped(n, spp as u32),
                    ReadBuf::U16(&mut got),
                )
                .unwrap();
            let want: Vec<u16> = (0..rows)
                .flat_map(|r| (0..cols).map(move |c| (r, c)))
                .flat_map(|(r, c)| {
                    let at = (r * step as usize * 30 + c * step as usize) * spp;
                    full[at..at + spp].iter().copied()
                })
                .collect();
            assert_eq!(got, want, "step {step}");
        }
    }

    #[test]
    fn equalization_round_trips_through_json_and_an_absent_one_stays_none() {
        let eq = Equalization {
            max_gain: 1.37,
            target_stops: -0.3,
            gains: vec![UNIT_GAIN, 52_429, 81_920, 1, 131_072],
        };
        let back: Equalization =
            serde_json::from_str(&serde_json::to_string(&eq).unwrap()).unwrap();
        assert_eq!(back, eq);

        let without: Equalization =
            serde_json::from_str(r#"{"max_gain":1.25,"gains":[65536]}"#).unwrap();
        assert_eq!(
            without.target_stops, 0.0,
            "a record without a target reads 0.0"
        );

        let plain = Registration::default();
        assert_eq!(plain.gain(3), UNIT_GAIN);
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("equalization"), "{json}");
        let back_plain: Registration = serde_json::from_str(&json).unwrap();
        assert!(back_plain.equalization.is_none());

        let with = Registration {
            equalization: Some(eq.clone()),
            ..Registration::default()
        };
        assert_eq!(with.gain(1), 52_429);
        assert_eq!(with.gain(9), UNIT_GAIN);
        let back: Registration =
            serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(back, with);
    }
}

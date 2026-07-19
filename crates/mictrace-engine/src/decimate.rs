//! Per-channel decimator (spec/02-audio-engine.md §2.7): one pass over each
//! tick's samples feeds two consumers at once —
//!
//! 1. **Live waveform** — signed min/max pairs at [`WAVEFORM_COLUMNS_PER_SEC`]
//!    (~60 columns/s) for the scrolling channel-strip waveform. The card's
//!    unipolar `max(|min|, |max|)` rendering and its re-decimation to pixel
//!    width are UI-side choices (spec/05 §5.2, M2.6) — the engine keeps the
//!    signed pair.
//! 2. **Timeline series** — 1 point/s of RMS dB + peak dB (same dB convention
//!    as `meters.rs`), plus the channel's fused SCP score (spec/02 §2.5's
//!    `mictrace_engine::scp::ScpScore::score`, TODO M3.15). Unlike RMS/peak,
//!    the score isn't derived from `samples` here — `ScpFusion::process`
//!    already turns a tick's raw block into one `0.0..=100.0` value one
//!    layer up the stack (this crate keeps "one score per already-computed
//!    tick", not a second feature-extraction pass) — so `process_block`
//!    takes it as an extra parameter, computed by the same host call that
//!    hands it `samples`. RF/battery join from telemetry outside this crate.
//!
//! Both series are addressed by **absolute index** on the same sample clock
//! as replay/meters/alerts (u64 samples since engine start): column `i`
//! covers samples `[i * samples_per_column, (i + 1) * samples_per_column)`
//! and point `i` covers second `i`, so "jump to where the alert fired" stays
//! exact arithmetic. Each series retains a fixed window (the 300 s replay /
//! timeline horizon); older entries read as `None`.
//!
//! Everything is allocated once in [`ChannelDecimator::new`]; `process_block`
//! is pure per-sample compares plus O(emitted) stores, so it runs on the tick
//! path per spec/02 §2.1 (see `tests/no_alloc.rs`).

use crate::meters::{linear_to_db, FLOOR_DB};

/// Waveform resolution: ~60 columns per second (spec/02 §2.7).
pub const WAVEFORM_COLUMNS_PER_SEC: u32 = 60;
/// Retained waveform window, matching the 300 s replay / timeline horizon
/// (spec/02 §2.3, spec/05 §5.3); the card's ~60 s view is a suffix of it.
pub const WAVEFORM_WINDOW_SECS: u32 = 300;
/// Retained timeline window: 300 s ⇒ 300 points per series (spec/02 §2.7).
pub const TIMELINE_WINDOW_SECS: u32 = 300;

/// One waveform column: signed extremes of `samples_per_column` samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaveformColumn {
    pub min: f32,
    pub max: f32,
}

/// One 1 Hz timeline point (spec/02 §2.7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimelinePoint {
    pub rms_db: f32,
    pub peak_db: f32,
    /// The channel's fused SCP score during this second, `0.0..=100.0`
    /// (spec/02 §2.5, TODO M3.15). Takes the **max** of every
    /// `process_block` call's `scp_score` argument that contributed to this
    /// point — like `peak_db`, not `rms_db` — so a brief fault that attacks
    /// and releases within one second still survives decimation instead of
    /// being averaged toward normal; a host that never supplies a nonzero
    /// score (no SCP fusion wired up) reads a steady `0.0`.
    pub scp_score: f32,
}

/// What one `process_block` call completed, borrowed from buffers owned by
/// the decimator (valid until the next call). `columns[k]` has absolute
/// index `first_column + k`; likewise for points.
#[derive(Debug)]
pub struct DecimatedBlock<'a> {
    pub columns: &'a [WaveformColumn],
    pub first_column: u64,
    pub points: &'a [TimelinePoint],
    pub first_point: u64,
}

/// Per-channel decimator state, fed one block of samples per engine tick
/// (the same live block the channel's meter sees).
pub struct ChannelDecimator {
    channel: u32,
    samples_per_column: u64,
    samples_per_point: u64,
    // In-progress column (min starts at +inf / max at -inf so the first
    // sample of each column sets both).
    col_min: f32,
    col_max: f32,
    col_fill: u64,
    // In-progress timeline point.
    point_sum_sq: f64,
    point_peak: f32,
    point_fill: u64,
    // Running max of `process_block`'s `scp_score` argument since the point
    // in progress started (see `TimelinePoint::scp_score`'s doc comment for
    // why max, not mean).
    point_scp_max: f32,
    // Absolute index of the *next* column/point to be emitted.
    columns_end: u64,
    points_end: u64,
    // Retained windows: fixed-size rings indexed by absolute index % len.
    column_history: Vec<WaveformColumn>,
    point_history: Vec<TimelinePoint>,
    // Per-call emission buffers, sized in `new` for `max_block_len`.
    emitted_columns: Vec<WaveformColumn>,
    emitted_points: Vec<TimelinePoint>,
}

impl ChannelDecimator {
    /// `max_block_len` is the largest block `process_block` will see (the
    /// engine tick's fixed block length); it sizes the per-call emission
    /// buffers so the steady state never allocates. Larger blocks still
    /// decimate correctly — they just may allocate to grow those buffers.
    ///
    /// `window_secs` sizes *both* retained windows (waveform columns and
    /// timeline points scale together — spec/02 §2.7 ties them to the same
    /// replay/timeline horizon, M2.2's `--replay-seconds`) rather than the
    /// crate's documented 300 s defaults ([`WAVEFORM_WINDOW_SECS`] /
    /// [`TIMELINE_WINDOW_SECS`]), so a caller whose replay ring is
    /// configured to a different length can keep the waveform/timeline
    /// history in sync with what's actually still in the ring — a per-
    /// channel scrub window plotted against a shorter or longer window than
    /// the ring holds would either show stale padding or be unable to reach
    /// audio the ring still has.
    pub fn new(channel: u32, sample_rate: u32, max_block_len: usize, window_secs: u32) -> Self {
        // `.max(1)`: a zero window would make both retained rings
        // zero-length, and every later `% history.len()` a division by
        // zero — clamped rather than treated as an error since `new` is
        // otherwise infallible and a degenerate window is still a
        // well-defined (if useless) one-column/one-point history.
        let window_secs = window_secs.max(1);
        let samples_per_column = u64::from(sample_rate / WAVEFORM_COLUMNS_PER_SEC).max(1);
        let samples_per_point = u64::from(sample_rate).max(1);
        let column_window = (WAVEFORM_COLUMNS_PER_SEC as usize) * (window_secs as usize);
        let point_window = window_secs as usize;
        let max_cols_per_block = max_block_len as u64 / samples_per_column + 2;
        let max_points_per_block = max_block_len as u64 / samples_per_point + 2;
        Self {
            channel,
            samples_per_column,
            samples_per_point,
            col_min: f32::INFINITY,
            col_max: f32::NEG_INFINITY,
            col_fill: 0,
            point_sum_sq: 0.0,
            point_peak: 0.0,
            point_fill: 0,
            point_scp_max: 0.0,
            columns_end: 0,
            points_end: 0,
            column_history: vec![WaveformColumn { min: 0.0, max: 0.0 }; column_window],
            point_history: vec![
                TimelinePoint {
                    rms_db: FLOOR_DB,
                    peak_db: FLOOR_DB,
                    scp_score: 0.0,
                };
                point_window
            ],
            emitted_columns: Vec::with_capacity(max_cols_per_block as usize),
            emitted_points: Vec::with_capacity(max_points_per_block as usize),
        }
    }

    pub fn channel(&self) -> u32 {
        self.channel
    }

    /// Samples per waveform column (absolute-time mapping: column `i` covers
    /// samples `[i * samples_per_column, (i + 1) * samples_per_column)`).
    pub fn samples_per_column(&self) -> u64 {
        self.samples_per_column
    }

    /// Samples per timeline point (point `i` covers second `i`).
    pub fn samples_per_point(&self) -> u64 {
        self.samples_per_point
    }

    /// One past the newest completed column's absolute index.
    pub fn columns_end(&self) -> u64 {
        self.columns_end
    }

    /// Oldest column still retained (window start).
    pub fn columns_start(&self) -> u64 {
        self.columns_end
            .saturating_sub(self.column_history.len() as u64)
    }

    /// One past the newest completed point's absolute index.
    pub fn points_end(&self) -> u64 {
        self.points_end
    }

    /// Oldest point still retained (window start).
    pub fn points_start(&self) -> u64 {
        self.points_end
            .saturating_sub(self.point_history.len() as u64)
    }

    /// Random access into the retained waveform window; `None` once evicted
    /// or not yet emitted.
    pub fn column(&self, index: u64) -> Option<WaveformColumn> {
        if index < self.columns_start() || index >= self.columns_end {
            return None;
        }
        self.column_history
            .get((index % self.column_history.len() as u64) as usize)
            .copied()
    }

    /// Random access into the retained timeline window; `None` once evicted
    /// or not yet emitted.
    pub fn point(&self, index: u64) -> Option<TimelinePoint> {
        if index < self.points_start() || index >= self.points_end {
            return None;
        }
        self.point_history
            .get((index % self.point_history.len() as u64) as usize)
            .copied()
    }

    /// Processes one tick's worth of samples in a single pass, updating both
    /// resolutions, and returns whatever columns/points completed inside this
    /// block (usually zero or one column, rarely a point). `scp_score` is
    /// this whole block's already-fused SCP score (spec/02 §2.5) — one value
    /// per call, applied uniformly to every sample in it, since fusion runs
    /// once per tick over the same block rather than per sample; pass `0.0`
    /// if no SCP fusion is wired up (matching [`TimelinePoint::scp_score`]'s
    /// "no fault" baseline).
    pub fn process_block(&mut self, samples: &[f32], scp_score: f32) -> DecimatedBlock<'_> {
        self.emitted_columns.clear();
        self.emitted_points.clear();
        let first_column = self.columns_end;
        let first_point = self.points_end;
        self.point_scp_max = self.point_scp_max.max(scp_score);

        for &s in samples {
            // Waveform accumulator.
            self.col_min = self.col_min.min(s);
            self.col_max = self.col_max.max(s);
            self.col_fill += 1;
            if self.col_fill == self.samples_per_column {
                let column = WaveformColumn {
                    min: self.col_min,
                    max: self.col_max,
                };
                let slot = (self.columns_end % self.column_history.len() as u64) as usize;
                self.column_history[slot] = column;
                self.emitted_columns.push(column);
                self.columns_end += 1;
                self.col_min = f32::INFINITY;
                self.col_max = f32::NEG_INFINITY;
                self.col_fill = 0;
            }

            // Timeline accumulator.
            self.point_sum_sq += f64::from(s) * f64::from(s);
            self.point_peak = self.point_peak.max(s.abs());
            self.point_fill += 1;
            if self.point_fill == self.samples_per_point {
                let rms = (self.point_sum_sq / self.samples_per_point as f64).sqrt() as f32;
                let point = TimelinePoint {
                    rms_db: linear_to_db(rms),
                    peak_db: linear_to_db(self.point_peak),
                    scp_score: self.point_scp_max,
                };
                let slot = (self.points_end % self.point_history.len() as u64) as usize;
                self.point_history[slot] = point;
                self.emitted_points.push(point);
                self.points_end += 1;
                self.point_sum_sq = 0.0;
                self.point_peak = 0.0;
                self.point_fill = 0;
                self.point_scp_max = 0.0;
            }
        }

        DecimatedBlock {
            columns: &self.emitted_columns,
            first_column,
            points: &self.emitted_points,
            first_point,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Emissions collected by `feed`, tagged with their absolute indices.
    type Emitted = (Vec<(u64, WaveformColumn)>, Vec<(u64, TimelinePoint)>);

    /// Feeds `samples` in `block_len`-sized blocks (last one may be short)
    /// with a constant `scp_score` on every call, collecting every emitted
    /// column and point with its absolute index. Most tests here care only
    /// about the RMS/peak/waveform math, so `0.0` (no fault) is the usual
    /// argument — see `feed_with_scores` for tests exercising `scp_score`
    /// itself.
    fn feed(dec: &mut ChannelDecimator, samples: &[f32], block_len: usize) -> Emitted {
        feed_with_scores(dec, samples, block_len, 0.0)
    }

    fn feed_with_scores(
        dec: &mut ChannelDecimator,
        samples: &[f32],
        block_len: usize,
        scp_score: f32,
    ) -> Emitted {
        let mut columns = Vec::new();
        let mut points = Vec::new();
        for block in samples.chunks(block_len) {
            let out = dec.process_block(block, scp_score);
            for (k, &c) in out.columns.iter().enumerate() {
                columns.push((out.first_column + k as u64, c));
            }
            for (k, &p) in out.points.iter().enumerate() {
                points.push((out.first_point + k as u64, p));
            }
        }
        (columns, points)
    }

    fn sine(amplitude: f32, freq_hz: f32, sample_rate: u32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                amplitude * (2.0 * std::f32::consts::PI * freq_hz * t).sin()
            })
            .collect()
    }

    #[test]
    fn column_length_is_exact_at_both_supported_rates() {
        // 60 col/s divides both nominal rates exactly (spec/02 §2.1).
        assert_eq!(
            ChannelDecimator::new(0, 48_000, 240, WAVEFORM_WINDOW_SECS).samples_per_column(),
            800
        );
        assert_eq!(
            ChannelDecimator::new(0, 44_100, 240, WAVEFORM_WINDOW_SECS).samples_per_column(),
            735
        );
    }

    #[test]
    fn column_min_max_is_exact_even_when_the_column_spans_blocks() {
        let mut dec = ChannelDecimator::new(0, 48_000, 240, WAVEFORM_WINDOW_SECS);
        // One 800-sample column, fed in 240-sample tick blocks: the min lands
        // in the first block, the max in the last.
        let mut samples = vec![0.1f32; 800];
        samples[7] = -0.75;
        samples[790] = 0.5;
        let (columns, points) = feed(&mut dec, &samples, 240);
        assert_eq!(columns.len(), 1);
        let (index, col) = columns[0];
        assert_eq!(index, 0);
        assert_eq!(col.min, -0.75);
        assert_eq!(col.max, 0.5);
        assert!(points.is_empty(), "no point before a full second");
        // The partial 4th block (800 = 3*240 + 80) left a column in progress.
        assert_eq!(dec.columns_end(), 1);
    }

    #[test]
    fn one_second_yields_sixty_columns_and_one_point() {
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        let samples = sine(0.5, 1000.0, sample_rate, sample_rate as usize);
        let (columns, points) = feed(&mut dec, &samples, 240);
        assert_eq!(columns.len(), WAVEFORM_COLUMNS_PER_SEC as usize);
        assert_eq!(points.len(), 1);
        assert_eq!(dec.columns_end(), 60);
        assert_eq!(dec.points_end(), 1);
        // Absolute indices are contiguous from zero.
        for (expect, (index, _)) in columns.iter().enumerate() {
            assert_eq!(*index, expect as u64);
        }
    }

    #[test]
    fn sine_timeline_point_reports_known_rms_and_peak() {
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        // Amplitude 0.5 ⇒ peak −6.02 dBFS, RMS 0.5/√2 ⇒ −9.03 dBFS. 1 kHz
        // divides 48 kHz exactly, so one second holds whole cycles and the
        // discrete RMS matches the analytic value tightly.
        let samples = sine(0.5, 1000.0, sample_rate, sample_rate as usize);
        let (_columns, points) = feed(&mut dec, &samples, 240);
        assert_eq!(points.len(), 1);
        let (index, point) = points[0];
        assert_eq!(index, 0);
        assert!(
            (point.rms_db - (-9.03)).abs() < 0.1,
            "rms_db = {}",
            point.rms_db
        );
        assert!(
            (point.peak_db - (-6.02)).abs() < 0.1,
            "peak_db = {}",
            point.peak_db
        );
        // The sine is symmetric: columns are near ±0.5 once a full cycle
        // fits in a column (800 samples = 16⅔ cycles).
        let col = dec
            .column(0)
            .map_or(WaveformColumn { min: 0.0, max: 0.0 }, |c| c);
        assert!((col.max - 0.5).abs() < 1e-3, "col.max = {}", col.max);
        assert!((col.min + 0.5).abs() < 1e-3, "col.min = {}", col.min);
    }

    #[test]
    fn silence_reads_floor_on_the_timeline() {
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        let samples = vec![0.0f32; sample_rate as usize];
        let (columns, points) = feed(&mut dec, &samples, 240);
        assert_eq!(points[0].1.rms_db, FLOOR_DB);
        assert_eq!(points[0].1.peak_db, FLOOR_DB);
        for (_, col) in columns {
            assert_eq!(col.min, 0.0);
            assert_eq!(col.max, 0.0);
        }
    }

    #[test]
    fn a_block_larger_than_a_column_emits_multiple_columns() {
        let mut dec = ChannelDecimator::new(0, 48_000, 2400, WAVEFORM_WINDOW_SECS);
        let mut samples = vec![0.0f32; 2400]; // exactly 3 columns of 800
        samples[100] = -0.2; // column 0
        samples[900] = 0.4; // column 1
        samples[2300] = -0.9; // column 2
        let out = dec.process_block(&samples, 0.0);
        assert_eq!(out.first_column, 0);
        assert_eq!(out.columns.len(), 3);
        assert_eq!(out.columns[0].min, -0.2);
        assert_eq!(out.columns[1].max, 0.4);
        assert_eq!(out.columns[2].min, -0.9);
    }

    #[test]
    fn windows_evict_oldest_but_absolute_indices_keep_counting() {
        // sample_rate 60 ⇒ 1 sample/column, 60 samples/point: the whole
        // 300 s waveform window (18 000 columns) fits in 18 000 samples.
        let mut dec = ChannelDecimator::new(0, 60, 64, WAVEFORM_WINDOW_SECS);
        let window = (WAVEFORM_COLUMNS_PER_SEC as u64) * u64::from(WAVEFORM_WINDOW_SECS);
        let total = window + 100;
        let samples: Vec<f32> = (0..total).map(|i| (i % 128) as f32 / 128.0).collect();
        let _ = feed(&mut dec, &samples, 64);

        assert_eq!(dec.columns_end(), total);
        assert_eq!(dec.columns_start(), 100);
        assert!(dec.column(99).is_none(), "evicted column must read None");
        assert!(dec.column(total).is_none(), "future column must read None");
        let oldest = dec.column(100).map(|c| c.max);
        assert_eq!(oldest, Some(100.0 / 128.0)); // sample 100, 100 % 128 = 100
        let newest = dec.column(total - 1).map(|c| c.max);
        assert_eq!(newest, Some(((total - 1) % 128) as f32 / 128.0));

        // Timeline: 300-point window over 305 emitted points.
        assert_eq!(dec.points_end(), total / 60);
        assert_eq!(dec.points_start(), total / 60 - 300);
        assert!(dec.point(dec.points_start() - 1).is_none());
        assert!(dec.point(dec.points_start()).is_some());
        assert!(dec.point(dec.points_end() - 1).is_some());
    }

    /// `window_secs` actually drives the retained history size — not still
    /// hardcoded to the crate's 300 s defaults — so a caller whose replay
    /// ring is configured shorter (M2.2's `--replay-seconds`) gets a
    /// waveform/timeline window that matches, rather than one padded with
    /// 300 s of stale zeros the ring never held.
    #[test]
    fn window_secs_scales_the_retained_history_not_the_300s_defaults() {
        // sample_rate 60 ⇒ 1 sample/column, 60 samples/point, same shape as
        // the eviction test above but with a 10 s window instead of 300 s.
        let short_window_secs = 10;
        let mut dec = ChannelDecimator::new(0, 60, 64, short_window_secs);
        let window = (WAVEFORM_COLUMNS_PER_SEC as u64) * u64::from(short_window_secs);
        assert_eq!(window, 600, "sanity: this test's window really is short");
        let total = window + 50;
        let samples: Vec<f32> = (0..total).map(|i| (i % 128) as f32 / 128.0).collect();
        let _ = feed(&mut dec, &samples, 64);

        assert_eq!(dec.columns_end(), total);
        assert_eq!(
            dec.columns_start(),
            50,
            "retained window should be the requested 10 s (600 columns), not 300 s"
        );
        assert!(dec.column(49).is_none(), "evicted column must read None");
        let oldest = dec.column(50).map(|c| c.max);
        assert_eq!(oldest, Some(50.0 / 128.0));

        // Timeline: a 10 s point window over 10-ish emitted points.
        assert_eq!(dec.points_end(), total / 60);
        assert_eq!(dec.points_start(), (total / 60).saturating_sub(10));
    }

    #[test]
    fn point_indices_stay_contiguous_across_many_blocks() {
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        let samples = sine(0.25, 440.0, sample_rate, 3 * sample_rate as usize);
        let (_columns, points) = feed(&mut dec, &samples, 240);
        assert_eq!(points.len(), 3);
        for (expect, (index, point)) in points.iter().enumerate() {
            assert_eq!(*index, expect as u64);
            assert!(
                (point.peak_db - (-12.04)).abs() < 0.2,
                "peak = {}",
                point.peak_db
            );
        }
        assert_eq!(dec.points_end(), 3);
    }

    #[test]
    fn zero_sample_rate_does_not_panic_or_divide_by_zero() {
        let mut dec = ChannelDecimator::new(0, 0, 16, WAVEFORM_WINDOW_SECS);
        // Degenerate but must stay well-defined: 1 sample per column/point.
        let out = dec.process_block(&[0.5, -0.5], 0.0);
        assert_eq!(out.columns.len(), 2);
        assert_eq!(out.points.len(), 2);
    }

    // --- scp_score ---

    #[test]
    fn scp_score_joins_the_timeline_point() {
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        let samples = vec![0.0f32; sample_rate as usize];
        let (_columns, points) = feed_with_scores(&mut dec, &samples, 240, 42.5);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].1.scp_score, 42.5);
    }

    #[test]
    fn scp_score_defaults_to_zero_when_the_host_supplies_none() {
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        let samples = vec![0.0f32; sample_rate as usize];
        let (_columns, points) = feed(&mut dec, &samples, 240); // feed's constant 0.0
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].1.scp_score, 0.0);
    }

    #[test]
    fn scp_score_takes_the_max_within_a_point_not_the_last_value() {
        // A point spans 48 000 samples fed in 240-sample blocks (200 ticks).
        // The score spikes mid-point then drops back down before the point
        // completes -- the emitted point must still show the spike (like
        // `peak_db`), not whatever the score happened to be on the last
        // tick.
        let sample_rate = 48_000;
        let mut dec = ChannelDecimator::new(0, sample_rate, 240, WAVEFORM_WINDOW_SECS);
        let block = vec![0.0f32; 240];
        let mut points = Vec::new();
        for i in 0..200 {
            let score = if i == 100 { 87.0 } else { 5.0 };
            let out = dec.process_block(&block, score);
            for (k, &p) in out.points.iter().enumerate() {
                points.push((out.first_point + k as u64, p));
            }
        }
        assert_eq!(points.len(), 1);
        assert_eq!(
            points[0].1.scp_score, 87.0,
            "the mid-point spike must survive"
        );
    }

    #[test]
    fn scp_score_resets_after_a_point_completes() {
        // First point scores high, second point scores low: the second
        // point's max must not be contaminated by the first point's already-
        // emitted spike.
        let sample_rate = 60; // 1 sample/point block below, tiny for a short test
        let mut dec = ChannelDecimator::new(0, sample_rate, 4, WAVEFORM_WINDOW_SECS);
        let mut points = Vec::new();
        let block = vec![0.0f32; 4];
        for i in 0..30 {
            // 30 * 4 = 120 samples = two 60-sample points.
            let score = if i < 15 { 90.0 } else { 3.0 };
            let out = dec.process_block(&block, score);
            for (k, &p) in out.points.iter().enumerate() {
                points.push((out.first_point + k as u64, p));
            }
        }
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].1.scp_score, 90.0);
        assert_eq!(points[1].1.scp_score, 3.0);
    }
}

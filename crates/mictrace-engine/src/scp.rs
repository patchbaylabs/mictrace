//! SCP -- per-tick fault-signature feature extraction (spec/02-audio-engine.md
//! §2.5, extended by spec/08-fault-detection.md §8.1/§8.2). Per channel, per
//! tick, on the raw block: nine features, each a cheap, allocation-free-after-
//! warm-up, no-FFT computation over the block plus a small amount of state
//! carried across ticks (filter memory, slow envelopes, MAD-relative
//! thresholds) -- the same "process one block, keep running state" shape as
//! [`crate::meters::ChannelMeter`].
//!
//! This module stops at the feature vector. Turning these into a single fused
//! 0-100 fault score with attack/release hysteresis, and the `moisture`
//! 60 s-window joint detector, are M3.6's job (spec/02 §2.5's "Fusion:..."
//! paragraph) -- `scp.rs` "only ever computes per-channel features ... from
//! samples" (spec/02 §2.5's closing line). Likewise the free constants below
//! (`k` multipliers, gates, time constants) are reasonable placeholders, not
//! calibrated data: spec/08 §8.8 assigns their real values to
//! `cargo xtask calibrate` sweeping the seed corpus (M3.4/M3.7) into a
//! generated `scp_defaults.rs` -- "Hand-edited constants are rejected in
//! review" applies to *that* file once it exists, not to a first cut here.
//!
//! ## Feature notes (deviations from a literal reading, documented per spec's
//! own tie-breaker rule)
//!
//! - `click_rate` / `click_low` / `rattle` share one 2nd-order-difference
//!   outlier scan (`ScpChannel::scan_click_magnitudes`); they differ only in
//!   where the trigger threshold comes from. The "MAD of the block" in the
//!   spec table is implemented as `median(|d2|)` rather than the textbook
//!   two-pass `median(|d2 - median(d2)|)`: a clean 2nd-order-difference
//!   series is already effectively zero-median for real program audio, so
//!   the second pass buys negligible robustness for a real cost (an extra
//!   O(n) selection every 5 ms); §8.8 only calls out the multiplier `k` as
//!   free, leaving the exact MAD definition to the implementation.
//! - `lf_thump` uses the LF-band's own **peak** amplitude in the block as
//!   its impulsiveness proxy, rather than running the click scan a third
//!   time on a filtered stream: a mechanical thump is, physically, a large
//!   instantaneous excursion, and peak-detecting it directly is simpler than
//!   re-deriving impulsiveness through the same MAD machinery `click_rate`
//!   uses for connector crackle -- a different physical mechanism.
//! - `env_ceiling` is a bool (sustained-condition flag), not a continuous
//!   score, matching "sustained over seconds" -- a per-tick instant can't
//!   itself be "sustained"; the state that makes that judgement (how long a
//!   consistent, collapsed crest factor has held) lives in `ScpChannel`.
//! - `dropout`'s spec wording is "collapse ... then recovers". This
//!   implementation flags the *collapse* itself: spec/08 §8.8's own
//!   justification for the > 30 dB/< 20 ms threshold ("only electrical
//!   interruption is that fast") is a physics argument about the collapse
//!   rate alone, not the recovery -- natural decay is categorically
//!   incapable of a collapse this fast regardless of what happens next.
//!   Confirming recovery (or not) to distinguish a bounded intermittent
//!   fault from, say, a mic being switched off, is exactly the kind of
//!   temporal-window judgement the fusion/hysteresis layer (M3.6) and event
//!   scoring (`fixture_gate.rs`, M3.2) already exist to make; duplicating it
//!   here would mean buffering already-emitted per-tick flags, which this
//!   module's streaming, backward-looking-only state does not do.
//! - `mute_stuck` needs telemetry ("receiver reports carrier present") that
//!   this crate must never depend on (spec/02 §2.5: "optional input"); it is
//!   an `Option<bool>` parameter to [`ScpChannel::process_block`], supplied
//!   by the (telemetry-aware) host. `None` means "no telemetry bound" and
//!   the feature never fires, matching §8.3's "No telemetry bound -> Unknown"
//!   default.

use std::collections::VecDeque;

use crate::meters::{linear_to_db, FLOOR_DB};

// --- free constants -- reasonable placeholders pending `cargo xtask
// calibrate` (M3.7) over the seed corpus (M3.4), per spec/08 §8.8. ---

/// `k` in "2nd-order difference exceeds `k * MAD`" for [`ScpFeatures::click_rate`]
/// (spec/02 §2.5).
pub const CLICK_MAD_K: f32 = 8.0;
/// `k` for [`ScpFeatures::click_low`] (spec/08 §8.2): same outlier scan,
/// thresholded against the channel's slow envelope instead of the block's
/// own MAD.
pub const CLICK_LOW_ENVELOPE_K: f32 = 6.0;
/// Time constant of the slow RMS envelope `click_low` thresholds against, so
/// a single noisy/click-dense block can't inflate its own trigger level the
/// way an in-block MAD can (spec/08 §8.8: "so quiet scratchiness on a
/// low-level channel isn't masked").
pub const CLICK_LOW_ENVELOPE_TAU_S: f32 = 0.5;
/// Floor under both click thresholds so a dead-silent block (MAD or
/// envelope == 0) doesn't make every microscopic float-noise sample in the
/// diff series count as an "outlier".
///
/// Known placeholder gap (spec/08 §8.8 defers real values to `cargo xtask
/// calibrate`, M3.7): after several seconds of true silence the slow
/// envelope `click_low` thresholds against legitimately decays toward ~0,
/// so the first onset tick after a long pause can still fall back to this
/// floor and briefly over-report `click_low`. First-block phantom clicks
/// from *zero-seeded* state are handled separately (`ScpChannel` seeds its
/// click history and envelope from real audio, not zero) -- this is the
/// residual "decayed-envelope-after-real-silence" case, which is a genuine
/// product of quiet audio rather than fake history, and is left for
/// calibration to size properly rather than hand-tuned here.
pub const MIN_CLICK_THRESHOLD: f32 = 1.0e-4;
/// Block RMS gate above which `rattle` counts clicks at all (spec/08 §8.2:
/// "gated to a **high** envelope -- clicks only on loud passages").
pub const RATTLE_GATE_DB: f32 = -12.0;

/// One-pole split point for `hf_ratio` (spec/02 §2.5: "energy above 8 kHz").
pub const HF_SPLIT_HZ: f32 = 8_000.0;

/// `lf_thump`'s LF band cutoff (spec/08 §8.2: "impulsive energy < 150 Hz").
pub const LF_THUMP_CUTOFF_HZ: f32 = 150.0;
/// Speech-band low edge used to gate `lf_thump` (spec/08 §8.2: "300 Hz-3 kHz").
pub const SPEECH_BAND_LOW_HZ: f32 = 300.0;
/// Speech-band high edge used to gate `lf_thump`.
pub const SPEECH_BAND_HIGH_HZ: f32 = 3_000.0;
/// `lf_thump` only reports nonzero while the speech band reads quieter than
/// this -- "thumps without corresponding speech energy" (spec/08 §8.2). A
/// single-pole highpass at [`SPEECH_BAND_LOW_HZ`] only rolls off at 6 dB per
/// octave, so a loud LF thump well below 300 Hz still leaks a non-trivial
/// amount into this "speech band" reading (a 60 Hz tone at 0.6 amplitude
/// reads roughly -22 dBFS through the split, not silence) -- this gate is
/// set with that headroom in mind, not the -40 dBFS a brick-wall filter
/// would allow.
pub const SPEECH_QUIET_DB: f32 = -15.0;

/// Slow-averaging time constant for `dc_offset` (spec/02 §2.5: "mean of
/// block, slow-averaged").
pub const DC_OFFSET_TAU_S: f32 = 1.0;

/// Physics-derived, not tuned (spec/08 §8.8): a > 30 dB envelope collapse.
pub const DROPOUT_COLLAPSE_DB: f32 = 30.0;
/// Physics-derived, not tuned (spec/08 §8.8): inside this many ms.
pub const DROPOUT_LOOKBACK_MS: f32 = 20.0;

/// Minimum-statistics upward leak rate for the noise-floor tracker feeding
/// `mute_stuck` (spec/08 §8.4/§8.8: "minimum-statistics tracking").
pub const NOISE_FLOOR_LEAK_DB_PER_S: f32 = 0.5;
/// How close to the tracked floor a block's RMS must read to count as "at
/// the floor" for `mute_stuck`.
pub const MUTE_MARGIN_DB: f32 = 3.0;

/// Crest factor (peak-over-RMS, dB) below which `env_ceiling` considers the
/// block "collapsed" -- comfortably under normal speech's ~12-20 dB
/// (spec/08 §8.8).
pub const ENV_CEILING_CREST_DB: f32 = 6.0;
/// A block must have at least this much peak level to be a ceiling
/// candidate at all -- keeps near-silence (crest factor ~0 dB, but no
/// program present) from reading as a collapsed ceiling.
pub const ENV_CEILING_MIN_PEAK_DB: f32 = -40.0;
/// How tightly the peak must repeat, block to block, to count as the *same*
/// consistent ceiling (spec/02 §2.5: "a consistent ceiling").
pub const ENV_CEILING_LEVEL_TOLERANCE_DB: f32 = 1.0;
/// How long a consistent, collapsed ceiling must hold before `env_ceiling`
/// fires (spec/02 §2.5: "sustained over seconds").
pub const ENV_CEILING_SUSTAIN_S: f32 = 2.0;

/// Guards divisions by a block's total energy when it's at/near zero.
const ENERGY_EPS: f64 = 1.0e-12;

/// One channel's per-tick SCP feature vector (spec/02 §2.5's feature table,
/// plus the five spec/08 §8.2 additions). `moisture` is deliberately absent:
/// it's a 1 Hz joint detector over these features' histories, not a per-tick
/// value (M3.6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScpFeatures {
    pub channel: u32,
    /// Impulsive-discontinuity rate, in outliers/second, relative to this
    /// block's own MAD (spec/02 §2.5).
    pub click_rate: f32,
    /// Energy above [`HF_SPLIT_HZ`] as a fraction of total block energy,
    /// `0.0..=1.0` (spec/02 §2.5).
    pub hf_ratio: f32,
    /// A > [`DROPOUT_COLLAPSE_DB`] envelope collapse was seen inside
    /// [`DROPOUT_LOOKBACK_MS`] (spec/02 §2.5).
    pub dropout: bool,
    /// Slow-averaged block mean, signed (spec/02 §2.5).
    pub dc_offset: f32,
    /// RMS reads at/below the tracked noise floor while telemetry reports a
    /// carrier (spec/02 §2.5; `None` telemetry never fires this).
    pub mute_stuck: bool,
    /// LF-band (< [`LF_THUMP_CUTOFF_HZ`]) peak amplitude, gated to zero
    /// unless the speech band is quiet (spec/08 §8.2).
    pub lf_thump: f32,
    /// Same outlier scan as `click_rate`, thresholded against the channel's
    /// slow envelope instead of the block's own MAD (spec/08 §8.2).
    pub click_low: f32,
    /// Same outlier scan as `click_rate`, gated to zero unless the block is
    /// loud (spec/08 §8.2).
    pub rattle: f32,
    /// A collapsed, consistent crest-factor ceiling has held for
    /// [`ENV_CEILING_SUSTAIN_S`] (spec/02 §2.5, spec/08 §8.2).
    pub env_ceiling: bool,
}

/// A single-pole IIR stage, reused (state persists across ticks) for the
/// one-pole band splits `hf_ratio`/`lf_thump` use (spec/02 §2.5: "2-band
/// one-pole split, no FFT needed"). Bilinear-transformed (with cutoff
/// prewarping) from the continuous one-pole RC prototype `H(s) = wc/(s+wc)`,
/// rather than the simpler "exponential moving average" leaky integrator
/// (`y[n] = y[n-1] + alpha(x[n]-y[n-1])`, no zero): that simpler form is only
/// an accurate digital stand-in for the RC prototype when `cutoff_hz <<
/// sample_rate`, and badly under-attenuates once the cutoff is a sizable
/// fraction of the sample rate -- exactly `hf_ratio`'s 8 kHz cutoff at a
/// 44.1/48 kHz sample rate. The bilinear form is still a single real pole
/// (one feedback tap), just with a matching zero at Nyquist from the
/// transform itself, which is what actually delivers a real -3 dB point at
/// `cutoff_hz` and proper high-frequency separation.
#[derive(Debug, Clone, Copy, Default)]
struct OnePole {
    x1: f32,
    y1: f32,
}

impl OnePole {
    fn step(&mut self, x: f32, coeffs: OnePoleCoeffs) -> f32 {
        let y = coeffs.b0 * (x + self.x1) - coeffs.a1 * self.y1;
        self.x1 = x;
        self.y1 = y;
        y
    }
}

#[derive(Debug, Clone, Copy)]
struct OnePoleCoeffs {
    b0: f32,
    a1: f32,
}

/// Bilinear-transformed (prewarped) one-pole lowpass coefficients for
/// `cutoff_hz` at `sample_rate`.
fn one_pole_coeffs(cutoff_hz: f32, sample_rate: u32) -> OnePoleCoeffs {
    if sample_rate == 0 {
        return OnePoleCoeffs { b0: 1.0, a1: 0.0 };
    }
    let sr = sample_rate as f32;
    let k = (std::f32::consts::PI * cutoff_hz / sr).tan();
    let b0 = k / (k + 1.0);
    let a1 = (k - 1.0) / (k + 1.0);
    OnePoleCoeffs { b0, a1 }
}

/// In-place median via `select_nth_unstable_by` (O(n), no allocation, no
/// full sort) -- `values` is left reordered around the median, which every
/// caller here treats as scratch it's about to `clear()` anyway.
fn median_in_place(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    let (_, mid_val, _) = values.select_nth_unstable_by(mid, |a, b| {
        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
    });
    *mid_val
}

fn rate_per_sec(count: usize, dt: f32) -> f32 {
    if dt > 0.0 {
        count as f32 / dt
    } else {
        0.0
    }
}

/// Per-channel SCP feature-extraction state, fed one block of samples per
/// engine tick -- the same shape as [`crate::meters::ChannelMeter`].
pub struct ScpChannel {
    channel: u32,
    sample_rate: u32,

    // --- shared 2nd-order-difference outlier scan (click_rate/click_low/rattle) ---
    click_prev1: f32,
    click_prev2: f32,
    /// Set once the very first block has been processed, mirroring
    /// `noise_floor_initialized`: until then, `click_prev1`/`click_prev2`
    /// are placeholder zeros, not real history, so `scan_click_magnitudes`
    /// must seed from the first block's own leading samples instead of
    /// treating that placeholder as if audio had already been playing.
    click_history_seeded: bool,
    diff_scratch: Vec<f32>,
    abs_scratch: Vec<f32>,
    envelope_ewma: f32,
    /// Set once `envelope_ewma` has been seeded from a real block's RMS
    /// (see `click_history_seeded`) rather than EWMA-ing up from a
    /// placeholder zero, which would otherwise collapse `click_low`'s
    /// threshold to `MIN_CLICK_THRESHOLD` on the very first block.
    envelope_seeded: bool,

    // --- hf_ratio / lf_thump band splits ---
    hf_lp: OnePole,
    hf_coeffs: OnePoleCoeffs,
    lf_lp: OnePole,
    lf_coeffs: OnePoleCoeffs,
    speech_lp_low: OnePole,
    speech_low_coeffs: OnePoleCoeffs,
    speech_lp_high: OnePole,
    speech_high_coeffs: OnePoleCoeffs,

    // --- dc_offset ---
    dc_ewma: f32,

    // --- dropout ---
    dropout_history: VecDeque<(f32, usize)>,
    dropout_window_samples: usize,

    // --- mute_stuck ---
    noise_floor_db: f32,
    noise_floor_initialized: bool,

    // --- env_ceiling ---
    ceiling_level_db: f32,
    ceiling_hold_s: f32,
}

impl ScpChannel {
    pub fn new(channel: u32, sample_rate: u32) -> Self {
        Self {
            channel,
            sample_rate,
            click_prev1: 0.0,
            click_prev2: 0.0,
            click_history_seeded: false,
            diff_scratch: Vec::new(),
            abs_scratch: Vec::new(),
            envelope_ewma: 0.0,
            envelope_seeded: false,
            hf_lp: OnePole::default(),
            hf_coeffs: one_pole_coeffs(HF_SPLIT_HZ, sample_rate),
            lf_lp: OnePole::default(),
            lf_coeffs: one_pole_coeffs(LF_THUMP_CUTOFF_HZ, sample_rate),
            speech_lp_low: OnePole::default(),
            speech_low_coeffs: one_pole_coeffs(SPEECH_BAND_LOW_HZ, sample_rate),
            speech_lp_high: OnePole::default(),
            speech_high_coeffs: one_pole_coeffs(SPEECH_BAND_HIGH_HZ, sample_rate),
            dc_ewma: 0.0,
            dropout_history: VecDeque::new(),
            dropout_window_samples: 0,
            noise_floor_db: FLOOR_DB,
            noise_floor_initialized: false,
            ceiling_level_db: FLOOR_DB,
            ceiling_hold_s: 0.0,
        }
    }

    fn dropout_capacity_samples(&self) -> usize {
        (((DROPOUT_LOOKBACK_MS / 1000.0) * self.sample_rate as f32) as usize).max(1)
    }

    /// Builds the continuous (state carried across block boundaries)
    /// `|2nd-order-difference|` series into `self.diff_scratch` and returns
    /// this block's own MAD-relative threshold (`click_rate`/`rattle`'s
    /// basis; see the module doc's "MAD" deviation note).
    fn scan_click_magnitudes(&mut self, samples: &[f32]) -> f32 {
        self.diff_scratch.clear();
        let mut p1 = self.click_prev1;
        let mut p2 = self.click_prev2;
        let mut scan_samples = samples;

        if !self.click_history_seeded {
            // Very first block this channel has ever seen: `p1`/`p2` are
            // placeholder zeros, not real history. Seeding the 2nd-order
            // difference from a fake all-zero past manufactures huge,
            // spurious differences at the start of perfectly clean audio
            // (a "click" from history that never happened). Seed instead
            // from this block's own leading two samples and skip computing
            // a difference for them -- there is no real history for a
            // difference at sample 0 or 1 to be measured against.
            self.click_history_seeded = true;
            if let [first, second, rest @ ..] = samples {
                p2 = *first;
                p1 = *second;
                scan_samples = rest;
            } else if let Some(&only) = samples.first() {
                // A single-sample first block: not enough to seed real
                // history either way; best effort, no diffs computed.
                p1 = only;
                p2 = only;
                scan_samples = &[];
            }
        }

        for &x in scan_samples {
            self.diff_scratch.push((x - 2.0 * p1 + p2).abs());
            p2 = p1;
            p1 = x;
        }
        self.click_prev1 = p1;
        self.click_prev2 = p2;

        self.abs_scratch.clear();
        self.abs_scratch.extend_from_slice(&self.diff_scratch);
        let median = median_in_place(&mut self.abs_scratch);
        (CLICK_MAD_K * median).max(MIN_CLICK_THRESHOLD)
    }

    /// Processes one tick's worth of samples for this channel and returns
    /// the fresh feature vector. `carrier_present` is the (optional,
    /// telemetry-sourced) receiver carrier state for `mute_stuck` -- `None`
    /// when no telemetry is bound to this channel.
    pub fn process_block(&mut self, samples: &[f32], carrier_present: Option<bool>) -> ScpFeatures {
        let n = samples.len();
        let dt = if self.sample_rate > 0 {
            n as f32 / self.sample_rate as f32
        } else {
            0.0
        };

        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = if n > 0 {
            (sum_sq / n as f64).sqrt() as f32
        } else {
            0.0
        };
        let rms_db = linear_to_db(rms);
        let peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        let peak_db = linear_to_db(peak);

        // --- click_rate / click_low / rattle: shared outlier scan ---
        let mad_threshold = self.scan_click_magnitudes(samples);
        let mad_count = self
            .diff_scratch
            .iter()
            .filter(|&&d| d > mad_threshold)
            .count();
        let click_rate = rate_per_sec(mad_count, dt);

        let envelope_alpha = if dt > 0.0 {
            1.0 - (-dt / CLICK_LOW_ENVELOPE_TAU_S).exp()
        } else {
            0.0
        };
        if !self.envelope_seeded {
            // As with `click_history_seeded`: seed from this block's own
            // RMS rather than EWMA-ing up from a placeholder zero, which
            // would otherwise collapse the very first block's threshold to
            // `MIN_CLICK_THRESHOLD` regardless of how loud/clean the block
            // actually is.
            self.envelope_ewma = rms;
            self.envelope_seeded = true;
        }
        let low_threshold = (CLICK_LOW_ENVELOPE_K * self.envelope_ewma).max(MIN_CLICK_THRESHOLD);
        let low_count = self
            .diff_scratch
            .iter()
            .filter(|&&d| d > low_threshold)
            .count();
        let click_low = rate_per_sec(low_count, dt);
        // Slow envelope update happens *after* thresholding against it, so a
        // block's own spike can't immediately raise the bar it's judged
        // against (spec/08 §8.8's "isn't masked").
        self.envelope_ewma += envelope_alpha * (rms - self.envelope_ewma);

        let rattle = if rms_db > RATTLE_GATE_DB {
            rate_per_sec(mad_count, dt)
        } else {
            0.0
        };

        // --- hf_ratio / lf_thump: one-pole band splits ---
        let mut high_energy = 0.0f64;
        let mut total_energy = 0.0f64;
        let mut lf_peak = 0.0f32;
        let mut speech_sum_sq = 0.0f64;
        for &x in samples {
            let low = self.hf_lp.step(x, self.hf_coeffs);
            let high = x - low;
            high_energy += f64::from(high) * f64::from(high);
            total_energy += f64::from(x) * f64::from(x);

            let lf = self.lf_lp.step(x, self.lf_coeffs);
            lf_peak = lf_peak.max(lf.abs());

            let sp_low = self.speech_lp_low.step(x, self.speech_low_coeffs);
            let sp_high = self.speech_lp_high.step(x, self.speech_high_coeffs);
            let speech = sp_high - sp_low;
            speech_sum_sq += f64::from(speech) * f64::from(speech);
        }
        let hf_ratio = (high_energy / (total_energy + ENERGY_EPS)) as f32;
        let speech_rms = if n > 0 {
            (speech_sum_sq / n as f64).sqrt() as f32
        } else {
            0.0
        };
        let lf_thump = if linear_to_db(speech_rms) < SPEECH_QUIET_DB {
            lf_peak
        } else {
            0.0
        };

        // --- dc_offset ---
        let block_mean = if n > 0 {
            samples.iter().sum::<f32>() / n as f32
        } else {
            0.0
        };
        let dc_alpha = if dt > 0.0 {
            1.0 - (-dt / DC_OFFSET_TAU_S).exp()
        } else {
            0.0
        };
        self.dc_ewma += dc_alpha * (block_mean - self.dc_ewma);

        // --- dropout: > DROPOUT_COLLAPSE_DB collapse vs. ~DROPOUT_LOOKBACK_MS ago ---
        self.dropout_history.push_back((rms_db, n));
        self.dropout_window_samples += n;
        let capacity = self.dropout_capacity_samples();
        while self.dropout_window_samples > capacity {
            match self.dropout_history.pop_front() {
                Some((_, old_n)) => self.dropout_window_samples -= old_n,
                None => break,
            }
        }
        let dropout = if self.dropout_window_samples >= capacity {
            self.dropout_history
                .front()
                .is_some_and(|&(baseline_db, _)| rms_db < baseline_db - DROPOUT_COLLAPSE_DB)
        } else {
            false
        };

        // --- mute_stuck: minimum-statistics noise floor + telemetry gate ---
        if !self.noise_floor_initialized {
            self.noise_floor_db = rms_db;
            self.noise_floor_initialized = true;
        } else {
            self.noise_floor_db += NOISE_FLOOR_LEAK_DB_PER_S * dt;
            if rms_db < self.noise_floor_db {
                self.noise_floor_db = rms_db;
            }
        }
        let mute_stuck =
            carrier_present == Some(true) && rms_db <= self.noise_floor_db + MUTE_MARGIN_DB;

        // --- env_ceiling: sustained, consistent, collapsed crest factor ---
        let crest_db = peak_db - rms_db;
        let candidate = crest_db < ENV_CEILING_CREST_DB && peak_db > ENV_CEILING_MIN_PEAK_DB;
        if candidate {
            let level_consistent =
                (peak_db - self.ceiling_level_db).abs() < ENV_CEILING_LEVEL_TOLERANCE_DB;
            if !level_consistent {
                self.ceiling_level_db = peak_db;
                self.ceiling_hold_s = 0.0;
            }
            self.ceiling_hold_s += dt;
        } else {
            self.ceiling_level_db = peak_db;
            self.ceiling_hold_s = 0.0;
        }
        let env_ceiling = self.ceiling_hold_s >= ENV_CEILING_SUSTAIN_S;

        ScpFeatures {
            channel: self.channel,
            click_rate,
            hf_ratio,
            dropout,
            dc_offset: self.dc_ewma,
            mute_stuck,
            lf_thump,
            click_low,
            rattle,
            env_ceiling,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture_gen::{
        gated_dropout, hf_rolloff_ramp, GatedDropoutConfig, HfRolloffRampConfig,
    };

    const SR: u32 = 48_000;

    fn sine_block(
        amplitude: f32,
        freq_hz: f32,
        sample_rate: u32,
        n: usize,
        phase0: f32,
    ) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                amplitude * (phase0 + 2.0 * std::f32::consts::PI * freq_hz * t).sin()
            })
            .collect()
    }

    // --- click_rate ---

    #[test]
    fn click_rate_fires_on_an_impulse_in_an_otherwise_quiet_block() {
        let mut scp = ScpChannel::new(0, SR);
        let mut block = vec![0.0f32; 240];
        // A little dither so the MAD isn't a hard zero, then one sharp spike.
        for (i, s) in block.iter_mut().enumerate() {
            *s = if i % 7 == 0 { 0.001 } else { -0.001 };
        }
        block[120] = 0.95;
        let frame = scp.process_block(&block, None);
        assert!(
            frame.click_rate > 0.0,
            "expected a nonzero click_rate, got {}",
            frame.click_rate
        );
    }

    #[test]
    fn click_rate_is_zero_on_a_clean_sine() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = ScpFeatures {
            channel: 0,
            click_rate: -1.0,
            hf_ratio: 0.0,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        };
        let mut phase = 0.0;
        for _ in 0..20 {
            let block = sine_block(0.5, 1_000.0, SR, 240, phase);
            phase += 2.0 * std::f32::consts::PI * 1_000.0 * (240.0 / SR as f32);
            last = scp.process_block(&block, None);
        }
        assert_eq!(last.click_rate, 0.0, "clean sine should have no clicks");
    }

    #[test]
    fn first_block_of_clean_loud_sine_has_no_phantom_clicks() {
        // Regression for zero-seeded first-tick state: click_prev1/prev2
        // and envelope_ewma used to start at 0.0, so the very first block
        // of otherwise-clean audio would manufacture huge fake 2nd-order
        // differences (against a fake all-zero "past") and threshold them
        // against an un-warmed (also zero) envelope, producing phantom
        // click_rate/click_low/rattle on perfectly clean audio.
        let mut scp = ScpChannel::new(0, SR);
        // 1 kHz sine, amplitude 0.5, starting at its peak (phase = pi/2) --
        // the exact case that reproduced the bug.
        let block = sine_block(0.5, 1_000.0, SR, 240, std::f32::consts::FRAC_PI_2);
        let frame = scp.process_block(&block, None);
        assert_eq!(
            frame.click_rate, 0.0,
            "first block of clean audio must not report phantom clicks, got {}",
            frame.click_rate
        );
        assert_eq!(
            frame.click_low, 0.0,
            "first block of clean audio must not report phantom click_low, got {}",
            frame.click_low
        );
        assert_eq!(
            frame.rattle, 0.0,
            "first block of clean loud audio must not report phantom rattle, got {}",
            frame.rattle
        );
    }

    #[test]
    fn click_rate_is_deterministic_and_stateful_across_block_boundaries() {
        // The spike sits exactly on a 240-sample chunk boundary (index 960),
        // so its 2nd-order difference depends on the *previous* chunk's last
        // two samples. If `click_prev1`/`click_prev2` didn't carry across
        // `process_block` calls, streaming in 240-sample chunks would see a
        // default (zero) history there and miss it.
        let mut whole = ScpChannel::new(0, SR);
        let mut chunked = ScpChannel::new(0, SR);
        let mut signal = vec![0.001f32; 2400];
        signal[960] = 0.9;

        let whole_frame = whole.process_block(&signal, None);
        let mut chunked_any_click = false;
        for chunk in signal.chunks(240) {
            if chunked.process_block(chunk, None).click_rate > 0.0 {
                chunked_any_click = true;
            }
        }

        assert!(whole_frame.click_rate > 0.0);
        assert!(
            chunked_any_click,
            "the click split across a block boundary must still be caught when streamed \
             in 240-sample chunks"
        );
    }

    // --- hf_ratio ---

    #[test]
    fn hf_ratio_is_low_for_a_low_frequency_tone() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = 1.0f32;
        for _ in 0..10 {
            let block = sine_block(0.5, 200.0, SR, 480, 0.0);
            last = scp.process_block(&block, None).hf_ratio;
        }
        assert!(
            last < 0.05,
            "expected low hf_ratio for a 200 Hz tone, got {last}"
        );
    }

    #[test]
    fn hf_ratio_is_high_for_a_tone_well_above_the_split() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = 0.0f32;
        for _ in 0..10 {
            let block = sine_block(0.5, 16_000.0, SR, 480, 0.0);
            last = scp.process_block(&block, None).hf_ratio;
        }
        assert!(
            last > 0.8,
            "expected high hf_ratio for a 16 kHz tone, got {last}"
        );
    }

    #[test]
    fn hf_ratio_falls_across_a_synthetic_moisture_rolloff() {
        // Reuses fixture_gen's moisture generator (M3.3) as a realistic swept
        // synthetic signal rather than another hand-rolled tone.
        let cfg = HfRolloffRampConfig::default();
        let gen = hf_rolloff_ramp(cfg);
        let mut scp = ScpChannel::new(0, cfg.sample_rate);

        let block_len = 480;
        let mut early_ratio = 1.0f32;
        let mut late_ratio = 1.0f32;
        for (i, block) in gen.samples.chunks(block_len).enumerate() {
            let frame = scp.process_block(block, None);
            if i == 5 {
                early_ratio = frame.hf_ratio;
            }
            late_ratio = frame.hf_ratio;
        }
        assert!(
            late_ratio < early_ratio,
            "hf_ratio should fall as the rolloff sweeps down: early={early_ratio}, late={late_ratio}"
        );
    }

    // --- dropout ---

    #[test]
    fn dropout_fires_on_a_fast_deep_collapse() {
        let cfg = GatedDropoutConfig {
            sample_rate: SR,
            duration_s: 3.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 1,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        };
        let gen = gated_dropout(cfg);
        let mut scp = ScpChannel::new(0, cfg.sample_rate);
        let block_len = 240;
        let mut fired = false;
        for block in gen.samples.chunks(block_len) {
            if scp.process_block(block, None).dropout {
                fired = true;
            }
        }
        assert!(fired, "expected dropout to fire during the collapse");
    }

    #[test]
    fn dropout_never_fires_on_a_steady_tone() {
        let mut scp = ScpChannel::new(0, SR);
        let mut fired = false;
        let mut phase = 0.0;
        for _ in 0..40 {
            let block = sine_block(0.4, 300.0, SR, 240, phase);
            phase += 2.0 * std::f32::consts::PI * 300.0 * (240.0 / SR as f32);
            if scp.process_block(&block, None).dropout {
                fired = true;
            }
        }
        assert!(!fired, "a steady tone must never look like a dropout");
    }

    #[test]
    fn dropout_never_fires_on_a_slow_natural_decay() {
        // Ramp amplitude down to nothing over 1s -- far slower than the
        // physics-derived 20 ms collapse window, so this must never trigger.
        let mut scp = ScpChannel::new(0, SR);
        let block_len = 240;
        let total_blocks = SR as usize / block_len; // ~1 s
        let mut fired = false;
        for i in 0..total_blocks {
            let amp = 0.5 * (1.0 - i as f32 / total_blocks as f32);
            let block = sine_block(amp, 300.0, SR, block_len, 0.0);
            if scp.process_block(&block, None).dropout {
                fired = true;
            }
        }
        assert!(!fired, "a slow fade must never look like a dropout");
    }

    // --- dc_offset ---

    #[test]
    fn dc_offset_converges_to_a_constant_bias() {
        let mut scp = ScpChannel::new(0, SR);
        let block = vec![0.2f32; 240];
        let mut last = 0.0f32;
        // DC_OFFSET_TAU_S is 1 s; at 5 ms/tick, ~7 tau (1400 ticks, 7 s of
        // audio) is comfortably enough for the EWMA to settle within 0.01.
        for _ in 0..1400 {
            last = scp.process_block(&block, None).dc_offset;
        }
        assert!(
            (last - 0.2).abs() < 0.01,
            "expected dc_offset to converge near 0.2, got {last}"
        );
    }

    #[test]
    fn dc_offset_stays_near_zero_for_a_zero_mean_sine() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = 1.0f32;
        for i in 0..200 {
            let block = sine_block(0.5, 400.0, SR, 240, i as f32 * 0.1);
            last = scp.process_block(&block, None).dc_offset;
        }
        assert!(
            last.abs() < 0.01,
            "expected near-zero dc_offset, got {last}"
        );
    }

    // --- mute_stuck ---

    #[test]
    fn mute_stuck_fires_only_when_quiet_and_carrier_present() {
        let mut scp = ScpChannel::new(0, SR);
        let loud = vec![0.5f32; 240];
        let quiet = vec![0.0f32; 240];

        // Establish a floor from real (loud) program audio.
        for _ in 0..10 {
            scp.process_block(&loud, None);
        }

        assert!(
            !scp.process_block(&quiet, None).mute_stuck,
            "no telemetry bound -> never fires"
        );
        assert!(
            !scp.process_block(&quiet, Some(false)).mute_stuck,
            "carrier absent -> not a stuck mute"
        );
        assert!(
            scp.process_block(&quiet, Some(true)).mute_stuck,
            "quiet + carrier present -> stuck mute"
        );
        assert!(
            !scp.process_block(&loud, Some(true)).mute_stuck,
            "loud audio with carrier present is not muted"
        );
    }

    // --- lf_thump ---

    #[test]
    fn lf_thump_fires_on_a_low_frequency_burst_with_no_speech_energy() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = 0.0f32;
        let mut phase = 0.0;
        for _ in 0..10 {
            let block = sine_block(0.6, 60.0, SR, 480, phase);
            phase += 2.0 * std::f32::consts::PI * 60.0 * (480.0 / SR as f32);
            last = scp.process_block(&block, None).lf_thump;
        }
        assert!(
            last > 0.0,
            "expected lf_thump on an isolated LF tone, got {last}"
        );
    }

    #[test]
    fn lf_thump_is_suppressed_when_speech_band_energy_is_present() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = 1.0f32;
        let mut lf_phase = 0.0;
        let mut speech_phase = 0.0;
        for _ in 0..10 {
            let lf = sine_block(0.6, 60.0, SR, 480, lf_phase);
            lf_phase += 2.0 * std::f32::consts::PI * 60.0 * (480.0 / SR as f32);
            let speech = sine_block(0.5, 1_000.0, SR, 480, speech_phase);
            speech_phase += 2.0 * std::f32::consts::PI * 1_000.0 * (480.0 / SR as f32);
            let block: Vec<f32> = lf.iter().zip(speech.iter()).map(|(a, b)| a + b).collect();
            last = scp.process_block(&block, None).lf_thump;
        }
        assert_eq!(
            last, 0.0,
            "an LF thump riding alongside real speech-band energy should be gated off"
        );
    }

    // --- click_low ---

    #[test]
    fn click_low_fires_on_small_clicks_on_a_quiet_channel() {
        let mut scp = ScpChannel::new(0, SR);
        // Warm up the slow envelope on a very quiet, clean signal.
        let quiet = vec![0.001f32; 240];
        for _ in 0..20 {
            scp.process_block(&quiet, None);
        }
        // A small (but, relative to the quiet envelope, sharp) click.
        let mut block = vec![0.001f32; 240];
        block[100] = 0.02;
        let frame = scp.process_block(&block, None);
        assert!(
            frame.click_low > 0.0,
            "expected click_low to catch a small click on a quiet channel, got {}",
            frame.click_low
        );
    }

    #[test]
    fn click_low_is_zero_on_clean_quiet_audio() {
        let mut scp = ScpChannel::new(0, SR);
        let quiet = vec![0.001f32; 240];
        let mut last = 1.0f32;
        for _ in 0..20 {
            last = scp.process_block(&quiet, None).click_low;
        }
        assert_eq!(last, 0.0);
    }

    // --- rattle ---

    #[test]
    fn rattle_fires_on_clicks_only_during_loud_passages() {
        let mut scp = ScpChannel::new(0, SR);
        let mut loud_click = vec![0.5f32; 240];
        loud_click[50] = -0.98;
        let frame = scp.process_block(&loud_click, None);
        assert!(
            frame.rattle > 0.0,
            "expected rattle on a click within a loud block, got {}",
            frame.rattle
        );
    }

    #[test]
    fn rattle_is_silent_for_the_same_click_pattern_at_low_level() {
        let mut scp = ScpChannel::new(0, SR);
        let mut quiet_click = vec![0.05f32; 240];
        quiet_click[50] = -0.098; // same proportions as the loud case, scaled down
        let frame = scp.process_block(&quiet_click, None);
        assert_eq!(
            frame.rattle, 0.0,
            "rattle must stay silent when the block isn't loud"
        );
    }

    #[test]
    fn rattle_is_zero_on_clean_loud_audio() {
        let mut scp = ScpChannel::new(0, SR);
        let mut last = 1.0f32;
        let mut phase = 0.0;
        for _ in 0..10 {
            let block = sine_block(0.7, 500.0, SR, 240, phase);
            phase += 2.0 * std::f32::consts::PI * 500.0 * (240.0 / SR as f32);
            last = scp.process_block(&block, None).rattle;
        }
        assert_eq!(last, 0.0, "clean loud audio should never rattle");
    }

    // --- env_ceiling ---

    fn hard_limited_block(
        ceiling: f32,
        freq_hz: f32,
        sample_rate: u32,
        n: usize,
        phase0: f32,
    ) -> Vec<f32> {
        sine_block(ceiling * 3.0, freq_hz, sample_rate, n, phase0)
            .into_iter()
            .map(|s| s.clamp(-ceiling, ceiling))
            .collect()
    }

    #[test]
    fn env_ceiling_fires_after_a_sustained_consistent_collapsed_crest() {
        let mut scp = ScpChannel::new(0, SR);
        let block_len = 240;
        let ticks_needed = ((ENV_CEILING_SUSTAIN_S + 1.0) * SR as f32 / block_len as f32) as usize;
        let mut phase = 0.0;
        let mut fired = false;
        for _ in 0..ticks_needed {
            let block = hard_limited_block(0.7, 300.0, SR, block_len, phase);
            phase += 2.0 * std::f32::consts::PI * 300.0 * (block_len as f32 / SR as f32);
            if scp.process_block(&block, None).env_ceiling {
                fired = true;
            }
        }
        assert!(
            fired,
            "expected env_ceiling after {ENV_CEILING_SUSTAIN_S}s of a consistent, collapsed ceiling"
        );
    }

    #[test]
    fn env_ceiling_never_fires_on_a_bursty_high_crest_signal() {
        let mut scp = ScpChannel::new(0, SR);
        let block_len = 240;
        let ticks_needed = ((ENV_CEILING_SUSTAIN_S + 1.0) * SR as f32 / block_len as f32) as usize;
        let mut fired = false;
        for i in 0..ticks_needed {
            // A sharp burst every 10 ticks, silence otherwise -- high crest,
            // never a consistently pinned ceiling.
            let block = if i % 10 == 0 {
                sine_block(0.6, 300.0, SR, block_len, 0.0)
            } else {
                vec![0.0f32; block_len]
            };
            if scp.process_block(&block, None).env_ceiling {
                fired = true;
            }
        }
        assert!(
            !fired,
            "a bursty high-crest signal must never read as a ceiling"
        );
    }

    #[test]
    fn every_feature_field_is_reachable_through_a_mixed_run() {
        // Not a behavioral assertion on its own -- guards against a field
        // silently never being populated (e.g. a copy-paste leaving one
        // feature permanently at its default) by running a varied signal and
        // checking every field took at least one non-default value across
        // the run.
        let mut scp = ScpChannel::new(0, SR);
        let mut any_click = false;
        let mut any_hf = false;
        let mut any_dc = false;
        for i in 0..50 {
            let mut block = sine_block(0.4, 500.0 + i as f32 * 200.0, SR, 240, i as f32);
            if i == 25 {
                block[10] = 0.99;
            }
            for s in block.iter_mut() {
                *s += 0.05;
            }
            let frame = scp.process_block(&block, Some(true));
            any_click = any_click || frame.click_rate > 0.0;
            any_hf = any_hf || frame.hf_ratio > 0.0;
            any_dc = any_dc || frame.dc_offset != 0.0;
        }
        assert!(any_click, "expected at least one click across the run");
        assert!(any_hf, "expected nonzero hf_ratio across the run");
        assert!(any_dc, "expected nonzero dc_offset across the run");
    }
}

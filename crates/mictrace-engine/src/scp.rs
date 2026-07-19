//! SCP -- per-tick fault-signature feature extraction (spec/02-audio-engine.md
//! §2.5, extended by spec/08-fault-detection.md §8.1/§8.2). Per channel, per
//! tick, on the raw block: nine features, each a cheap, allocation-free-after-
//! warm-up, no-FFT computation over the block plus a small amount of state
//! carried across ticks (filter memory, slow envelopes, MAD-relative
//! thresholds) -- the same "process one block, keep running state" shape as
//! [`crate::meters::ChannelMeter`].
//!
//! [`ScpChannel`] stops at the per-tick feature vector. M3.6 adds the next
//! layer on top, per spec/02 §2.5's "Fusion:..." paragraph and spec/08 §8.2:
//! [`MoistureDetector`], the `moisture` 60 s-window joint detector that
//! "consumes the other features' histories rather than raw samples, so it
//! runs at 1 Hz on the decimated series, not in the per-tick hot path"; and
//! [`ScpFusion`], which turns the per-tick feature vector (plus `moisture`)
//! into a single 0-100 fault score with attack/release hysteresis. Neither
//! reads raw samples, matching spec/02 §2.5's closing line that "this crate
//! only ever computes per-channel features and scores **from samples**" --
//! fusion computes a score from *features*, one level removed. Likewise the
//! free constants below (`k` multipliers, gates, time constants, fusion
//! weights) are reasonable placeholders, not calibrated data: spec/08 §8.8
//! assigns their real values to `cargo xtask calibrate` sweeping the seed
//! corpus (M3.4/M3.7) into a generated `scp_defaults.rs` -- "Hand-edited
//! constants are rejected in review" applies to *that* file once it exists,
//! not to a first cut here.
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
//!
//! ## Fusion notes (M3.6)
//!
//! - `moisture`'s "slow RMS drop" is read off the *block RMS the host
//!   already meters* (spec/02 §2.4's `ChannelMeter`), not a second RMS
//!   computed here -- [`MoistureDetector::push_tick`] and
//!   [`ScpFusion::process`] both take an `rms_db` parameter rather than raw
//!   samples, keeping this layer feature-in/score-out as spec/02 §2.5's
//!   closing line requires, and avoiding a duplicate RMS pass the host has
//!   already paid for.
//! - `moisture`'s baseline is the 60 s window's own early/recent halves,
//!   not the "first minutes of qualified speech tonight" per-show baseline
//!   spec/08 §8.8 describes for `hf_ratio` generally -- that longer-lived,
//!   cross-tick baseline belongs to the (telemetry-aware, stateful-across-
//!   the-show) host, not this crate's per-block state machines. Comparing
//!   the window against itself is still a self-normalizing baseline (no
//!   shipped absolute threshold), just scoped to the 60 s window `moisture`
//!   already owns rather than reaching further back.
//! - Fusion reads "exponentially-weighted score per feature -> combined
//!   fault score" (spec/02 §2.5) as: normalize each feature's instantaneous
//!   value to a `0.0..=1.0` contribution, run *that* through the
//!   attack/release hysteresis EWMA per feature, then combine the smoothed
//!   contributions with fixed weights into the final 0-100 score. This
//!   keeps exactly one smoothing stage (matching the sentence's singular
//!   "exponentially-weighted"), applied identically to every feature, with
//!   the weighted sum itself needing no further smoothing since a linear
//!   combination of already-smooth signals is smooth.
//! - `env_ceiling` never joins the fusion sum: spec/02 §2.5's feature table
//!   says it "feeds a gain advisory, not the fault score" explicitly.

use std::collections::VecDeque;

use crate::meters::{linear_to_db, FLOOR_DB};
use crate::mine::DominantFeature;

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

/// The subset of the free constants above that spec/08 §8.8 actually calls
/// "what remains" free after physics-derived and self-normalizing baselines
/// are excluded: "`k`, the feature-fusion weights, the default score
/// threshold (60), attack/release hysteresis". Bundled into one struct
/// (rather than left as bare module `const`s) so `cargo xtask calibrate`
/// (M3.7) can construct and evaluate many candidate parameterizations
/// against the fixture corpus without editing source -- [`ScpConfig::default`]
/// reproduces exactly the placeholder values the bare constants held before
/// this struct existed, so every pre-M3.7 call site (`ScpChannel::new`,
/// `ScpFusion::new`) and their tests are unaffected.
///
/// Everything *not* in this struct (envelope time constants, the HF/LF band
/// splits, the dropout collapse/lookback pair, noise-floor leak rate,
/// env_ceiling's crest/tolerance/sustain) is either physics-derived or a
/// self-normalizing baseline per spec/08 §8.8's own taxonomy, and stays a
/// plain module constant -- calibration has nothing to say about those.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScpConfig {
    /// `k` in [`CLICK_MAD_K`]'s "2nd-order difference exceeds `k * MAD`".
    pub click_mad_k: f32,
    /// `k` in [`CLICK_LOW_ENVELOPE_K`]'s slow-envelope-relative threshold.
    pub click_low_envelope_k: f32,
    /// Fusion attack hysteresis time constant ([`FUSION_ATTACK_TAU_S`]).
    pub fusion_attack_tau_s: f32,
    /// Fusion release hysteresis time constant ([`FUSION_RELEASE_TAU_S`]).
    pub fusion_release_tau_s: f32,
    /// The default SCP alert score threshold ([`SCP_ALERT_THRESHOLD`]).
    pub alert_threshold: f32,
    /// Feature-fusion weight for `click_rate` ([`FUSION_WEIGHT_CLICK_RATE`]).
    pub weight_click_rate: f32,
    /// Feature-fusion weight for `hf_ratio` ([`FUSION_WEIGHT_HF_RATIO`]).
    pub weight_hf_ratio: f32,
    /// Feature-fusion weight for `dropout` ([`FUSION_WEIGHT_DROPOUT`]).
    pub weight_dropout: f32,
    /// Feature-fusion weight for `dc_offset` ([`FUSION_WEIGHT_DC_OFFSET`]).
    pub weight_dc_offset: f32,
    /// Feature-fusion weight for `mute_stuck` ([`FUSION_WEIGHT_MUTE_STUCK`]).
    pub weight_mute_stuck: f32,
    /// Feature-fusion weight for `lf_thump` ([`FUSION_WEIGHT_LF_THUMP`]).
    pub weight_lf_thump: f32,
    /// Feature-fusion weight for `click_low` ([`FUSION_WEIGHT_CLICK_LOW`]).
    pub weight_click_low: f32,
    /// Feature-fusion weight for `rattle` ([`FUSION_WEIGHT_RATTLE`]).
    pub weight_rattle: f32,
    /// Feature-fusion weight for `moisture` ([`FUSION_WEIGHT_MOISTURE`]).
    pub weight_moisture: f32,
}

impl Default for ScpConfig {
    fn default() -> Self {
        Self {
            click_mad_k: CLICK_MAD_K,
            click_low_envelope_k: CLICK_LOW_ENVELOPE_K,
            fusion_attack_tau_s: FUSION_ATTACK_TAU_S,
            fusion_release_tau_s: FUSION_RELEASE_TAU_S,
            alert_threshold: SCP_ALERT_THRESHOLD,
            weight_click_rate: FUSION_WEIGHT_CLICK_RATE,
            weight_hf_ratio: FUSION_WEIGHT_HF_RATIO,
            weight_dropout: FUSION_WEIGHT_DROPOUT,
            weight_dc_offset: FUSION_WEIGHT_DC_OFFSET,
            weight_mute_stuck: FUSION_WEIGHT_MUTE_STUCK,
            weight_lf_thump: FUSION_WEIGHT_LF_THUMP,
            weight_click_low: FUSION_WEIGHT_CLICK_LOW,
            weight_rattle: FUSION_WEIGHT_RATTLE,
            weight_moisture: FUSION_WEIGHT_MOISTURE,
        }
    }
}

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
    config: ScpConfig,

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
    /// Builds a channel with [`ScpConfig::default`] -- the placeholder
    /// constants this module shipped with before M3.7, unchanged.
    pub fn new(channel: u32, sample_rate: u32) -> Self {
        Self::with_config(channel, sample_rate, ScpConfig::default())
    }

    /// Builds a channel with an explicit [`ScpConfig`], the constructor
    /// `cargo xtask calibrate` (M3.7) uses to evaluate candidate `k` values
    /// against the fixture corpus without touching this module's source.
    pub fn with_config(channel: u32, sample_rate: u32, config: ScpConfig) -> Self {
        Self {
            channel,
            sample_rate,
            config,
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
        (self.config.click_mad_k * median).max(MIN_CLICK_THRESHOLD)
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
        let low_threshold =
            (self.config.click_low_envelope_k * self.envelope_ewma).max(MIN_CLICK_THRESHOLD);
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

// --- moisture: 1 Hz joint detector (spec/02 §2.5, spec/08 §8.2) ---

/// Decimation cadence `moisture` runs at ("1 Hz on the decimated series",
/// spec/02 §2.5). [`MoistureDetector::push_tick`] is still called at full
/// tick rate -- it buckets internally -- so no host-side decimation logic
/// is needed to satisfy this.
pub const MOISTURE_BUCKET_S: f32 = 1.0;
/// Sliding window length, in 1 Hz buckets. At [`MOISTURE_BUCKET_S`] = 1.0 s
/// this is the spec's "60 s-window" (spec/02 §2.5).
pub const MOISTURE_WINDOW_SAMPLES: usize = 60;
/// `hf_ratio` must fall this fraction (relative) from the window's early
/// half to its recent half to count as "falling" (spec/02 §2.5).
pub const MOISTURE_HF_RATIO_RELATIVE_DROP: f32 = 0.20;
/// `click_rate` must rise by at least this many outliers/second, early half
/// to recent half, to count as "rising" (spec/02 §2.5).
pub const MOISTURE_CLICK_RATE_RISE_HZ: f32 = 2.0;
/// The block-RMS mean must fall by at least this many dB, early half to
/// recent half, to count as a "slow RMS drop" (spec/02 §2.5: "slow
/// sensitivity drop").
pub const MOISTURE_RMS_DROP_DB: f32 = 3.0;

#[derive(Debug, Clone, Copy)]
struct MoistureSample {
    hf_ratio: f32,
    click_rate: f32,
    rms_db: f32,
}

/// The `moisture` joint detector (spec/02 §2.5, spec/08 §8.2): "`hf_ratio`
/// falling **and** `click_rate` rising **and** slow RMS drop -- jointly".
/// Consumes `hf_ratio`/`click_rate` (from [`ScpChannel::process_block`]'s
/// per-tick [`ScpFeatures`]) and the channel's block RMS (from the host's
/// meter, spec/02 §2.4) -- never raw samples, matching spec/02 §2.5's
/// closing line. Internally decimates to [`MOISTURE_BUCKET_S`]-second
/// buckets and keeps a [`MOISTURE_WINDOW_SAMPLES`]-long sliding window, so
/// [`Self::push_tick`] is safe to call every engine tick without moisture
/// itself running per-tick work at tick rate.
pub struct MoistureDetector {
    bucket_hf_sum: f32,
    bucket_click_sum: f32,
    bucket_rms_sum: f32,
    bucket_elapsed_s: f32,
    window: VecDeque<MoistureSample>,
    moisture: bool,
}

impl Default for MoistureDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl MoistureDetector {
    pub fn new() -> Self {
        Self {
            bucket_hf_sum: 0.0,
            bucket_click_sum: 0.0,
            bucket_rms_sum: 0.0,
            bucket_elapsed_s: 0.0,
            window: VecDeque::with_capacity(MOISTURE_WINDOW_SAMPLES),
            moisture: false,
        }
    }

    /// Feeds one tick's already-computed `hf_ratio`/`click_rate` (from this
    /// tick's [`ScpFeatures`]) and block `rms_db` (from the host's meter).
    /// Returns the current (possibly unchanged) `moisture` condition --
    /// re-evaluated only when a bucket completes, so most calls are a cheap
    /// accumulate-and-return.
    pub fn push_tick(&mut self, hf_ratio: f32, click_rate: f32, rms_db: f32, dt_s: f32) -> bool {
        if dt_s <= 0.0 {
            return self.moisture;
        }
        self.bucket_hf_sum += hf_ratio * dt_s;
        self.bucket_click_sum += click_rate * dt_s;
        self.bucket_rms_sum += rms_db * dt_s;
        self.bucket_elapsed_s += dt_s;
        if self.bucket_elapsed_s < MOISTURE_BUCKET_S {
            return self.moisture;
        }

        let elapsed = self.bucket_elapsed_s;
        // Pop before push so `window` never transiently exceeds its
        // `with_capacity(MOISTURE_WINDOW_SAMPLES)` allocation -- the
        // previous push-then-trim shape briefly reached
        // `MOISTURE_WINDOW_SAMPLES + 1` elements, which can force a heap
        // reallocation on this documented-safe-to-call-every-tick path
        // (AGENTS.md forbids allocation on the engine tick path).
        if self.window.len() == MOISTURE_WINDOW_SAMPLES {
            self.window.pop_front();
        }
        self.window.push_back(MoistureSample {
            hf_ratio: self.bucket_hf_sum / elapsed,
            click_rate: self.bucket_click_sum / elapsed,
            rms_db: self.bucket_rms_sum / elapsed,
        });
        self.bucket_hf_sum = 0.0;
        self.bucket_click_sum = 0.0;
        self.bucket_rms_sum = 0.0;
        self.bucket_elapsed_s = 0.0;

        self.moisture = self.evaluate();
        self.moisture
    }

    /// Splits the (full) window into early/recent halves and checks all
    /// three joint conditions -- the window's own early half is the
    /// self-normalizing baseline the recent half is judged against (see the
    /// module doc's "Fusion notes").
    fn evaluate(&self) -> bool {
        if self.window.len() < MOISTURE_WINDOW_SAMPLES {
            return false;
        }
        let half = self.window.len() / 2;
        if half == 0 {
            return false;
        }

        let mut early_hf = 0.0f32;
        let mut early_click = 0.0f32;
        let mut early_rms = 0.0f32;
        let mut recent_hf = 0.0f32;
        let mut recent_click = 0.0f32;
        let mut recent_rms = 0.0f32;
        for (i, sample) in self.window.iter().enumerate() {
            if i < half {
                early_hf += sample.hf_ratio;
                early_click += sample.click_rate;
                early_rms += sample.rms_db;
            } else {
                recent_hf += sample.hf_ratio;
                recent_click += sample.click_rate;
                recent_rms += sample.rms_db;
            }
        }
        let early_n = half as f32;
        let recent_n = (self.window.len() - half) as f32;
        let early_hf_mean = early_hf / early_n;
        let early_click_mean = early_click / early_n;
        let early_rms_mean = early_rms / early_n;
        let recent_hf_mean = recent_hf / recent_n;
        let recent_click_mean = recent_click / recent_n;
        let recent_rms_mean = recent_rms / recent_n;

        let hf_falling = recent_hf_mean <= early_hf_mean * (1.0 - MOISTURE_HF_RATIO_RELATIVE_DROP);
        let click_rising = recent_click_mean >= early_click_mean + MOISTURE_CLICK_RATE_RISE_HZ;
        let rms_falling = recent_rms_mean <= early_rms_mean - MOISTURE_RMS_DROP_DB;

        hf_falling && click_rising && rms_falling
    }
}

// --- fusion: combined 0-100 fault score with attack/release hysteresis
// (spec/02 §2.5, spec/08 §8.2) ---

/// "attack fast ~250 ms" (spec/02 §2.5).
pub const FUSION_ATTACK_TAU_S: f32 = 0.25;
/// "release slow ~5 s so momentary hits stay visible" (spec/02 §2.5).
pub const FUSION_RELEASE_TAU_S: f32 = 5.0;
/// "Score > threshold (default 60, adjustable) => SCP alert" (spec/02 §2.5).
pub const SCP_ALERT_THRESHOLD: f32 = 60.0;

/// `click_rate`/`click_low`/`rattle` share a normalization reference (all
/// three are outlier rates from the same underlying scan, see the module
/// doc's click-scan deviation note): a rate at/above this many outliers per
/// second saturates that feature's fusion contribution at `1.0`.
pub const FUSION_CLICK_RATE_FULL_SCORE_HZ: f32 = 15.0;
/// `hf_ratio` at/below this reads as a fusion contribution of `0.0` --
/// ordinary program material has *some* HF content, so only the excess
/// above a normal-ish floor should count toward the fault score.
pub const FUSION_HF_RATIO_BASE: f32 = 0.15;
/// `hf_ratio` at/above this saturates its fusion contribution at `1.0`.
pub const FUSION_HF_RATIO_FULL_SCORE: f32 = 0.45;
/// `|dc_offset|` at/above this saturates its fusion contribution at `1.0`.
pub const FUSION_DC_OFFSET_FULL_SCORE: f32 = 0.05;
/// `lf_thump` at/above this (linear amplitude) saturates its fusion
/// contribution at `1.0`.
pub const FUSION_LF_THUMP_FULL_SCORE: f32 = 0.3;

/// Fusion weights (spec/08 §8.8: "the feature-fusion weights" are a
/// bench-calibrated free constant, `cargo xtask calibrate`'s job -- these
/// are placeholders). Sum to `1.0` so a channel with every feature
/// simultaneously pinned at its saturation point scores exactly 100.
/// `env_ceiling` is deliberately absent (spec/02 §2.5: "feeds a gain
/// advisory, not the fault score").
pub const FUSION_WEIGHT_CLICK_RATE: f32 = 0.15;
pub const FUSION_WEIGHT_HF_RATIO: f32 = 0.05;
pub const FUSION_WEIGHT_DROPOUT: f32 = 0.20;
pub const FUSION_WEIGHT_DC_OFFSET: f32 = 0.10;
pub const FUSION_WEIGHT_MUTE_STUCK: f32 = 0.10;
pub const FUSION_WEIGHT_LF_THUMP: f32 = 0.10;
pub const FUSION_WEIGHT_CLICK_LOW: f32 = 0.10;
pub const FUSION_WEIGHT_RATTLE: f32 = 0.10;
pub const FUSION_WEIGHT_MOISTURE: f32 = 0.10;

/// Maps `value` linearly onto `0.0..=1.0`, `0.0` at/below `base` and `1.0`
/// at/above `full`.
fn saturating_ratio(value: f32, base: f32, full: f32) -> f32 {
    if full <= base {
        return if value >= full { 1.0 } else { 0.0 };
    }
    ((value - base) / (full - base)).clamp(0.0, 1.0)
}

/// One attack/release hysteresis step (spec/02 §2.5: "attack fast ~250 ms,
/// release slow ~5 s"): a fast-rising, slow-falling EWMA, same `1 -
/// exp(-dt/tau)` shape as the plain EWMAs elsewhere in this module
/// ([`ScpChannel`]'s `dc_ewma`/`envelope_ewma`), just with the time
/// constant chosen per-sample by whether the input is above or below the
/// current state. `attack_tau_s`/`release_tau_s` come from the caller's
/// [`ScpConfig`] rather than the bare [`FUSION_ATTACK_TAU_S`]/
/// [`FUSION_RELEASE_TAU_S`] constants, so `cargo xtask calibrate` (M3.7) can
/// sweep them.
fn hysteresis_step(
    state: f32,
    instant: f32,
    dt_s: f32,
    attack_tau_s: f32,
    release_tau_s: f32,
) -> f32 {
    if dt_s <= 0.0 {
        return state;
    }
    let tau = if instant > state {
        attack_tau_s
    } else {
        release_tau_s
    };
    let alpha = 1.0 - (-dt_s / tau).exp();
    state + alpha * (instant - state)
}

/// One channel's fused SCP output: the combined `0.0..=100.0` fault score,
/// the raw `moisture` condition, and the derived alert bool (spec/02 §2.5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScpScore {
    pub channel: u32,
    /// Combined fault score, `0.0..=100.0` (spec/02 §2.5).
    pub score: f32,
    /// This tick's `moisture` condition (spec/08 §8.2), already folded into
    /// `score` via [`FUSION_WEIGHT_MOISTURE`] but surfaced separately so a
    /// host/UI can label a sweat-out event distinctly (spec/08 §8.7).
    pub moisture: bool,
    /// `score > `[`SCP_ALERT_THRESHOLD`] (spec/02 §2.5).
    pub alert: bool,
}

/// Per-channel fusion state: [`MoistureDetector`] plus one attack/release
/// hysteresis state per fused feature. Same "per-channel, fed one block's
/// worth of already-computed features per call" shape as [`ScpChannel`]
/// itself, one layer up the stack.
pub struct ScpFusion {
    channel: u32,
    config: ScpConfig,
    moisture: MoistureDetector,
    click_rate_s: f32,
    hf_ratio_s: f32,
    dropout_s: f32,
    dc_offset_s: f32,
    mute_stuck_s: f32,
    lf_thump_s: f32,
    click_low_s: f32,
    rattle_s: f32,
    moisture_s: f32,
}

impl ScpFusion {
    /// Builds fusion state with [`ScpConfig::default`] -- the placeholder
    /// weights/threshold/hysteresis this module shipped with before M3.7,
    /// unchanged.
    pub fn new(channel: u32) -> Self {
        Self::with_config(channel, ScpConfig::default())
    }

    /// Builds fusion state with an explicit [`ScpConfig`], the constructor
    /// `cargo xtask calibrate` (M3.7) uses to evaluate candidate
    /// weights/threshold/hysteresis against the fixture corpus without
    /// touching this module's source.
    pub fn with_config(channel: u32, config: ScpConfig) -> Self {
        Self {
            channel,
            config,
            moisture: MoistureDetector::new(),
            click_rate_s: 0.0,
            hf_ratio_s: 0.0,
            dropout_s: 0.0,
            dc_offset_s: 0.0,
            mute_stuck_s: 0.0,
            lf_thump_s: 0.0,
            click_low_s: 0.0,
            rattle_s: 0.0,
            moisture_s: 0.0,
        }
    }

    /// Folds one tick's [`ScpFeatures`] (plus the host-metered `rms_db`
    /// `moisture` needs) into the running fusion state and returns the
    /// fresh [`ScpScore`]. `dt_s` is the same per-tick duration
    /// [`ScpChannel::process_block`] derives internally -- the host already
    /// has it (block length / sample rate) from driving that call.
    pub fn process(&mut self, features: &ScpFeatures, rms_db: f32, dt_s: f32) -> ScpScore {
        let moisture =
            self.moisture
                .push_tick(features.hf_ratio, features.click_rate, rms_db, dt_s);
        let attack = self.config.fusion_attack_tau_s;
        let release = self.config.fusion_release_tau_s;

        self.click_rate_s = hysteresis_step(
            self.click_rate_s,
            saturating_ratio(features.click_rate, 0.0, FUSION_CLICK_RATE_FULL_SCORE_HZ),
            dt_s,
            attack,
            release,
        );
        self.hf_ratio_s = hysteresis_step(
            self.hf_ratio_s,
            saturating_ratio(
                features.hf_ratio,
                FUSION_HF_RATIO_BASE,
                FUSION_HF_RATIO_FULL_SCORE,
            ),
            dt_s,
            attack,
            release,
        );
        self.dropout_s = hysteresis_step(
            self.dropout_s,
            if features.dropout { 1.0 } else { 0.0 },
            dt_s,
            attack,
            release,
        );
        self.dc_offset_s = hysteresis_step(
            self.dc_offset_s,
            saturating_ratio(features.dc_offset.abs(), 0.0, FUSION_DC_OFFSET_FULL_SCORE),
            dt_s,
            attack,
            release,
        );
        self.mute_stuck_s = hysteresis_step(
            self.mute_stuck_s,
            if features.mute_stuck { 1.0 } else { 0.0 },
            dt_s,
            attack,
            release,
        );
        self.lf_thump_s = hysteresis_step(
            self.lf_thump_s,
            saturating_ratio(features.lf_thump, 0.0, FUSION_LF_THUMP_FULL_SCORE),
            dt_s,
            attack,
            release,
        );
        self.click_low_s = hysteresis_step(
            self.click_low_s,
            saturating_ratio(features.click_low, 0.0, FUSION_CLICK_RATE_FULL_SCORE_HZ),
            dt_s,
            attack,
            release,
        );
        self.rattle_s = hysteresis_step(
            self.rattle_s,
            saturating_ratio(features.rattle, 0.0, FUSION_CLICK_RATE_FULL_SCORE_HZ),
            dt_s,
            attack,
            release,
        );
        self.moisture_s = hysteresis_step(
            self.moisture_s,
            if moisture { 1.0 } else { 0.0 },
            dt_s,
            attack,
            release,
        );

        let raw = self.config.weight_click_rate * self.click_rate_s
            + self.config.weight_hf_ratio * self.hf_ratio_s
            + self.config.weight_dropout * self.dropout_s
            + self.config.weight_dc_offset * self.dc_offset_s
            + self.config.weight_mute_stuck * self.mute_stuck_s
            + self.config.weight_lf_thump * self.lf_thump_s
            + self.config.weight_click_low * self.click_low_s
            + self.config.weight_rattle * self.rattle_s
            + self.config.weight_moisture * self.moisture_s;
        let score = (raw * 100.0).clamp(0.0, 100.0);

        ScpScore {
            channel: self.channel,
            score,
            moisture,
            alert: score > self.config.alert_threshold,
        }
    }

    /// Which feature's *weighted* contribution (`weight * hysteresis state`,
    /// not the raw smoothed state alone) is currently largest -- what
    /// actually drove [`Self::process`]'s last fused score, including
    /// hysteresis, unlike an argmax over a tick's raw [`ScpFeatures`] alone
    /// (which a fast-attack/slow-release feature could dominate transiently
    /// without dominating the smoothed score fusion actually sums). Used by
    /// [`crate::mine::mine_channel`] to label a mined candidate with a
    /// friendlier tag than its bare score.
    pub fn dominant_feature(&self) -> DominantFeature {
        let contributions = [
            (
                DominantFeature::ClickRate,
                self.config.weight_click_rate * self.click_rate_s,
            ),
            (
                DominantFeature::HfRatio,
                self.config.weight_hf_ratio * self.hf_ratio_s,
            ),
            (
                DominantFeature::Dropout,
                self.config.weight_dropout * self.dropout_s,
            ),
            (
                DominantFeature::DcOffset,
                self.config.weight_dc_offset * self.dc_offset_s,
            ),
            (
                DominantFeature::MuteStuck,
                self.config.weight_mute_stuck * self.mute_stuck_s,
            ),
            (
                DominantFeature::LfThump,
                self.config.weight_lf_thump * self.lf_thump_s,
            ),
            (
                DominantFeature::ClickLow,
                self.config.weight_click_low * self.click_low_s,
            ),
            (
                DominantFeature::Rattle,
                self.config.weight_rattle * self.rattle_s,
            ),
            (
                DominantFeature::Moisture,
                self.config.weight_moisture * self.moisture_s,
            ),
        ];
        // `contributions` is a fixed nonempty array, so `max_by` always
        // returns `Some` -- the fallback only guards against a future
        // refactor accidentally emptying it, not a reachable runtime case
        // (`unwrap`/`expect` are denied crate-wide, per AGENTS.md).
        contributions
            .into_iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map_or(DominantFeature::ClickRate, |(feature, _)| feature)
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

    // --- moisture ---

    #[test]
    fn moisture_fires_when_hf_falls_click_rises_and_rms_drops_jointly() {
        let mut m = MoistureDetector::new();
        // First 30 s "bucket-seconds": stable clean-ish channel.
        let mut last = true;
        for _ in 0..30 {
            last = m.push_tick(0.40, 1.0, -20.0, 1.0);
        }
        assert!(
            !last,
            "must not fire on the early half alone, before any trend exists"
        );
        // Next 30 s: hf_ratio collapses, click_rate climbs, RMS sags --
        // the classic sweat-out arc (spec/08 §8.2).
        for i in 0..30 {
            last = m.push_tick(0.10, 5.0, -30.0, 1.0);
            if i < 29 {
                assert!(!last, "window must not fire before it is full");
            }
        }
        assert!(
            last,
            "expected moisture once the full 60 s window shows all three joint trends"
        );
    }

    #[test]
    fn moisture_does_not_fire_when_only_hf_ratio_falls() {
        let mut m = MoistureDetector::new();
        let mut last = true;
        for _ in 0..30 {
            last = m.push_tick(0.40, 2.0, -20.0, 1.0);
        }
        for _ in 0..30 {
            // hf_ratio falls, but click_rate and RMS hold steady -- normal
            // program material can do this alone (e.g. someone turning
            // away from an omni capsule).
            last = m.push_tick(0.10, 2.0, -20.0, 1.0);
        }
        assert!(
            !last,
            "hf_ratio falling alone must not read as moisture -- \"any one alone is normal \
             program\" (spec/08 §8.2)"
        );
    }

    #[test]
    fn moisture_does_not_fire_when_only_click_rate_rises() {
        let mut m = MoistureDetector::new();
        let mut last = true;
        for _ in 0..30 {
            last = m.push_tick(0.30, 1.0, -20.0, 1.0);
        }
        for _ in 0..30 {
            last = m.push_tick(0.30, 6.0, -20.0, 1.0);
        }
        assert!(
            !last,
            "click_rate rising alone (e.g. applause) must not read as moisture"
        );
    }

    #[test]
    fn moisture_does_not_fire_before_the_window_fills() {
        let mut m = MoistureDetector::new();
        let mut fired = false;
        // Extreme joint values, but only 10 buckets -- nowhere near the
        // 60 s window.
        for _ in 0..10 {
            if m.push_tick(0.05, 20.0, -60.0, 1.0) {
                fired = true;
            }
        }
        assert!(!fired, "a 10 s trend must not satisfy the 60 s window");
    }

    #[test]
    fn moisture_decimates_sub_second_ticks_into_one_bucket_per_second() {
        // Same joint arc as the main positive test, but fed as sub-second
        // ticks instead of one call per second -- proves the internal
        // bucketing, not just the API accepting dt = 1.0. dt = 0.25 (an
        // exact power-of-two fraction) so four ticks sum to exactly 1.0
        // bucket-second with no float-rounding risk at the bucket boundary.
        let mut m = MoistureDetector::new();
        let ticks_per_bucket = 4;
        let mut last = true;
        for _ in 0..30 {
            for _ in 0..ticks_per_bucket {
                last = m.push_tick(0.40, 1.0, -20.0, 0.25);
            }
        }
        assert!(!last, "must not fire during the stable half");
        for _ in 0..30 {
            for _ in 0..ticks_per_bucket {
                last = m.push_tick(0.10, 5.0, -30.0, 0.25);
            }
        }
        assert!(
            last,
            "the joint arc must still be detected when fed at sub-second tick rate"
        );
    }

    // --- fusion ---

    fn quiet_features(channel: u32) -> ScpFeatures {
        ScpFeatures {
            channel,
            click_rate: 0.0,
            hf_ratio: 0.10,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        }
    }

    #[test]
    fn fusion_score_is_near_zero_on_sustained_clean_features() {
        let mut fusion = ScpFusion::new(0);
        let features = quiet_features(0);
        let mut last = ScpScore {
            channel: 0,
            score: 100.0,
            moisture: false,
            alert: true,
        };
        for _ in 0..200 {
            last = fusion.process(&features, -20.0, 0.005);
        }
        assert!(
            last.score < 1.0,
            "clean sustained audio should fuse to ~0, got {}",
            last.score
        );
        assert!(!last.alert);
        assert!(!last.moisture);
    }

    #[test]
    fn fusion_ignores_env_ceiling_entirely() {
        // spec/02 §2.5: env_ceiling "feeds a gain advisory, not the fault
        // score".
        let mut fusion = ScpFusion::new(0);
        let mut features = quiet_features(0);
        features.env_ceiling = true;
        let mut last_score = 100.0;
        for _ in 0..400 {
            last_score = fusion.process(&features, -20.0, 0.005).score;
        }
        assert!(
            last_score < 1.0,
            "env_ceiling must never contribute to the fault score, got {last_score}"
        );
    }

    #[test]
    fn fusion_attack_is_fast_and_release_is_slow() {
        // Drive dropout (weight FUSION_WEIGHT_DROPOUT = 0.20, so a fully
        // saturated contribution is a score of 20) on for long enough to
        // fully saturate the attack, then off, and check the ballistics:
        // fast rise, slow fall (spec/02 §2.5: "attack fast ~250 ms, release
        // slow ~5 s so momentary hits stay visible").
        let mut fusion = ScpFusion::new(0);
        let mut on = quiet_features(0);
        on.dropout = true;
        let off = quiet_features(0);
        let dt = 0.005;

        // ~10 attack time-constants of dropout -- contribution saturates.
        let mut peak_score = 0.0;
        for _ in 0..500 {
            peak_score = fusion.process(&on, -20.0, dt).score;
        }
        assert!(
            peak_score > 19.0,
            "expected the dropout contribution to saturate near 20, got {peak_score}"
        );

        // 100 ms after the fault stops: release tau is 5 s, so almost none
        // of the score should have decayed yet.
        for _ in 0..(0.1 / dt) as usize {
            let _ = fusion.process(&off, -20.0, dt);
        }
        let score_after_100ms = fusion.process(&off, -20.0, dt).score;
        assert!(
            score_after_100ms > 0.9 * peak_score,
            "release should barely have moved after 100 ms: peak={peak_score}, \
             after_100ms={score_after_100ms}"
        );

        // A further ~3 release time-constants later (15 s): most of the
        // score should be gone (e^-3 ~= 0.05 of the remainder).
        for _ in 0..(15.0 / dt) as usize {
            let _ = fusion.process(&off, -20.0, dt);
        }
        let score_after_15s = fusion.process(&off, -20.0, dt).score;
        assert!(
            score_after_15s < 0.1 * peak_score,
            "release should be mostly complete after ~3 time constants: peak={peak_score}, \
             after_15s={score_after_15s}"
        );
    }

    #[test]
    fn fusion_alert_crosses_the_default_threshold_when_multiple_features_fire() {
        let mut fusion = ScpFusion::new(0);
        let mut features = quiet_features(0);
        features.dropout = true;
        features.click_rate = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.click_low = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.rattle = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.mute_stuck = true;
        // Weights: 0.20 + 0.15 + 0.10 + 0.10 + 0.10 = 0.65 -> saturates well
        // past the default 60 threshold once the attack settles.
        let mut last = ScpScore {
            channel: 0,
            score: 0.0,
            moisture: false,
            alert: false,
        };
        for _ in 0..500 {
            last = fusion.process(&features, -20.0, 0.005);
        }
        assert!(last.score > SCP_ALERT_THRESHOLD, "got {}", last.score);
        assert!(last.alert);
    }

    #[test]
    fn fusion_alert_stays_false_for_a_single_weak_feature() {
        let mut fusion = ScpFusion::new(0);
        let mut features = quiet_features(0);
        features.lf_thump = FUSION_LF_THUMP_FULL_SCORE; // saturates only lf_thump's 0.10 weight
        let mut last = ScpScore {
            channel: 0,
            score: 100.0,
            moisture: false,
            alert: true,
        };
        for _ in 0..500 {
            last = fusion.process(&features, -20.0, 0.005);
        }
        assert!(
            last.score < SCP_ALERT_THRESHOLD,
            "a single saturated weak feature must not cross the alert threshold, got {}",
            last.score
        );
        assert!(!last.alert);
    }

    #[test]
    fn dominant_feature_picks_the_only_fired_feature() {
        let mut fusion = ScpFusion::new(0);
        let mut features = quiet_features(0);
        features.dropout = true;
        for _ in 0..50 {
            fusion.process(&features, -20.0, 0.005);
        }
        assert_eq!(fusion.dominant_feature(), DominantFeature::Dropout);
    }

    #[test]
    fn dominant_feature_weighs_contributions_not_raw_state() {
        // click_rate (weight 0.15) saturated vs. lf_thump (weight 0.10)
        // saturated: click_rate's larger weight must win even though both
        // raw hysteresis states settle to the same ~1.0.
        let mut fusion = ScpFusion::new(0);
        let mut features = quiet_features(0);
        features.click_rate = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.lf_thump = FUSION_LF_THUMP_FULL_SCORE;
        for _ in 0..500 {
            fusion.process(&features, -20.0, 0.005);
        }
        assert_eq!(fusion.dominant_feature(), DominantFeature::ClickRate);
    }

    #[test]
    fn fusion_moisture_condition_feeds_the_score_and_is_surfaced() {
        // Two fusion instances driven by an identical click_rate/hf_ratio
        // arc; only the `moisture_fusion` run also sags rms_db, so only it
        // satisfies moisture's third joint condition ("slow RMS drop") and
        // ever flips `moisture` true. Comparing the two isolates moisture's
        // own contribution to the fused score. Asserting `score > 0.0`
        // alone (the previous version of this test) does not: click_rate
        // rising to 5.0 already pushes the score above zero via
        // FUSION_WEIGHT_CLICK_RATE regardless of whether moisture's
        // FUSION_WEIGHT_MOISTURE term is wired up at all, so that assertion
        // passed even with the moisture term deleted from the fusion sum.
        let mut moisture_fusion = ScpFusion::new(0);
        let mut control_fusion = ScpFusion::new(0);
        let mut hf = 0.40;
        let mut click = 1.0;
        let dt = 1.0; // one bucket per call, matching MoistureDetector's tests
        let mut moisture_last = ScpScore {
            channel: 0,
            score: 100.0,
            moisture: false,
            alert: true,
        };
        let mut control_last = moisture_last;
        for i in 0..60 {
            if i == 30 {
                hf = 0.10;
                click = 5.0;
            }
            let features = ScpFeatures {
                click_rate: click,
                hf_ratio: hf,
                ..quiet_features(0)
            };
            // moisture run: rms sags along with the rest of the arc,
            // satisfying all three joint conditions.
            let moisture_rms = if i < 30 { -20.0 } else { -30.0 };
            moisture_last = moisture_fusion.process(&features, moisture_rms, dt);
            // control run: identical click_rate/hf_ratio arc, but rms_db
            // never drops, so moisture's "slow RMS drop" condition never
            // holds and moisture never fires.
            control_last = control_fusion.process(&features, -20.0, dt);
        }
        assert!(
            moisture_last.moisture,
            "expected the joint arc to trip moisture after the 60 s window fills"
        );
        assert!(
            !control_last.moisture,
            "control run (rms_db held steady) must never trip moisture"
        );
        assert!(
            moisture_last.score > control_last.score + 5.0,
            "moisture firing must add a FUSION_WEIGHT_MOISTURE-sized contribution to the \
             fused score beyond whatever click_rate/hf_ratio alone contribute: \
             moisture_score={}, control_score={}",
            moisture_last.score,
            control_last.score
        );
    }
}

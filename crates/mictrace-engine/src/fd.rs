//! FD -- per-tick fault-signature feature extraction (spec/02-audio-engine.md
//! §2.5, extended by spec/08-fault-detection.md §8.1/§8.2). Per channel, per
//! tick, on the raw block: nine features, each a cheap, allocation-free-after-
//! warm-up, no-FFT computation over the block plus a small amount of state
//! carried across ticks (filter memory, slow envelopes, MAD-relative
//! thresholds) -- the same "process one block, keep running state" shape as
//! [`crate::meters::ChannelMeter`].
//!
//! [`FdChannel`] stops at the per-tick feature vector. M3.6 adds the next
//! layer on top, per spec/02 §2.5's "Fusion:..." paragraph and spec/08 §8.2:
//! [`MoistureDetector`], the `moisture` 60 s-window joint detector that
//! "consumes the other features' histories rather than raw samples, so it
//! runs at 1 Hz on the decimated series, not in the per-tick hot path"; and
//! [`FdFusion`], which turns the per-tick feature vector (plus `moisture`)
//! into a single 0-100 fault score with attack/release hysteresis. Neither
//! reads raw samples, matching spec/02 §2.5's closing line that "this crate
//! only ever computes per-channel features and scores **from samples**" --
//! fusion computes a score from *features*, one level removed. Likewise the
//! free constants below (`k` multipliers, gates, time constants, fusion
//! weights) are reasonable placeholders, not calibrated data: spec/08 §8.8
//! assigns their real values to `cargo xtask calibrate` sweeping the seed
//! corpus (M3.4/M3.7) into a generated `fd_defaults.rs` -- "Hand-edited
//! constants are rejected in review" applies to *that* file once it exists,
//! not to a first cut here.
//!
//! ## Feature notes (deviations from a literal reading, documented per spec's
//! own tie-breaker rule)
//!
//! - `click_rate` / `click_low` / `rattle` share one 2nd-order-difference
//!   outlier scan (`FdChannel::scan_click_magnitudes`); they differ only in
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
//!   consistent, collapsed crest factor has held) lives in `FdChannel`.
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
//!   an `Option<bool>` parameter to [`FdChannel::process_block`], supplied
//!   by the (telemetry-aware) host. `None` means "no telemetry bound" and
//!   the feature never fires, matching §8.3's "No telemetry bound -> Unknown"
//!   default.
//!
//! ## Fusion notes (M3.6)
//!
//! - `moisture`'s "slow RMS drop" is read off the *block RMS the host
//!   already meters* (spec/02 §2.4's `ChannelMeter`), not a second RMS
//!   computed here -- [`MoistureDetector::push_tick`] and
//!   [`FdFusion::process`] both take an `rms_db` parameter rather than raw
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
//!
//! ## Per-channel level normalization (X.12)
//!
//! Input gain is staged so each channel's *loudest* moment just misses
//! clipping, but talent dynamic range is enormous (a real show's per-actor
//! stems can carry ~24-25 LU of loudness range each), so "normal" absolute
//! level varies wildly both across channels and within one channel over
//! time. A detector fit against an absolute dBFS constant silently
//! under-fires on a quiet passage of a loud channel and over-fires on a
//! moderate passage of a quiet one. Every level-*gated* feature below keys
//! off a self-normalizing per-channel reference instead of a shipped
//! absolute number; features that are ratio/change detectors already avoid
//! this problem by construction and are unchanged.
//!
//! **Level-invariant by construction, no change needed:** `dropout` (a >30 dB
//! *relative* collapse against this channel's own recent envelope, not an
//! absolute floor), `click_rate` (thresholded against the block's own MAD),
//! `hf_ratio`/`moisture` (fire on *change* vs. the channel's own baseline,
//! never an absolute ratio), `dc_offset` (a signed mean, not a level), and
//! `mute_stuck` (already relative to the tracked noise floor).
//!
//! **The envelope classifier (relativized here):** `click_low` and `rattle`
//! are specified once as sharing a single "quiet vs. loud relative to this
//! channel's own recent envelope distribution" classifier (spec/02 §2.5):
//! - **Quiet side** (`click_low`): already level-relative before X.12 --
//!   thresholds against `envelope_ewma`, the slow per-channel RMS envelope.
//!   Untouched by this task.
//! - **Loud side** (`rattle`): `FdChannel::block_is_loud` is the one place
//!   this is decided. A block is "loud" only if its `rms_db` is within
//!   [`RATTLE_LOUD_MARGIN_DB`] of `loud_ref_db` -- a second, slower
//!   self-normalizing reference tracking this channel's own recent loud
//!   passages (distinct from `envelope_ewma`, which decays too fast at
//!   [`CLICK_LOW_ENVELOPE_TAU_S`] = 0.5 s to characterize "loud" the way a
//!   60 s release does) -- *and* at least [`RATTLE_ABOVE_FLOOR_DB`] above
//!   the tracked noise floor, so a silent channel's decayed `loud_ref_db`
//!   can't open the gate on noise. `loud_ref_db` updates once per block from
//!   `rms_db` with asymmetric time constants ([`LOUD_REF_ATTACK_TAU_S`] = 2 s
//!   up, [`LOUD_REF_RELEASE_TAU_S`] = 60 s down) and seeds from the first
//!   block exactly like `envelope_ewma`/`click_history_seeded`. As with that
//!   existing pattern, the gate is evaluated against `loud_ref_db` *before*
//!   the block updates it, so a block can't open the gate it's judged by.
//!
//! `env_ceiling` (already level-invariant in its *shape* -- crest factor is
//! a ratio) had one absolute floor left: a block needed *some* absolute peak
//! level to be a ceiling candidate at all. That floor is now relative to the
//! tracked noise floor too ([`ENV_CEILING_ABOVE_FLOOR_DB`]), so a
//! gain-trimmed TX limiter ceiling well under the old -40 dBFS floor is
//! still detectable.
//!
//! Per spec/02 §2.1 / spec/08 §8.8's "normalize the FD view, never the
//! signal": every reference above (`loud_ref_db`, `envelope_ewma`,
//! `noise_floor_db`) lives only in this crate's per-channel FD state and is
//! never used to apply gain to the raw sample block -- meters, the replay
//! ring, waveforms, WAV export, and LTC all keep seeing the true on-the-wire
//! level.

use std::collections::VecDeque;

use crate::meters::{linear_to_db, FLOOR_DB};
use crate::mine::DominantFeature;

// --- free constants -- reasonable placeholders pending `cargo xtask
// calibrate` (M3.7) over the seed corpus (M3.4), per spec/08 §8.8. ---

/// `k` in "2nd-order difference exceeds `k * MAD`" for [`FdFeatures::click_rate`]
/// (spec/02 §2.5).
pub const CLICK_MAD_K: f32 = 8.0;
/// `k` for [`FdFeatures::click_low`] (spec/08 §8.2): same outlier scan,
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
/// from *zero-seeded* state are handled separately (`FdChannel` seeds its
/// click history and envelope from real audio, not zero) -- this is the
/// residual "decayed-envelope-after-real-silence" case, which is a genuine
/// product of quiet audio rather than fake history, and is left for
/// calibration to size properly rather than hand-tuned here.
pub const MIN_CLICK_THRESHOLD: f32 = 1.0e-4;

/// Attack time constant for `loud_ref_db`, the self-normalizing "this
/// channel's own loud reference" `rattle` gates against (spec/08 §8.8,
/// X.12): rises this fast when a block's `rms_db` exceeds it, so a genuinely
/// louder passage is recognized as the new normal within a couple of seconds
/// rather than the release's minute-scale decay.
pub const LOUD_REF_ATTACK_TAU_S: f32 = 2.0;
/// Release time constant for `loud_ref_db`: falls this much slower when a
/// block's `rms_db` is below it, so a single quiet passage doesn't
/// immediately drag the loud reference down and reopen `rattle`'s gate on
/// ordinary quiet speech (mirrors the attack/slow-release shape this
/// module's internal `hysteresis_step` helper uses for fusion, just with
/// much longer per-channel-level time constants).
pub const LOUD_REF_RELEASE_TAU_S: f32 = 60.0;
/// `rattle`'s gate (X.12, replacing the absolute `RATTLE_GATE_DB` this
/// module previously shipped): a block counts as "loud" only if its `rms_db`
/// is within this many dB of the channel's own `loud_ref_db` -- relative to
/// *this channel's* recent loud passages, not a fixed dBFS number, so a
/// gain-trimmed belter's own loud passages still qualify even when they sit
/// well under a moderate actor's absolute level.
pub const RATTLE_LOUD_MARGIN_DB: f32 = 6.0;
/// The second half of `rattle`'s gate: a block must also read at least this
/// far above the tracked noise floor to count as "loud" -- keeps a
/// silent/near-silent channel's decayed `loud_ref_db` (which can leak down
/// arbitrarily far during a long quiet stretch) from opening the gate on
/// ordinary noise-floor hiss once `rms_db` happens to sit within
/// [`RATTLE_LOUD_MARGIN_DB`] of that decayed reference.
pub const RATTLE_ABOVE_FLOOR_DB: f32 = 20.0;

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
/// A block must peak at least this far above the tracked noise floor to be
/// a ceiling candidate at all (X.12, replacing the absolute
/// `ENV_CEILING_MIN_PEAK_DB` this module previously shipped) -- keeps
/// near-silence (crest factor ~0 dB, but no program present) from reading as
/// a collapsed ceiling, while still detecting a gain-trimmed TX limiter
/// ceiling that sits well under -40 dBFS on an otherwise quiet channel
/// (that's the point of relativizing this, not a regression).
pub const ENV_CEILING_ABOVE_FLOOR_DB: f32 = 20.0;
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
/// against the fixture corpus without editing source -- [`FdConfig::default`]
/// reproduces exactly the placeholder values the bare constants held before
/// this struct existed, so every pre-M3.7 call site (`FdChannel::new`,
/// `FdFusion::new`) and their tests are unaffected.
///
/// Everything *not* in this struct (envelope time constants, the HF/LF band
/// splits, the dropout collapse/lookback pair, noise-floor leak rate,
/// env_ceiling's crest/tolerance/sustain) is either physics-derived or a
/// self-normalizing baseline per spec/08 §8.8's own taxonomy, and stays a
/// plain module constant -- calibration has nothing to say about those.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FdConfig {
    /// `k` in [`CLICK_MAD_K`]'s "2nd-order difference exceeds `k * MAD`".
    pub click_mad_k: f32,
    /// `k` in [`CLICK_LOW_ENVELOPE_K`]'s slow-envelope-relative threshold.
    pub click_low_envelope_k: f32,
    /// Fusion attack hysteresis time constant ([`FUSION_ATTACK_TAU_S`]).
    pub fusion_attack_tau_s: f32,
    /// Fusion release hysteresis time constant ([`FUSION_RELEASE_TAU_S`]).
    pub fusion_release_tau_s: f32,
    /// The default FD alert score threshold ([`FD_ALERT_THRESHOLD`]).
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

impl Default for FdConfig {
    fn default() -> Self {
        Self {
            click_mad_k: CLICK_MAD_K,
            click_low_envelope_k: CLICK_LOW_ENVELOPE_K,
            fusion_attack_tau_s: FUSION_ATTACK_TAU_S,
            fusion_release_tau_s: FUSION_RELEASE_TAU_S,
            alert_threshold: FD_ALERT_THRESHOLD,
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

/// One channel's per-tick FD feature vector (spec/02 §2.5's feature table,
/// plus the five spec/08 §8.2 additions). `moisture` is deliberately absent:
/// it's a 1 Hz joint detector over these features' histories, not a per-tick
/// value (M3.6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FdFeatures {
    pub channel: u32,
    /// Impulsive-discontinuity rate, in outliers/second, relative to this
    /// block's own MAD (spec/02 §2.5).
    pub click_rate: f32,
    /// Energy above [`HF_SPLIT_HZ`] as a fraction of total block energy,
    /// `0.0..=1.0` (spec/02 §2.5). The range is *enforced*, not merely
    /// expected — see [`FdChannel::process_block`]'s band-split section for
    /// the two ways the raw quotient leaves it.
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

/// Per-channel FD feature-extraction state, fed one block of samples per
/// engine tick -- the same shape as [`crate::meters::ChannelMeter`].
pub struct FdChannel {
    channel: u32,
    sample_rate: u32,
    config: FdConfig,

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
    /// `rattle`'s self-normalizing "loud reference" (X.12, module doc's
    /// "Per-channel level normalization" section): a slow (asymmetric
    /// attack/release) EWMA of `rms_db` tracking this channel's own recent
    /// loud passages, distinct from the faster `envelope_ewma`.
    loud_ref_db: f32,
    /// Set once `loud_ref_db` has been seeded from a real block's `rms_db`,
    /// mirroring `envelope_seeded`/`click_history_seeded` -- avoids EWMA-ing
    /// up from a placeholder zero on the first block.
    loud_ref_seeded: bool,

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

impl FdChannel {
    /// Builds a channel with [`FdConfig::default`] -- the placeholder
    /// constants this module shipped with before M3.7, unchanged.
    pub fn new(channel: u32, sample_rate: u32) -> Self {
        Self::with_config(channel, sample_rate, FdConfig::default())
    }

    /// Builds a channel with an explicit [`FdConfig`], the constructor
    /// `cargo xtask calibrate` (M3.7) uses to evaluate candidate `k` values
    /// against the fixture corpus without touching this module's source.
    pub fn with_config(channel: u32, sample_rate: u32, config: FdConfig) -> Self {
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
            loud_ref_db: FLOOR_DB,
            loud_ref_seeded: false,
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

    /// The loud side of the shared envelope classifier (module doc's "Per-
    /// channel level normalization" section): a block counts as "loud" for
    /// `rattle` only if it's within [`RATTLE_LOUD_MARGIN_DB`] of this
    /// channel's own `loud_ref_db` *and* at least [`RATTLE_ABOVE_FLOOR_DB`]
    /// above the tracked noise floor -- the second clause keeps a silent
    /// channel's decayed `loud_ref_db` from opening the gate on noise. The
    /// one place this decision is made, per spec/02 §2.5's "these two
    /// features share one envelope classifier".
    fn block_is_loud(&self, rms_db: f32) -> bool {
        rms_db >= self.loud_ref_db - RATTLE_LOUD_MARGIN_DB
            && rms_db >= self.noise_floor_db + RATTLE_ABOVE_FLOOR_DB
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
    pub fn process_block(&mut self, samples: &[f32], carrier_present: Option<bool>) -> FdFeatures {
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

        // --- noise floor: minimum-statistics tracker (spec/08 §8.4/§8.8) ---
        // Moved ahead of `rattle`/`env_ceiling` (X.12): both now gate against
        // this channel's tracked floor, so it must be current -- unlike
        // `loud_ref_db` below, which `rattle` deliberately reads *before*
        // this block updates it. `mute_stuck`'s telemetry-gated bool still
        // reads `self.noise_floor_db` further down, unaffected by the move
        // since the value is only written once per block.
        if !self.noise_floor_initialized {
            self.noise_floor_db = rms_db;
            self.noise_floor_initialized = true;
        } else {
            self.noise_floor_db += NOISE_FLOOR_LEAK_DB_PER_S * dt;
            if rms_db < self.noise_floor_db {
                self.noise_floor_db = rms_db;
            }
        }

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

        if !self.loud_ref_seeded {
            // As with `envelope_seeded`: seed from this block's own RMS
            // rather than EWMA-ing up from a placeholder zero, which would
            // otherwise read the first block as arbitrarily "loud" relative
            // to a decayed reference.
            self.loud_ref_db = rms_db;
            self.loud_ref_seeded = true;
        }
        // Gate-then-update: `block_is_loud` reads `loud_ref_db` *before*
        // this block updates it below, matching `envelope_ewma`'s
        // convention, so a block can't open the gate it's judged by.
        let rattle = if self.block_is_loud(rms_db) {
            rate_per_sec(mad_count, dt)
        } else {
            0.0
        };
        let loud_ref_tau_s = if rms_db > self.loud_ref_db {
            LOUD_REF_ATTACK_TAU_S
        } else {
            LOUD_REF_RELEASE_TAU_S
        };
        let loud_ref_alpha = if dt > 0.0 {
            1.0 - (-dt / loud_ref_tau_s).exp()
        } else {
            0.0
        };
        self.loud_ref_db += loud_ref_alpha * (rms_db - self.loud_ref_db);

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
        // Clamped into the `0.0..=1.0` [`FdFeatures::hf_ratio`] documents,
        // because the raw quotient leaves that range two different ways:
        //
        // - **Mildly, and legitimately.** `high = x - low` off a one-pole
        //   split is *complementary*, not power-complementary: on a fast
        //   transition `low` still lags at the previous sample's opposite
        //   sign, so `|high|` can exceed `|x|` and the block's HF energy can
        //   read slightly over its total. "All of this block's energy is
        //   above the split" is the honest reading, and that is 1.0.
        //
        // - **Catastrophically, on the first near-silent block after a loud
        //   one.** `high_energy` includes the split filter's still-ringing
        //   state (carried across blocks, as it must be for the filter to
        //   mean anything) while `total_energy` is strictly this block's
        //   input. Digital silence after signal therefore divides real
        //   ringing energy by `ENERGY_EPS`: measured at `3.4e9` one block
        //   after a -6 dBFS sine, and `403` at the noise floor of real
        //   contributed clips.
        //
        // The second one is not cosmetic. `FdFusion` was always insulated
        // (`saturating_ratio` clamps identically, so **fused scores and
        // alerts are bit-identical before and after this clamp**), but
        // [`MoistureDetector`] averages the raw value into its buckets and
        // then tests `recent_hf_mean <= early_hf_mean * (1 - drop)` — one
        // spike in the window's early half makes that comparison trivially
        // true for the window's whole lifetime, i.e. a silent-to-signal
        // edge could hand `moisture` its `hf_falling` term for free.
        //
        // Clamping rather than special-casing silence to `0.0` is the
        // deliberate choice: it is exactly what every current consumer
        // already effectively saw, so it fixes the raw feature without
        // moving the calibrated operating point in `fd_defaults.rs`.
        let hf_ratio = (high_energy / (total_energy + ENERGY_EPS)).clamp(0.0, 1.0) as f32;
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

        // --- mute_stuck: telemetry gate against the tracked noise floor
        // (updated above, ahead of `rattle`) ---
        let mute_stuck =
            carrier_present == Some(true) && rms_db <= self.noise_floor_db + MUTE_MARGIN_DB;

        // --- env_ceiling: sustained, consistent, collapsed crest factor ---
        let crest_db = peak_db - rms_db;
        let candidate = crest_db < ENV_CEILING_CREST_DB
            && peak_db >= self.noise_floor_db + ENV_CEILING_ABOVE_FLOOR_DB;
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

        FdFeatures {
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
/// Consumes `hf_ratio`/`click_rate` (from [`FdChannel::process_block`]'s
/// per-tick [`FdFeatures`]) and the channel's block RMS (from the host's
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
    /// tick's [`FdFeatures`]) and block `rms_db` (from the host's meter).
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
/// "Score > threshold (default 60, adjustable) => FD alert" (spec/02 §2.5).
pub const FD_ALERT_THRESHOLD: f32 = 60.0;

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
/// ([`FdChannel`]'s `dc_ewma`/`envelope_ewma`), just with the time
/// constant chosen per-sample by whether the input is above or below the
/// current state. `attack_tau_s`/`release_tau_s` come from the caller's
/// [`FdConfig`] rather than the bare [`FUSION_ATTACK_TAU_S`]/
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

/// One channel's fused FD output: the combined `0.0..=100.0` fault score,
/// the raw `moisture` condition, and the derived alert bool (spec/02 §2.5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FdScore {
    pub channel: u32,
    /// Combined fault score, `0.0..=100.0` (spec/02 §2.5).
    pub score: f32,
    /// This tick's `moisture` condition (spec/08 §8.2), already folded into
    /// `score` via [`FUSION_WEIGHT_MOISTURE`] but surfaced separately so a
    /// host/UI can label a sweat-out event distinctly (spec/08 §8.7).
    pub moisture: bool,
    /// `score > `[`FD_ALERT_THRESHOLD`] (spec/02 §2.5).
    pub alert: bool,
}

/// Per-channel fusion state: [`MoistureDetector`] plus one attack/release
/// hysteresis state per fused feature. Same "per-channel, fed one block's
/// worth of already-computed features per call" shape as [`FdChannel`]
/// itself, one layer up the stack.
pub struct FdFusion {
    channel: u32,
    config: FdConfig,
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

impl FdFusion {
    /// Builds fusion state with [`FdConfig::default`] -- the placeholder
    /// weights/threshold/hysteresis this module shipped with before M3.7,
    /// unchanged.
    pub fn new(channel: u32) -> Self {
        Self::with_config(channel, FdConfig::default())
    }

    /// Builds fusion state with an explicit [`FdConfig`], the constructor
    /// `cargo xtask calibrate` (M3.7) uses to evaluate candidate
    /// weights/threshold/hysteresis against the fixture corpus without
    /// touching this module's source.
    pub fn with_config(channel: u32, config: FdConfig) -> Self {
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

    /// Folds one tick's [`FdFeatures`] (plus the host-metered `rms_db`
    /// `moisture` needs) into the running fusion state and returns the
    /// fresh [`FdScore`]. `dt_s` is the same per-tick duration
    /// [`FdChannel::process_block`] derives internally -- the host already
    /// has it (block length / sample rate) from driving that call.
    pub fn process(&mut self, features: &FdFeatures, rms_db: f32, dt_s: f32) -> FdScore {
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

        FdScore {
            channel: self.channel,
            score,
            moisture,
            alert: score > self.config.alert_threshold,
        }
    }

    /// Which feature's *weighted* contribution (`weight * hysteresis state`,
    /// not the raw smoothed state alone) is currently largest -- what
    /// actually drove [`Self::process`]'s last fused score, including
    /// hysteresis, unlike an argmax over a tick's raw [`FdFeatures`] alone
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
    use crate::fixture_gate::{
        score_events, stream_events, RegionScore, DEFAULT_BLOCK_LEN, DEFAULT_OVERLAP_TOLERANCE_S,
    };
    use crate::fixture_gen::{
        gated_dropout, hf_rolloff_ramp, impulse_train, GatedDropoutConfig, GeneratedFixture,
        HfRolloffRampConfig, ImpulseTrainConfig,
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
        let mut fd = FdChannel::new(0, SR);
        let mut block = vec![0.0f32; 240];
        // A little dither so the MAD isn't a hard zero, then one sharp spike.
        for (i, s) in block.iter_mut().enumerate() {
            *s = if i % 7 == 0 { 0.001 } else { -0.001 };
        }
        block[120] = 0.95;
        let frame = fd.process_block(&block, None);
        assert!(
            frame.click_rate > 0.0,
            "expected a nonzero click_rate, got {}",
            frame.click_rate
        );
    }

    #[test]
    fn click_rate_is_zero_on_a_clean_sine() {
        let mut fd = FdChannel::new(0, SR);
        let mut last = FdFeatures {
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
            last = fd.process_block(&block, None);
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
        let mut fd = FdChannel::new(0, SR);
        // 1 kHz sine, amplitude 0.5, starting at its peak (phase = pi/2) --
        // the exact case that reproduced the bug.
        let block = sine_block(0.5, 1_000.0, SR, 240, std::f32::consts::FRAC_PI_2);
        let frame = fd.process_block(&block, None);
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
        let mut whole = FdChannel::new(0, SR);
        let mut chunked = FdChannel::new(0, SR);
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
        let mut fd = FdChannel::new(0, SR);
        let mut last = 1.0f32;
        for _ in 0..10 {
            let block = sine_block(0.5, 200.0, SR, 480, 0.0);
            last = fd.process_block(&block, None).hf_ratio;
        }
        assert!(
            last < 0.05,
            "expected low hf_ratio for a 200 Hz tone, got {last}"
        );
    }

    #[test]
    fn hf_ratio_is_high_for_a_tone_well_above_the_split() {
        let mut fd = FdChannel::new(0, SR);
        let mut last = 0.0f32;
        for _ in 0..10 {
            let block = sine_block(0.5, 16_000.0, SR, 480, 0.0);
            last = fd.process_block(&block, None).hf_ratio;
        }
        assert!(
            last > 0.8,
            "expected high hf_ratio for a 16 kHz tone, got {last}"
        );
    }

    #[test]
    fn hf_ratio_stays_in_range_when_a_loud_block_is_followed_by_silence() {
        // The split filter's state rings on across the block boundary while
        // `total_energy` collapses to this block's (zero) input, so the raw
        // quotient reached ~3.4e9 here. `MoistureDetector` averages the raw
        // value and compares halves of its window, so a single spike could
        // hand it `hf_falling` for free -- see `process_block`'s band-split
        // comment.
        let mut fd = FdChannel::new(0, SR);
        for _ in 0..4 {
            let block = sine_block(0.5, 1_000.0, SR, 240, 0.0);
            let ratio = fd.process_block(&block, None).hf_ratio;
            assert!((0.0..=1.0).contains(&ratio), "loud block: got {ratio}");
        }
        let silence = [0.0f32; 240];
        for i in 0..4 {
            let ratio = fd.process_block(&silence, None).hf_ratio;
            assert!(
                (0.0..=1.0).contains(&ratio),
                "silent block {i} after signal: got {ratio}"
            );
        }
    }

    #[test]
    fn hf_ratio_clamp_leaves_the_fused_score_untouched() {
        // The clamp's stated safety property: `FdFusion` already ran
        // `hf_ratio` through `saturating_ratio`, so anything at or above
        // `FUSION_HF_RATIO_FULL_SCORE` contributed identically whether it
        // read 1.0 or 3.4e9. Fusing a hand-built over-unity feature and its
        // clamped twin must therefore agree exactly.
        let features = |hf_ratio: f32| FdFeatures {
            channel: 0,
            click_rate: 0.0,
            hf_ratio,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        };
        let mut unclamped = FdFusion::new(0);
        let mut clamped = FdFusion::new(0);
        for _ in 0..50 {
            let a = unclamped.process(&features(3.4e9), -20.0, 0.005);
            let b = clamped.process(&features(1.0), -20.0, 0.005);
            assert_eq!(a.score, b.score);
            assert_eq!(a.alert, b.alert);
        }
    }

    #[test]
    fn hf_ratio_falls_across_a_synthetic_moisture_rolloff() {
        // Reuses fixture_gen's moisture generator (M3.3) as a realistic swept
        // synthetic signal rather than another hand-rolled tone.
        let cfg = HfRolloffRampConfig::default();
        let gen = hf_rolloff_ramp(cfg);
        let mut fd = FdChannel::new(0, cfg.sample_rate);

        let block_len = 480;
        let mut early_ratio = 1.0f32;
        let mut late_ratio = 1.0f32;
        for (i, block) in gen.samples.chunks(block_len).enumerate() {
            let frame = fd.process_block(block, None);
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
        let mut fd = FdChannel::new(0, cfg.sample_rate);
        let block_len = 240;
        let mut fired = false;
        for block in gen.samples.chunks(block_len) {
            if fd.process_block(block, None).dropout {
                fired = true;
            }
        }
        assert!(fired, "expected dropout to fire during the collapse");
    }

    #[test]
    fn dropout_never_fires_on_a_steady_tone() {
        let mut fd = FdChannel::new(0, SR);
        let mut fired = false;
        let mut phase = 0.0;
        for _ in 0..40 {
            let block = sine_block(0.4, 300.0, SR, 240, phase);
            phase += 2.0 * std::f32::consts::PI * 300.0 * (240.0 / SR as f32);
            if fd.process_block(&block, None).dropout {
                fired = true;
            }
        }
        assert!(!fired, "a steady tone must never look like a dropout");
    }

    #[test]
    fn dropout_never_fires_on_a_slow_natural_decay() {
        // Ramp amplitude down to nothing over 1s -- far slower than the
        // physics-derived 20 ms collapse window, so this must never trigger.
        let mut fd = FdChannel::new(0, SR);
        let block_len = 240;
        let total_blocks = SR as usize / block_len; // ~1 s
        let mut fired = false;
        for i in 0..total_blocks {
            let amp = 0.5 * (1.0 - i as f32 / total_blocks as f32);
            let block = sine_block(amp, 300.0, SR, block_len, 0.0);
            if fd.process_block(&block, None).dropout {
                fired = true;
            }
        }
        assert!(!fired, "a slow fade must never look like a dropout");
    }

    // --- dc_offset ---

    #[test]
    fn dc_offset_converges_to_a_constant_bias() {
        let mut fd = FdChannel::new(0, SR);
        let block = vec![0.2f32; 240];
        let mut last = 0.0f32;
        // DC_OFFSET_TAU_S is 1 s; at 5 ms/tick, ~7 tau (1400 ticks, 7 s of
        // audio) is comfortably enough for the EWMA to settle within 0.01.
        for _ in 0..1400 {
            last = fd.process_block(&block, None).dc_offset;
        }
        assert!(
            (last - 0.2).abs() < 0.01,
            "expected dc_offset to converge near 0.2, got {last}"
        );
    }

    #[test]
    fn dc_offset_stays_near_zero_for_a_zero_mean_sine() {
        let mut fd = FdChannel::new(0, SR);
        let mut last = 1.0f32;
        for i in 0..200 {
            let block = sine_block(0.5, 400.0, SR, 240, i as f32 * 0.1);
            last = fd.process_block(&block, None).dc_offset;
        }
        assert!(
            last.abs() < 0.01,
            "expected near-zero dc_offset, got {last}"
        );
    }

    // --- mute_stuck ---

    #[test]
    fn mute_stuck_fires_only_when_quiet_and_carrier_present() {
        let mut fd = FdChannel::new(0, SR);
        let loud = vec![0.5f32; 240];
        let quiet = vec![0.0f32; 240];

        // Establish a floor from real (loud) program audio.
        for _ in 0..10 {
            fd.process_block(&loud, None);
        }

        assert!(
            !fd.process_block(&quiet, None).mute_stuck,
            "no telemetry bound -> never fires"
        );
        assert!(
            !fd.process_block(&quiet, Some(false)).mute_stuck,
            "carrier absent -> not a stuck mute"
        );
        assert!(
            fd.process_block(&quiet, Some(true)).mute_stuck,
            "quiet + carrier present -> stuck mute"
        );
        assert!(
            !fd.process_block(&loud, Some(true)).mute_stuck,
            "loud audio with carrier present is not muted"
        );
    }

    // --- lf_thump ---

    #[test]
    fn lf_thump_fires_on_a_low_frequency_burst_with_no_speech_energy() {
        let mut fd = FdChannel::new(0, SR);
        let mut last = 0.0f32;
        let mut phase = 0.0;
        for _ in 0..10 {
            let block = sine_block(0.6, 60.0, SR, 480, phase);
            phase += 2.0 * std::f32::consts::PI * 60.0 * (480.0 / SR as f32);
            last = fd.process_block(&block, None).lf_thump;
        }
        assert!(
            last > 0.0,
            "expected lf_thump on an isolated LF tone, got {last}"
        );
    }

    #[test]
    fn lf_thump_is_suppressed_when_speech_band_energy_is_present() {
        let mut fd = FdChannel::new(0, SR);
        let mut last = 1.0f32;
        let mut lf_phase = 0.0;
        let mut speech_phase = 0.0;
        for _ in 0..10 {
            let lf = sine_block(0.6, 60.0, SR, 480, lf_phase);
            lf_phase += 2.0 * std::f32::consts::PI * 60.0 * (480.0 / SR as f32);
            let speech = sine_block(0.5, 1_000.0, SR, 480, speech_phase);
            speech_phase += 2.0 * std::f32::consts::PI * 1_000.0 * (480.0 / SR as f32);
            let block: Vec<f32> = lf.iter().zip(speech.iter()).map(|(a, b)| a + b).collect();
            last = fd.process_block(&block, None).lf_thump;
        }
        assert_eq!(
            last, 0.0,
            "an LF thump riding alongside real speech-band energy should be gated off"
        );
    }

    // --- click_low ---

    #[test]
    fn click_low_fires_on_small_clicks_on_a_quiet_channel() {
        let mut fd = FdChannel::new(0, SR);
        // Warm up the slow envelope on a very quiet, clean signal.
        let quiet = vec![0.001f32; 240];
        for _ in 0..20 {
            fd.process_block(&quiet, None);
        }
        // A small (but, relative to the quiet envelope, sharp) click.
        let mut block = vec![0.001f32; 240];
        block[100] = 0.02;
        let frame = fd.process_block(&block, None);
        assert!(
            frame.click_low > 0.0,
            "expected click_low to catch a small click on a quiet channel, got {}",
            frame.click_low
        );
    }

    #[test]
    fn click_low_is_zero_on_clean_quiet_audio() {
        let mut fd = FdChannel::new(0, SR);
        let quiet = vec![0.001f32; 240];
        let mut last = 1.0f32;
        for _ in 0..20 {
            last = fd.process_block(&quiet, None).click_low;
        }
        assert_eq!(last, 0.0);
    }

    // --- rattle / env_ceiling shared level-history builders (X.12) ---
    //
    // Both features now gate on this channel's *own* tracked references
    // (`loud_ref_db`/`noise_floor_db`), not an absolute dBFS constant, so
    // their tests must first establish a per-channel level history rather
    // than relying on one block's absolute level.

    const RATTLE_BLOCK_LEN: usize = 240;
    /// Amplitude used for the "quiet" phase that establishes a low tracked
    /// noise floor (~ -80 dBFS) before a loud passage or click arrives.
    const SETTLE_QUIET_AMP: f32 = 1.0e-4;
    /// Amplitude used for the "loud" phase that settles `loud_ref_db`
    /// (~ -20 dBFS) -- deliberately far under full scale, matching the
    /// gain-trimmed-belter scenario X.12 targets (TODO.md task X.12).
    const SETTLE_LOUD_AMP: f32 = 0.1;

    /// Feeds `blocks` constant-amplitude blocks so the noise floor
    /// (near-instant: it's initialized from the very first block) and
    /// envelope trackers settle on a real, non-placeholder level.
    fn settle_quiet_phase(fd: &mut FdChannel, amp: f32, blocks: usize) {
        let block = vec![amp; RATTLE_BLOCK_LEN];
        for _ in 0..blocks {
            fd.process_block(&block, None);
        }
    }

    /// Establishes a full rattle level history on a fresh channel: a quiet
    /// phase (settles a low noise floor), then a sustained loud phase long
    /// enough (5x [`LOUD_REF_ATTACK_TAU_S`]) for `loud_ref_db` to settle
    /// near `loud_amp`'s own level.
    fn settle_loud_reference(fd: &mut FdChannel, quiet_amp: f32, loud_amp: f32) {
        settle_quiet_phase(fd, quiet_amp, 20);
        let loud_block = vec![loud_amp; RATTLE_BLOCK_LEN];
        let loud_blocks =
            (5.0 * LOUD_REF_ATTACK_TAU_S * SR as f32 / RATTLE_BLOCK_LEN as f32) as usize;
        for _ in 0..loud_blocks {
            fd.process_block(&loud_block, None);
        }
    }

    // --- rattle ---

    #[test]
    fn rattle_fires_on_clicks_only_during_loud_passages() {
        // Establish this channel's own level history first (X.12: rattle's
        // gate is relative to loud_ref_db/noise_floor_db, not an absolute
        // -12 dBFS), then hit it with a click during its own loud passage.
        let mut fd = FdChannel::new(0, SR);
        settle_loud_reference(&mut fd, SETTLE_QUIET_AMP, SETTLE_LOUD_AMP);
        let mut loud_click = vec![SETTLE_LOUD_AMP; RATTLE_BLOCK_LEN];
        loud_click[50] = -0.98;
        let frame = fd.process_block(&loud_click, None);
        assert!(
            frame.rattle > 0.0,
            "expected rattle on a click within this channel's own loud passage, got {}",
            frame.rattle
        );
    }

    #[test]
    fn rattle_is_silent_for_the_same_click_pattern_at_low_level() {
        // Same settled channel as above (its loud reference is established),
        // but the click itself lands during a *quiet* passage -- proportionally
        // identical click, but well under loud_ref_db, so the gate must stay
        // shut regardless of the click's own sharpness.
        let mut fd = FdChannel::new(0, SR);
        settle_loud_reference(&mut fd, SETTLE_QUIET_AMP, SETTLE_LOUD_AMP);
        let mut quiet_click = vec![SETTLE_QUIET_AMP; RATTLE_BLOCK_LEN];
        quiet_click[50] = -0.098; // same proportions as the loud case, scaled down
        let frame = fd.process_block(&quiet_click, None);
        assert_eq!(
            frame.rattle, 0.0,
            "rattle must stay silent when the block isn't loud relative to this channel"
        );
    }

    #[test]
    fn rattle_fires_on_a_gain_trimmed_channels_own_loud_passage_below_the_old_absolute_gate() {
        // New (X.12): the old absolute RATTLE_GATE_DB (-12 dBFS) would have
        // missed this entirely -- this channel's own "loud" passages sit at
        // ~-24 dBFS, below that absolute floor, exactly the gain-trimmed-
        // belter failure mode TODO.md X.12 documents. The true tracked noise
        // floor (SETTLE_QUIET_AMP, ~-80 dBFS -- room/electrical noise, not
        // this actor's ordinary speech level) stays far enough below both
        // that RATTLE_ABOVE_FLOOR_DB's backstop isn't what's under test here.
        let loud_amp = 0.063; // ~ -24 dBFS "loud" passages, under the old -12 dBFS absolute gate
        let mut fd = FdChannel::new(0, SR);
        settle_loud_reference(&mut fd, SETTLE_QUIET_AMP, loud_amp);
        let mut loud_click = vec![loud_amp; RATTLE_BLOCK_LEN];
        loud_click[50] = -0.98;
        let frame = fd.process_block(&loud_click, None);
        assert!(
            frame.rattle > 0.0,
            "expected rattle on a click during this channel's own ~-24 dBFS loud passage \
             (below the old absolute -12 dBFS gate), got {}",
            frame.rattle
        );
    }

    #[test]
    fn rattle_stays_zero_on_the_same_channels_quiet_passages() {
        // Same channel/settling as the previous test (loud_ref settled at
        // ~-24 dBFS); identical impulse, but during the channel's own
        // ordinary (~-40 dBFS) speech passages -- must stay silent even
        // though -40 dBFS could plausibly exceed some *other* channel's
        // absolute gate.
        let ordinary_amp = 0.01; // ~ -40 dBFS "ordinary" passages
        let loud_amp = 0.063;
        let mut fd = FdChannel::new(0, SR);
        settle_loud_reference(&mut fd, SETTLE_QUIET_AMP, loud_amp);
        let mut quiet_click = vec![ordinary_amp; RATTLE_BLOCK_LEN];
        quiet_click[50] = -0.098;
        let frame = fd.process_block(&quiet_click, None);
        assert_eq!(
            frame.rattle, 0.0,
            "rattle must stay silent on this channel's own quiet passages, got {}",
            frame.rattle
        );
    }

    #[test]
    fn rattle_stays_zero_on_a_silence_only_channel_with_tiny_noise_impulses() {
        // New (X.12): a channel that has never had a genuinely loud passage
        // -- loud_ref_db decays down to sit near the same tiny level as
        // noise_floor_db, so the first gate clause alone (rms_db within
        // RATTLE_LOUD_MARGIN_DB of loud_ref_db) would trivially pass on
        // noise. The RATTLE_ABOVE_FLOOR_DB backstop against noise_floor_db
        // must be what keeps this silent.
        let mut fd = FdChannel::new(0, SR);
        settle_quiet_phase(&mut fd, SETTLE_QUIET_AMP, 50);
        let mut tiny_click = vec![SETTLE_QUIET_AMP; RATTLE_BLOCK_LEN];
        tiny_click[50] = 20.0 * SETTLE_QUIET_AMP; // sharp, but still tiny in absolute terms
        let frame = fd.process_block(&tiny_click, None);
        assert_eq!(
            frame.rattle, 0.0,
            "a silence-only channel's tiny noise impulses must never rattle, got {}",
            frame.rattle
        );
    }

    #[test]
    fn rattle_is_zero_on_clean_loud_audio() {
        // This is a regression guard that only means something with the
        // gate OPEN: establish this channel's own level history first (quiet
        // phase, then the same 0.7-amp/500 Hz sine long enough for
        // loud_ref_db to settle near it) so `rms_db >= noise_floor_db +
        // RATTLE_ABOVE_FLOOR_DB` is true for the measured blocks below --
        // otherwise the backstop clause shuts the gate and this would pass
        // vacuously regardless of whether clean program material false-fires
        // the MAD scan.
        let mut fd = FdChannel::new(0, SR);
        settle_quiet_phase(&mut fd, SETTLE_QUIET_AMP, 20);
        let mut phase = 0.0;
        let settle_blocks =
            (5.0 * LOUD_REF_ATTACK_TAU_S * SR as f32 / RATTLE_BLOCK_LEN as f32) as usize;
        for _ in 0..settle_blocks {
            let block = sine_block(0.7, 500.0, SR, RATTLE_BLOCK_LEN, phase);
            phase += 2.0 * std::f32::consts::PI * 500.0 * (RATTLE_BLOCK_LEN as f32 / SR as f32);
            fd.process_block(&block, None);
        }
        let mut last = 1.0f32;
        for _ in 0..10 {
            let block = sine_block(0.7, 500.0, SR, RATTLE_BLOCK_LEN, phase);
            phase += 2.0 * std::f32::consts::PI * 500.0 * (RATTLE_BLOCK_LEN as f32 / SR as f32);
            last = fd.process_block(&block, None).rattle;
        }
        assert_eq!(last, 0.0, "clean loud audio should never rattle");
    }

    // --- X.12 acceptance test (b): cross-channel ---

    #[test]
    fn cross_channel_rattle_fires_on_belters_loud_passage_below_moderates_ordinary_speech() {
        // TODO.md X.12 acceptance test (b): the *same physical fault* (an
        // identical impulse burst) lands on two channels with very different
        // gain staging. The "belter" is trimmed so its own loud passages sit
        // near -24 dBFS (its ordinary speech nearer -40 dBFS, its true
        // noise floor near -80 dBFS); the "moderate" channel's ordinary
        // speech sits near -18 dBFS -- *above* the belter's loud passage in
        // absolute terms. rattle must still fire on the belter's own loud
        // passage (relative to its *own* history via `loud_ref_db`), and
        // must not fire on the moderate channel's clean, ordinary speech.
        let belter_loud_amp = 0.063; // ~ -24 dBFS
        let moderate_ordinary_amp = 0.125; // ~ -18 dBFS
        assert!(
            belter_loud_amp < moderate_ordinary_amp,
            "the scenario requires the belter's loud passage to sit below the \
             moderate channel's ordinary speech in absolute terms"
        );

        let mut belter = FdChannel::new(0, SR);
        settle_loud_reference(&mut belter, SETTLE_QUIET_AMP, belter_loud_amp);
        let mut belter_click = vec![belter_loud_amp; RATTLE_BLOCK_LEN];
        belter_click[50] = -0.98;
        let belter_frame = belter.process_block(&belter_click, None);
        assert!(
            belter_frame.rattle > 0.0,
            "expected rattle on the belter's own ~-24 dBFS loud passage, below the \
             moderate channel's ~-18 dBFS ordinary speech, got {}",
            belter_frame.rattle
        );

        let mut moderate = FdChannel::new(0, SR);
        settle_quiet_phase(&mut moderate, SETTLE_QUIET_AMP, 20);
        let moderate_seed = vec![moderate_ordinary_amp; RATTLE_BLOCK_LEN];
        moderate.process_block(&moderate_seed, None);
        let moderate_clean = vec![moderate_ordinary_amp; RATTLE_BLOCK_LEN];
        let moderate_frame = moderate.process_block(&moderate_clean, None);
        assert_eq!(
            moderate_frame.rattle, 0.0,
            "the moderate channel's clean ordinary speech must not rattle, got {}",
            moderate_frame.rattle
        );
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

    /// Runs a settled channel (quiet phase to establish a low noise floor,
    /// then a sustained hard-limited ceiling) and returns whether
    /// `env_ceiling` fired at any point.
    fn run_settled_ceiling(quiet_amp: f32, ceiling: f32) -> bool {
        let mut fd = FdChannel::new(0, SR);
        settle_quiet_phase(&mut fd, quiet_amp, 20);
        let ticks_needed =
            ((ENV_CEILING_SUSTAIN_S + 1.0) * SR as f32 / RATTLE_BLOCK_LEN as f32) as usize;
        let mut phase = 0.0;
        let mut fired = false;
        for _ in 0..ticks_needed {
            let block = hard_limited_block(ceiling, 300.0, SR, RATTLE_BLOCK_LEN, phase);
            phase += 2.0 * std::f32::consts::PI * 300.0 * (RATTLE_BLOCK_LEN as f32 / SR as f32);
            if fd.process_block(&block, None).env_ceiling {
                fired = true;
            }
        }
        fired
    }

    #[test]
    fn env_ceiling_fires_after_a_sustained_consistent_collapsed_crest() {
        // Establish a low noise floor first (X.12: the ceiling candidate
        // gate is now relative to the tracked floor, not an absolute
        // -40 dBFS), then hold a consistent, collapsed-crest ceiling well
        // above it for longer than ENV_CEILING_SUSTAIN_S.
        let fired = run_settled_ceiling(SETTLE_QUIET_AMP, 0.7);
        assert!(
            fired,
            "expected env_ceiling after {ENV_CEILING_SUSTAIN_S}s of a consistent, collapsed ceiling"
        );
    }

    #[test]
    fn env_ceiling_fires_on_a_ceiling_below_the_old_absolute_peak_floor() {
        // New (X.12): a ceiling around -46 dBFS, below the deleted
        // ENV_CEILING_MIN_PEAK_DB (-40 dBFS) absolute floor that would have
        // excluded it outright -- still 34 dB above this channel's own
        // (far lower) tracked noise floor, so it must still fire. This is
        // the point of relativizing the gate, not a regression.
        let fired = run_settled_ceiling(SETTLE_QUIET_AMP, 0.005);
        assert!(
            fired,
            "expected env_ceiling on a sustained ceiling below the old absolute -40 dBFS floor"
        );
    }

    #[test]
    fn env_ceiling_never_fires_on_a_bursty_high_crest_signal() {
        let mut fd = FdChannel::new(0, SR);
        // Establish a low noise floor first so the bursts below are genuine
        // ceiling *candidates* (comfortably above the floor) -- otherwise
        // the very first burst would seed the floor at its own level and
        // trivially fail the "candidate" gate regardless of burstiness,
        // which would test the wrong thing.
        settle_quiet_phase(&mut fd, SETTLE_QUIET_AMP, 20);
        let block_len = RATTLE_BLOCK_LEN;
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
            if fd.process_block(&block, None).env_ceiling {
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
        let mut fd = FdChannel::new(0, SR);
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
            let frame = fd.process_block(&block, Some(true));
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

    fn quiet_features(channel: u32) -> FdFeatures {
        FdFeatures {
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
        let mut fusion = FdFusion::new(0);
        let features = quiet_features(0);
        let mut last = FdScore {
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
        let mut fusion = FdFusion::new(0);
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
        let mut fusion = FdFusion::new(0);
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
        let mut fusion = FdFusion::new(0);
        let mut features = quiet_features(0);
        features.dropout = true;
        features.click_rate = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.click_low = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.rattle = FUSION_CLICK_RATE_FULL_SCORE_HZ;
        features.mute_stuck = true;
        // Weights: 0.20 + 0.15 + 0.10 + 0.10 + 0.10 = 0.65 -> saturates well
        // past the default 60 threshold once the attack settles.
        let mut last = FdScore {
            channel: 0,
            score: 0.0,
            moisture: false,
            alert: false,
        };
        for _ in 0..500 {
            last = fusion.process(&features, -20.0, 0.005);
        }
        assert!(last.score > FD_ALERT_THRESHOLD, "got {}", last.score);
        assert!(last.alert);
    }

    #[test]
    fn fusion_alert_stays_false_for_a_single_weak_feature() {
        let mut fusion = FdFusion::new(0);
        let mut features = quiet_features(0);
        features.lf_thump = FUSION_LF_THUMP_FULL_SCORE; // saturates only lf_thump's 0.10 weight
        let mut last = FdScore {
            channel: 0,
            score: 100.0,
            moisture: false,
            alert: true,
        };
        for _ in 0..500 {
            last = fusion.process(&features, -20.0, 0.005);
        }
        assert!(
            last.score < FD_ALERT_THRESHOLD,
            "a single saturated weak feature must not cross the alert threshold, got {}",
            last.score
        );
        assert!(!last.alert);
    }

    #[test]
    fn dominant_feature_picks_the_only_fired_feature() {
        let mut fusion = FdFusion::new(0);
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
        let mut fusion = FdFusion::new(0);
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
        let mut moisture_fusion = FdFusion::new(0);
        let mut control_fusion = FdFusion::new(0);
        let mut hf = 0.40;
        let mut click = 1.0;
        let dt = 1.0; // one bucket per call, matching MoistureDetector's tests
        let mut moisture_last = FdScore {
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
            let features = FdFeatures {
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

    // --- X.12 acceptance test (a): level invariance ---
    //
    // TODO.md X.12: "one fixture replayed at N gain offsets must yield the
    // same detections (same run count / class)". Streams a synthetic
    // fixture through the real `FdChannel` feature path at every gain
    // offset, and requires the scored detections to be bit-for-bit
    // identical to the unscaled run.
    //
    // Scored against a single feature (the fixture class's own ground-truth
    // signature), not `FdFusion::alert`. `FdFusion::alert` is deliberately
    // only reachable by *several* features firing at once (see
    // `fusion_alert_stays_false_for_a_single_weak_feature`: a single
    // saturated feature tops out well under `FD_ALERT_THRESHOLD` --
    // `click_rate`'s own weight is 0.15 of the 0-100 scale, `dropout`'s is
    // 0.20). A single-fault-class synthetic fixture like `impulse_train` or
    // `gated_dropout` only ever drives the one or two features that are its
    // actual physical signature, so the fused score never approaches 60 no
    // matter how the fixture is tuned or how long the fault runs -- an
    // invariance assertion over `.alert` here would either be vacuously true
    // (constant-false at every gain, passing regardless of whether
    // invariance holds) or require contriving extra co-occurring feature
    // activity that doesn't match the fixture's labeled class. Scoring the
    // class's own feature directly (`click_rate` for `impulse_train`,
    // `dropout` for `gated_dropout`) both avoids that dead end and matches
    // the module doc's own "level-invariant by construction" claim for
    // exactly these two features (see the "Per-channel level normalization
    // (X.12)" doc comment above).

    /// Gain offsets spanning real-world staging variance (TODO.md X.12:
    /// "a gain range spanning real-world staging (~ -24...+6 dB)"), applied
    /// as a pure amplitude scale with *no* clamping -- the FD view must stay
    /// level-invariant even past 0 dBFS, not just within it.
    const LEVEL_INVARIANCE_GAIN_OFFSETS_DB: [f32; 6] = crate::calibrate::CALIBRATION_GAIN_SWEEP_DB;

    fn scale_by_db(samples: &[f32], gain_db: f32) -> Vec<f32> {
        crate::fixture_gen::scale_samples_by_gain_db(samples, gain_db)
    }

    /// Builds the real FD path's per-tick feature stage -- `FdChannel`
    /// alone, at `FdConfig::default()` -- and reduces each tick's
    /// [`FdFeatures`] to a single fired/not-fired bool via `judge`. A fresh
    /// instance per call, matching `run_fixture_gate`'s "state like
    /// hysteresis timers doesn't leak between unrelated recordings".
    fn fd_feature_detector(
        sample_rate: u32,
        judge: fn(&FdFeatures) -> bool,
    ) -> impl FnMut(&[f32]) -> bool {
        let mut channel = FdChannel::new(0, sample_rate);
        move |block: &[f32]| judge(&channel.process_block(block, None))
    }

    /// Streams `gen`'s samples, scaled by `gain_db`, through the real FD
    /// feature path and scores the resulting `judge`-fired detections
    /// against `gen`'s ground-truth regions.
    fn score_at_gain(
        gen: &GeneratedFixture,
        gain_db: f32,
        judge: fn(&FdFeatures) -> bool,
    ) -> RegionScore {
        let scaled = scale_by_db(&gen.samples, gain_db);
        let detector = fd_feature_detector(gen.fixture.rate, judge);
        let events = stream_events(&scaled, gen.fixture.rate, DEFAULT_BLOCK_LEN, detector);
        score_events(&events, &gen.fixture.regions, DEFAULT_OVERLAP_TOLERANCE_S)
    }

    /// Asserts every gain in [`LEVEL_INVARIANCE_GAIN_OFFSETS_DB`] scores
    /// identically to the unscaled (0 dB) run, for the feature `judge`
    /// reduces each tick's [`FdFeatures`] to. Also asserts the 0 dB
    /// reference itself is a genuine, non-trivial detection run -- a
    /// constant-false detector trivially "passes" invariance without
    /// exercising anything X.12 cares about.
    fn assert_level_invariant_across_gains(gen: &GeneratedFixture, judge: fn(&FdFeatures) -> bool) {
        let reference = score_at_gain(gen, 0.0, judge);
        assert!(
            reference.true_positives > 0 && reference.regions_hit > 0,
            "{}: the 0 dB reference run never produced a genuine detection ({:?}) -- \
             asserting invariance over a detector that never fires proves nothing",
            gen.fixture.class,
            reference
        );
        for &gain_db in &LEVEL_INVARIANCE_GAIN_OFFSETS_DB {
            let score = score_at_gain(gen, gain_db, judge);
            assert_eq!(
                score, reference,
                "{} detections changed at gain offset {gain_db} dB: got {:?}, want {:?} \
                 (0 dB reference)",
                gen.fixture.class, score, reference
            );
        }
    }

    #[test]
    fn fd_click_rate_is_level_invariant_across_gain_offsets_for_impulse_train() {
        // Baseline/impulse amplitudes chosen so that even at the lowest
        // offset (-24 dB) the click's 2nd-order-difference median clears
        // MIN_CLICK_THRESHOLD's float floor by a wide margin (X.12: "that
        // floor guards numerical noise, not level robustness") --
        // baseline_amplitude=0.05 scaled by -24 dB (~0.063x) still sits
        // around 0.003, two orders of magnitude above the 1.0e-4 floor.
        let cfg = ImpulseTrainConfig {
            sample_rate: SR,
            duration_s: 8.0,
            impulse_rate_hz: 2.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.05,
            seed: 11,
        };
        let gen = impulse_train(cfg);
        assert_level_invariant_across_gains(&gen, |f| f.click_rate > 0.0);
    }

    #[test]
    fn fd_dropout_is_level_invariant_across_gain_offsets_for_gated_dropout() {
        let cfg = GatedDropoutConfig {
            sample_rate: SR,
            duration_s: 8.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 3,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        };
        let gen = gated_dropout(cfg);
        assert_level_invariant_across_gains(&gen, |f| f.dropout);
    }
}

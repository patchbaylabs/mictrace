//! Synthetic fixture generator (`cargo xtask fixture-gen`, spec/08-fault-detection.md
//! §8.9's third "programmatic consumption" tool).
//!
//! Produces labeled audio **entirely in memory** -- deterministic, seeded where
//! randomness is involved -- with ground-truth [`Region`]s computed from the same
//! parameters that shaped the audio, not eyeballed after the fact. Per spec:
//! "synthesizes labeled fixtures (impulse trains, gate-shaped dropouts, HF-rolloff
//! ramps, envelope pumping) at test time with exact ground truth; nothing synthetic
//! is stored in the repo, and per §8.5 nothing synthetic counts toward acceptance --
//! the gate and calibration always run against real recordings."
//!
//! Consequently this module does **no file I/O of its own** -- it hands back a
//! [`GeneratedFixture`] ([`Fixture`] + `Vec<f32>` samples) that callers can feed
//! straight into [`crate::fixture_gate::stream_events`] /
//! [`crate::fixture_gate::score_events`] for unit tests (M3.5's detector tests are
//! the intended long-term consumer), or, if a human wants to *listen* to what a
//! synthetic class sounds like, materialize with [`crate::replay`]'s WAV export
//! (`cargo xtask fixture-gen --preview <dir>` does exactly that, writing outside the
//! repo). Nothing here is ever written to `mictrace-fixtures` or the corpus cache.
//!
//! Four generators, matching the taxonomy rows and physics constants in
//! spec/08-fault-detection.md §8.1/§8.8:
//!
//! - [`impulse_train`] -- periodic sharp clicks over a quiet noise floor
//!   (`solder-intermittent`: "impulsive clicks + micro-dropouts").
//! - [`gated_dropout`] -- a fast (< 20 ms) > 30 dB envelope collapse, held, then
//!   recovered (`pilot-loss-squelch-mute`: "abrupt full mute" -- the `dropout`
//!   feature's physics-derived threshold, §8.8).
//! - [`hf_rolloff_ramp`] -- a one-pole low-pass sweeping its cutoff down over time
//!   (`moisture-sweat-out`: "gradual HF collapse").
//! - [`envelope_pumping`] -- an amplitude-modulated episode riding on otherwise
//!   steady program (`rf-compander-pumping`: "pumping/breathing").

use crate::fixture::{Fixture, Region, Source, SCHEMA_VER};

/// A synthesized fixture: the audio plus the ground-truth [`Fixture`] describing
/// it, ready to hand to [`crate::fixture_gate::stream_events`] / `score_events`
/// without ever touching disk.
#[derive(Debug, Clone)]
pub struct GeneratedFixture {
    pub fixture: Fixture,
    /// Mono samples, normalized to roughly `[-1.0, 1.0]`, at `fixture.rate`.
    pub samples: Vec<f32>,
}

/// Scales `samples` by `gain_db`, applied as a pure linear amplitude
/// multiplier with **no clamping** (TODO.md X.12 part 4, spec/08
/// §8.9 consumer #3's gain-augmentation axis): the single dB-to-linear
/// gain application shared by [`GeneratedFixture::with_gain_db`] (used by
/// this crate's level-invariance fixture tests) and `cargo xtask
/// calibrate`'s level-robustness sweep (`crate::calibrate`), which scales
/// already-loaded corpus fixtures the same way. No clamping: real
/// gain-staged audio can be pushed past 0 dBFS by a positive offset, and
/// both calibration and tests must be exercised against that too, not
/// silently clipped back down.
pub fn scale_samples_by_gain_db(samples: &[f32], gain_db: f32) -> Vec<f32> {
    let factor = 10f32.powf(gain_db / 20.0);
    samples.iter().map(|&s| s * factor).collect()
}

impl GeneratedFixture {
    /// Returns a copy of this fixture with every sample scaled by `gain_db`
    /// via [`scale_samples_by_gain_db`] -- regions and every other label are
    /// unchanged, only level moves.
    pub fn with_gain_db(&self, gain_db: f32) -> GeneratedFixture {
        GeneratedFixture {
            fixture: self.fixture.clone(),
            samples: scale_samples_by_gain_db(&self.samples, gain_db),
        }
    }
}

// --- deterministic PRNG (splitmix64) -- avoids pulling in a `rand` dependency
// for a handful of noise floors, matching AGENTS.md's dependency-light rule for
// this crate. Not cryptographic, not RT (this module never runs on the tick
// path) -- just "same seed, same fixture, forever". ---

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Avoid the degenerate seed=0 fixed point.
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform-ish `f32` in `[-1.0, 1.0)`.
    fn next_f32_bipolar(&mut self) -> f32 {
        let bits = (self.next_u64() >> 40) as u32; // top 24 bits
        (bits as f32 / 8_388_608.0) - 1.0
    }
}

fn synthetic_fixture(class: &str, note: &str, rate: u32, regions: Vec<Region>) -> Fixture {
    Fixture {
        schema_ver: SCHEMA_VER,
        class: class.to_string(),
        regions,
        telemetry: Vec::new(),
        mic: "synthetic".to_string(),
        method: format!("cargo xtask fixture-gen: {note}"),
        chain: "synthetic (spec/08-fault-detection.md §8.9's augmentation generator)".to_string(),
        rate,
        source: Source::Bench,
        license: "N/A -- synthetic, never distributed or stored in the corpus".to_string(),
    }
}

// --- impulse_train ---

/// Configuration for [`impulse_train`].
#[derive(Debug, Clone, Copy)]
pub struct ImpulseTrainConfig {
    pub sample_rate: u32,
    pub duration_s: f64,
    /// Impulses per second.
    pub impulse_rate_hz: f64,
    /// Peak amplitude of each impulse (roughly full-scale for a sharp click).
    pub impulse_amplitude: f32,
    /// Amplitude of the quiet noise floor between impulses.
    pub baseline_amplitude: f32,
    pub seed: u64,
}

impl Default for ImpulseTrainConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            duration_s: 10.0,
            impulse_rate_hz: 2.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.05,
            seed: 1,
        }
    }
}

/// A quiet noise floor punctuated by periodic single-sample impulses -- the
/// `solder-intermittent` signature (spec/08 §8.1: "impulsive clicks + micro-
/// dropouts"), and the shape `click_rate`'s MAD-relative outlier test (§8.8) is
/// meant to catch: each impulse is an outlier against the block's own quiet
/// statistics regardless of the absolute level chosen.
///
/// Ground truth: one region per impulse, a 1 ms pad either side of the exact
/// sample it landed on.
pub fn impulse_train(cfg: ImpulseTrainConfig) -> GeneratedFixture {
    let sample_rate = cfg.sample_rate.max(1);
    let duration_s = cfg.duration_s.max(0.0);
    let total = ((duration_s * f64::from(sample_rate)).round() as usize).max(1);
    let mut rng = Rng::new(cfg.seed);

    let mut samples = vec![0.0f32; total];
    for s in &mut samples {
        *s = rng.next_f32_bipolar() * cfg.baseline_amplitude;
    }

    let period_samples = f64::from(sample_rate) / cfg.impulse_rate_hz.max(0.001);
    const REGION_PAD_S: f64 = 0.001;
    let mut regions = Vec::new();
    let mut i = 0usize;
    loop {
        let idx = (i as f64 * period_samples).round() as usize;
        if idx >= total {
            break;
        }
        let sign = if rng.next_u64().is_multiple_of(2) {
            1.0
        } else {
            -1.0
        };
        samples[idx] = cfg.impulse_amplitude * sign;
        let t_s = idx as f64 / f64::from(sample_rate);
        regions.push(Region {
            start_s: (t_s - REGION_PAD_S).max(0.0),
            end_s: (t_s + REGION_PAD_S).min(duration_s),
        });
        i += 1;
    }

    let fixture = synthetic_fixture(
        "solder-intermittent",
        &format!(
            "impulse_train: {:.2}/s impulses at {:.2} amplitude over a {:.2}-amplitude \
             noise floor (seed {})",
            cfg.impulse_rate_hz, cfg.impulse_amplitude, cfg.baseline_amplitude, cfg.seed
        ),
        sample_rate,
        regions,
    );
    GeneratedFixture { fixture, samples }
}

// --- gated_dropout ---

/// Configuration for [`gated_dropout`].
#[derive(Debug, Clone, Copy)]
pub struct GatedDropoutConfig {
    pub sample_rate: u32,
    pub duration_s: f64,
    /// Peak amplitude of the steady program tone.
    pub program_amplitude: f32,
    pub tone_hz: f64,
    pub num_dropouts: u32,
    /// How long each dropout holds at the floor.
    pub dropout_duration_s: f64,
    /// Ramp time on each edge of the collapse/recovery. Spec/08 §8.8's
    /// `dropout` feature is defined as "a > 30 dB envelope collapse inside
    /// 20 ms" -- keep this at or under 0.02 to stay inside that physics
    /// envelope.
    pub collapse_time_s: f64,
}

impl Default for GatedDropoutConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            duration_s: 10.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 3,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        }
    }
}

/// -40 dB floor gain during a dropout's hold -- comfortably past the > 30 dB
/// physics threshold (spec/08 §8.8) so the collapse is unambiguous.
const DROPOUT_FLOOR_GAIN: f32 = 0.01;

/// A steady tone with `num_dropouts` fast, deep gate-shaped collapses cut into
/// it: full amplitude -> ramp down to the floor within `collapse_time_s` ->
/// held at the floor for `dropout_duration_s` -> ramp back up within
/// `collapse_time_s`. Models the `dropout` physics-derived constant (spec/08
/// §8.8: "only electrical interruption is that fast") -- evenly spaced with
/// generous clean lead-in/lead-out/gaps around each, per §8.9's fixture
/// recording convention.
///
/// Ground truth: one region per dropout, spanning the full collapse-hold-
/// recovery window (not just the held floor) -- a detector firing anywhere in
/// that window is legitimately catching the fault in progress.
pub fn gated_dropout(cfg: GatedDropoutConfig) -> GeneratedFixture {
    let sample_rate = cfg.sample_rate.max(1);
    let duration_s = cfg.duration_s.max(0.0);
    let total = ((duration_s * f64::from(sample_rate)).round() as usize).max(1);
    let sr = f64::from(sample_rate);

    let omega = 2.0 * std::f64::consts::PI * cfg.tone_hz / sr;
    let mut samples = vec![0.0f32; total];
    for (n, s) in samples.iter_mut().enumerate() {
        *s = (omega * n as f64).sin() as f32 * cfg.program_amplitude;
    }

    let num = cfg.num_dropouts.max(1);
    let collapse_time_s = cfg.collapse_time_s.max(0.0);
    let spacing_s = duration_s / f64::from(num + 1);
    let mut regions = Vec::with_capacity(num as usize);

    for i in 0..num {
        let center_s = spacing_s * f64::from(i + 1);
        let gap_start_s = (center_s - cfg.dropout_duration_s / 2.0).max(0.0);
        let gap_end_s = (gap_start_s + cfg.dropout_duration_s).min(duration_s);
        let ramp_down_start_s = (gap_start_s - collapse_time_s).max(0.0);
        let ramp_up_end_s = (gap_end_s + collapse_time_s).min(duration_s);

        apply_envelope_gate(
            &mut samples,
            sample_rate,
            ramp_down_start_s,
            gap_start_s,
            gap_end_s,
            ramp_up_end_s,
        );

        regions.push(Region {
            start_s: ramp_down_start_s,
            end_s: ramp_up_end_s,
        });
    }

    let fixture = synthetic_fixture(
        "pilot-loss-squelch-mute",
        &format!(
            "gated_dropout: {} collapses of {:.0} ms each, {:.0} ms collapse/recovery \
             ramps, {:.0} dB floor",
            num,
            cfg.dropout_duration_s * 1000.0,
            collapse_time_s * 1000.0,
            20.0 * f64::from(DROPOUT_FLOOR_GAIN).log10()
        ),
        sample_rate,
        regions,
    );
    GeneratedFixture { fixture, samples }
}

/// Multiplies `samples` by a trapezoidal gain envelope: 1.0 outside
/// `[ramp_down_start_s, ramp_up_end_s)`, linearly ramping from 1.0 to
/// [`DROPOUT_FLOOR_GAIN`] over `[ramp_down_start_s, gap_start_s)`, held at the
/// floor over `[gap_start_s, gap_end_s)`, and ramping back over
/// `[gap_end_s, ramp_up_end_s)`.
fn apply_envelope_gate(
    samples: &mut [f32],
    sample_rate: u32,
    ramp_down_start_s: f64,
    gap_start_s: f64,
    gap_end_s: f64,
    ramp_up_end_s: f64,
) {
    let sr = f64::from(sample_rate);
    let to_idx = |t_s: f64| -> usize { ((t_s * sr).round().max(0.0) as usize).min(samples.len()) };
    let rd = to_idx(ramp_down_start_s);
    let gs = to_idx(gap_start_s);
    let ge = to_idx(gap_end_s);
    let ru = to_idx(ramp_up_end_s);

    for (n, s) in samples.iter_mut().enumerate().take(gs).skip(rd) {
        let t = if gs > rd {
            (n - rd) as f32 / (gs - rd) as f32
        } else {
            1.0
        };
        *s *= 1.0 - t * (1.0 - DROPOUT_FLOOR_GAIN);
    }
    for s in samples.iter_mut().take(ge).skip(gs) {
        *s *= DROPOUT_FLOOR_GAIN;
    }
    for (n, s) in samples.iter_mut().enumerate().take(ru).skip(ge) {
        let t = if ru > ge {
            (n - ge) as f32 / (ru - ge) as f32
        } else {
            1.0
        };
        *s *= DROPOUT_FLOOR_GAIN + t * (1.0 - DROPOUT_FLOOR_GAIN);
    }
}

// --- hf_rolloff_ramp ---

/// Configuration for [`hf_rolloff_ramp`].
#[derive(Debug, Clone, Copy)]
pub struct HfRolloffRampConfig {
    pub sample_rate: u32,
    pub duration_s: f64,
    /// Amplitude of the broadband noise source fed into the one-pole filter.
    pub source_amplitude: f32,
    /// Filter cutoff at `t = 0` -- near-transparent.
    pub start_cutoff_hz: f64,
    /// Filter cutoff at `t = duration_s` -- heavily muffled.
    pub end_cutoff_hz: f64,
    /// The cutoff threshold, in Hz, at which the rolloff is considered
    /// "detectable" -- the region begins the first instant the sweeping
    /// cutoff drops to or below this.
    pub detectable_cutoff_hz: f64,
    pub seed: u64,
}

impl Default for HfRolloffRampConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            duration_s: 20.0,
            source_amplitude: 0.3,
            start_cutoff_hz: 16_000.0,
            end_cutoff_hz: 500.0,
            detectable_cutoff_hz: 4_000.0,
            seed: 2,
        }
    }
}

/// Broadband noise through a one-pole low-pass whose cutoff sweeps, log-
/// linearly, from `start_cutoff_hz` down to `end_cutoff_hz` over
/// `duration_s` -- the `moisture-sweat-out` signature (spec/08 §8.1: "gradual
/// HF collapse"), recomputing the filter coefficient every sample so the
/// rolloff is a continuous ramp rather than a step.
///
/// Ground truth: one region starting the instant the sweeping cutoff first
/// crosses `detectable_cutoff_hz`, running to the end of the recording.
pub fn hf_rolloff_ramp(cfg: HfRolloffRampConfig) -> GeneratedFixture {
    let sample_rate = cfg.sample_rate.max(1);
    let duration_s = cfg.duration_s.max(1e-6);
    let total = ((duration_s * f64::from(sample_rate)).round() as usize).max(1);
    let sr = f64::from(sample_rate);
    let mut rng = Rng::new(cfg.seed);

    let log_start = cfg.start_cutoff_hz.max(1.0).ln();
    let log_end = cfg.end_cutoff_hz.max(1.0).ln();

    let mut samples = vec![0.0f32; total];
    let mut y = 0.0f32;
    for (n, s) in samples.iter_mut().enumerate() {
        let t_s = n as f64 / sr;
        let frac = (t_s / duration_s).clamp(0.0, 1.0);
        let log_fc = log_start + (log_end - log_start) * frac;
        let fc = log_fc.exp();
        let alpha = (1.0 - (-2.0 * std::f64::consts::PI * fc / sr).exp()) as f32;
        let x = rng.next_f32_bipolar() * cfg.source_amplitude;
        y += alpha * (x - y);
        *s = y;
    }

    let log_detect = cfg.detectable_cutoff_hz.max(1.0).ln();
    let frac_detect = if (log_end - log_start).abs() > f64::EPSILON {
        ((log_detect - log_start) / (log_end - log_start)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let region_start_s = duration_s * frac_detect;

    let regions = vec![Region {
        start_s: region_start_s,
        end_s: duration_s,
    }];

    let fixture = synthetic_fixture(
        "moisture-sweat-out",
        &format!(
            "hf_rolloff_ramp: one-pole cutoff sweeping {:.0} Hz -> {:.0} Hz over {:.1} s \
             (seed {})",
            cfg.start_cutoff_hz, cfg.end_cutoff_hz, duration_s, cfg.seed
        ),
        sample_rate,
        regions,
    );
    GeneratedFixture { fixture, samples }
}

// --- envelope_pumping ---

/// Configuration for [`envelope_pumping`].
#[derive(Debug, Clone, Copy)]
pub struct EnvelopePumpingConfig {
    pub sample_rate: u32,
    pub duration_s: f64,
    pub program_amplitude: f32,
    pub tone_hz: f64,
    /// Modulation rate of the pumping/breathing episode.
    pub pump_rate_hz: f64,
    /// Modulation depth, `0.0..=1.0` of the program amplitude.
    pub pump_depth: f32,
    /// When the pumping episode starts, seconds from the start of the
    /// recording. Kept away from `0` so there is clean lead-in (§8.9).
    pub onset_s: f64,
    pub episode_duration_s: f64,
}

impl Default for EnvelopePumpingConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            duration_s: 12.0,
            program_amplitude: 0.4,
            tone_hz: 200.0,
            pump_rate_hz: 4.0,
            pump_depth: 0.6,
            onset_s: 4.0,
            episode_duration_s: 4.0,
        }
    }
}

/// A steady tone that, only for one episode window, is amplitude-modulated at
/// `pump_rate_hz` -- the `rf-compander-pumping` signature (spec/08 §8.1:
/// "pumping/breathing coincident with an RF dip"; the RF side of the fusion
/// test is telemetry's job, M3.9+ -- this generator supplies the audio half).
/// Clean, unmodulated program before and after the episode, per §8.9's
/// "generous clean lead-in/lead-out" convention.
///
/// Ground truth: one region exactly matching the modulated episode.
pub fn envelope_pumping(cfg: EnvelopePumpingConfig) -> GeneratedFixture {
    let sample_rate = cfg.sample_rate.max(1);
    let duration_s = cfg.duration_s.max(0.0);
    let total = ((duration_s * f64::from(sample_rate)).round() as usize).max(1);
    let sr = f64::from(sample_rate);

    let tone_omega = 2.0 * std::f64::consts::PI * cfg.tone_hz / sr;
    let pump_omega = 2.0 * std::f64::consts::PI * cfg.pump_rate_hz / sr;
    let episode_start_s = cfg.onset_s.max(0.0).min(duration_s);
    let episode_end_s = (episode_start_s + cfg.episode_duration_s.max(0.0)).min(duration_s);

    let mut samples = vec![0.0f32; total];
    for (n, s) in samples.iter_mut().enumerate() {
        let t_s = n as f64 / sr;
        let carrier = (tone_omega * n as f64).sin() as f32;
        let gain = if t_s >= episode_start_s && t_s < episode_end_s {
            1.0 + cfg.pump_depth * (pump_omega * n as f64).sin() as f32
        } else {
            1.0
        };
        *s = carrier * cfg.program_amplitude * gain;
    }

    let regions = vec![Region {
        start_s: episode_start_s,
        end_s: episode_end_s,
    }];

    let fixture = synthetic_fixture(
        "rf-compander-pumping",
        &format!(
            "envelope_pumping: {:.1} Hz tone amplitude-modulated at {:.1} Hz (depth \
             {:.0}%) from {:.1}s to {:.1}s",
            cfg.tone_hz,
            cfg.pump_rate_hz,
            f64::from(cfg.pump_depth) * 100.0,
            episode_start_s,
            episode_end_s
        ),
        sample_rate,
        regions,
    );
    GeneratedFixture { fixture, samples }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn root_mean_square(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / samples.len() as f64).sqrt() as f32
    }

    // --- impulse_train ---

    #[test]
    fn impulse_train_places_one_region_per_impulse_at_the_expected_time() {
        let cfg = ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 5.0,
            impulse_rate_hz: 1.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.05,
            seed: 7,
        };
        let gen = impulse_train(cfg);

        assert_eq!(gen.fixture.class, "solder-intermittent");
        assert_eq!(gen.samples.len(), 5 * 48_000);
        // 1 Hz over 5s: impulses at t = 0, 1, 2, 3, 4.
        assert_eq!(gen.fixture.regions.len(), 5);
        for (i, region) in gen.fixture.regions.iter().enumerate() {
            let expected_t = i as f64;
            assert!(region.start_s <= expected_t && region.end_s >= expected_t);
            assert!(region.end_s - region.start_s <= 0.0025 + 1e-9);
        }
    }

    #[test]
    fn impulse_train_spikes_land_exactly_on_the_labeled_samples() {
        let cfg = ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 3.0,
            impulse_rate_hz: 1.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.05,
            seed: 3,
        };
        let gen = impulse_train(cfg);
        // Reconstruct exactly where each impulse landed the same way the
        // generator placed it, rather than backing it out of the region
        // (the first/last region can be asymmetrically clamped to the
        // recording bounds, which would throw off a midpoint-based guess).
        let period_samples = f64::from(cfg.sample_rate) / cfg.impulse_rate_hz;

        for (i, region) in gen.fixture.regions.iter().enumerate() {
            let idx = (i as f64 * period_samples).round() as usize;
            assert!(
                gen.samples[idx].abs() > 0.5,
                "expected a spike at sample {idx}, got {}",
                gen.samples[idx]
            );
            let t_s = idx as f64 / f64::from(cfg.sample_rate);
            assert!(
                region.contains(t_s) || (t_s - region.end_s).abs() < 1e-9,
                "impulse at {t_s}s should fall inside its own labeled region \
                 [{}, {})",
                region.start_s,
                region.end_s
            );
        }
    }

    #[test]
    fn impulse_train_baseline_never_exceeds_its_configured_amplitude() {
        let cfg = ImpulseTrainConfig {
            baseline_amplitude: 0.05,
            impulse_amplitude: 0.9,
            ..ImpulseTrainConfig::default()
        };
        let gen = impulse_train(cfg);
        let period_samples = f64::from(cfg.sample_rate) / cfg.impulse_rate_hz;
        // Same reconstruction as above -- region midpoints are unreliable
        // for the (possibly clamped) first/last impulse.
        let impulse_indices: std::collections::HashSet<usize> = (0..gen.fixture.regions.len())
            .map(|i| (i as f64 * period_samples).round() as usize)
            .collect();
        for (idx, &s) in gen.samples.iter().enumerate() {
            if !impulse_indices.contains(&idx) {
                assert!(
                    s.abs() <= cfg.baseline_amplitude + 1e-6,
                    "sample {idx} = {s} exceeds the noise floor"
                );
            }
        }
    }

    #[test]
    fn impulse_train_is_deterministic_for_a_given_seed() {
        let cfg = ImpulseTrainConfig::default();
        let a = impulse_train(cfg);
        let b = impulse_train(cfg);
        assert_eq!(a.samples, b.samples);
        assert_eq!(a.fixture.regions, b.fixture.regions);
    }

    // --- gated_dropout ---

    #[test]
    fn gated_dropout_collapses_more_than_30db_within_the_20ms_physics_ceiling() {
        let cfg = GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 4.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 1,
            dropout_duration_s: 0.2,
            collapse_time_s: 0.02, // exactly the physics ceiling (spec/08 §8.8)
        };
        let gen = gated_dropout(cfg);

        // A steady sine's RMS is amplitude/sqrt(2), independent of phase, over
        // any window that is an exact number of samples long here sampled far
        // from either edge (well before the ramp begins).
        let pre_window = &gen.samples[0..4_000];
        let pre_rms = root_mean_square(pre_window);

        assert_eq!(gen.fixture.regions.len(), 1);
        let region = gen.fixture.regions[0];
        let gap_start_idx = ((region.start_s + cfg.collapse_time_s) * 48_000.0).round() as usize;
        let gap_end_idx = ((region.end_s - cfg.collapse_time_s) * 48_000.0).round() as usize;
        let gap_window = &gen.samples[gap_start_idx..gap_end_idx];
        let gap_rms = root_mean_square(gap_window);

        let drop_db = 20.0 * (gap_rms / pre_rms).log10();
        assert!(
            drop_db <= -30.0,
            "expected > 30 dB collapse, got {drop_db} dB (pre_rms={pre_rms}, gap_rms={gap_rms})"
        );
    }

    #[test]
    fn gated_dropout_recovers_after_the_hold() {
        let cfg = GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 4.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 1,
            dropout_duration_s: 0.2,
            collapse_time_s: 0.02,
        };
        let gen = gated_dropout(cfg);
        let region = gen.fixture.regions[0];
        let recovered_start = ((region.end_s + 0.05) * 48_000.0).round() as usize;
        let recovered_end = (recovered_start + 4_000).min(gen.samples.len());
        let recovered_rms = root_mean_square(&gen.samples[recovered_start..recovered_end]);
        let expected_rms = cfg.program_amplitude / std::f32::consts::SQRT_2;
        assert!(
            (recovered_rms - expected_rms).abs() < 0.01,
            "expected full recovery to ~{expected_rms}, got {recovered_rms}"
        );
    }

    #[test]
    fn gated_dropout_produces_one_region_per_dropout_spanning_ramps_and_hold() {
        let cfg = GatedDropoutConfig {
            num_dropouts: 3,
            dropout_duration_s: 0.1,
            collapse_time_s: 0.01,
            ..GatedDropoutConfig::default()
        };
        let gen = gated_dropout(cfg);
        assert_eq!(gen.fixture.regions.len(), 3);
        for region in &gen.fixture.regions {
            assert!(region.end_s > region.start_s);
            let span = region.end_s - region.start_s;
            let expected = cfg.dropout_duration_s + 2.0 * cfg.collapse_time_s;
            assert!(
                (span - expected).abs() < 0.001,
                "region span {span} should be ~{expected} (hold + both ramps)"
            );
        }
        // Regions must be in time order and non-overlapping (evenly spaced).
        for pair in gen.fixture.regions.windows(2) {
            assert!(pair[0].end_s <= pair[1].start_s);
        }
    }

    // --- hf_rolloff_ramp ---

    fn high_frequency_proxy(samples: &[f32]) -> f32 {
        // Mean absolute first difference: a crude but adequate proxy for HF
        // energy content -- a signal with only low frequencies left changes
        // slowly sample-to-sample.
        if samples.len() < 2 {
            return 0.0;
        }
        let sum: f32 = samples.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
        sum / (samples.len() - 1) as f32
    }

    #[test]
    fn hf_rolloff_ramp_high_frequency_content_falls_off_over_time() {
        let cfg = HfRolloffRampConfig::default();
        let gen = hf_rolloff_ramp(cfg);

        let window = gen.samples.len() / 20; // first/last 5%
        let start_proxy = high_frequency_proxy(&gen.samples[..window]);
        let end_proxy = high_frequency_proxy(&gen.samples[gen.samples.len() - window..]);

        assert!(
            end_proxy < start_proxy * 0.5,
            "expected HF content to collapse over the ramp: start={start_proxy}, end={end_proxy}"
        );
    }

    #[test]
    fn hf_rolloff_ramp_region_starts_earlier_for_a_higher_detectable_threshold() {
        let base = HfRolloffRampConfig::default();
        let high_threshold = hf_rolloff_ramp(HfRolloffRampConfig {
            detectable_cutoff_hz: 8_000.0,
            ..base
        });
        let low_threshold = hf_rolloff_ramp(HfRolloffRampConfig {
            detectable_cutoff_hz: 2_000.0,
            ..base
        });

        // The cutoff sweeps monotonically downward, so crossing a *higher*
        // threshold happens *earlier* in time than crossing a lower one.
        assert!(
            high_threshold.fixture.regions[0].start_s < low_threshold.fixture.regions[0].start_s
        );
    }

    #[test]
    fn hf_rolloff_ramp_region_is_within_the_recording_bounds() {
        let cfg = HfRolloffRampConfig::default();
        let gen = hf_rolloff_ramp(cfg);
        let region = gen.fixture.regions[0];
        assert!(region.start_s >= 0.0);
        assert!(region.end_s <= cfg.duration_s + 1e-9);
        assert!(region.start_s < region.end_s);
    }

    // --- envelope_pumping ---

    #[test]
    fn envelope_pumping_region_matches_the_configured_episode() {
        let cfg = EnvelopePumpingConfig::default();
        let gen = envelope_pumping(cfg);
        assert_eq!(gen.fixture.regions.len(), 1);
        let region = gen.fixture.regions[0];
        assert!((region.start_s - cfg.onset_s).abs() < 1e-9);
        assert!((region.end_s - (cfg.onset_s + cfg.episode_duration_s)).abs() < 1e-9);
    }

    #[test]
    fn envelope_pumping_modulates_amplitude_only_inside_the_episode() {
        // tone_hz chosen so one block == exactly one full tone cycle at this
        // sample rate: a sine's RMS over an exact number of full cycles is
        // amplitude/sqrt(2) regardless of phase, so outside the modulated
        // episode every block's RMS should be identical to high precision.
        let cfg = EnvelopePumpingConfig {
            sample_rate: 48_000,
            tone_hz: 200.0, // period = 240 samples at 48kHz
            pump_rate_hz: 4.0,
            pump_depth: 0.6,
            program_amplitude: 0.4,
            onset_s: 4.0,
            episode_duration_s: 4.0,
            duration_s: 12.0,
        };
        let gen = envelope_pumping(cfg);
        let block_len = 240usize;
        let baseline_rms = cfg.program_amplitude / std::f32::consts::SQRT_2;

        let mut max_in_episode = 0.0f32;
        let mut min_in_episode = f32::MAX;

        for (block_index, block) in gen.samples.chunks_exact(block_len).enumerate() {
            let block_center_s =
                (block_index as f64 + 0.5) * block_len as f64 / f64::from(cfg.sample_rate);
            let rms = root_mean_square(block);
            if block_center_s >= cfg.onset_s
                && block_center_s < cfg.onset_s + cfg.episode_duration_s
            {
                max_in_episode = max_in_episode.max(rms);
                min_in_episode = min_in_episode.min(rms);
            } else {
                assert!(
                    (rms - baseline_rms).abs() < 0.002,
                    "block at {block_center_s}s outside the episode should be unmodulated: \
                     rms={rms}, baseline={baseline_rms}"
                );
            }
        }

        assert!(
            max_in_episode > baseline_rms * (1.0 + 0.5 * cfg.pump_depth),
            "expected a modulation peak well above baseline: max={max_in_episode}, \
             baseline={baseline_rms}"
        );
        assert!(
            min_in_episode < baseline_rms * (1.0 - 0.5 * cfg.pump_depth),
            "expected a modulation trough well below baseline: min={min_in_episode}, \
             baseline={baseline_rms}"
        );
    }

    // --- with_gain_db / scale_samples_by_gain_db ---

    #[test]
    fn with_gain_db_at_zero_db_is_the_identity() {
        let gen = impulse_train(ImpulseTrainConfig::default());
        let scaled = gen.with_gain_db(0.0);
        assert_eq!(scaled.samples, gen.samples);
        assert_eq!(scaled.fixture, gen.fixture);
    }

    #[test]
    fn with_gain_db_scales_every_sample_by_the_linear_factor_and_leaves_regions_unchanged() {
        let gen = impulse_train(ImpulseTrainConfig::default());
        let scaled = gen.with_gain_db(-6.0);
        let factor = 10f32.powf(-6.0 / 20.0);
        for (a, b) in gen.samples.iter().zip(scaled.samples.iter()) {
            assert!(
                (b - a * factor).abs() < 1e-6,
                "expected {a} * {factor} = {}, got {b}",
                a * factor
            );
        }
        assert_eq!(scaled.fixture.regions, gen.fixture.regions);
        assert_eq!(scaled.fixture.class, gen.fixture.class);
    }

    #[test]
    fn with_gain_db_does_not_clamp_past_full_scale() {
        let gen = impulse_train(ImpulseTrainConfig {
            impulse_amplitude: 0.9,
            ..ImpulseTrainConfig::default()
        });
        let boosted = gen.with_gain_db(12.0); // ~4x -- pushes the 0.9 impulse well past 1.0
        let max_sample = boosted.samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(
            max_sample > 1.0,
            "expected an unclamped sample past full scale, got max {max_sample}"
        );
    }

    // --- shared: every generator's output survives Fixture::validate ---

    #[test]
    fn every_generator_produces_a_fixture_that_passes_validation() {
        let generators: Vec<GeneratedFixture> = vec![
            impulse_train(ImpulseTrainConfig::default()),
            gated_dropout(GatedDropoutConfig::default()),
            hf_rolloff_ramp(HfRolloffRampConfig::default()),
            envelope_pumping(EnvelopePumpingConfig::default()),
        ];
        for gen in generators {
            // save()/load() round-trip runs Fixture::validate() internally --
            // exercised here via a temp file rather than duplicating the
            // regions>=start<end check.
            let path = std::env::temp_dir().join(format!(
                "mictrace-fixture-gen-validate-{}-{}.json",
                std::process::id(),
                gen.fixture.class
            ));
            gen.fixture.save(&path).unwrap();
            let loaded = Fixture::load(&path).unwrap();
            assert_eq!(loaded, gen.fixture);
            let _ = std::fs::remove_file(&path);
        }
    }
}

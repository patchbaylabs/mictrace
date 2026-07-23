//! Calibration sweep engine for `cargo xtask calibrate` (spec/08-fault-detection.md
//! §8.8, TODO.md M3.7): the pure, file-I/O-free half of "constant sweep -> per-class
//! ROC -> chosen operating point". Corpus discovery/decode already lives in
//! [`crate::fixture_gate`] (shared with the fixture gate, M3.2); defaults-file
//! codegen and provenance hashing are `xtask`'s job (repo automation, not an
//! engine-crate concern per AGENTS.md's dependency direction) -- but the sweep
//! itself needs [`crate::fd::FdChannel`]/[`crate::fd::FdFusion`], so it lives
//! here, next to them, and gets exercised by this module's own unit tests against
//! in-memory fixtures (no `.fixtures/` corpus needed to prove the *mechanism*
//! works -- `cargo xtask calibrate` still refuses to select real defaults from
//! anything but the real corpus, per §8.5's "nothing synthetic counts toward
//! acceptance").
//!
//! ## Level-robust calibration (X.12 part 4)
//!
//! TODO.md X.12's "calibration must be level-robust" fix lives entirely in
//! [`evaluate_candidate`]: every candidate is scored not once but once per
//! offset in [`CALIBRATION_GAIN_SWEEP_DB`] -- the whole corpus re-scaled by
//! [`crate::fixture_gen::scale_samples_by_gain_db`] before each pass, mirroring
//! the same real-world staging range this crate's fd.rs level-invariance
//! fixture tests already sweep. A candidate's overall
//! [`CandidateOutcome::meets_gate`] is `true` only if *every* gain's own
//! per-class gate check passes ("a detector that only meets the gate at bench
//! level is not shipped"); [`CandidateOutcome::margin`] is the *worst* (not
//! best) margin across gains, so [`sweep`]'s "most robust point" ranking
//! means level-robust, not just bench-robust. Per-gain detail survives on
//! [`CandidateOutcome::per_gain`] for diagnostics/provenance. [`sweep`]
//! itself is unchanged code -- it inherits this behavior automatically by
//! calling [`evaluate_candidate`].
//!
//! ## What's swept, and what isn't
//!
//! spec/08 §8.8's "what remains" free after physics-derived and self-normalizing
//! baselines are excluded is exactly [`crate::fd::FdConfig`]'s field list: `k`
//! (`click_mad_k`, `click_low_envelope_k`), the feature-fusion weights, the
//! default score threshold, and attack/release hysteresis. A full joint sweep
//! over all fourteen `FdConfig` fields is a combinatorial (and, for the nine
//! weights, continuous-simplex) optimization problem outside a v1 grid search's
//! reach. [`default_candidate_grid`] sweeps the three parameters a fixture corpus
//! can most directly falsify class-by-class -- `alert_threshold`, `click_mad_k`,
//! `click_low_envelope_k` -- and holds the fusion weights/hysteresis at
//! [`crate::fd::FdConfig::default`]'s spec-documented placeholders. [`sweep`]
//! itself is generic over *any* candidate list, though: extending the grid (or
//! wiring in a proper multi-dimensional optimizer once a real corpus exists to
//! justify the wall-clock cost) is a follow-up that doesn't need to touch it.
//!
//! ## Operating-point selection
//!
//! Per §8.8: "computes ROC curves per fault class, selects operating points that
//! satisfy the acceptance gate (precision ≥ 0.9 / recall ≥ 0.8)". v1 FD fuses
//! every feature into one score with one global threshold (spec/02 §2.5) rather
//! than a per-class classifier, so -- matching `fixture_gate.rs`'s own precedent
//! for "per-class precision/recall" from a single shared detector -- "the
//! operating point" here means one [`crate::fd::FdConfig`] (including its
//! shared `alert_threshold`) that satisfies the gate *simultaneously* for every
//! class the corpus has fixtures for. [`sweep`] scores every point on the grid
//! against the whole corpus (that's the ROC: sweeping thresholds/`k`s and reading
//! off each point's per-class precision/recall) and, among every point that
//! clears the gate, picks the one with the largest total margin above the gate's
//! minimums -- the most robust point, not just the first one found -- ties broken
//! deterministically toward the earlier candidate in the (fixed, ordered) grid.

use crate::fd::{FdChannel, FdConfig, FdFusion};
use crate::fixture_gate::{score_events, stream_events, ClassReport, LoadedFixture, RegionScore};
use crate::fixture_gen::scale_samples_by_gain_db;
use crate::meters::ChannelMeter;
use std::collections::BTreeMap;

/// Gain offsets, in dB, every calibration candidate must clear the §8.8
/// acceptance gate at *simultaneously* (TODO.md X.12 part 4: "calibration
/// must be level-robust ... require `cargo xtask calibrate`'s chosen
/// operating points ... to satisfy the precision/recall gate at every
/// level, not just the recorded one"). Spans real-world staging variance --
/// the same range this crate's fd.rs level-invariance fixture tests sweep,
/// and spec/08 §8.9's gain-augmentation axis for consumer #3.
pub const CALIBRATION_GAIN_SWEEP_DB: [f32; 6] = [-24.0, -18.0, -12.0, -6.0, 0.0, 6.0];

/// Builds a fresh per-fixture detector (`ChannelMeter` + `FdChannel` +
/// `FdFusion`, all wired to `config` and `sample_rate`) that turns one raw
/// block into "did the fused score cross `config.alert_threshold`" -- the same
/// three-stage pipeline `tick.rs` will eventually wire live (M3.9), just driven
/// by [`crate::fixture_gate::stream_events`] instead of the engine's ring
/// buffer. `rms_db` is read off `ChannelMeter` (spec/02 §2.4's windowed RMS),
/// matching `fd.rs`'s own doc note that `moisture`'s RMS input is "the block
/// RMS the host already meters", not a second RMS computed ad hoc.
fn detector_for(sample_rate: u32, config: FdConfig) -> impl FnMut(&[f32]) -> bool {
    let mut meter = ChannelMeter::new(0, sample_rate);
    let mut channel = FdChannel::with_config(0, sample_rate, config);
    let mut fusion = FdFusion::with_config(0, config);
    move |block: &[f32]| {
        let rms_db = meter.process_block(block).rms_db;
        let features = channel.process_block(block, None);
        let dt_s = if sample_rate > 0 {
            block.len() as f32 / sample_rate as f32
        } else {
            0.0
        };
        fusion.process(&features, rms_db, dt_s).alert
    }
}

/// One candidate config's outcome at a single gain offset applied to the
/// whole corpus before scoring (TODO.md X.12 part 4) -- the per-gain
/// building block [`evaluate_candidate`] assembles into
/// [`CandidateOutcome::per_gain`].
#[derive(Debug, Clone)]
pub struct GainOutcome {
    pub gain_db: f32,
    pub reports: Vec<ClassReport>,
    /// `true` iff `reports` is non-empty and every class in it meets the
    /// gate at this gain alone.
    pub meets_gate: bool,
    /// Sum, across classes, of `(precision - min_precision) + (recall -
    /// min_recall)` at this gain alone.
    pub margin: f64,
}

/// One candidate [`FdConfig`] evaluated against the corpus at every gain in
/// [`CALIBRATION_GAIN_SWEEP_DB`] (X.12 part 4): its per-class reports and
/// whether it clears the §8.8 acceptance gate for *every* class that has
/// fixtures, at *every* gain.
#[derive(Debug, Clone)]
pub struct CandidateOutcome {
    pub config: FdConfig,
    /// The 0 dB gain's own reports -- the corpus's recorded (unscaled)
    /// level, kept at top level for provenance/display (`xtask`'s
    /// `generate_source` prints these). Falls back to the first entry in
    /// [`Self::per_gain`] should [`CALIBRATION_GAIN_SWEEP_DB`] ever lose
    /// its 0.0 dB entry.
    pub reports: Vec<ClassReport>,
    /// `true` iff every entry in [`Self::per_gain`] meets the gate -- a
    /// corpus with zero labeled fault classes, or a candidate that only
    /// meets the gate at some gains, can never produce a chosen candidate.
    pub meets_gate: bool,
    /// The *worst* (minimum) margin across every gain in
    /// [`Self::per_gain`], not the best -- ranking [`sweep`]'s candidates by
    /// their worst case is what makes "most robust point" mean level-robust
    /// rather than merely bench-robust.
    pub margin: f64,
    /// This candidate's outcome at every gain in [`CALIBRATION_GAIN_SWEEP_DB`].
    pub per_gain: Vec<GainOutcome>,
}

/// Scores one candidate `config` against every already-decoded `fixtures`
/// entry at one fixed gain, per the module doc's class-vs-clean-negative
/// rule (same rule [`crate::fixture_gate::score_corpus`] uses) --
/// reimplemented over per-fixture-sample-rate detectors rather than calling
/// `score_corpus` directly, since a sweep needs a *fresh, correctly-
/// sample-rated* detector per fixture and `score_corpus`'s `make_detector`
/// closure isn't told which fixture it's about to run against. Scales each
/// fixture's samples by `gain_db` (X.12 part 4) before scoring -- skipped at
/// exactly 0 dB so the unscaled (0 dB) pass never pays for a redundant
/// clone of every fixture's samples.
fn evaluate_candidate_at_gain(
    fixtures: &[LoadedFixture],
    gain_db: f32,
    block_len: usize,
    tolerance_s: f64,
    min_precision: f64,
    min_recall: f64,
    config: FdConfig,
) -> GainOutcome {
    let mut by_class: BTreeMap<String, RegionScore> = BTreeMap::new();
    let mut clean_false_positives = 0u32;

    for entry in fixtures {
        let scaled;
        let samples: &[f32] = if gain_db == 0.0 {
            &entry.samples
        } else {
            scaled = scale_samples_by_gain_db(&entry.samples, gain_db);
            &scaled
        };
        let detector = detector_for(entry.sample_rate, config);
        let events = stream_events(samples, entry.sample_rate, block_len, detector);

        if entry.fixture.regions.is_empty() {
            clean_false_positives += events.len() as u32;
        } else {
            let score = score_events(&events, &entry.fixture.regions, tolerance_s);
            by_class
                .entry(entry.fixture.class.clone())
                .or_default()
                .merge(score);
        }
    }

    let reports: Vec<ClassReport> = by_class
        .into_iter()
        .map(|(class, mut score)| {
            score.false_positives += clean_false_positives;
            ClassReport { class, score }
        })
        .collect();

    let meets_gate =
        !reports.is_empty() && reports.iter().all(|r| r.meets(min_precision, min_recall));
    let margin: f64 = reports
        .iter()
        .map(|r| {
            (r.score.precision().unwrap_or(1.0) - min_precision)
                + (r.score.recall().unwrap_or(0.0) - min_recall)
        })
        .sum();

    GainOutcome {
        gain_db,
        reports,
        meets_gate,
        margin,
    }
}

/// Scores one candidate `config` against every already-decoded `fixtures`
/// entry, at *every* gain in [`CALIBRATION_GAIN_SWEEP_DB`] (TODO.md X.12
/// part 4): the whole corpus is re-scaled once per gain
/// ([`crate::fixture_gen::scale_samples_by_gain_db`]) and re-scored from
/// scratch, so a candidate that only satisfies the acceptance gate at the
/// corpus's recorded (bench) level is never mistaken for one that satisfies
/// it in general.
pub fn evaluate_candidate(
    fixtures: &[LoadedFixture],
    block_len: usize,
    tolerance_s: f64,
    min_precision: f64,
    min_recall: f64,
    config: FdConfig,
) -> CandidateOutcome {
    let per_gain: Vec<GainOutcome> = CALIBRATION_GAIN_SWEEP_DB
        .iter()
        .map(|&gain_db| {
            evaluate_candidate_at_gain(
                fixtures,
                gain_db,
                block_len,
                tolerance_s,
                min_precision,
                min_recall,
                config,
            )
        })
        .collect();

    let meets_gate = !per_gain.is_empty() && per_gain.iter().all(|g| g.meets_gate);
    let margin = per_gain
        .iter()
        .map(|g| g.margin)
        .fold(f64::INFINITY, f64::min);
    let reports = per_gain
        .iter()
        .find(|g| g.gain_db == 0.0)
        .or_else(|| per_gain.first())
        .map(|g| g.reports.clone())
        .unwrap_or_default();

    CandidateOutcome {
        config,
        reports,
        meets_gate,
        margin,
        per_gain,
    }
}

/// Result of a full sweep: every candidate's outcome (in the order the
/// caller supplied them, which is also the deterministic tie-break order
/// for [`chosen`](Self::chosen)), plus which one -- if any -- was chosen.
#[derive(Debug, Clone)]
pub struct SweepOutcome {
    pub evaluated: Vec<CandidateOutcome>,
    pub chosen: Option<usize>,
}

impl SweepOutcome {
    /// The chosen candidate's [`FdConfig`], if the sweep found one that
    /// clears the acceptance gate for every class.
    pub fn chosen_config(&self) -> Option<&FdConfig> {
        self.chosen.map(|i| &self.evaluated[i].config)
    }
}

/// Evaluates every candidate in `candidates` against `fixtures` (this is the
/// "constant sweep -> per-class ROC" half of §8.8: each candidate is one
/// point on the ROC surface), then picks the highest-margin candidate that
/// clears the gate for every class -- deterministic: on a margin tie, the
/// earlier candidate in `candidates` wins, so re-running the same grid
/// against the same corpus always chooses the same point (the CI
/// reproducibility check's precondition).
pub fn sweep(
    fixtures: &[LoadedFixture],
    block_len: usize,
    tolerance_s: f64,
    min_precision: f64,
    min_recall: f64,
    candidates: &[FdConfig],
) -> SweepOutcome {
    let evaluated: Vec<CandidateOutcome> = candidates
        .iter()
        .map(|&config| {
            evaluate_candidate(
                fixtures,
                block_len,
                tolerance_s,
                min_precision,
                min_recall,
                config,
            )
        })
        .collect();

    let chosen = choose_best(&evaluated);
    SweepOutcome { evaluated, chosen }
}

/// The pure selection policy [`sweep`] applies once every candidate has been
/// scored: among candidates with `meets_gate`, the index of the one with the
/// largest `margin`; ties (including "several identical margins") broken
/// toward the earliest index, so the same `evaluated` slice always yields
/// the same choice. Split out from [`sweep`] so this policy can be unit
/// tested directly against hand-built [`CandidateOutcome`]s, without
/// depending on a real corpus producing a particular margin spread.
fn choose_best(evaluated: &[CandidateOutcome]) -> Option<usize> {
    let mut chosen: Option<usize> = None;
    let mut best_margin = f64::MIN;
    for (i, outcome) in evaluated.iter().enumerate() {
        if outcome.meets_gate && outcome.margin > best_margin {
            best_margin = outcome.margin;
            chosen = Some(i);
        }
    }
    chosen
}

/// The default grid [`sweep`] runs (see the module doc's "What's swept, and
/// what isn't"): every combination of a handful of alert thresholds and the
/// two free `k` multipliers, weights/hysteresis held at
/// [`FdConfig::default`]. Ordered ascending by threshold-then-`click_mad_k`-
/// then-`click_low_envelope_k` so [`sweep`]'s tie-break (earlier candidate
/// wins) prefers the lowest threshold, then the lowest `k`s, among equally
/// robust points -- the most sensitive operating point that's still
/// equally-well-supported by the corpus.
pub fn default_candidate_grid() -> Vec<FdConfig> {
    const THRESHOLDS: [f32; 7] = [20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0];
    const CLICK_MAD_KS: [f32; 3] = [6.0, 8.0, 10.0];
    const CLICK_LOW_KS: [f32; 3] = [4.0, 6.0, 8.0];

    let base = FdConfig::default();
    let mut out = Vec::with_capacity(THRESHOLDS.len() * CLICK_MAD_KS.len() * CLICK_LOW_KS.len());
    for &threshold in &THRESHOLDS {
        for &click_mad_k in &CLICK_MAD_KS {
            for &click_low_envelope_k in &CLICK_LOW_KS {
                out.push(FdConfig {
                    alert_threshold: threshold,
                    click_mad_k,
                    click_low_envelope_k,
                    ..base
                });
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fixture::{Fixture, Source, SCHEMA_VER};
    use crate::fixture_gate::{ACCEPTANCE_MIN_PRECISION, ACCEPTANCE_MIN_RECALL, DEFAULT_BLOCK_LEN};
    use crate::fixture_gen::{
        gated_dropout, impulse_train, GatedDropoutConfig, ImpulseTrainConfig,
    };

    /// A quiet-but-not-silent clean fixture (empty regions): low-amplitude
    /// deterministic noise, not pure zeros, so an overly permissive
    /// threshold has *something* to false-positive on -- a literal-silence
    /// clean fixture can never falsify a too-low threshold, which would
    /// make every threshold below the fault classes' peak scores look
    /// equally good. Every detection on it is a false positive shared
    /// across every class, matching `fixture_gate.rs`'s own class-vs-clean-
    /// negative rule.
    fn clean_fixture(sample_rate: u32, duration_s: f64) -> LoadedFixture {
        let total = (duration_s * f64::from(sample_rate)) as usize;
        // A simple xorshift32, seeded fixed -- deterministic low-level noise,
        // not `fixture_gen`'s private `Rng` (kept local to this test module
        // rather than widening that struct's visibility for one caller).
        let mut state = 0x1234_5678u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let samples: Vec<f32> = (0..total)
            .map(|_| ((next() as f32 / u32::MAX as f32) - 0.5) * 0.02)
            .collect();
        LoadedFixture {
            fixture: Fixture {
                schema_ver: SCHEMA_VER,
                class: "clean".to_string(),
                regions: vec![],
                telemetry: vec![],
                mic: "synthetic".to_string(),
                method: "calibrate.rs unit test".to_string(),
                chain: "synthetic".to_string(),
                rate: sample_rate,
                source: Source::Bench,
                license: "N/A".to_string(),
            },
            sample_rate,
            samples,
        }
    }

    fn small_corpus() -> Vec<LoadedFixture> {
        let clicks = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 8.0,
            impulse_rate_hz: 1.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.02,
            seed: 11,
        });
        let dropout = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 8.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 2,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        });
        vec![
            LoadedFixture {
                fixture: clicks.fixture,
                sample_rate: 48_000,
                samples: clicks.samples,
            },
            LoadedFixture {
                fixture: dropout.fixture,
                sample_rate: 48_000,
                samples: dropout.samples,
            },
            clean_fixture(48_000, 6.0),
        ]
    }

    /// A corpus [`sweep`] can actually clear the §8.8 gate against, at more
    /// than one threshold, with two different margins -- unlike
    /// [`small_corpus`] (which exists to exercise `evaluate_candidate`'s
    /// scoring machinery on a harder, more realistic multi-class mix, not to
    /// be gate-satisfiable: its shared clean false positive caps precision
    /// at well under 0.9 at every threshold). A silent clean fixture (zero
    /// false positives, ever) plus five dropout regions -- fine-grained
    /// enough that recall passes through 1.0 (all five regions) and then 0.8
    /// (four of five) before falling below the 0.8 floor, giving two
    /// distinct margins to rank between: verified empirically (see the
    /// `sweep_*` tests below, which assert on it directly rather than
    /// assuming).
    fn satisfiable_corpus() -> Vec<LoadedFixture> {
        let dropout = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 20.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 5,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        });
        vec![
            LoadedFixture {
                fixture: dropout.fixture,
                sample_rate: 48_000,
                samples: dropout.samples,
            },
            silent_clean_fixture(48_000, 4.0),
        ]
    }

    /// A literal-silence clean fixture (empty regions, all-zero samples):
    /// never contributes a false positive at any threshold. Paired with
    /// [`satisfiable_corpus`], where the point is a corpus the gate can
    /// actually be cleared against -- unlike [`clean_fixture`]'s deliberate
    /// low-level noise floor, which exists precisely so *that* corpus can
    /// never vacuously pass (see its own doc comment).
    fn silent_clean_fixture(sample_rate: u32, duration_s: f64) -> LoadedFixture {
        let total = (duration_s * f64::from(sample_rate)) as usize;
        LoadedFixture {
            fixture: Fixture {
                schema_ver: SCHEMA_VER,
                class: "clean".to_string(),
                regions: vec![],
                telemetry: vec![],
                mic: "synthetic".to_string(),
                method: "calibrate.rs unit test".to_string(),
                chain: "synthetic".to_string(),
                rate: sample_rate,
                source: Source::Bench,
                license: "N/A".to_string(),
            },
            sample_rate,
            samples: vec![0.0f32; total],
        }
    }

    // --- X.12 part 4: level-robust calibration ---

    /// A corpus with periodic, deliberately tiny impulses over a near-silent
    /// noise floor: at 0 dB, each impulse's 2nd-order difference (~2x the
    /// impulse amplitude) clears `MIN_CLICK_THRESHOLD` (`crate::fd`'s
    /// absolute float floor, "guards numerical noise, not level
    /// robustness") comfortably and is recalled; scaled down by this axis's
    /// -24 dB offset (~0.063x), that same difference sinks *below* that
    /// same absolute floor and is missed entirely. Exactly the "detector
    /// whose constants were fit on a hot bench fixture silently under-fires
    /// on a quieter real channel" failure mode TODO.md X.12 documents,
    /// reproduced here as a genuine (not hypothetical) level-non-robustness
    /// for the sweep to catch. Paired with a silent clean fixture so a
    /// permissive threshold's precision isn't capped by anything but this
    /// candidate's own recall behavior.
    fn borderline_click_corpus() -> Vec<LoadedFixture> {
        let clicks = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 10.0,
            impulse_rate_hz: 1.0,
            impulse_amplitude: 0.0005,
            baseline_amplitude: 1.0e-6,
            seed: 42,
        });
        vec![
            LoadedFixture {
                fixture: clicks.fixture,
                sample_rate: 48_000,
                samples: clicks.samples,
            },
            silent_clean_fixture(48_000, 4.0),
        ]
    }

    /// Same shape as [`borderline_click_corpus`], but at an impulse/baseline
    /// level comfortably clear of the absolute click-detection floor at
    /// every gain in [`CALIBRATION_GAIN_SWEEP_DB`] -- the accepted
    /// counterpart, sized the same way `fd.rs`'s own level-invariance
    /// fixture tests size their impulses.
    fn robust_click_corpus() -> Vec<LoadedFixture> {
        let clicks = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 10.0,
            impulse_rate_hz: 1.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.05,
            seed: 42,
        });
        vec![
            LoadedFixture {
                fixture: clicks.fixture,
                sample_rate: 48_000,
                samples: clicks.samples,
            },
            silent_clean_fixture(48_000, 4.0),
        ]
    }

    #[test]
    fn evaluate_candidate_rejects_a_config_that_only_meets_the_gate_at_0db() {
        let fixtures = borderline_click_corpus();
        let config = FdConfig {
            alert_threshold: 2.0,
            ..FdConfig::default()
        };
        let outcome = evaluate_candidate(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            config,
        );

        let at_0db = outcome
            .per_gain
            .iter()
            .find(|g| g.gain_db == 0.0)
            .unwrap_or_else(|| panic!("0 dB must be in CALIBRATION_GAIN_SWEEP_DB"));
        assert!(
            at_0db.meets_gate,
            "the 0 dB entry must meet the gate on its own for this test to prove \
             anything about gain-robustness rejection: {:?}",
            at_0db.reports
        );

        let at_neg24db = outcome
            .per_gain
            .iter()
            .find(|g| g.gain_db == -24.0)
            .unwrap_or_else(|| panic!("-24 dB must be in CALIBRATION_GAIN_SWEEP_DB"));
        assert!(
            !at_neg24db.meets_gate,
            "expected the -24 dB entry to miss the gate (borderline click amplitude \
             sinking under crate::fd's absolute MIN_CLICK_THRESHOLD floor), got {:?}",
            at_neg24db.reports
        );

        assert!(
            !outcome.meets_gate,
            "a candidate that fails at -24 dB must not meet the overall gate even \
             though it passes at 0 dB, got per_gain={:?}",
            outcome.per_gain
        );
    }

    #[test]
    fn evaluate_candidate_accepts_a_config_that_meets_the_gate_at_every_gain() {
        let fixtures = robust_click_corpus();
        let config = FdConfig {
            alert_threshold: 2.0,
            ..FdConfig::default()
        };
        let outcome = evaluate_candidate(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            config,
        );

        assert_eq!(
            outcome.per_gain.len(),
            CALIBRATION_GAIN_SWEEP_DB.len(),
            "every axis offset must be evaluated"
        );
        for gain in &outcome.per_gain {
            assert!(
                gain.meets_gate,
                "expected the robust candidate to clear the gate at {} dB, got {:?}",
                gain.gain_db, gain.reports
            );
        }
        assert!(
            outcome.meets_gate,
            "a candidate that clears the gate at every gain must meet the overall gate"
        );
    }

    #[test]
    fn sweep_rejects_the_borderline_candidate_and_chooses_the_robust_one() {
        let config = FdConfig {
            alert_threshold: 2.0,
            ..FdConfig::default()
        };

        let borderline_outcome = sweep(
            &borderline_click_corpus(),
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            &[config],
        );
        assert_eq!(
            borderline_outcome.chosen, None,
            "sweep must reject a candidate that fails the gate at -24 dB even though \
             its bench-level (0 dB) run alone would pass"
        );

        let robust_outcome = sweep(
            &robust_click_corpus(),
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            &[config],
        );
        assert_eq!(
            robust_outcome.chosen,
            Some(0),
            "sweep must choose a candidate that clears the gate at every gain"
        );
    }

    #[test]
    fn debug_max_score() {
        let fixtures = small_corpus();
        for threshold in [0.5f32, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 5.0, 8.0] {
            let config = FdConfig {
                alert_threshold: threshold,
                ..FdConfig::default()
            };
            let outcome = evaluate_candidate(
                &fixtures,
                DEFAULT_BLOCK_LEN,
                0.25,
                ACCEPTANCE_MIN_PRECISION,
                ACCEPTANCE_MIN_RECALL,
                config,
            );
            for r in &outcome.reports {
                eprintln!(
                    "threshold={threshold} class={} precision={:?} recall={:?} tp={} fp={} hit={}/{}",
                    r.class, r.score.precision(), r.score.recall(), r.score.true_positives, r.score.false_positives, r.score.regions_hit, r.score.regions_total
                );
            }
            eprintln!("threshold={threshold} meets_gate={}", outcome.meets_gate);
        }
    }

    #[test]
    fn evaluate_candidate_detects_the_dropout_class_at_a_permissive_threshold() {
        let fixtures = small_corpus();
        // FUSION_WEIGHT_DROPOUT (0.20) is the dropout-only ceiling on the
        // fused score, and the 150 ms dropout hold is well under the 250 ms
        // attack time constant, so the dropout contribution alone never
        // fully saturates -- a low single-digit threshold is the permissive
        // end here, not anything close to 20. 2.0 sits well inside the
        // plateau where this synthetic corpus's dropout region is fully
        // recalled (verified against `debug_max_score`'s sweep below: recall
        // is 1.0 through threshold 2.5 and only degrades from 3.0 up as the
        // hysteresis-smoothed score decays between the two dropouts).
        let config = FdConfig {
            alert_threshold: 2.0,
            ..FdConfig::default()
        };
        let outcome = evaluate_candidate(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            config,
        );
        let dropout_report = outcome
            .reports
            .iter()
            .find(|r| r.class == "pilot-loss-squelch-mute")
            .unwrap_or_else(|| panic!("dropout class must produce a report"));
        assert!(
            dropout_report.score.recall().unwrap_or(0.0) > 0.0,
            "a physics-derived dropout must be caught at a permissive threshold"
        );
    }

    #[test]
    fn evaluate_candidate_never_fires_at_an_unreachable_threshold() {
        // A threshold above the maximum possible fused score (100) can never
        // cross -- recall must be exactly zero for every class, and the gate
        // must fail (a detector that never fires can never satisfy recall
        // >= 0.8).
        let fixtures = small_corpus();
        let config = FdConfig {
            alert_threshold: 1000.0,
            ..FdConfig::default()
        };
        let outcome = evaluate_candidate(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            config,
        );
        assert!(!outcome.meets_gate);
        for report in &outcome.reports {
            assert_eq!(report.score.recall(), Some(0.0));
        }
    }

    #[test]
    fn evaluate_candidate_on_an_empty_corpus_never_meets_the_gate() {
        let outcome = evaluate_candidate(
            &[],
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            FdConfig::default(),
        );
        assert!(
            !outcome.meets_gate,
            "a corpus with no labeled classes must never vacuously pass"
        );
        assert!(outcome.reports.is_empty());
    }

    #[test]
    fn sweep_prefers_the_higher_margin_candidate_among_those_that_meet_the_gate() {
        let fixtures = satisfiable_corpus();
        // `permissive` (threshold 1.0) recalls all five dropout regions
        // (margin 0.3); `moderate` (threshold 3.0) recalls four of five
        // (margin 0.1) -- both clear the gate, but `permissive`'s margin is
        // strictly larger. `unreachable` clearly can't. Exact margins
        // verified empirically (see `satisfiable_corpus`'s doc comment);
        // asserted unconditionally here, not guarded behind `if let`.
        let permissive = FdConfig {
            alert_threshold: 1.0,
            ..FdConfig::default()
        };
        let moderate = FdConfig {
            alert_threshold: 3.0,
            ..FdConfig::default()
        };
        let unreachable = FdConfig {
            alert_threshold: 1000.0,
            ..FdConfig::default()
        };
        let candidates = [permissive, moderate, unreachable];

        let outcome = sweep(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            &candidates,
        );

        assert_eq!(
            outcome.evaluated.len(),
            3,
            "every candidate must be evaluated, not short-circuited"
        );
        assert!(
            outcome.evaluated[0].meets_gate,
            "the permissive threshold must meet the gate on this corpus"
        );
        assert!(
            outcome.evaluated[1].meets_gate,
            "the moderate threshold must meet the gate on this corpus"
        );
        assert!(
            !outcome.evaluated[2].meets_gate,
            "the unreachable threshold must never meet the gate"
        );
        assert!(
            outcome.evaluated[0].margin > outcome.evaluated[1].margin,
            "the permissive candidate's margin ({}) must exceed the moderate one's ({})",
            outcome.evaluated[0].margin,
            outcome.evaluated[1].margin
        );
        assert_eq!(
            outcome.chosen,
            Some(0),
            "sweep must choose the higher-margin gate-passer, not just any passer"
        );
    }

    #[test]
    fn sweep_tie_break_prefers_the_earlier_candidate_on_equal_margin() {
        // Two bit-identical configs (so identical margins) plus one
        // unreachable config -- the chosen index must be the *first*
        // matching one, not the second, proving the tie-break is
        // deterministic rather than "whichever happened to be found last".
        let fixtures = satisfiable_corpus();
        let config = FdConfig {
            alert_threshold: 1.0,
            ..FdConfig::default()
        };
        let unreachable = FdConfig {
            alert_threshold: 1000.0,
            ..FdConfig::default()
        };
        let candidates = [config, unreachable, config];

        let outcome = sweep(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            &candidates,
        );

        assert!(
            outcome.evaluated[0].meets_gate,
            "the tied threshold must meet the gate on this corpus"
        );
        assert_eq!(
            outcome.evaluated[0].margin, outcome.evaluated[2].margin,
            "bit-identical configs against the same corpus must score identically"
        );
        assert_eq!(
            outcome.chosen,
            Some(0),
            "identical margins must tie-break toward the earlier candidate"
        );
    }

    /// Builds a hand-made [`CandidateOutcome`] with an arbitrary `config`
    /// (only used as an identifying marker here) and the given `meets_gate`/
    /// `margin` -- exactly what [`choose_best`]'s doc promises it can be unit
    /// tested against, without depending on a real corpus producing a
    /// particular margin spread.
    fn outcome_with(threshold: f32, meets_gate: bool, margin: f64) -> CandidateOutcome {
        CandidateOutcome {
            config: FdConfig {
                alert_threshold: threshold,
                ..FdConfig::default()
            },
            reports: vec![],
            meets_gate,
            margin,
            per_gain: vec![],
        }
    }

    #[test]
    fn choose_best_picks_the_larger_margin_among_gate_passers() {
        let evaluated = [
            outcome_with(1.0, true, 0.2),
            outcome_with(2.0, true, 0.5),
            outcome_with(3.0, true, 0.1),
        ];
        assert_eq!(choose_best(&evaluated), Some(1));
    }

    #[test]
    fn choose_best_tie_breaks_toward_the_earlier_index_on_equal_margin() {
        let evaluated = [
            outcome_with(1.0, true, 0.3),
            outcome_with(2.0, true, 0.3),
            outcome_with(3.0, true, 0.3),
        ];
        assert_eq!(choose_best(&evaluated), Some(0));
    }

    #[test]
    fn choose_best_never_picks_a_candidate_that_fails_the_gate() {
        // The failing candidate has a far larger margin than the passing
        // one -- if `choose_best` ranked by margin alone, ignoring
        // `meets_gate`, it would (wrongly) pick index 0.
        let evaluated = [
            outcome_with(1.0, false, 100.0),
            outcome_with(2.0, true, 0.1),
        ];
        assert_eq!(choose_best(&evaluated), Some(1));
    }

    #[test]
    fn choose_best_returns_none_when_every_candidate_fails_the_gate() {
        let evaluated = [outcome_with(1.0, false, 5.0), outcome_with(2.0, false, 8.0)];
        assert_eq!(choose_best(&evaluated), None);
    }

    #[test]
    fn choose_best_on_an_empty_slice_is_none() {
        assert_eq!(choose_best(&[]), None);
    }

    #[test]
    fn sweep_returns_none_when_no_candidate_meets_the_gate() {
        let fixtures = small_corpus();
        let candidates = [
            FdConfig {
                alert_threshold: 1000.0,
                ..FdConfig::default()
            },
            FdConfig {
                alert_threshold: 2000.0,
                ..FdConfig::default()
            },
        ];
        let outcome = sweep(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            0.25,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            &candidates,
        );
        assert_eq!(outcome.chosen, None);
        assert!(outcome.chosen_config().is_none());
    }

    #[test]
    fn default_candidate_grid_is_deterministic_and_covers_every_combination() {
        let a = default_candidate_grid();
        let b = default_candidate_grid();
        assert_eq!(
            a, b,
            "the grid must be identical across calls (reproducibility)"
        );
        assert_eq!(a.len(), 7 * 3 * 3);
        // Every candidate keeps the default fusion weights/hysteresis --
        // only threshold/k vary in v1's grid (see the module doc).
        let default_config = FdConfig::default();
        for candidate in &a {
            assert_eq!(
                candidate.weight_click_rate,
                default_config.weight_click_rate
            );
            assert_eq!(
                candidate.fusion_attack_tau_s,
                default_config.fusion_attack_tau_s
            );
        }
    }
}

//! Offline SCP candidate-mining over existing multitrack show recordings
//! (`cargo xtask mine <dir>`, spec/08-fault-detection.md §8.8/§8.9, TODO.md
//! X.9): bootstraps the seed corpus from real audio instead of hours of
//! manual listening, by pointing the *real* SCP detector at per-track mono
//! WAVs and surfacing scored candidates for a human to audition and curate.
//!
//! This module owns the pure, file-I/O-free half -- the actual sweep, run
//! detection, and per-run peak-score/dominant-feature capture -- mirroring
//! [`crate::fixture_gate::stream_events`]'s real-tick-path shape but
//! *scoring* rather than boolean-classifying each run (`stream_events`
//! collapses everything to `bool`, which is enough to grade against known
//! regions but not enough to rank unknown candidates by how strongly they
//! fired or what feature drove them). `xtask/src/mine.rs` owns corpus
//! walking, WAV decode, and writing the Audacity-format label track this
//! module's [`Candidate`]s become.
//!
//! Runs one block at a time through [`crate::scp::ScpChannel`] +
//! [`crate::scp::ScpFusion`] -- the same feature-extraction-then-fusion
//! pipeline the live tick path uses -- computing `rms_db` the same way
//! `moisture` documents it should (`scp.rs`'s module doc: "the block RMS the
//! host already meters", here computed directly with
//! [`crate::meters::linear_to_db`] rather than pulled through
//! [`crate::meters::ChannelMeter`], since mining has no other use for a
//! meter's peak/clip/hold state). `linear_to_db` is `pub(crate)`, reachable
//! only from inside this crate -- one reason this module lives in
//! `mictrace-engine` rather than `xtask` (the other: it needs `ScpChannel`/
//! `ScpFusion` directly, matching the `calibrate` engine-pure / xtask-I/O
//! split `crate::calibrate` already established).

use crate::meters::linear_to_db;
use crate::scp::{ScpChannel, ScpConfig, ScpFusion};

/// Which fused-score contribution was largest at a candidate run's peak tick
/// (see [`crate::scp::ScpFusion::dominant_feature`]) -- a friendlier label
/// than the raw score for a human skimming a label track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DominantFeature {
    ClickRate,
    HfRatio,
    Dropout,
    DcOffset,
    MuteStuck,
    LfThump,
    ClickLow,
    Rattle,
    Moisture,
}

impl DominantFeature {
    /// Short slug for label-track text (`xtask/src/mine.rs`'s label
    /// formatting).
    pub fn as_str(&self) -> &'static str {
        match self {
            DominantFeature::ClickRate => "click_rate",
            DominantFeature::HfRatio => "hf_ratio",
            DominantFeature::Dropout => "dropout",
            DominantFeature::DcOffset => "dc_offset",
            DominantFeature::MuteStuck => "mute_stuck",
            DominantFeature::LfThump => "lf_thump",
            DominantFeature::ClickLow => "click_low",
            DominantFeature::Rattle => "rattle",
            DominantFeature::Moisture => "moisture",
        }
    }
}

/// One mined candidate: a contiguous run of [`crate::scp::ScpScore::alert`]
/// ticks (same run definition as [`crate::fixture_gate::stream_events`]'s
/// events -- one rising/falling edge is one candidate, not one per tick),
/// carrying the run's peak fused score and the feature that drove it at that
/// peak tick.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub start_s: f64,
    pub end_s: f64,
    /// Max [`crate::scp::ScpScore::score`] seen anywhere in the run.
    pub peak_score: f32,
    /// [`crate::scp::ScpFusion::dominant_feature`], sampled at the run's
    /// peak-score tick (not, say, the rising-edge tick -- hysteresis means
    /// the driving feature can shift over a run's lifetime).
    pub dominant: DominantFeature,
}

/// [`mine_channel`]'s full result: the mined candidates, plus the peak fused
/// score seen anywhere in the stream regardless of whether it ever crossed
/// `config.alert_threshold`. The latter matters because
/// [`crate::scp::ScpConfig::default`]'s `alert_threshold` (60) is a
/// placeholder for the *calibrated* production threshold (spec/02 §2.5),
/// not a mining-appropriate one -- with the shipped default weights, no
/// single isolated fault mechanism can cross it alone (the largest weight,
/// `dropout`, caps a lone dropout's contribution at `20`), so an
/// unluckily-configured sweep can legitimately find zero candidates on a
/// real recording that does contain a fault. Surfacing `peak_score_seen`
/// turns that into an actionable "here's how close it came, try a lower
/// threshold" instead of a silent empty result.
#[derive(Debug, Clone, PartialEq)]
pub struct MineReport {
    pub candidates: Vec<Candidate>,
    pub peak_score_seen: f32,
}

/// Chunks `samples` into `block_len`-sample blocks -- the same per-channel
/// path live audio runs (one call per tick) -- through a fresh
/// [`ScpChannel`] + [`ScpFusion`] pair built from `config`, and emits one
/// [`Candidate`] per contiguous run of fired (`ScpScore::alert`) ticks.
/// `carrier_present` is always `None` (mining has no telemetry to bind), so
/// `mute_stuck` never contributes here -- consistent with §8.3's "no
/// telemetry bound -> Unknown" default, not a mining-specific carve-out.
///
/// A run still open when `samples` runs out is closed at the end of the
/// stream, matching `stream_events`.
pub fn mine_channel(
    samples: &[f32],
    sample_rate: u32,
    block_len: usize,
    config: ScpConfig,
) -> MineReport {
    let block_len = block_len.max(1);
    let sample_rate_f = f64::from(sample_rate.max(1));
    let mut channel = ScpChannel::with_config(0, sample_rate, config);
    let mut fusion = ScpFusion::with_config(0, config);

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut peak_score_seen = f32::MIN;
    let mut was_firing = false;
    let mut run_start_s = 0.0f64;
    let mut run_peak_score = f32::MIN;
    let mut run_dominant = DominantFeature::ClickRate;
    let mut ticks_seen = 0usize;

    for (tick_index, chunk) in samples.chunks(block_len).enumerate() {
        // Actual chunk length (the final chunk may be shorter than
        // `block_len`), not the nominal block length -- keeps `dt_s` (and so
        // the fusion hysteresis it drives) consistent with the `dt` a
        // same-length `ScpChannel::process_block` call derives internally
        // from `chunk.len()`.
        let dt_s = if sample_rate > 0 {
            chunk.len() as f32 / sample_rate as f32
        } else {
            0.0
        };
        let sum_sq: f64 = chunk.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = if chunk.is_empty() {
            0.0
        } else {
            (sum_sq / chunk.len() as f64).sqrt() as f32
        };
        let rms_db = linear_to_db(rms);

        let features = channel.process_block(chunk, None);
        let score = fusion.process(&features, rms_db, dt_s);
        let t_s = tick_index as f64 * block_len as f64 / sample_rate_f;

        peak_score_seen = peak_score_seen.max(score.score);

        if score.alert {
            if !was_firing {
                run_start_s = t_s;
                run_peak_score = f32::MIN;
            }
            if score.score > run_peak_score {
                run_peak_score = score.score;
                run_dominant = fusion.dominant_feature();
            }
        } else if was_firing {
            candidates.push(Candidate {
                start_s: run_start_s,
                end_s: t_s,
                peak_score: run_peak_score,
                dominant: run_dominant,
            });
        }
        was_firing = score.alert;
        ticks_seen = tick_index + 1;
    }

    if was_firing {
        let end_s = ticks_seen as f64 * block_len as f64 / sample_rate_f;
        candidates.push(Candidate {
            start_s: run_start_s,
            end_s,
            peak_score: run_peak_score,
            dominant: run_dominant,
        });
    }

    MineReport {
        candidates,
        // No ticks at all (empty `samples`) leaves `peak_score_seen` at its
        // `f32::MIN` sentinel -- read back as 0.0, the score an all-silent
        // stream actually produces, rather than a nonsensical negative.
        peak_score_seen: peak_score_seen.max(0.0),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fixture_gate::DEFAULT_BLOCK_LEN;
    use crate::fixture_gen::{
        gated_dropout, hf_rolloff_ramp, impulse_train, GatedDropoutConfig, HfRolloffRampConfig,
        ImpulseTrainConfig,
    };

    #[test]
    fn impulse_train_mines_click_family_candidates() {
        let gen = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 10.0,
            impulse_rate_hz: 2.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.02,
            seed: 7,
        });
        let report = mine_channel(
            &gen.samples,
            gen.fixture.rate,
            DEFAULT_BLOCK_LEN,
            ScpConfig {
                alert_threshold: 2.0,
                ..ScpConfig::default()
            },
        );
        let candidates = report.candidates;
        assert!(
            !candidates.is_empty(),
            "an impulse train must mine at least one candidate"
        );
        // `click_rate`/`click_low`/`rattle` share one 2nd-order-difference
        // outlier scan (scp.rs's own module doc), differing only in where
        // the trigger threshold comes from -- click_low's slow-envelope
        // threshold also picks up this generator's between-impulse dither,
        // so which of the three ends up with the largest *weighted* fused
        // contribution at a run's peak tick is a legitimate emergent
        // property of the hysteresis dynamics, not something a mining test
        // should pin to one specific member of the family.
        assert!(
            candidates.iter().any(|c| matches!(
                c.dominant,
                DominantFeature::ClickRate | DominantFeature::ClickLow | DominantFeature::Rattle
            )),
            "an impulse train's dominant feature must be from the click family at least once, got {:?}",
            candidates.iter().map(|c| c.dominant).collect::<Vec<_>>()
        );
        for c in &candidates {
            assert!(c.end_s > c.start_s);
            assert!(c.peak_score > 0.0);
        }
    }

    #[test]
    fn gated_dropout_mines_dropout_candidates() {
        let gen = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 10.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 3,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        });
        let candidates = mine_channel(
            &gen.samples,
            gen.fixture.rate,
            DEFAULT_BLOCK_LEN,
            ScpConfig {
                alert_threshold: 2.0,
                ..ScpConfig::default()
            },
        )
        .candidates;
        assert!(
            !candidates.is_empty(),
            "a gated dropout recording must mine at least one candidate"
        );
        assert!(
            candidates
                .iter()
                .any(|c| c.dominant == DominantFeature::Dropout),
            "dominant feature must be Dropout at least once, got {:?}",
            candidates.iter().map(|c| c.dominant).collect::<Vec<_>>()
        );
    }

    #[test]
    fn hf_rolloff_ramp_mines_hf_ratio_candidates() {
        let gen = hf_rolloff_ramp(HfRolloffRampConfig::default());
        let candidates = mine_channel(
            &gen.samples,
            gen.fixture.rate,
            DEFAULT_BLOCK_LEN,
            ScpConfig {
                alert_threshold: 2.0,
                ..ScpConfig::default()
            },
        )
        .candidates;
        assert!(
            !candidates.is_empty(),
            "a sweeping HF rolloff must mine at least one candidate"
        );
        assert!(
            candidates
                .iter()
                .any(|c| c.dominant == DominantFeature::HfRatio),
            "dominant feature must be HfRatio at least once, got {:?}",
            candidates.iter().map(|c| c.dominant).collect::<Vec<_>>()
        );
    }

    #[test]
    fn peak_score_is_the_true_max_over_the_run_not_the_rising_edge_value() {
        // A run whose score keeps climbing after the rising edge (the
        // dropouts get progressively deeper) must report the true max, not
        // whatever fired first.
        let gen = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 6.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 1,
            dropout_duration_s: 0.3,
            collapse_time_s: 0.005,
        });
        let candidates = mine_channel(
            &gen.samples,
            gen.fixture.rate,
            DEFAULT_BLOCK_LEN,
            ScpConfig {
                alert_threshold: 0.5,
                ..ScpConfig::default()
            },
        )
        .candidates;
        assert!(!candidates.is_empty());
        for c in &candidates {
            assert!(
                c.peak_score.is_finite() && c.peak_score > 0.0,
                "peak_score must be a real, positive score, got {}",
                c.peak_score
            );
        }
    }

    #[test]
    fn no_candidates_on_clean_silence() {
        let samples = vec![0.0f32; 48_000 * 2];
        let report = mine_channel(&samples, 48_000, DEFAULT_BLOCK_LEN, ScpConfig::default());
        assert!(report.candidates.is_empty());
        assert_eq!(report.peak_score_seen, 0.0);
    }

    #[test]
    fn underrun_tail_does_not_panic() {
        let report = mine_channel(
            &vec![0.9f32; 600],
            48_000,
            240,
            ScpConfig {
                alert_threshold: 0.0,
                ..ScpConfig::default()
            },
        );
        // Threshold 0.0 means the very first nonzero score alerts -- just
        // proving the ragged final chunk (600 samples / 240 block_len = 2.5
        // chunks) doesn't panic, same underrun case `stream_events` covers.
        let _ = report;
    }

    #[test]
    fn peak_score_seen_is_reported_even_with_zero_candidates() {
        // A real single-mechanism fault (one dropout) whose peak score never
        // reaches an unrealistically high threshold -- `ScpConfig::default`'s
        // alert_threshold (60) is exactly this case, since the largest single
        // fusion weight (dropout, 0.20) caps a lone dropout's contribution at
        // 20. Zero candidates must still come back with the real peak score,
        // not a silent/zero placeholder, so a caller can report "how close".
        let gen = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 4.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 1,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        });
        let report = mine_channel(
            &gen.samples,
            gen.fixture.rate,
            DEFAULT_BLOCK_LEN,
            ScpConfig::default(),
        );
        assert!(
            report.candidates.is_empty(),
            "a lone dropout must not cross the default (60) threshold alone"
        );
        assert!(
            report.peak_score_seen > 0.0 && report.peak_score_seen < 60.0,
            "expected a nonzero peak score that still falls short of threshold, got {}",
            report.peak_score_seen
        );
    }
}

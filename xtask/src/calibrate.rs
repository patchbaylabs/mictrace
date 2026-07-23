//! `cargo xtask calibrate` (spec/08-fault-detection.md §8.8, TODO.md M3.7).
//!
//! The sweep mechanism itself -- "evaluate one `FdConfig` against the whole
//! corpus", "pick the highest-margin candidate that clears the §8.8
//! acceptance gate for every class" -- lives in
//! `mictrace_engine::calibrate` (M3.7's engine half): it's pure, file-I/O-
//! free, and exercised by its own unit tests against in-memory fixtures.
//! This module is the repo-automation half: read `fixtures.lock` + the
//! synced corpus cache, run that sweep, and turn the result into the
//! checked-in `fd_defaults.rs` -- codegen and provenance hashing are
//! xtask's job, not an engine-crate concern (AGENTS.md's dependency
//! direction; `mictrace-engine` has no business writing Rust source files).
//!
//! Two modes:
//! - `cargo xtask calibrate` sweeps the corpus and **writes**
//!   `crates/mictrace-engine/src/fd_defaults.rs`.
//! - `cargo xtask calibrate --check` re-runs the same sweep and compares the
//!   result against what's already checked in, **without writing** --
//!   `fd_defaults.rs` is a reproducible build artifact (spec/08 §8.8:
//!   "Hand-edited constants are rejected in review"), and this is how CI
//!   proves nobody hand-edited it since the last real regeneration.
//!
//! ## Level-robust calibration (TODO.md X.12 part 4)
//!
//! The sweep itself (`mictrace_engine::calibrate::sweep`/`evaluate_candidate`)
//! now scores every candidate against the corpus re-scaled at every offset in
//! [`mictrace_engine::calibrate::CALIBRATION_GAIN_SWEEP_DB`], and only
//! chooses a candidate that clears the §8.8 acceptance gate at *every*
//! offset -- this module doesn't pass the axis in (it's baked into the
//! engine sweep so there's exactly one definition), but does record it in
//! the generated provenance header, alongside the corpus hash, so it's
//! visible what range a shipped `fd_defaults.rs` was actually proven robust
//! across.
//!
//! ## Staying green without the corpus
//!
//! `fixtures.lock` pins a real `mictrace-fixtures` revision (M0.6), but that
//! revision is scaffold-only -- no audio -- until M3.4 (recording the seed
//! corpus) lands, which is a ⛔ HUMAN task not done yet. Per AGENTS.md /
//! TODO.md's own M3.7 note, both modes must stay green in that state: an
//! unconfigured or unsynced corpus is a loud skip, not a failure, in either
//! mode -- exactly the precedent `fixture_gate.rs`'s `GateOutcome::Skipped`
//! and its integration test already set for M3.2. Consequently no
//! `fd_defaults.rs` is checked in by this commit: one can't be honestly
//! generated -- with genuine corpus-hash provenance -- without a real
//! corpus to sweep. The first real run of `cargo xtask calibrate`, once
//! M3.4 lands, both creates that file and gives `--check` something to
//! verify from then on.

use crate::fixtures_lock::FixturesLock;
use mictrace_engine::calibrate::{
    default_candidate_grid, sweep, CandidateOutcome, CALIBRATION_GAIN_SWEEP_DB,
};
use mictrace_engine::fd::FdConfig;
use mictrace_engine::fixture_gate::{
    is_corpus_synced, load_corpus, ACCEPTANCE_MIN_PRECISION, ACCEPTANCE_MIN_RECALL,
    DEFAULT_BLOCK_LEN, DEFAULT_OVERLAP_TOLERANCE_S,
};
use std::fmt::Write as _;
use std::path::Path;

const USAGE: &str = "usage: cargo xtask calibrate [--check]\n\
    \x20 (no flags)  sweep the synced corpus and write crates/mictrace-engine/src/fd_defaults.rs\n\
    \x20 --check     CI mode: verify fd_defaults.rs is reproducible from the pinned corpus, without writing";

/// Where `fixtures.lock` lives, relative to the repo root (xtask is always
/// invoked from there via `cargo xtask`, same assumption `fixture.rs` makes
/// for `fixtures.lock`/`.fixtures`).
const LOCK_PATH: &str = "fixtures.lock";
/// Where `cargo xtask fixture sync` caches the corpus, relative to the repo
/// root.
const CORPUS_ROOT: &str = ".fixtures";
/// Where the generated defaults file lives, relative to the repo root.
const DEFAULTS_PATH: &str = "crates/mictrace-engine/src/fd_defaults.rs";

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let check = parse_args(args)?;
    calibrate(
        Path::new(LOCK_PATH),
        Path::new(CORPUS_ROOT),
        Path::new(DEFAULTS_PATH),
        &default_candidate_grid(),
        check,
    )
}

fn parse_args(args: &[String]) -> anyhow::Result<bool> {
    match args {
        [] => Ok(false),
        [flag] if flag == "--check" => Ok(true),
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// Core implementation, parameterized over every path and the candidate
/// grid -- so tests can point it at a temp corpus/lock/defaults-file with a
/// small, fast, deterministic candidate list instead of the real repo
/// layout and the full production grid.
fn calibrate(
    lock_path: &Path,
    corpus_root: &Path,
    defaults_path: &Path,
    candidates: &[FdConfig],
    check: bool,
) -> anyhow::Result<()> {
    let lock = FixturesLock::load(lock_path)?;

    if !lock.is_configured() {
        println!(
            "cargo xtask calibrate: skipping -- fixtures.lock has no corpus configured yet \
             (repo = \"TBD\"); see TODO.md M0.6. Tests and CI stay green without the corpus \
             (spec/08-fault-detection.md §8.9)."
        );
        return Ok(());
    }
    if !is_corpus_synced(corpus_root) {
        println!(
            "cargo xtask calibrate: skipping -- no fixtures found under {} -- run \
             `cargo xtask fixture sync`; M3.4 (real bench recordings) hasn't landed yet \
             either, so even a fresh sync may be audio-less. Tests and CI stay green \
             without the corpus (spec/08-fault-detection.md §8.9).",
            corpus_root.display()
        );
        return Ok(());
    }

    let fixtures = load_corpus(corpus_root)
        .map_err(|e| anyhow::anyhow!("loading corpus at {}: {e}", corpus_root.display()))?;

    let outcome = sweep(
        &fixtures,
        DEFAULT_BLOCK_LEN,
        DEFAULT_OVERLAP_TOLERANCE_S,
        ACCEPTANCE_MIN_PRECISION,
        ACCEPTANCE_MIN_RECALL,
        candidates,
    );
    let chosen_index = outcome.chosen.ok_or_else(|| {
        anyhow::anyhow!(
            "no candidate among {} swept configs clears the §8.8 acceptance gate \
             (precision >= {ACCEPTANCE_MIN_PRECISION}, recall >= {ACCEPTANCE_MIN_RECALL}) for \
             every labeled class in the corpus -- widen the sweep grid, add fixtures, or \
             investigate the detector before shipping defaults from this corpus",
            candidates.len()
        )
    })?;
    let chosen = &outcome.evaluated[chosen_index];

    let source = generate_source(&lock, chosen);

    if check {
        verify(defaults_path, &source, &lock)
    } else {
        write(defaults_path, &source, &lock, chosen)
    }
}

fn verify(defaults_path: &Path, source: &str, lock: &FixturesLock) -> anyhow::Result<()> {
    let existing = std::fs::read_to_string(defaults_path).map_err(|e| {
        anyhow::anyhow!(
            "reading {}: {e} -- run `cargo xtask calibrate` (without --check) to generate it",
            defaults_path.display()
        )
    })?;

    if strip_generated_line(&existing) == strip_generated_line(source) {
        println!(
            "cargo xtask calibrate --check: {} is reproducible from the pinned corpus \
             ({}@{}, {})",
            defaults_path.display(),
            lock.repo,
            lock.revision,
            lock.content_hash
        );
        Ok(())
    } else {
        anyhow::bail!(
            "{} is out of date with the pinned corpus/sweep -- re-run `cargo xtask calibrate` \
             and commit the result. Hand-edited constants are rejected in review (spec/08 \
             §8.8); if a value must change, the corpus or the sweep must justify it.",
            defaults_path.display()
        )
    }
}

fn write(
    defaults_path: &Path,
    source: &str,
    lock: &FixturesLock,
    chosen: &CandidateOutcome,
) -> anyhow::Result<()> {
    if let Some(parent) = defaults_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("creating {}: {e}", parent.display()))?;
    }
    std::fs::write(defaults_path, source)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", defaults_path.display()))?;
    println!(
        "cargo xtask calibrate: wrote {} (corpus {}@{}, {} classes, alert_threshold={})",
        defaults_path.display(),
        lock.repo,
        lock.revision,
        chosen.reports.len(),
        chosen.config.alert_threshold,
    );
    Ok(())
}

/// Lines starting with `// generated:` (the wall-clock date stamp) are
/// provenance-only, not part of what makes the file "reproducible" -- the
/// corpus hash and chosen constants are what `--check` actually verifies.
/// Stripping this one line lets a `--check` run on a different calendar day
/// than the last real `cargo xtask calibrate` still pass.
fn strip_generated_line(source: &str) -> String {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("// generated:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders the checked-in `fd_defaults.rs`: a provenance header (corpus
/// pin, chosen operating point's per-class scores) followed by a `const
/// DEFAULTS: FdConfig` with the sweep's chosen field values.
fn generate_source(lock: &FixturesLock, chosen: &CandidateOutcome) -> String {
    let mut out = String::new();
    let config = chosen.config;

    let _ = writeln!(
        out,
        "// GENERATED FILE -- do not hand-edit (spec/08-fault-detection.md §8.8)."
    );
    let _ = writeln!(out, "//");
    let _ = writeln!(
        out,
        "// Produced by `cargo xtask calibrate`: a sweep of candidate `FdConfig`s"
    );
    let _ = writeln!(
        out,
        "// (crates/mictrace-engine/src/calibrate.rs's `default_candidate_grid`) scored"
    );
    let _ = writeln!(
        out,
        "// against the seed fixture corpus, selecting the point with the largest margin"
    );
    let _ = writeln!(
        out,
        "// above the §8.8 acceptance gate (precision >= {ACCEPTANCE_MIN_PRECISION}, recall >= \
         {ACCEPTANCE_MIN_RECALL}) for every labeled fault class. Hand-edited constants are"
    );
    let _ = writeln!(
        out,
        "// rejected in review -- if a value here must change, the corpus \
         (mictrace-fixtures) or"
    );
    let _ = writeln!(
        out,
        "// the sweep (calibrate.rs) must justify it, then re-run `cargo xtask calibrate`."
    );
    let _ = writeln!(out, "//");
    let _ = writeln!(out, "// corpus: {}@{}", lock.repo, lock.revision);
    let _ = writeln!(out, "// corpus_hash: {}", lock.content_hash);
    let _ = writeln!(
        out,
        "// gain_sweep_db: {} -- every candidate below was required to clear the gate at",
        format_gain_axis()
    );
    let _ = writeln!(
        out,
        "// *every* one of these offsets (TODO.md X.12 part 4), not just the corpus's own"
    );
    let _ = writeln!(
        out,
        "// recorded (0 dB) level; the per-class scores that follow are that 0 dB run's own."
    );
    let _ = writeln!(out, "// generated: {}", today_utc_date());
    let _ = writeln!(out, "//");
    let _ = writeln!(out, "// per-class scores at the chosen operating point:");
    for report in &chosen.reports {
        let _ = writeln!(
            out,
            "//   {}: precision={:.3} recall={:.3} (tp={} fp={} regions {}/{})",
            report.class,
            report.score.precision().unwrap_or(1.0),
            report.score.recall().unwrap_or(0.0),
            report.score.true_positives,
            report.score.false_positives,
            report.score.regions_hit,
            report.score.regions_total,
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "use crate::fd::FdConfig;");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "/// The calibrated defaults chosen by the sweep described in this file's header."
    );
    let _ = writeln!(out, "pub const DEFAULTS: FdConfig = FdConfig {{");
    let _ = writeln!(out, "    click_mad_k: {:?},", config.click_mad_k);
    let _ = writeln!(
        out,
        "    click_low_envelope_k: {:?},",
        config.click_low_envelope_k
    );
    let _ = writeln!(
        out,
        "    fusion_attack_tau_s: {:?},",
        config.fusion_attack_tau_s
    );
    let _ = writeln!(
        out,
        "    fusion_release_tau_s: {:?},",
        config.fusion_release_tau_s
    );
    let _ = writeln!(out, "    alert_threshold: {:?},", config.alert_threshold);
    let _ = writeln!(
        out,
        "    weight_click_rate: {:?},",
        config.weight_click_rate
    );
    let _ = writeln!(out, "    weight_hf_ratio: {:?},", config.weight_hf_ratio);
    let _ = writeln!(out, "    weight_dropout: {:?},", config.weight_dropout);
    let _ = writeln!(out, "    weight_dc_offset: {:?},", config.weight_dc_offset);
    let _ = writeln!(
        out,
        "    weight_mute_stuck: {:?},",
        config.weight_mute_stuck
    );
    let _ = writeln!(out, "    weight_lf_thump: {:?},", config.weight_lf_thump);
    let _ = writeln!(out, "    weight_click_low: {:?},", config.weight_click_low);
    let _ = writeln!(out, "    weight_rattle: {:?},", config.weight_rattle);
    let _ = writeln!(out, "    weight_moisture: {:?},", config.weight_moisture);
    let _ = writeln!(out, "}};");

    out
}

/// Renders [`CALIBRATION_GAIN_SWEEP_DB`] as `[-24.0, -18.0, ..., 6.0] dB` for
/// the provenance header -- a plain `{:?}` on the `[f32; N]` would work too,
/// but spelling out the unit inline keeps the header self-explanatory
/// without a reader having to chase the constant's own doc comment.
fn format_gain_axis() -> String {
    let values: Vec<String> = CALIBRATION_GAIN_SWEEP_DB
        .iter()
        .map(|db| format!("{db:.1}"))
        .collect();
    format!("[{}] dB", values.join(", "))
}

/// Today's date as `YYYY-MM-DD` (UTC), for the provenance header's
/// `generated:` line only -- never part of what `--check` compares (see
/// [`strip_generated_line`]). No `chrono` dependency for one non-load-
/// bearing timestamp; `civil_from_days` is Howard Hinnant's well-known
/// days-since-epoch -> proleptic-Gregorian-date algorithm.
fn today_utc_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mictrace_engine::fixture::{Fixture, Region, Source, SCHEMA_VER};
    use mictrace_engine::fixture_gen::{gated_dropout, GatedDropoutConfig};
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-xtask-calibrate-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_lock(dir: &Path, repo: &str) -> PathBuf {
        let path = dir.join("fixtures.lock");
        std::fs::write(
            &path,
            format!(
                "repo = \"{repo}\"\nrevision = \"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\"\n\
                 content_hash = \"sha256:abc123\"\n"
            ),
        )
        .unwrap();
        path
    }

    fn write_fixture(dir: &Path, class: &str, regions: Vec<Region>, samples: &[f32], rate: u32) {
        std::fs::create_dir_all(dir).unwrap();
        let fixture = Fixture {
            schema_ver: SCHEMA_VER,
            class: class.to_string(),
            regions,
            telemetry: vec![],
            mic: "test".to_string(),
            method: "test".to_string(),
            chain: "test".to_string(),
            rate,
            source: Source::Bench,
            license: "CC0".to_string(),
        };
        fixture.save(&dir.join("fixture.json")).unwrap();
        write_wav_i16(&dir.join("audio.wav"), rate, samples);
    }

    fn write_wav_i16(path: &Path, sample_rate: u32, samples: &[f32]) {
        let mut data = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            let i = (s.clamp(-1.0, 1.0) * 32_767.0) as i16;
            data.extend_from_slice(&i.to_le_bytes());
        }
        let byte_rate = sample_rate * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).unwrap();
    }

    /// A satisfiable synthetic corpus: one dropout fault fixture, one clean
    /// fixture with no spurious energy -- a permissive threshold clears the
    /// gate cleanly, an unreachable one never does. Mirrors
    /// `mictrace_engine::calibrate`'s own test corpus.
    fn small_corpus_dir(root: &Path) {
        let dropout = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 8.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 2,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        });
        write_fixture(
            &root.join("faults/pilot-loss-squelch-mute/001-test"),
            &dropout.fixture.class,
            dropout.fixture.regions,
            &dropout.samples,
            dropout.fixture.rate,
        );
        write_fixture(
            &root.join("clean/silence/001-test"),
            "clean",
            vec![],
            &vec![0.0f32; 48_000 * 4],
            48_000,
        );
    }

    fn permissive_candidates() -> Vec<FdConfig> {
        vec![
            FdConfig {
                alert_threshold: 1000.0,
                ..FdConfig::default()
            },
            FdConfig {
                alert_threshold: 1.0,
                ..FdConfig::default()
            },
        ]
    }

    #[test]
    fn parse_args_accepts_no_flags_or_check() {
        assert!(!parse_args(&[]).unwrap());
        assert!(parse_args(&["--check".to_string()]).unwrap());
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        assert!(parse_args(&["--bogus".to_string()]).is_err());
        assert!(parse_args(&["--check".to_string(), "extra".to_string()]).is_err());
    }

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(19_922), (2024, 7, 18));
    }

    #[test]
    fn strip_generated_line_removes_only_the_date_line() {
        let source = "// corpus_hash: abc\n// generated: 2024-01-01\nfn x() {}\n";
        let stripped = strip_generated_line(source);
        assert!(!stripped.contains("generated:"));
        assert!(stripped.contains("corpus_hash: abc"));
        assert!(stripped.contains("fn x() {}"));
    }

    #[test]
    fn calibrate_skips_cleanly_when_the_lock_is_unconfigured() {
        let dir = temp_dir("unconfigured-lock");
        let lock_path = write_lock(&dir, "TBD");
        let defaults_path = dir.join("fd_defaults.rs");

        calibrate(
            &lock_path,
            &dir.join(".fixtures"),
            &defaults_path,
            &permissive_candidates(),
            false,
        )
        .expect("an unconfigured lock must skip, not error");
        assert!(!defaults_path.exists(), "nothing should be written");
    }

    #[test]
    fn calibrate_skips_cleanly_when_the_corpus_is_unsynced() {
        let dir = temp_dir("unsynced-corpus");
        let lock_path = write_lock(&dir, "git@example.com:org/mictrace-fixtures.git");
        let defaults_path = dir.join("fd_defaults.rs");

        calibrate(
            &lock_path,
            &dir.join(".fixtures"), // never created
            &defaults_path,
            &permissive_candidates(),
            false,
        )
        .expect("an unsynced corpus must skip, not error");
        assert!(!defaults_path.exists());

        // --check must also stay green with nothing to check.
        calibrate(
            &lock_path,
            &dir.join(".fixtures"),
            &defaults_path,
            &permissive_candidates(),
            true,
        )
        .expect("--check must also skip cleanly without the corpus");
    }

    #[test]
    fn calibrate_errors_when_no_candidate_clears_the_gate() {
        let dir = temp_dir("no-candidate-clears-gate");
        let lock_path = write_lock(&dir, "git@example.com:org/mictrace-fixtures.git");
        let corpus_root = dir.join(".fixtures");
        small_corpus_dir(&corpus_root);
        let defaults_path = dir.join("fd_defaults.rs");

        let unreachable = vec![FdConfig {
            alert_threshold: 100_000.0,
            ..FdConfig::default()
        }];
        let err = calibrate(
            &lock_path,
            &corpus_root,
            &defaults_path,
            &unreachable,
            false,
        )
        .expect_err("an unreachable-only grid must fail loudly, not write garbage defaults");
        assert!(err.to_string().contains("acceptance gate"));
        assert!(!defaults_path.exists());
    }

    #[test]
    fn calibrate_writes_a_defaults_file_with_provenance_and_check_confirms_it() {
        let dir = temp_dir("write-then-check");
        let lock_path = write_lock(&dir, "git@example.com:org/mictrace-fixtures.git");
        let corpus_root = dir.join(".fixtures");
        small_corpus_dir(&corpus_root);
        let defaults_path = dir.join("fd_defaults.rs");
        let candidates = permissive_candidates();

        calibrate(&lock_path, &corpus_root, &defaults_path, &candidates, false)
            .expect("a satisfiable corpus/grid must write successfully");

        let written = std::fs::read_to_string(&defaults_path).unwrap();
        assert!(written.contains("GENERATED FILE"));
        assert!(written.contains("corpus_hash: sha256:abc123"));
        assert!(written.contains("pub const DEFAULTS: FdConfig"));
        assert!(written.contains("alert_threshold: 1.0"));

        calibrate(&lock_path, &corpus_root, &defaults_path, &candidates, true)
            .expect("re-running the identical sweep must verify as reproducible");
    }

    #[test]
    fn calibrate_check_fails_on_hand_edited_drift() {
        let dir = temp_dir("check-detects-drift");
        let lock_path = write_lock(&dir, "git@example.com:org/mictrace-fixtures.git");
        let corpus_root = dir.join(".fixtures");
        small_corpus_dir(&corpus_root);
        let defaults_path = dir.join("fd_defaults.rs");
        let candidates = permissive_candidates();

        calibrate(&lock_path, &corpus_root, &defaults_path, &candidates, false).unwrap();

        // Simulate a hand-edit: tweak a constant in the checked-in file.
        let mut written = std::fs::read_to_string(&defaults_path).unwrap();
        written = written.replace("alert_threshold: 1.0", "alert_threshold: 42.0");
        std::fs::write(&defaults_path, written).unwrap();

        let err = calibrate(&lock_path, &corpus_root, &defaults_path, &candidates, true)
            .expect_err("a hand-edited defaults file must fail --check");
        assert!(err.to_string().contains("out of date"));
    }

    #[test]
    fn calibrate_check_without_an_existing_file_errors_with_guidance() {
        let dir = temp_dir("check-missing-file");
        let lock_path = write_lock(&dir, "git@example.com:org/mictrace-fixtures.git");
        let corpus_root = dir.join(".fixtures");
        small_corpus_dir(&corpus_root);
        let defaults_path = dir.join("fd_defaults.rs"); // never written

        let err = calibrate(
            &lock_path,
            &corpus_root,
            &defaults_path,
            &permissive_candidates(),
            true,
        )
        .expect_err("--check against a corpus with no generated file yet must error");
        assert!(err.to_string().contains("cargo xtask calibrate"));
    }

    #[test]
    fn generated_source_is_deterministic_modulo_the_date_line() {
        let dir = temp_dir("deterministic-source");
        let lock_path = write_lock(&dir, "git@example.com:org/mictrace-fixtures.git");
        let lock = FixturesLock::load(&lock_path).unwrap();
        let corpus_root = dir.join(".fixtures");
        small_corpus_dir(&corpus_root);
        let fixtures = load_corpus(&corpus_root).unwrap();
        let candidates = permissive_candidates();
        let outcome = sweep(
            &fixtures,
            DEFAULT_BLOCK_LEN,
            DEFAULT_OVERLAP_TOLERANCE_S,
            ACCEPTANCE_MIN_PRECISION,
            ACCEPTANCE_MIN_RECALL,
            &candidates,
        );
        let chosen = &outcome.evaluated[outcome.chosen.unwrap()];

        let a = generate_source(&lock, chosen);
        let b = generate_source(&lock, chosen);
        assert_eq!(
            strip_generated_line(&a),
            strip_generated_line(&b),
            "regenerating from the same corpus/config must be byte-identical apart \
             from the date stamp"
        );
    }
}

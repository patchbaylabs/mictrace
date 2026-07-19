//! Fixture gate integration test (spec/02-audio-engine.md §2.9, spec/08-fault-
//! detection.md §8.9's "programmatic consumption" #1): walks the synced
//! `mictrace-fixtures` corpus cache (`.fixtures/` at the repo root, fetched by
//! `cargo xtask fixture sync`, pinned by `fixtures.lock`), streams every WAV
//! found through the real engine tick path, and asserts per-class
//! precision/recall against the §8.8 acceptance gate (precision ≥ 0.9,
//! recall ≥ 0.8).
//!
//! `scp.rs` -- the real detector -- doesn't exist yet (lands in M3.5), and
//! `fixtures.lock` today pins a scaffold-only revision of the corpus with no
//! audio in it yet (M3.4 is the human task that records the seed corpus). So
//! in *this* repo state the corpus reads as unsynced/empty either way, and
//! this test exercises only the "skip with a loud warning" path -- which is
//! exactly the AGENTS.md/task contract: tests and CI must stay green without
//! the corpus. `crates/mictrace-engine/src/fixture_gate.rs`'s unit tests
//! cover the harness's actual scoring behavior against a synthetic in-memory
//! corpus, since that doesn't depend on `mictrace-fixtures` existing at all.
//!
//! Once M3.5 lands `scp.rs` and M3.4 lands real recordings, swap
//! `placeholder_detector` below for the real fused-score threshold crossing.

use mictrace_engine::fixture_gate::{
    run_fixture_gate, GateOutcome, ACCEPTANCE_MIN_PRECISION, ACCEPTANCE_MIN_RECALL,
    DEFAULT_BLOCK_LEN, DEFAULT_OVERLAP_TOLERANCE_S,
};
use std::path::{Path, PathBuf};

/// `.fixtures/` lives at the repo root; this crate's manifest is two levels
/// down (`crates/mictrace-engine`).
fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.fixtures")
}

#[test]
fn fixture_gate_runs_against_the_synced_corpus_or_skips_with_a_warning() {
    let root = corpus_root();

    let outcome = run_fixture_gate(
        &root,
        DEFAULT_BLOCK_LEN,
        DEFAULT_OVERLAP_TOLERANCE_S,
        || {
            // Placeholder until M3.5's scp.rs lands: never fires. Real per-class
            // precision/recall assertions only matter once this is the real
            // fused SCP score crossing its threshold.
            |_block: &[f32]| false
        },
    )
    .expect("the harness itself must not error on a missing/empty corpus");

    match outcome {
        GateOutcome::Skipped { reason } => {
            eprintln!(
                "WARNING: fixture gate skipped -- {reason}\n\
                 (expected until M3.4 lands real recordings and M3.5 lands scp.rs)"
            );
        }
        GateOutcome::Complete { reports } => {
            assert!(
                !reports.is_empty(),
                "a non-empty corpus must produce at least one class report"
            );
            for report in &reports {
                let precision = report.score.precision().unwrap_or(1.0);
                let recall = report.score.recall().unwrap_or(0.0);
                assert!(
                    report.meets(ACCEPTANCE_MIN_PRECISION, ACCEPTANCE_MIN_RECALL),
                    "class {:?} fails the spec/08 §8.8 acceptance gate: \
                     precision {precision:.3} (need >= {ACCEPTANCE_MIN_PRECISION}), \
                     recall {recall:.3} (need >= {ACCEPTANCE_MIN_RECALL})",
                    report.class,
                );
            }
        }
    }
}

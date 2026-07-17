//! Criterion bench for M2.9: replay write throughput, 128 channels sustained
//! (spec/02-audio-engine.md §2.3 storage + the §2.8 bench list). Each
//! iteration appends one ~5ms tick block (240 frames) to 128 full-size
//! (300 s, 28.8 MB) in-RAM replay rings — exactly the per-tick replay work
//! T1 does after draining capture. Every ring is pre-filled to capacity
//! during setup, so measured appends are the steady-state case: pure
//! wraparound index arithmetic and atomic stores, not first-touch
//! allocation.
//!
//! CI (`.github/workflows/ci.yml`'s `bench-compare` job) runs this with
//! `--output-format bencher`, wired identically to the M1.11 tick bench:
//! (1) hard-fail past the spec CPU budget ceiling of 1,250,000 ns — replay
//! append runs *inside* the same 5 ms tick the budget covers
//! (01-architecture.md §CPU budget), so 25% of one tick bounds it a
//! fortiori; (2) a non-fatal warning past 150% of
//! `benches/replay_write_baseline_ns.txt`'s last known-good figure. Shared
//! CI runners are too noisy for a hard percentage-regression gate.

use criterion::{criterion_group, criterion_main, Criterion};
use mictrace_engine::replay::{ReplayWriter, REPLAY_SECONDS};

const CHANNEL_COUNT: usize = 128;
const BLOCK_LEN: usize = 240; // ~5ms @ 48kHz, matching the tick bench
const SAMPLE_RATE: u32 = 48_000;

fn bench_replay_write(c: &mut Criterion) {
    let mut writers: Vec<ReplayWriter> = (0..CHANNEL_COUNT)
        .map(|_| {
            ReplayWriter::create(SAMPLE_RATE)
                .expect("create full-size replay ring")
                .0
        })
        .collect();

    // Pre-fill each ring to exactly its capacity (300 × 1 s blocks) so the
    // measured loop starts wrapped: wraparound arithmetic and re-stored
    // slots, not the ring's one-time init allocation.
    let prefill: Vec<f32> = (0..SAMPLE_RATE as usize)
        .map(|i| 0.3 * (i as f32 * 0.05).sin())
        .collect();
    for writer in &mut writers {
        for _ in 0..REPLAY_SECONDS {
            writer.append(&prefill);
        }
    }

    // One tick block per channel, per-channel phase like the tick bench's
    // refill(), so the f32→i16 conversion sees varied real values.
    let blocks: Vec<Vec<f32>> = (0..CHANNEL_COUNT)
        .map(|ch| {
            (0..BLOCK_LEN)
                .map(|i| 0.3 * ((ch as f32 + 1.0) * i as f32 * 0.05).sin())
                .collect()
        })
        .collect();

    c.bench_function("replay_write_128ch_tick_block", |b| {
        b.iter(|| {
            for (writer, block) in writers.iter_mut().zip(&blocks) {
                writer.append(criterion::black_box(block));
            }
        });
    });
}

criterion_group!(benches, bench_replay_write);
criterion_main!(benches);

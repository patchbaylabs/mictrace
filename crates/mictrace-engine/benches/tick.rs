//! Criterion bench for the worst-case tick load (spec/01-architecture.md §CPU
//! budget: ≤25% of one performance core for 128ch @ 48kHz). Feeds all 128
//! channels a full ~5ms block (240 frames) and mixes a 32-channel multi
//! selection, matching a realistic large show.
//!
//! CI (`.github/workflows/ci.yml`'s `bench-compare` job, M1.11) runs this with
//! `--output-format bencher`, then: (1) hard-fails if the mean tick time
//! exceeds the spec's CPU budget converted to an absolute per-tick ceiling
//! (25% of a 5 ms tick = 1,250,000 ns) — a stable, spec-grounded bar rather
//! than a percentage around one noisy machine's run; (2) prints a non-fatal
//! warning if it's regressed >50% versus `benches/baseline_ns.txt`'s last
//! known-good figure, as a heads-up to review and update that file when a
//! perf change is intentional. Shared CI runners are noisy enough that a hard
//! percentage-regression gate would be flaky.

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::EngineTick;

const CHANNEL_COUNT: usize = 128;
const BLOCK_LEN: usize = 240; // ~5ms @ 48kHz
const SAMPLE_RATE: u32 = 48_000;

fn refill(rings: &[SampleRing]) {
    for (ch, ring) in rings.iter().enumerate() {
        for i in 0..BLOCK_LEN {
            let phase = (ch as f32 + 1.0) * i as f32 * 0.05;
            ring.push(0.3 * phase.sin());
        }
    }
}

fn bench_full_tick(c: &mut Criterion) {
    let rings: Vec<SampleRing> = (0..CHANNEL_COUNT).map(|_| SampleRing::new(1024)).collect();
    let refs: Vec<&SampleRing> = rings.iter().collect();
    let mut tick = EngineTick::new(CHANNEL_COUNT, BLOCK_LEN, SAMPLE_RATE);
    // 32-channel multi selection: a realistic "listen to my group" mix.
    let selection = ListenSelection::multi((0..32u32).map(|c| (c, 0.7)));

    c.bench_function("tick_128ch_meters_and_mix", |b| {
        b.iter_batched(
            || refill(&rings),
            |()| {
                let (frames, out) = tick.run(&refs, &selection);
                std::hint::black_box(frames);
                std::hint::black_box(out);
            },
            BatchSize::SmallInput,
        );
    });
}

criterion_group!(benches, bench_full_tick);
criterion_main!(benches);

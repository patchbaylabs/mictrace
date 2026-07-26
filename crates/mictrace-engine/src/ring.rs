//! Lock-free SPSC ring buffer for the real-time audio path (spec/02-audio-engine.md
//! §2.2). One producer (the cpal RT callback) and one consumer (the engine tick)
//! share a ring; capacity is rounded up to a power of two and indices are
//! cache-line-padded to avoid false sharing between the two threads.
//!
//! Samples are stored as `AtomicU32` bit-patterns (`f32::to_bits`/`from_bits`)
//! rather than behind `UnsafeCell`, so every access — including the racy ones
//! that overwrite-oldest deliberately allows — is a genuine atomic operation
//! with no data race, and the crate stays free of `unsafe`.
//!
//! Overrun policy: when the ring is full, `push` overwrites the oldest unread
//! sample and increments a counter (surfaced in Diagnostics) rather than
//! blocking or dropping the newest data — RT threads must never block.

#[cfg(not(loom))]
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

#[cfg(loom)]
use loom::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crossbeam_utils::CachePadded;

/// Frames pre-allocated per channel ring (spec/01-architecture.md §sample path).
pub const DEFAULT_CAPACITY_FRAMES: usize = 8192;

pub struct SampleRing {
    buffer: Box<[AtomicU32]>,
    mask: usize,
    write: CachePadded<AtomicUsize>,
    read: CachePadded<AtomicUsize>,
    overruns: CachePadded<AtomicU64>,
}

impl SampleRing {
    /// Rounds `capacity` up to a power of two (minimum 2).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.next_power_of_two().max(2);
        let buffer = (0..capacity)
            .map(|_| AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buffer,
            mask: capacity - 1,
            write: CachePadded::new(AtomicUsize::new(0)),
            read: CachePadded::new(AtomicUsize::new(0)),
            overruns: CachePadded::new(AtomicU64::new(0)),
        }
    }

    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    /// Number of unread samples currently in the ring (best-effort snapshot).
    pub fn len(&self) -> usize {
        let write = self.write.load(Ordering::Acquire);
        let read = self.read.load(Ordering::Acquire);
        write.wrapping_sub(read)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Count of samples dropped because the ring was full when pushed.
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Zeroes the overrun counter (Diagnostics' "Reset stats" button) — lets
    /// an operator clear a one-time startup burst without restarting the
    /// session, so the counter reflects "since I last reset" rather than
    /// "since the process started." Never called from an RT thread, but
    /// `Relaxed` is fine either way: this only ever races the same producer
    /// that increments it, and losing/duplicating one increment around a
    /// reset is inconsequential for a diagnostics counter.
    pub fn reset_overruns(&self) {
        self.overruns.store(0, Ordering::Relaxed);
    }

    /// Producer side: push one sample. Never blocks, never allocates. If the
    /// ring is full this overwrites the oldest unread sample and counts it.
    pub fn push(&self, sample: f32) {
        let write = self.write.load(Ordering::Relaxed);
        loop {
            let read = self.read.load(Ordering::Acquire);
            if write.wrapping_sub(read) < self.capacity() {
                break;
            }
            // Ring full: drop the oldest unread sample to make room. CAS
            // rather than a plain store because the consumer may be
            // concurrently advancing `read` via its own pop().
            if self
                .read
                .compare_exchange_weak(
                    read,
                    read.wrapping_add(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                self.overruns.fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        let idx = write & self.mask;
        self.buffer[idx].store(sample.to_bits(), Ordering::Release);
        self.write.store(write.wrapping_add(1), Ordering::Release);
    }

    /// Producer side: push a whole interleaved-then-deinterleaved block.
    pub fn push_slice(&self, samples: &[f32]) {
        for &s in samples {
            self.push(s);
        }
    }

    /// Consumer side: pop one sample if available.
    pub fn pop(&self) -> Option<f32> {
        let mut read = self.read.load(Ordering::Relaxed);
        loop {
            let write = self.write.load(Ordering::Acquire);
            if read == write {
                return None;
            }
            let idx = read & self.mask;
            let bits = self.buffer[idx].load(Ordering::Acquire);
            match self.read.compare_exchange(
                read,
                read.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(f32::from_bits(bits)),
                // Producer force-advanced `read` under us (overwrite-oldest);
                // re-read from the new position.
                Err(actual) => read = actual,
            }
        }
    }

    /// Drains up to `out.len()` samples into `out`, returns how many were
    /// written. Callers that need underrun-as-silence should zero-fill the
    /// remainder themselves.
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        let mut n = 0;
        while n < out.len() {
            match self.pop() {
                Some(s) => {
                    out[n] = s;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }
}

/// Input-side counterpart to `mictrace-server::capture::HIGH_WATERMARK_PCT`
/// (0.75) — kept as its own constant here rather than shared, because this
/// crate must stay dependency-light and reusable outside mictrace (see this
/// module's own doc comment); depending on `mictrace-server` to share one
/// float would invert the workspace's dependency direction (`engine <- core
/// <- server`, never the reverse). Same value, same reasoning: above this
/// fraction the ring is backing up rather than sitting in its normal,
/// mostly-empty steady state.
pub const INPUT_DRIFT_HIGH_WATERMARK_PCT: f32 = 0.75;

/// Where a correction pass stops, expressed in engine tick blocks of slack
/// left in the ring. Correcting all the way to empty would leave nothing to
/// absorb ordinary arrival jitter and turn every late callback into an
/// underrun (silence, via `tick.rs::run_with`'s zero-fill); X.7's field
/// occupancy readouts put a healthy ring at roughly 1-3 blocks, so three is
/// the top of normal rather than an aggressive floor.
pub const INPUT_DRIFT_TARGET_BLOCKS: usize = 3;

/// Input-ring drift compensation (TODO X.8, `capture.rs` module doc's "two
/// crystals" problem applied to the input side): decides how many *extra*
/// samples — beyond a tick's normal fixed-size `pop_into` drain — to remove,
/// walking an accumulated backlog back down toward the ring's normal
/// near-empty steady state. This type only makes the *decision* (0 or 1 extra
/// sample this tick); how that sample is removed is the caller's concern —
/// originally a bare discard, now (TODO X.27) resampled away via
/// `mictrace-server::engine_thread::apply_input_drift_correction` and
/// `EngineTick::run_with`'s `extra_lead` (`crate::resample::
/// resample_drop_one`), so real captured audio no longer has to be thrown
/// away to make this correction.
///
/// **Latching, not a bare threshold.** Correction starts when occupancy
/// reaches [`INPUT_DRIFT_HIGH_WATERMARK_PCT`] of capacity and then continues
/// every tick until occupancy is back down to [`INPUT_DRIFT_TARGET_BLOCKS`]
/// blocks, at which point it stops until the high watermark is crossed again.
/// The latch is the whole point: a stateless "discard while above the high
/// watermark" rule stops the instant occupancy dips one sample below it, so
/// drift immediately pushes it back up and the ring settles into a limit
/// cycle parked *at* the watermark — on the 8192-sample rings this engine
/// uses that is ~6144 samples, ~128ms of standing latency that never
/// recovers. Stopping the sample loss but leaving the latency is only half of
/// what X.8 exists to fix, since everything downstream (meters, replay, FD,
/// LTC) is reading that stale.
///
/// **One-directional by design**, unlike `capture::watermark_action`, which
/// both drops *and* duplicates. The input ring only ever needs correcting in
/// the "too full" direction. Field evidence from a real 3h/38-channel show
/// (TODO.md's X.8 entry has the ppm arithmetic) showed it filling steadily
/// toward its ceiling and sticking there — the engine tick thread's own timer
/// running very slightly slow relative to the input device's sample clock, so
/// real audio arrives fractionally faster than the fixed per-tick drain
/// removes it; ordinary two-crystal drift rather than a stall. There is also
/// no sound reason to add a "low watermark, duplicate a sample" side even if
/// it did run dry: `SlipAction::DuplicateOne` replays a real, already-mixed
/// *output* frame that is simply held a moment longer, but fabricating an
/// *input* sample would inject audio that was never captured into the
/// meters/replay/FD pipeline — those treat the input ring's contents as
/// ground truth in a way nothing downstream of the output ring does.
///
/// **Deliberately slow:** at most one sample per tick, never "however far
/// past the watermark we are right now." At the engine's ~5ms tick that is a
/// 200 samples/s correction budget against field-observed drift of roughly
/// 0.76-0.89 samples/s (X.8's arithmetic, input and output rings agreeing to
/// within ~15%), so it overpowers drift by more than two orders of magnitude
/// while taking ~27s to walk a full 8192-sample ring back to target — far
/// too gradual to be audible as anything but a slow re-centering, and with no
/// proportional term to hunt or overshoot.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputDriftCompensator {
    /// Whether a correction pass is currently under way — see the type's doc
    /// comment for why this has to be remembered across ticks.
    correcting: bool,
    /// Counters below are diagnostics only — nothing about the correction
    /// decision reads them. They exist because a pass is otherwise invisible
    /// after the fact: it removes one sample per tick, uniformly across
    /// channels (TODO X.27: resampled away rather than discarded — see this
    /// type's own doc comment), and an operator correlating an FD alert or
    /// a dismissal against "was the engine re-centring right then?" has no
    /// other way to tell. Counting in samples rather than seconds keeps them
    /// exact; the UI converts using the sample rate it already knows.
    passes: u64,
    samples_discarded: u64,
    current_pass_samples: u64,
    last_pass_samples: u64,
}

impl InputDriftCompensator {
    pub const fn new() -> Self {
        Self {
            correcting: false,
            passes: 0,
            samples_discarded: 0,
            current_pass_samples: 0,
            last_pass_samples: 0,
        }
    }

    /// True while a correction pass is running. Diagnostics-only.
    pub fn is_correcting(&self) -> bool {
        self.correcting
    }

    /// Correction passes started since the last [`reset_stats`](Self::reset_stats).
    pub fn passes(&self) -> u64 {
        self.passes
    }

    /// Samples removed *per channel* since the last reset — the correction
    /// removes the same count from every drained ring, so this is also
    /// exactly the input latency recovered, in samples. The name predates
    /// TODO X.27 and is kept for API stability; since then the samples this
    /// counts are resampled away (`crate::resample::resample_drop_one`), not
    /// thrown out — see [`InputDriftCompensator`]'s own doc comment.
    pub fn samples_discarded(&self) -> u64 {
        self.samples_discarded
    }

    /// Samples removed by the most recently *completed* pass (0 before the
    /// first one finishes).
    pub fn last_pass_samples(&self) -> u64 {
        self.last_pass_samples
    }

    /// Clears the diagnostics counters without disturbing an in-flight pass —
    /// same "since I last reset" semantics as
    /// [`SampleRing::reset_overruns`], driven by the same Diagnostics button.
    pub fn reset_stats(&mut self) {
        self.passes = 0;
        self.samples_discarded = 0;
        self.last_pass_samples = 0;
    }

    /// One tick's decision. `occupancy` is the worst case across the rings
    /// this tick is about to drain, `capacity` that ring's capacity, and
    /// `block_len` the tick's fixed drain size. Returns the number of extra
    /// samples to remove from *every* drained ring this tick (0 or 1) — the
    /// caller must apply it uniformly, never per-ring, or channels drift out
    /// of phase with each other (see `engine_thread.rs`'s
    /// `apply_input_drift_correction`). This only says *how many*; the
    /// caller decides *how* (TODO X.27: resampled, not discarded).
    pub fn tick(&mut self, occupancy: usize, capacity: usize, block_len: usize) -> usize {
        if capacity == 0 {
            self.correcting = false;
            return 0;
        }
        let high = (capacity as f32 * INPUT_DRIFT_HIGH_WATERMARK_PCT) as usize;
        // Clamped below `high` so a ring too small to hold the nominal slack
        // (only reachable in tests — real rings are `DEFAULT_CAPACITY_FRAMES`)
        // can still finish a pass instead of latching on forever.
        let target = block_len
            .saturating_mul(INPUT_DRIFT_TARGET_BLOCKS)
            .min(high.saturating_sub(1));
        if self.correcting {
            if occupancy <= target {
                self.correcting = false;
                self.last_pass_samples = self.current_pass_samples;
                return 0;
            }
        } else if occupancy >= high {
            self.correcting = true;
            self.passes = self.passes.saturating_add(1);
            self.current_pass_samples = 0;
        } else {
            return 0;
        }
        self.samples_discarded = self.samples_discarded.saturating_add(1);
        self.current_pass_samples = self.current_pass_samples.saturating_add(1);
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_capacity_up_to_power_of_two() {
        assert_eq!(SampleRing::new(100).capacity(), 128);
        assert_eq!(SampleRing::new(8).capacity(), 8);
        assert_eq!(SampleRing::new(1).capacity(), 2);
    }

    #[test]
    fn fifo_round_trip_single_threaded() {
        let ring = SampleRing::new(16);
        for i in 0..10 {
            ring.push(i as f32);
        }
        for i in 0..10 {
            assert_eq!(ring.pop(), Some(i as f32));
        }
        assert_eq!(ring.pop(), None);
        assert_eq!(ring.overruns(), 0);
    }

    #[test]
    fn empty_ring_pops_none() {
        let ring = SampleRing::new(4);
        assert!(ring.is_empty());
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn overwrite_oldest_on_overrun_counts_it() {
        let ring = SampleRing::new(4);
        for i in 0..8 {
            ring.push(i as f32);
        }
        // Only the newest 4 samples survive; the oldest 4 were overwritten.
        assert_eq!(ring.overruns(), 4);
        let mut drained = Vec::new();
        while let Some(s) = ring.pop() {
            drained.push(s);
        }
        assert_eq!(drained, vec![4.0, 5.0, 6.0, 7.0]);
    }

    #[test]
    fn reset_overruns_zeroes_the_counter_without_disturbing_the_ring() {
        let ring = SampleRing::new(4);
        for i in 0..8 {
            ring.push(i as f32);
        }
        assert_eq!(ring.overruns(), 4);
        ring.reset_overruns();
        assert_eq!(ring.overruns(), 0);
        // Unread samples are untouched by a reset — it only clears the
        // counter, not the ring's actual contents.
        assert_eq!(ring.pop(), Some(4.0));
    }

    /// Mirrors `mictrace-server::capture::watermark_action_boundaries`'
    /// shape, minus the low-watermark case — the compensator is
    /// one-directional (see [`InputDriftCompensator`]'s doc comment).
    #[test]
    fn input_drift_compensator_boundaries() {
        // block_len 8 -> target 24, high 75.
        let mut c = InputDriftCompensator::new();
        assert_eq!(c.tick(74, 100, 8), 0, "just under high: don't start");
        assert!(!c.is_correcting());
        assert_eq!(c.tick(75, 100, 8), 1, "exactly at high: start correcting");
        assert!(c.is_correcting());
        assert_eq!(c.tick(80, 100, 8), 1, "above high: keep correcting");

        let mut c = InputDriftCompensator::new();
        assert_eq!(c.tick(0, 100, 8), 0, "empty ring: nothing to discard");
        assert_eq!(c.tick(0, 0, 8), 0, "zero capacity never discards");
    }

    /// The regression this type exists for: a bare "discard while above the
    /// high watermark" rule stops one sample under it, so drift parks the
    /// ring at ~75% of capacity forever (~128ms of standing latency on the
    /// real 8192-sample rings). The latch must keep correcting all the way
    /// down to the block-based target.
    #[test]
    fn input_drift_compensator_corrects_past_the_watermark_down_to_target() {
        let capacity = 8192;
        let block_len = 240;
        let target = block_len * INPUT_DRIFT_TARGET_BLOCKS; // 720
        let high = (capacity as f32 * INPUT_DRIFT_HIGH_WATERMARK_PCT) as usize; // 6144
        let mut c = InputDriftCompensator::new();

        // Simulate the field backlog, draining one sample per correcting tick.
        let mut occupancy = capacity;
        let mut ticks = 0;
        while c.tick(occupancy, capacity, block_len) == 1 {
            occupancy -= 1;
            ticks += 1;
            assert!(ticks < capacity * 2, "must terminate");
        }
        assert_eq!(occupancy, target, "must land on target, not the watermark");
        assert!(
            occupancy < high,
            "must not park at the high watermark ({occupancy} vs {high})"
        );
        assert!(!c.is_correcting(), "pass must latch off once at target");

        // Idle below the watermark: drift can push occupancy back up well
        // past the target without restarting a pass, so ordinary jitter in
        // the normal operating band never costs samples.
        assert_eq!(c.tick(target + 1, capacity, block_len), 0);
        assert_eq!(c.tick(high - 1, capacity, block_len), 0);
        // ...until it reaches the high watermark again.
        assert_eq!(c.tick(high, capacity, block_len), 1);
    }

    /// The diagnostics counters an operator correlates an FD alert against —
    /// they must account for every discarded sample exactly, since "how much
    /// real audio did the compensator throw away, and when" is the whole
    /// question they exist to answer.
    #[test]
    fn input_drift_compensator_counts_passes_and_discarded_samples() {
        let capacity = 8192;
        let block_len = 240;
        let target = block_len * INPUT_DRIFT_TARGET_BLOCKS;
        let mut c = InputDriftCompensator::new();
        assert_eq!(c.passes(), 0);
        assert_eq!(c.samples_discarded(), 0);
        assert_eq!(c.last_pass_samples(), 0);

        let run_pass = |c: &mut InputDriftCompensator| {
            let mut occupancy = capacity;
            let mut discarded = 0u64;
            while c.tick(occupancy, capacity, block_len) == 1 {
                occupancy -= 1;
                discarded += 1;
            }
            discarded
        };

        let first = run_pass(&mut c);
        assert_eq!(first, (capacity - target) as u64, "walked the full backlog");
        assert_eq!(c.passes(), 1);
        assert_eq!(c.samples_discarded(), first);
        assert_eq!(
            c.last_pass_samples(),
            first,
            "last-pass figure is what the log line reports"
        );

        // A second pass adds to the cumulative total but replaces last-pass.
        let second = run_pass(&mut c);
        assert_eq!(c.passes(), 2);
        assert_eq!(c.samples_discarded(), first + second);
        assert_eq!(c.last_pass_samples(), second);

        // Reset clears the counters, matching `reset_overruns`' semantics.
        c.reset_stats();
        assert_eq!(c.passes(), 0);
        assert_eq!(c.samples_discarded(), 0);
        assert_eq!(c.last_pass_samples(), 0);
    }

    /// A ring too small to hold `INPUT_DRIFT_TARGET_BLOCKS` blocks (only
    /// reachable in tests) must still be able to finish a pass rather than
    /// latching on forever with an unreachable target.
    #[test]
    fn input_drift_compensator_terminates_when_target_exceeds_capacity() {
        let mut c = InputDriftCompensator::new();
        let (capacity, block_len) = (16, 240);
        let mut occupancy = capacity;
        let mut ticks = 0;
        while c.tick(occupancy, capacity, block_len) == 1 {
            occupancy -= 1;
            ticks += 1;
            assert!(ticks <= capacity, "must terminate, got {ticks} ticks");
        }
        assert!(!c.is_correcting());
    }

    #[test]
    fn push_slice_and_pop_into_round_trip() {
        let ring = SampleRing::new(16);
        let input: Vec<f32> = (0..10).map(|i| i as f32 * 0.5).collect();
        ring.push_slice(&input);
        let mut out = vec![0.0f32; 16];
        let n = ring.pop_into(&mut out);
        assert_eq!(n, 10);
        assert_eq!(&out[..10], &input[..]);
    }

    #[test]
    fn concurrent_producer_consumer_never_panics() {
        use std::sync::Arc;
        use std::thread;

        let ring = Arc::new(SampleRing::new(64));
        let producer_ring = ring.clone();
        let producer = thread::spawn(move || {
            for i in 0..20_000 {
                producer_ring.push(i as f32);
            }
        });

        // With a 64-slot ring and a fast, unyielding producer, overwrite-
        // oldest will drop plenty of samples before the consumer reads them —
        // `received` will never reach 20_000 on its own. Drain opportunistically
        // while the producer runs (this is what exercises the actual race), but
        // don't trust `is_finished()` for the correctness-critical cutoff: it
        // doesn't carry the same documented happens-before guarantee as
        // `join()` for observing the producer's very last writes. `join()`
        // does, so the final drain-to-empty after it is what the assertion
        // below actually relies on.
        let mut received = 0usize;
        while !producer.is_finished() {
            if ring.pop().is_some() {
                received += 1;
            }
        }
        if producer.join().is_err() {
            panic!("producer thread panicked");
        }
        while ring.pop().is_some() {
            received += 1;
        }
        // Every pushed sample was either received or counted as an overrun.
        assert_eq!(received as u64 + ring.overruns(), 20_000);
    }
}

/// Loom-driven exploration of the producer/consumer interleavings on a tiny
/// ring, run under `RUSTFLAGS="--cfg loom" cargo test --release -p
/// mictrace-engine --lib ring::loom_tests` (state space is kept tiny
/// deliberately — loom explores every interleaving). `--lib` matters: with
/// the cfg applied globally, `loom` — a dev-dependency — isn't visible when
/// the lib is also compiled as a dependency of this crate's benches/
/// integration tests, which don't get dev-deps; `--lib` restricts the build
/// to just the unit-test binary, which does.
#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn spsc_push_pop_has_no_data_race() {
        loom::model(|| {
            let ring = Arc::new(SampleRing::new(2));
            let producer = ring.clone();
            let t = thread::spawn(move || {
                producer.push(1.0);
                producer.push(2.0);
            });

            let mut popped = Vec::new();
            for _ in 0..2 {
                if let Some(v) = ring.pop() {
                    popped.push(v);
                }
            }
            t.join().unwrap();
            // Any values observed must be ones that were actually pushed —
            // loom's job is to catch UB/lost-update bugs, not enforce order.
            for v in popped {
                assert!(v == 1.0 || v == 2.0);
            }
        });
    }

    /// Covers the one branch `spsc_push_pop_has_no_data_race` above can never
    /// reach: its producer pushes exactly `capacity` samples, so
    /// `write - read` never *equals* capacity and `push`'s overwrite-oldest
    /// `compare_exchange_weak` — the only place producer and consumer race to
    /// advance the same `read` index, and the subtlest code in this file — is
    /// dead under loom. Pushing one past capacity while the consumer is
    /// concurrently popping is exactly that contention.
    ///
    /// Deliberately still tiny (3 pushes against a 2-slot ring, one
    /// concurrent pop) — loom explores every interleaving, so each extra
    /// atomic operation multiplies the state space. The post-join drain is
    /// single-threaded and costs nothing to explore.
    #[test]
    fn spsc_overwrite_oldest_races_the_consumer_without_ub() {
        // Proves this test actually reaches the branch it exists for. The
        // invariant asserted inside the model holds just as well when the
        // ring never fills, so without this the test could silently stop
        // covering the CAS path (a capacity tweak, a push count change) and
        // still pass — which is precisely how the gap it closes went
        // unnoticed. A plain `std` atomic, not a loom one: it is a side
        // channel for observing the exploration, not part of the modelled
        // state loom is permuting.
        static SAW_OVERRUN: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);

        loom::model(|| {
            let ring = Arc::new(SampleRing::new(2));
            let producer = ring.clone();
            let t = thread::spawn(move || {
                // The third push finds the ring full — and so takes the
                // CAS-overwrite branch — unless the consumer got in first and
                // made room, so both sides of that branch get explored.
                producer.push(1.0);
                producer.push(2.0);
                producer.push(3.0);
            });

            let mut received = 0u64;
            if ring.pop().is_some() {
                received += 1;
            }
            // `join()` (not `is_finished()`) is what carries the
            // happens-before needed to observe the producer's last write —
            // same reasoning as `concurrent_producer_consumer_never_panics`.
            if t.join().is_err() {
                panic!("producer thread panicked");
            }
            while ring.pop().is_some() {
                received += 1;
            }
            // The invariant overwrite-oldest has to preserve on every
            // interleaving: each pushed sample was either handed to the
            // consumer or counted as an overrun — never silently dropped
            // without being counted, never counted twice, and never both.
            assert_eq!(
                received + ring.overruns(),
                3,
                "received {received} + overruns {} must account for all 3 pushes",
                ring.overruns()
            );
            if ring.overruns() > 0 {
                SAW_OVERRUN.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });

        assert!(
            SAW_OVERRUN.load(std::sync::atomic::Ordering::Relaxed),
            "no explored interleaving ever filled the ring, so push's \
             overwrite-oldest CAS was never exercised — this test is not \
             covering what it claims to"
        );
    }
}

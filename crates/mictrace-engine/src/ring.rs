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

/// Where the drift controller holds the input ring, expressed in engine tick
/// blocks of slack. Holding all the way at empty would leave nothing to absorb
/// ordinary arrival jitter and turn every late callback into an underrun
/// (silence, via `tick.rs::run_with`'s zero-fill); X.7's field occupancy
/// readouts put a healthy ring at roughly 1-3 blocks, so three is the top of
/// normal rather than an aggressive floor.
pub const INPUT_DRIFT_TARGET_BLOCKS: usize = 3;

/// Proportional gain, in samples-removed-per-tick per sample of occupancy
/// error. `1 / KP` ticks (~400 ticks, ~2 s) is the loop's time constant, and
/// the correction saturates at its one-sample-per-tick ceiling once the
/// error passes `1 / KP` (~400 samples) — so a large backlog (a stall, a
/// contended machine) is walked down at the same 200 samples/s the old
/// bang-bang pass used, tapering smoothly near the setpoint instead of
/// stopping dead.
const INPUT_DRIFT_KP: f32 = 0.0025;

/// Integral gain (per tick², same units as `KP` per tick), chosen for
/// critical damping against the occupancy integrator: `KI = KP² / 4`.
const INPUT_DRIFT_KI: f32 = INPUT_DRIFT_KP * INPUT_DRIFT_KP / 4.0;

/// Ceiling on the learned drift estimate, in parts per million. Real clock
/// pairs measured 3-51 ppm (TODO X.29); 500 ppm is ~10x the worst of them,
/// and bounds integrator wind-up when the ring is being held up by a stall
/// rather than by the clock ratio.
const INPUT_DRIFT_MAX_PPM: f32 = 500.0;

/// Smoothing for the occupancy the controller reacts to. The raw figure
/// swings by up to a block as device callbacks land between ticks; 1/16 per
/// tick (~16 ticks, 80 ms) removes that without adding meaningful lag
/// against a 2 s loop.
const INPUT_DRIFT_FILTER_ALPHA: f32 = 1.0 / 16.0;

/// A backlog episode ("pass") starts when smoothed occupancy exceeds the
/// setpoint by this many blocks and ends when it is back within
/// [`INPUT_DRIFT_RECOVERY_EXIT_BLOCKS`]. Steady-state tracking of clock drift
/// never reaches it; it exists so a stall or startup backlog is still an
/// identifiable, logged event.
const INPUT_DRIFT_RECOVERY_ENTER_BLOCKS: f32 = 3.0;
const INPUT_DRIFT_RECOVERY_EXIT_BLOCKS: f32 = 1.0;

/// Input-ring drift compensation (TODO X.8, X.30): decides how many *extra*
/// samples — beyond a tick's normal fixed-size `pop_into` drain — to remove.
/// This type only makes the *decision* (0 or 1 extra sample this tick); how
/// that sample is removed is the caller's concern — resampled away via
/// `mictrace-server::engine_thread::apply_input_drift_correction` and
/// `EngineTick::run_with`'s `extra_lead` (`crate::resample::
/// resample_drop_one`, TODO X.27), so no captured audio is thrown away.
///
/// **Continuous, not bang-bang (TODO X.30).** X.8 waited for the 75%
/// watermark and then removed a sample every tick until the ring was back at
/// target, so standing latency sawtoothed between ~15 ms and ~128 ms. This is
/// a PI controller on (smoothed) occupancy error against a setpoint of
/// [`INPUT_DRIFT_TARGET_BLOCKS`] blocks. The integral term converges on the
/// actual clock ratio (see [`estimated_drift_ppm`](Self::estimated_drift_ppm)),
/// so in steady state it removes exactly the drifted samples — about one per
/// second at real-hardware drift — and the ring stays parked at the setpoint.
/// The proportional term makes a large backlog saturate at the original
/// one-sample-per-tick ceiling, so recovery from a stall is as fast as X.8's
/// was.
///
/// **One-directional by design.** The input ring only ever needs correcting
/// in the "too full" direction; fabricating an *input* sample would inject
/// audio that was never captured into the meters/replay/FD pipeline. The
/// controller output is clamped at zero and the integrator cannot go
/// negative.
///
/// **The ratio is estimated from input occupancy only** — never from the
/// output slip counter, which is a different clock pair (TODO X.29(q): 12 ppm
/// in vs 3 ppm out on the same rig).
///
/// **State is per tick thread, not per ring**: one decision per tick, applied
/// uniformly to every drained ring by the caller, so channels stay
/// time-aligned.
///
/// **Passes.** A "pass" is now a *backlog-recovery episode* (smoothed
/// occupancy more than [`INPUT_DRIFT_RECOVERY_ENTER_BLOCKS`] above setpoint
/// until it is within [`INPUT_DRIFT_RECOVERY_EXIT_BLOCKS`]), so
/// [`is_correcting`](Self::is_correcting)/`passes`/`last_pass_samples` keep
/// their diagnostic meaning ("the engine was re-centering a stall's worth of
/// latency right then"). Routine drift removals count toward
/// `samples_discarded` but not toward any pass.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputDriftCompensator {
    /// Whether a backlog-recovery episode is under way.
    correcting: bool,
    /// Smoothed occupancy, in samples. `None` until the first tick seeds it.
    filtered: Option<f32>,
    /// Learned drift, in samples removed per tick (the integral term).
    integral: f32,
    /// Fractional-sample accumulator; a sample is removed each time it
    /// reaches 1.
    accumulator: f32,
    /// Last `block_len` seen, only to convert `integral` to ppm.
    block_len: usize,
    /// Counters below are diagnostics only — nothing about the correction
    /// decision reads them. Counting in samples rather than seconds keeps
    /// them exact; the UI converts using the sample rate it already knows.
    passes: u64,
    samples_discarded: u64,
    current_pass_samples: u64,
    last_pass_samples: u64,
}

impl InputDriftCompensator {
    pub const fn new() -> Self {
        Self {
            correcting: false,
            filtered: None,
            integral: 0.0,
            accumulator: 0.0,
            block_len: 0,
            passes: 0,
            samples_discarded: 0,
            current_pass_samples: 0,
            last_pass_samples: 0,
        }
    }

    /// True while a backlog-recovery episode is running. Diagnostics-only.
    pub fn is_correcting(&self) -> bool {
        self.correcting
    }

    /// Backlog-recovery episodes started since the last
    /// [`reset_stats`](Self::reset_stats).
    pub fn passes(&self) -> u64 {
        self.passes
    }

    /// Samples removed *per channel* since the last reset — the correction
    /// removes the same count from every drained ring, so this is also
    /// exactly the input latency recovered, in samples. The name predates
    /// TODO X.27 and is kept for API stability; the samples this counts are
    /// resampled away (`crate::resample::resample_drop_one`), not thrown out.
    pub fn samples_discarded(&self) -> u64 {
        self.samples_discarded
    }

    /// Samples removed by the most recently *completed* pass (0 before the
    /// first one finishes).
    pub fn last_pass_samples(&self) -> u64 {
        self.last_pass_samples
    }

    /// The controller's current estimate of input-clock drift, in ppm (input
    /// device producing faster than the tick thread drains). 0 until it has
    /// seen a tick.
    pub fn estimated_drift_ppm(&self) -> f32 {
        if self.block_len == 0 {
            return 0.0;
        }
        self.integral / self.block_len as f32 * 1.0e6
    }

    /// Clears the diagnostics counters without disturbing the controller or
    /// an in-flight pass — same "since I last reset" semantics as
    /// [`SampleRing::reset_overruns`], driven by the same Diagnostics button.
    /// The learned drift estimate deliberately survives: it's state of the
    /// loop, not a statistic.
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
            self.end_pass();
            return 0;
        }
        self.block_len = block_len;
        // Clamped below capacity so a ring too small to hold the nominal
        // slack (only reachable in tests — real rings are
        // `DEFAULT_CAPACITY_FRAMES`) still has an attainable setpoint.
        let setpoint = block_len
            .saturating_mul(INPUT_DRIFT_TARGET_BLOCKS)
            .min(capacity.saturating_sub(1)) as f32;
        let occ = occupancy as f32;
        let filtered = match self.filtered {
            // Seed on the first tick (and re-seed from any big jump is
            // unnecessary: the filter is only 80 ms deep).
            None => occ,
            Some(f) => f + INPUT_DRIFT_FILTER_ALPHA * (occ - f),
        };
        self.filtered = Some(filtered);
        let err = filtered - setpoint;

        // Episode bookkeeping, with hysteresis.
        let block = block_len as f32;
        if self.correcting {
            if err <= INPUT_DRIFT_RECOVERY_EXIT_BLOCKS * block {
                self.end_pass();
            }
        } else if err >= INPUT_DRIFT_RECOVERY_ENTER_BLOCKS * block {
            self.correcting = true;
            self.passes = self.passes.saturating_add(1);
            self.current_pass_samples = 0;
        }

        // PI with a one-directional output. Anti-windup: freeze the integral
        // while the output is pinned at either end and the error would push
        // it further in.
        let max_integral = INPUT_DRIFT_MAX_PPM * 1.0e-6 * block;
        let raw = INPUT_DRIFT_KP * err + self.integral;
        let rate = raw.clamp(0.0, 1.0);
        let pushing_further = (raw > 1.0 && err > 0.0) || (raw < 0.0 && err < 0.0);
        if !pushing_further {
            self.integral = (self.integral + INPUT_DRIFT_KI * err).clamp(0.0, max_integral);
        }

        self.accumulator = (self.accumulator + rate).min(1.0);
        if self.accumulator < 1.0 {
            return 0;
        }
        self.accumulator -= 1.0;
        self.samples_discarded = self.samples_discarded.saturating_add(1);
        if self.correcting {
            self.current_pass_samples = self.current_pass_samples.saturating_add(1);
        }
        1
    }

    fn end_pass(&mut self) {
        if self.correcting {
            self.correcting = false;
            self.last_pass_samples = self.current_pass_samples;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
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

    /// Simulates a ring fed `drift_per_tick` samples faster than the tick
    /// drains it (fractional, accumulated), with the compensator removing
    /// what it asks for. Returns the occupancy trace.
    fn simulate(
        c: &mut InputDriftCompensator,
        start: usize,
        drift_per_tick: f32,
        ticks: usize,
        capacity: usize,
        block_len: usize,
    ) -> Vec<usize> {
        let mut occupancy = start as f32;
        let mut frac = 0.0f32;
        let mut trace = Vec::with_capacity(ticks);
        for _ in 0..ticks {
            frac += drift_per_tick;
            let whole = frac.floor();
            frac -= whole;
            occupancy = (occupancy + whole).min(capacity as f32);
            let removed = c.tick(occupancy as usize, capacity, block_len);
            occupancy = (occupancy - removed as f32).max(0.0);
            trace.push(occupancy as usize);
        }
        trace
    }

    #[test]
    fn input_drift_compensator_idle_at_or_below_setpoint() {
        let mut c = InputDriftCompensator::new();
        for _ in 0..2000 {
            assert_eq!(c.tick(240, 8192, 240), 0, "below setpoint: never remove");
            assert_eq!(c.tick(720, 8192, 240), 0, "at setpoint with no drift: idle");
        }
        assert_eq!(c.samples_discarded(), 0);
        assert!(!c.is_correcting());
        let mut c = InputDriftCompensator::new();
        assert_eq!(c.tick(0, 0, 240), 0, "zero capacity never removes");
    }

    /// X.30's whole point: with steady real-hardware drift (12.5 ppm at
    /// 48 kHz/240-sample blocks = 0.003 samples/tick) the ring is held at the
    /// setpoint, not left to sawtooth up to the 75% watermark.
    // 1.44M simulated ticks: pure arithmetic with no UB surface, and far too
    // slow under Miri (CI's `-- ring` filter would otherwise pick it up).
    #[test]
    #[cfg_attr(miri, ignore)]
    fn input_drift_compensator_holds_setpoint_under_steady_drift() {
        let (capacity, block_len) = (8192, 240);
        let drift = 12.5e-6 * block_len as f32;
        let mut c = InputDriftCompensator::new();
        // 2h of ticks at 200/s.
        let trace = simulate(&mut c, 720, drift, 200 * 3600 * 2, capacity, block_len);
        let worst = *trace.iter().max().unwrap();
        assert!(
            worst < 720 + 2 * block_len,
            "occupancy must stay near setpoint, peaked at {worst}"
        );
        assert_eq!(c.passes(), 0, "steady drift is not a backlog episode");
        let ppm = c.estimated_drift_ppm();
        assert!((ppm - 12.5).abs() < 2.0, "estimated {ppm} ppm, want ~12.5");
        // Removal rate matches the drift (0.6/s * 7200 s), not a bulk pass.
        let removed = c.samples_discarded() as f32;
        assert!(
            (removed - 0.6 * 7200.0).abs() < 0.1 * 0.6 * 7200.0,
            "{removed}"
        );
    }

    /// A stall dumps a backlog; the proportional term saturates at the old
    /// one-sample-per-tick ceiling, then tapers onto the setpoint without
    /// undershooting it.
    #[test]
    fn input_drift_compensator_recovers_a_stall_backlog_and_logs_one_pass() {
        let (capacity, block_len) = (8192, 240);
        let mut c = InputDriftCompensator::new();
        let trace = simulate(&mut c, 3100, 0.003, 200 * 120, capacity, block_len);
        let settled = *trace.last().unwrap();
        assert!(
            (720 - block_len..=720 + block_len).contains(&settled),
            "settled at {settled}"
        );
        assert!(
            *trace.iter().skip(200).min().unwrap() >= 720 - block_len,
            "must not undershoot the setpoint materially"
        );
        assert_eq!(c.passes(), 1);
        assert!(!c.is_correcting());
        assert!(c.last_pass_samples() > 1500, "{}", c.last_pass_samples());
        // ~2400 samples over the ceiling rate of 1/tick is ~12 s; check it
        // really is as fast as X.8's pass was.
        let first_settled = trace.iter().position(|&o| o <= 720 + block_len).unwrap();
        assert!(first_settled < 200 * 20, "took {first_settled} ticks");
    }

    #[test]
    fn input_drift_compensator_never_exceeds_one_sample_per_tick() {
        let mut c = InputDriftCompensator::new();
        for _ in 0..1000 {
            assert!(c.tick(8192, 8192, 240) <= 1);
        }
    }

    /// The diagnostics counters an operator correlates an FD alert against.
    #[test]
    fn input_drift_compensator_counts_passes_and_discarded_samples() {
        let (capacity, block_len) = (8192, 240);
        let mut c = InputDriftCompensator::new();
        assert_eq!(c.passes(), 0);
        assert_eq!(c.samples_discarded(), 0);
        assert_eq!(c.last_pass_samples(), 0);

        simulate(&mut c, 4000, 0.0, 5000, capacity, block_len);
        assert_eq!(c.passes(), 1);
        let first = c.samples_discarded();
        assert!(first > 0);
        assert!(c.last_pass_samples() > 0);
        assert!(c.last_pass_samples() <= first);

        simulate(&mut c, 4000, 0.0, 5000, capacity, block_len);
        assert_eq!(c.passes(), 2);
        assert!(c.samples_discarded() > first);

        let ppm = c.estimated_drift_ppm();
        c.reset_stats();
        assert_eq!(c.passes(), 0);
        assert_eq!(c.samples_discarded(), 0);
        assert_eq!(c.last_pass_samples(), 0);
        assert_eq!(c.estimated_drift_ppm(), ppm, "learned drift survives reset");
    }

    /// A ring too small to hold the nominal setpoint (only reachable in
    /// tests) must still be able to finish a pass.
    #[test]
    fn input_drift_compensator_terminates_when_target_exceeds_capacity() {
        let mut c = InputDriftCompensator::new();
        let (capacity, block_len) = (16, 240);
        simulate(&mut c, capacity, 0.0, 500, capacity, block_len);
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

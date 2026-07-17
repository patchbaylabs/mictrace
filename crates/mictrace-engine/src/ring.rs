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
}

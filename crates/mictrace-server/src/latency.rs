//! Latency measurement harness (spec/05-desktop-ui.md §5.9, TODO M1.10): plays
//! a short test impulse out the output device and listens for its arrival on
//! the input device via a loopback cable (or virtual loopback device),
//! reporting the measured added latency for display in Settings → Audio.
//!
//! Detection is a brute-force normalized cross-correlation peak — the test
//! signal is tiny (tens of ms), so this isn't a perf-sensitive path, and a
//! one-shot calibration tool doesn't need anything fancier.
//!
//! **What this measures, and why it doesn't route through the mixbus:** the
//! impulse bypasses `EngineTick`'s mixbus — it's written straight to the
//! output ring, sample-for-sample replacing the mix for that slot — and read
//! straight back out of the input ring. That isolates the one component of
//! spec/01-architecture.md's latency budget that's genuinely
//! hardware-dependent and worth measuring empirically: output driver buffer +
//! cable/network path (e.g. an analog loopback through a Dante device) +
//! input driver buffer. The engine's own contribution ("Input ring → engine
//! tick: ≤5ms (tick interval)", "Monitor mix → output ring: 0, same tick") is
//! *not* something a loopback signal can measure meaningfully — it's a
//! structural bound from the tick thread's fixed cadence
//! (`engine_thread::TICK_INTERVAL`), already enforced by construction and
//! separately monitored via `TickLoad`'s load percentage. So `measure`
//! reports the raw round trip *and* that round trip plus one tick interval,
//! rather than trying to chase the tick's contribution through audio.
//!
//! The impulse itself is queued via `engine_thread::PendingImpulse` and
//! actually written to the output ring by the tick thread — never by the
//! thread running this test directly. Two earlier designs were considered
//! and rejected as unsound rather than just less accurate: synthetically
//! injecting into the real *input* ring would have raced the actual cpal
//! input callback, and writing the impulse straight to the *output* ring
//! from this thread raced the tick thread's own real-time writes there (a
//! second producer on what's supposed to be a single-producer ring — it
//! showed up in practice as a burst of watermark-triggered slips clustered
//! around every test run). Routing through `PendingImpulse` keeps the tick
//! thread as the one and only producer for both rings.

use std::time::Duration;

use mictrace_engine::ring::SampleRing;

use crate::engine_thread::{PendingImpulse, TICK_INTERVAL};

pub const IMPULSE_AMPLITUDE: f32 = 0.8;
/// Minimum normalized correlation to trust a detected offset — below this,
/// treat it as "no loopback signal found" rather than reporting noise.
const MIN_CORRELATION: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencyResult {
    /// The measured output-driver + cable/network + input-driver round trip —
    /// the one genuinely hardware-dependent, non-deterministic component.
    ///
    /// **Includes up to one `TICK_INTERVAL` (~5ms) of test-delivery
    /// scheduling overhead**, not present in real monitoring: the impulse is
    /// queued via `PendingImpulse` and only actually written to the output
    /// ring on the tick thread's *next* scheduled wake, rather than
    /// immediately — deliberately, to avoid a second thread racing the tick
    /// thread's own writes to that ring (see the module doc comment). Real
    /// monitored audio never goes through `PendingImpulse`, so this number is
    /// a conservative overestimate of actual added latency by up to that
    /// amount, not a regression in real monitoring performance.
    pub round_trip_samples: usize,
    pub round_trip_ms: f32,
    /// `round_trip_ms` plus one `TICK_INTERVAL`, as an estimate of total
    /// added latency matching spec/01-architecture.md's budget table. Not
    /// itself measured — the tick contribution is structural, see the module
    /// doc comment.
    pub estimated_total_ms: f32,
}

/// A short, unmistakable test signal: one nearly-full-scale sample followed
/// by silence. Recognizable against room/electrical noise because nothing
/// else in a quiet loopback path produces a single-sample discontinuity this
/// large.
pub fn generate_test_impulse(len: usize) -> Vec<f32> {
    let mut signal = vec![0.0f32; len];
    if let Some(first) = signal.first_mut() {
        *first = IMPULSE_AMPLITUDE;
    }
    signal
}

/// Finds the sample offset in `captured` best correlated with `played`.
/// Returns `None` if nothing clears [`MIN_CORRELATION`] (e.g. no loopback
/// connected, or the signal was lost in noise).
pub fn detect_offset(played: &[f32], captured: &[f32]) -> Option<usize> {
    if played.is_empty() || captured.len() < played.len() {
        return None;
    }
    let played_energy: f32 = played.iter().map(|s| s * s).sum();
    if played_energy <= 0.0 {
        return None;
    }

    let mut best_offset = None;
    let mut best_score = 0.0f32;
    for offset in 0..=(captured.len() - played.len()) {
        let window = &captured[offset..offset + played.len()];
        let window_energy: f32 = window.iter().map(|s| s * s).sum();
        if window_energy <= 0.0 {
            continue;
        }
        let dot: f32 = played.iter().zip(window).map(|(&p, &c)| p * c).sum();
        // Normalized so a loud, poorly-aligned window can't outscore a
        // quieter, well-aligned one.
        let score = dot / (played_energy.sqrt() * window_energy.sqrt());
        if score > best_score {
            best_score = score;
            best_offset = Some(offset);
        }
    }
    tracing::info!(
        "latency test: best correlation {best_score:.3} at offset {best_offset:?} samples \
         (of {} captured, threshold {MIN_CORRELATION})",
        captured.len()
    );
    if best_score > MIN_CORRELATION {
        best_offset
    } else {
        None
    }
}

pub fn offset_to_ms(offset: usize, sample_rate: u32) -> f32 {
    if sample_rate == 0 {
        return 0.0;
    }
    (offset as f32 / sample_rate as f32) * 1000.0
}

/// Runs the whole measurement given a played test signal and a captured
/// buffer (already collected by the caller). `None` if the loopback signal
/// wasn't found in `captured`.
pub fn measure(played: &[f32], captured: &[f32], sample_rate: u32) -> Option<LatencyResult> {
    let samples = detect_offset(played, captured)?;
    let round_trip_ms = offset_to_ms(samples, sample_rate);
    let estimated_total_ms = round_trip_ms + TICK_INTERVAL.as_secs_f32() * 1000.0;
    Some(LatencyResult {
        round_trip_samples: samples,
        round_trip_ms,
        estimated_total_ms,
    })
}

/// Drives an actual loopback test: queues [`generate_test_impulse`] via
/// `pending_impulse` for the tick thread to write out (bypassing the mix bus
/// — this is a calibration tool, not program audio — but not the tick
/// thread's ownership of the output ring; see the module doc comment), waits
/// for the round trip, then drains `input_ring` and measures the offset.
///
/// **Threading requirements the caller must uphold**, both load-bearing for
/// correctness, not just style:
/// - `input_ring` must be a device input the engine tick thread is *not*
///   currently draining for a live monitored channel — i.e. one with no
///   patch entry (`Patch::first_unpatched_input`). `SampleRing` is SPSC; a
///   patched input already has the tick thread as its one consumer, and a
///   second concurrent `pop`/`pop_into` here would race it.
/// - This function blocks its calling thread for ~300ms (the round-trip
///   wait). Call it from a background thread, never the UI thread — see
///   `mictrace-desktop::app::run_latency_test` for the pattern (spawn +
///   poll a shared slot), not a direct call from an egui button handler.
///
/// Requires real hardware (an output→input loopback path — e.g. a cable from
/// the headphone/monitor output into a Dante-networked device's input,
/// arriving back on `input_ring`) to return `Some`; exercised manually / at
/// the M1.12 hardware soak, not in CI.
///
/// **Drains `input_ring` continuously throughout the wait rather than once
/// at the end.** `input_ring`'s capacity is only ~170ms (at 48kHz) — nothing
/// else reads it between test runs by design (it's the intentionally
/// unpatched spare input), so it's constantly being overwritten by real
/// hardware input the whole time. A single sleep-then-drain risks the
/// round-trip signal aging out of that ~170ms window and being silently
/// discarded before it's ever read, if the actual round trip plus impulse
/// duration approaches or exceeds that capacity — which showed up in
/// practice as spurious "no loopback signal detected" results even with a
/// verified, physically-present signal. Draining every few ms instead means
/// nothing is ever at risk of aging out unread, regardless of round-trip
/// length.
pub fn run_loopback_test(
    pending_impulse: &PendingImpulse,
    input_ring: &SampleRing,
    sample_rate: u32,
) -> Option<LatencyResult> {
    let impulse_len = (sample_rate as usize / 10).max(1); // 100 ms
    let impulse = generate_test_impulse(impulse_len);

    // Flush whatever's already sitting in the ring before queuing. Nothing
    // else reads this (intentionally unpatched) ring between test runs, so
    // without this, stale backlog — or worse, a *previous* test's own
    // impulse, which has the exact same shape — would be captured as
    // leading data ahead of the real signal, and `detect_offset` would
    // report its length as if it were part of the round trip (a reported
    // round trip inflated by roughly one ring's worth of stale backlog,
    // ~170ms at 48kHz, is the signature of this exact bug).
    let mut flushed = 0usize;
    while input_ring.pop().is_some() {
        flushed += 1;
    }
    tracing::info!("latency test: flushed {flushed} stale sample(s) before queuing impulse");

    pending_impulse.queue(&impulse);

    const TOTAL_WAIT: Duration = Duration::from_millis(300);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);
    let mut captured = Vec::with_capacity(sample_rate as usize / 2);
    let mut scratch = vec![0.0f32; sample_rate as usize];
    let deadline = std::time::Instant::now() + TOTAL_WAIT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(POLL_INTERVAL);
        let n = input_ring.pop_into(&mut scratch);
        captured.extend_from_slice(&scratch[..n]);
    }
    tracing::info!("latency test: captured {} sample(s) total", captured.len());

    measure(&impulse, &captured, sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_exact_delay() {
        let played = generate_test_impulse(64);
        let delay = 137;
        let mut captured = vec![0.0f32; delay + played.len() + 200];
        captured[delay..delay + played.len()].copy_from_slice(&played);

        let result = measure(&played, &captured, 48_000).expect("should detect the impulse");
        assert_eq!(result.round_trip_samples, delay);
        let expected_round_trip_ms = delay as f32 / 48_000.0 * 1000.0;
        assert!((result.round_trip_ms - expected_round_trip_ms).abs() < 1e-3);
        assert!(
            (result.estimated_total_ms
                - (expected_round_trip_ms + TICK_INTERVAL.as_secs_f32() * 1000.0))
                .abs()
                < 1e-3
        );
    }

    #[test]
    fn detects_delay_through_attenuation() {
        let played = generate_test_impulse(32);
        let delay = 50;
        let mut captured = vec![0.0f32; delay + played.len() + 100];
        for (i, &s) in played.iter().enumerate() {
            captured[delay + i] = s * 0.3; // attenuated, as through a real cable
        }

        let result = detect_offset(&played, &captured);
        assert_eq!(result, Some(delay));
    }

    #[test]
    fn silence_yields_no_detection() {
        let played = generate_test_impulse(32);
        let captured = vec![0.0f32; 500];
        assert_eq!(detect_offset(&played, &captured), None);
    }

    #[test]
    fn captured_shorter_than_played_yields_no_detection() {
        let played = generate_test_impulse(100);
        let captured = vec![0.0f32; 10];
        assert_eq!(detect_offset(&played, &captured), None);
    }

    #[test]
    fn offset_to_ms_is_correct() {
        assert!((offset_to_ms(4800, 48_000) - 100.0).abs() < 1e-3);
        assert_eq!(offset_to_ms(100, 0), 0.0);
    }
}

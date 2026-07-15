//! Latency measurement harness (spec/05-desktop-ui.md §5.9, TODO M1.10): plays
//! a short test impulse out the output device and listens for its arrival on
//! the input device via a loopback cable (or virtual loopback device),
//! reporting the measured added latency for display in Settings → Audio.
//!
//! Detection is a brute-force normalized cross-correlation peak — the test
//! signal is tiny (tens of ms), so this isn't a perf-sensitive path, and a
//! one-shot calibration tool doesn't need anything fancier.

use std::time::Duration;

use crate::capture::CaptureHost;

pub const IMPULSE_AMPLITUDE: f32 = 0.8;
/// Minimum normalized correlation to trust a detected offset — below this,
/// treat it as "no loopback signal found" rather than reporting noise.
const MIN_CORRELATION: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencyResult {
    pub samples: usize,
    pub ms: f32,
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
    Some(LatencyResult {
        samples,
        ms: offset_to_ms(samples, sample_rate),
    })
}

/// Drives an actual loopback test against a running [`CaptureHost`]: pushes
/// [`generate_test_impulse`] straight to the output ring pair (bypassing the
/// mix bus — this is a calibration tool, not program audio), waits for the
/// round trip, then drains `test_channel`'s input ring and measures the
/// offset. Requires real hardware (an output→input loopback path) to return
/// `Some`; exercised manually / at the M1.12 hardware soak, not in CI.
pub fn run_loopback_test(capture: &CaptureHost, test_channel: usize) -> Option<LatencyResult> {
    let sample_rate = capture.sample_rate();
    let impulse_len = (sample_rate as usize / 10).max(1); // 100 ms
    let impulse = generate_test_impulse(impulse_len);

    for &sample in &impulse {
        capture.output().push_frame([sample, sample]);
    }

    // Give the round trip (driver buffers + loopback path) time to complete.
    std::thread::sleep(Duration::from_millis(300));

    let ring = capture.input_rings().get(test_channel)?;
    let capture_len = sample_rate as usize / 2; // 500 ms capture window
    let mut captured = vec![0.0f32; capture_len];
    let n = ring.pop_into(&mut captured);
    captured.truncate(n);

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
        assert_eq!(result.samples, delay);
        assert!((result.ms - (delay as f32 / 48_000.0 * 1000.0)).abs() < 1e-3);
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

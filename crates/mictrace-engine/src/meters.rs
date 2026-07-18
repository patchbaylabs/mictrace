//! Per-channel level meters (spec/02-audio-engine.md §2.4): a 300 ms sliding-window
//! RMS, per-tick peak with a 1.5 s hold and 20 dB/s decay, and a true-clip flag
//! (≥3 consecutive samples at/above 0 dBFS − ε) that stays lit for 3 s after the
//! last clipped sample before auto-clearing. Emits `MeterFrame` per channel; the
//! tick loop (`tick.rs`) decouples the 30 Hz UI emission rate from the ~5 ms tick
//! cadence.

use std::collections::VecDeque;

pub const RMS_WINDOW_MS: f32 = 300.0;
pub const PEAK_HOLD_SECS: f32 = 1.5;
pub const PEAK_DECAY_DB_PER_SEC: f32 = 20.0;
/// "0 dBFS − ε": samples at or above this level count toward a clip run.
pub const CLIP_THRESHOLD_DB: f32 = -0.1;
/// Consecutive samples at/above `CLIP_THRESHOLD_DB` needed to set the sticky flag.
pub const CLIP_CONSECUTIVE: u32 = 3;
/// Seconds the clip flag stays set after the last clipped sample before it
/// auto-clears.
pub const CLIP_HOLD_SECS: f32 = 3.0;
/// Silence floor so `20 * log10(0)` doesn't produce `-inf`. Shared with
/// `decimate.rs` so meters and the timeline series use one dB convention.
pub(crate) const FLOOR_DB: f32 = -120.0;

pub(crate) fn linear_to_db(x: f32) -> f32 {
    // Short-circuits to the exact `FLOOR_DB` constant at/below the floor's
    // linear equivalent, rather than computing `log10(x.max(floor_linear))`
    // and hoping it rounds back to bit-exact `FLOOR_DB` — `log10`/`powf` are
    // libm calls, and that round-trip isn't guaranteed to land on the same
    // bit pattern across implementations (it happens to on the usual native
    // targets, but not under Miri's, which surfaced this as a spurious
    // `assert_eq!` failure on silence — a real fragility, not a Miri quirk).
    let floor_linear = db_to_linear(FLOOR_DB);
    if x <= floor_linear {
        FLOOR_DB
    } else {
        (20.0 * x.log10()).max(FLOOR_DB)
    }
}

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeterFrame {
    pub channel: u32,
    pub rms_db: f32,
    pub peak_db: f32,
    pub clip: bool,
}

/// Per-channel meter state, fed one block of samples per engine tick.
pub struct ChannelMeter {
    channel: u32,
    sample_rate: u32,
    window: VecDeque<(f64, usize)>,
    window_sum_sq: f64,
    window_samples: usize,
    peak_hold_db: f32,
    time_since_peak_s: f32,
    clip_run: u32,
    clip_sticky: bool,
    time_since_clip_s: f32,
}

impl ChannelMeter {
    pub fn new(channel: u32, sample_rate: u32) -> Self {
        Self {
            channel,
            sample_rate,
            window: VecDeque::new(),
            window_sum_sq: 0.0,
            window_samples: 0,
            peak_hold_db: FLOOR_DB,
            time_since_peak_s: 0.0,
            clip_run: 0,
            clip_sticky: false,
            time_since_clip_s: 0.0,
        }
    }

    fn window_capacity_samples(&self) -> usize {
        ((RMS_WINDOW_MS / 1000.0) * self.sample_rate as f32) as usize
    }

    /// UI-side acknowledgment that clears the sticky clip indicator early,
    /// ahead of the `CLIP_HOLD_SECS` auto-clear.
    pub fn clear_clip(&mut self) {
        self.clip_sticky = false;
        self.clip_run = 0;
        self.time_since_clip_s = 0.0;
    }

    /// Processes one tick's worth of samples for this channel and returns the
    /// current meter reading.
    pub fn process_block(&mut self, samples: &[f32]) -> MeterFrame {
        let n = samples.len();
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let block_peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        let dt = if self.sample_rate > 0 {
            n as f32 / self.sample_rate as f32
        } else {
            0.0
        };

        // --- RMS: 300 ms sliding window over per-tick sums of squares ---
        self.window.push_back((sum_sq, n));
        self.window_sum_sq += sum_sq;
        self.window_samples += n;
        let capacity = self.window_capacity_samples();
        while self.window_samples > capacity {
            match self.window.pop_front() {
                Some((old_sum, old_n)) => {
                    self.window_sum_sq -= old_sum;
                    self.window_samples -= old_n;
                }
                None => break,
            }
        }
        let rms = if self.window_samples > 0 {
            (self.window_sum_sq / self.window_samples as f64).sqrt() as f32
        } else {
            0.0
        };
        let rms_db = linear_to_db(rms);

        // --- Peak: per-tick max, with 1.5 s hold + 20 dB/s decay ---
        let block_peak_db = linear_to_db(block_peak);
        if block_peak_db >= self.peak_hold_db {
            self.peak_hold_db = block_peak_db;
            self.time_since_peak_s = 0.0;
        } else {
            self.time_since_peak_s += dt;
            if self.time_since_peak_s > PEAK_HOLD_SECS {
                let decay_elapsed = self.time_since_peak_s - PEAK_HOLD_SECS;
                let decayed = self.peak_hold_db - PEAK_DECAY_DB_PER_SEC * dt;
                self.peak_hold_db = decayed.max(block_peak_db).max(FLOOR_DB);
                let _ = decay_elapsed; // decay is applied incrementally per tick above
            }
        }

        // --- True clip: set once 3+ consecutive near-full-scale samples seen,
        // held for CLIP_HOLD_SECS after the last clipped sample then auto-cleared ---
        let clip_threshold = db_to_linear(CLIP_THRESHOLD_DB);
        let mut clipped_this_block = false;
        for &s in samples {
            if s.abs() >= clip_threshold {
                self.clip_run += 1;
                if self.clip_run >= CLIP_CONSECUTIVE {
                    self.clip_sticky = true;
                    clipped_this_block = true;
                }
            } else {
                self.clip_run = 0;
            }
        }
        if clipped_this_block {
            self.time_since_clip_s = 0.0;
        } else if self.clip_sticky {
            self.time_since_clip_s += dt;
            if self.time_since_clip_s > CLIP_HOLD_SECS {
                self.clip_sticky = false;
            }
        }

        MeterFrame {
            channel: self.channel,
            rms_db,
            peak_db: self.peak_hold_db,
            clip: self.clip_sticky,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_block(
        amplitude: f32,
        freq_hz: f32,
        sample_rate: u32,
        n: usize,
        phase0: f32,
    ) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                amplitude * (phase0 + 2.0 * std::f32::consts::PI * freq_hz * t).sin()
            })
            .collect()
    }

    #[test]
    fn silence_reads_floor_and_no_clip() {
        let mut meter = ChannelMeter::new(0, 48_000);
        let frame = meter.process_block(&vec![0.0f32; 2400]);
        assert_eq!(frame.rms_db, FLOOR_DB);
        assert_eq!(frame.peak_db, FLOOR_DB);
        assert!(!frame.clip);
    }

    #[test]
    fn sine_reports_expected_rms_and_peak_dbfs() {
        let sample_rate = 48_000;
        let mut meter = ChannelMeter::new(0, sample_rate);
        // Amplitude 0.5 => peak -6.02 dBFS, RMS (0.5/sqrt(2)) => -9.03 dBFS.
        // Feed enough ticks (~240 samples/5ms) to fill the 300 ms window and
        // guarantee at least one full cycle hits the true peak.
        let block = 240;
        let mut phase = 0.0;
        let mut frame = MeterFrame {
            channel: 0,
            rms_db: FLOOR_DB,
            peak_db: FLOOR_DB,
            clip: false,
        };
        for _ in 0..(sample_rate as usize / block) {
            let samples = sine_block(0.5, 1000.0, sample_rate, block, phase);
            phase += 2.0 * std::f32::consts::PI * 1000.0 * (block as f32 / sample_rate as f32);
            frame = meter.process_block(&samples);
        }
        assert!(
            (frame.rms_db - (-9.03)).abs() < 0.5,
            "rms_db = {}",
            frame.rms_db
        );
        assert!(
            (frame.peak_db - (-6.02)).abs() < 0.5,
            "peak_db = {}",
            frame.peak_db
        );
        assert!(!frame.clip);
    }

    #[test]
    fn impulse_holds_then_decays() {
        let sample_rate = 48_000;
        let mut meter = ChannelMeter::new(0, sample_rate);
        let mut impulse = vec![0.0f32; 240];
        impulse[0] = 1.0; // 0 dBFS impulse
        let frame = meter.process_block(&impulse);
        assert!((frame.peak_db - 0.0).abs() < 0.01);

        // During the 1.5 s hold, silence must not move the held peak.
        let silence = vec![0.0f32; 240];
        let hold_ticks = (1.0 / (240.0 / sample_rate as f32)) as usize; // ~1.0 s worth
        let mut frame = frame;
        for _ in 0..hold_ticks {
            frame = meter.process_block(&silence);
        }
        assert!(
            (frame.peak_db - 0.0).abs() < 0.5,
            "peak should still be held: {}",
            frame.peak_db
        );

        // Push well past the hold window; decay at 20 dB/s should show up.
        for _ in 0..hold_ticks * 3 {
            frame = meter.process_block(&silence);
        }
        assert!(
            frame.peak_db < -10.0,
            "peak should have decayed substantially: {}",
            frame.peak_db
        );
    }

    #[test]
    fn three_consecutive_full_scale_samples_sets_sticky_clip() {
        let mut meter = ChannelMeter::new(0, 48_000);
        let mut block = vec![0.0f32; 10];
        block[3] = 1.0;
        block[4] = 1.0;
        block[5] = 1.0;
        let frame = meter.process_block(&block);
        assert!(frame.clip);

        // Stays sticky across subsequent silent blocks until cleared.
        let frame = meter.process_block(&[0.0f32; 100]);
        assert!(frame.clip);
        meter.clear_clip();
        let frame = meter.process_block(&[0.0f32; 100]);
        assert!(!frame.clip);
    }

    #[test]
    fn clip_auto_clears_after_hold_secs() {
        let sample_rate = 48_000;
        let mut meter = ChannelMeter::new(0, sample_rate);
        let mut block = vec![0.0f32; 10];
        block[3] = 1.0;
        block[4] = 1.0;
        block[5] = 1.0;
        let frame = meter.process_block(&block);
        assert!(frame.clip);

        // Just under the hold window: still lit. Leave a healthy margin below
        // CLIP_HOLD_SECS so accumulated f32 rounding across many ticks can't
        // flip this into the "past the hold" case.
        let silence = vec![0.0f32; 240];
        let ticks_per_sec = sample_rate as f32 / silence.len() as f32;
        let just_under_hold = ((CLIP_HOLD_SECS - 0.5) * ticks_per_sec) as usize;
        let mut frame = frame;
        for _ in 0..just_under_hold {
            frame = meter.process_block(&silence);
        }
        assert!(
            frame.clip,
            "clip should still be held just under CLIP_HOLD_SECS"
        );

        // Push well past the hold window: should auto-clear without calling clear_clip().
        for _ in 0..ticks_per_sec as usize {
            frame = meter.process_block(&silence);
        }
        assert!(
            !frame.clip,
            "clip should have auto-cleared after CLIP_HOLD_SECS"
        );
    }

    #[test]
    fn two_consecutive_full_scale_samples_does_not_clip() {
        let mut meter = ChannelMeter::new(0, 48_000);
        let mut block = vec![0.0f32; 10];
        block[3] = 1.0;
        block[4] = 1.0;
        let frame = meter.process_block(&block);
        assert!(!frame.clip);
    }

    #[test]
    fn rms_window_forgets_old_loud_blocks() {
        let sample_rate = 48_000;
        let mut meter = ChannelMeter::new(0, sample_rate);
        let loud = vec![0.9f32; 240];
        for _ in 0..10 {
            meter.process_block(&loud);
        }
        // The 300 ms window holds 60 blocks of 240 samples; push well past
        // that many silence blocks so every loud block has been evicted.
        let silence = vec![0.0f32; 240];
        let mut frame = MeterFrame {
            channel: 0,
            rms_db: FLOOR_DB,
            peak_db: FLOOR_DB,
            clip: false,
        };
        for _ in 0..70 {
            frame = meter.process_block(&silence);
        }
        assert_eq!(frame.rms_db, FLOOR_DB, "rms_db = {}", frame.rms_db);
    }
}

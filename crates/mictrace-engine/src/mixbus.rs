//! Per-listener monitor mix (spec/02-audio-engine.md §2.8). Each listener (the
//! local operator, or a network client) owns a `ListenSelection` — solo (one
//! channel) or multi (sum of selected channels, each with its own trim) — and
//! selections are fully independent of one another: soloing a channel for one
//! listener never affects any other. Output is a soft-clipped dual-mono block
//! (per-channel pan is a v2 nicety per spec). Replay-cursor listening (spec
//! §2.8's third mode) is the same selection fed from the replay rings instead
//! of the live tap — see `crate::transport` for the per-listener cursor and
//! `EngineTick::run_with` for the tap switch.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

/// Upper end of the operator's monitor volume. Mics are deliberately not run
/// hot (dynamic range), so the monitor mix routinely needs real boost; the
/// soft clip after the gain stage keeps a boosted peak from ever hard clipping.
pub const MONITOR_GAIN_MAX_DB: f32 = 30.0;

/// Process-wide monitor volume (linear gain as `f32` bits), `1.0` = unity.
/// A static rather than a handle threaded through the engine thread's spawn
/// signature: it is one operator-facing knob, read with a single relaxed load
/// per tick / output callback (no lock, no allocation — RT-safe).
static MONITOR_GAIN: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0f32

/// Sets the monitor volume in dB, clamped to `..=MONITOR_GAIN_MAX_DB`. Anything
/// at or below −60 dB is treated as mute.
pub fn set_monitor_gain_db(db: f32) {
    MONITOR_GAIN.store(monitor_gain_from_db(db).to_bits(), Ordering::Relaxed);
}

/// Current monitor volume as a linear gain.
pub fn monitor_gain() -> f32 {
    f32::from_bits(MONITOR_GAIN.load(Ordering::Relaxed))
}

/// dB → linear monitor gain (pure; what [`set_monitor_gain_db`] stores).
pub fn monitor_gain_from_db(db: f32) -> f32 {
    if db.is_nan() || db <= -60.0 {
        0.0
    } else {
        db_to_linear(db.min(MONITOR_GAIN_MAX_DB))
    }
}

/// −3 dBFS: the soft-clip knee starts here, linear below it.
pub const SOFT_CLIP_THRESHOLD_DB: f32 = -3.0;

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Soft clip: linear passthrough below the knee, `tanh`-shaped saturation
/// above it that asymptotically approaches ±1.0 with a continuous slope at
/// the knee (matches the linear region's slope of 1 at the threshold).
pub fn soft_clip(x: f32) -> f32 {
    let threshold = db_to_linear(SOFT_CLIP_THRESHOLD_DB);
    let mag = x.abs();
    if mag <= threshold {
        return x;
    }
    let span = 1.0 - threshold;
    let over = (mag - threshold) / span;
    let shaped = threshold + span * over.tanh();
    x.signum() * shaped
}

/// What a single listener currently wants to hear.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum ListenSelection {
    #[default]
    None,
    /// Exactly one channel, unweighted.
    Solo(u32),
    /// Sum of channels, each at its own linear trim.
    Multi(HashMap<u32, f32>),
}

impl ListenSelection {
    pub fn solo(channel: u32) -> Self {
        Self::Solo(channel)
    }

    pub fn multi(trims: impl IntoIterator<Item = (u32, f32)>) -> Self {
        Self::Multi(trims.into_iter().collect())
    }
}

/// Mixes one tick's worth of per-channel blocks according to `selection`,
/// returning a soft-clipped dual-mono (`[L, R]`, `L == R`) output block of
/// `block_len` frames. Missing channels (not present in `channel_blocks`, or
/// shorter than `block_len`) contribute silence for the gap — a channel
/// dropping out mid-block must never panic the mix.
pub fn mix(
    selection: &ListenSelection,
    channel_blocks: &HashMap<u32, &[f32]>,
    block_len: usize,
) -> Vec<[f32; 2]> {
    let mut sum = vec![0.0f32; block_len];
    match selection {
        ListenSelection::None => {}
        ListenSelection::Solo(channel) => {
            if let Some(block) = channel_blocks.get(channel) {
                for (i, slot) in sum.iter_mut().enumerate().take(block.len()) {
                    *slot = block[i];
                }
            }
        }
        ListenSelection::Multi(trims) => {
            for (channel, trim) in trims {
                if let Some(block) = channel_blocks.get(channel) {
                    for (i, slot) in sum.iter_mut().enumerate().take(block.len()) {
                        *slot += block[i] * trim;
                    }
                }
            }
        }
    }
    sum.into_iter()
        .map(|s| {
            let clipped = soft_clip(s);
            [clipped, clipped]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_gain_from_db_clamps_and_mutes() {
        assert!((monitor_gain_from_db(0.0) - 1.0).abs() < 1e-6);
        assert!((monitor_gain_from_db(20.0) - 10.0).abs() < 1e-4);
        assert_eq!(monitor_gain_from_db(-60.0), 0.0);
        assert_eq!(monitor_gain_from_db(f32::NAN), 0.0);
        assert_eq!(
            monitor_gain_from_db(99.0),
            monitor_gain_from_db(MONITOR_GAIN_MAX_DB)
        );
    }

    #[test]
    fn none_selection_is_silence() {
        let blocks: HashMap<u32, &[f32]> = HashMap::new();
        let out = mix(&ListenSelection::None, &blocks, 4);
        assert_eq!(out, vec![[0.0, 0.0]; 4]);
    }

    #[test]
    fn solo_passes_single_channel_unweighted() {
        let ch5: Vec<f32> = vec![0.1, 0.2, 0.3];
        let mut blocks: HashMap<u32, &[f32]> = HashMap::new();
        blocks.insert(5, &ch5);
        blocks.insert(7, &[0.9, 0.9, 0.9]);
        let out = mix(&ListenSelection::solo(5), &blocks, 3);
        for (frame, expected) in out.iter().zip(ch5.iter()) {
            assert!((frame[0] - expected).abs() < 1e-6);
            assert_eq!(frame[0], frame[1], "dual-mono: L must equal R");
        }
    }

    #[test]
    fn multi_sums_trimmed_channels_below_clip_threshold() {
        let ch1: Vec<f32> = vec![0.1, 0.1];
        let ch2: Vec<f32> = vec![0.1, 0.1];
        let mut blocks: HashMap<u32, &[f32]> = HashMap::new();
        blocks.insert(1, &ch1);
        blocks.insert(2, &ch2);
        let selection = ListenSelection::multi([(1, 1.0), (2, 0.5)]);
        let out = mix(&selection, &blocks, 2);
        // 0.1*1.0 + 0.1*0.5 = 0.15, well under the -3 dBFS knee so unclipped.
        for frame in &out {
            assert!((frame[0] - 0.15).abs() < 1e-5, "got {}", frame[0]);
        }
    }

    #[test]
    fn selections_are_independent() {
        let ch5: Vec<f32> = vec![0.4];
        let ch7: Vec<f32> = vec![0.2];
        let mut blocks: HashMap<u32, &[f32]> = HashMap::new();
        blocks.insert(5, &ch5);
        blocks.insert(7, &ch7);

        let listener_a = ListenSelection::solo(5);
        let listener_b = ListenSelection::multi([(5, 1.0), (7, 1.0)]);

        let out_a = mix(&listener_a, &blocks, 1);
        let out_b = mix(&listener_b, &blocks, 1);

        assert!((out_a[0][0] - 0.4).abs() < 1e-6);
        assert!((out_b[0][0] - 0.6).abs() < 1e-6);
    }

    #[test]
    fn missing_or_short_channel_contributes_silence_not_panic() {
        let short: Vec<f32> = vec![0.5];
        let mut blocks: HashMap<u32, &[f32]> = HashMap::new();
        blocks.insert(1, &short);
        let selection = ListenSelection::multi([(1, 1.0), (99, 1.0)]);
        let out = mix(&selection, &blocks, 4);
        assert!((out[0][0] - 0.5).abs() < 1e-6);
        assert_eq!(out[1], [0.0, 0.0]);
        assert_eq!(out[2], [0.0, 0.0]);
        assert_eq!(out[3], [0.0, 0.0]);
    }

    #[test]
    fn soft_clip_is_continuous_and_bounded() {
        let threshold = db_to_linear(SOFT_CLIP_THRESHOLD_DB);
        // Linear region: passthrough.
        assert!((soft_clip(0.1) - 0.1).abs() < 1e-6);
        // Continuous at the knee.
        assert!((soft_clip(threshold) - threshold).abs() < 1e-4);
        // Never exceeds full scale even for large inputs (tanh saturates to
        // exactly 1.0 in f32 well before x=10, so this is `<=`, not `<`).
        assert!(soft_clip(10.0) <= 1.0);
        assert!(soft_clip(-10.0) >= -1.0);
        // Monotonic increasing.
        assert!(soft_clip(0.9) > soft_clip(0.8));
    }
}

//! Engine tick orchestration (spec/01-architecture.md §threads, spec/02-audio-
//! engine.md §2.1): for each channel, drain its input ring into a pre-allocated
//! scratch block, update its meter, then mix the local listener's selection
//! into a dual-mono output block. Every buffer is allocated once in `new` —
//! `run` never allocates (see `tests/no_alloc.rs`).
//!
//! The OS thread that calls `run` on a ~5 ms cadence with elevated priority,
//! and the `MeterFrame` emission decoupling to 30 Hz for the UI, live in
//! `mictrace-server` (this crate has no threads, no I/O). `mixbus::mix`'s
//! `HashMap`-keyed API is for sparse/testable listener selections; this
//! hot path mixes directly over the contiguous scratch array instead, since
//! by tick time the patch fan-out has already mapped channels to contiguous
//! indices.

use crate::meters::{ChannelMeter, MeterFrame};
use crate::mixbus::{soft_clip, ListenSelection};
use crate::ring::SampleRing;

/// Which per-channel blocks feed the monitor mix this tick (spec/02 §2.3:
/// "a replay cursor per listener feeds the monitor mix *instead of* the live
/// tap"). The engine never reads the replay rings itself — the host fills
/// the selected channels' blocks via [`EngineTick::replay_block_mut`] before
/// the tick when this is `Replay` (the rings' `ReplayWriter`s live on the
/// same thread, so those reads are plain same-thread copies).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixTap {
    /// The blocks just drained from the input rings.
    Live,
    /// The pre-filled replay scratch blocks.
    Replay,
    /// Zeros (replay is paused). Metering still runs on the live blocks —
    /// the grid must keep showing *now* even while the audio is historical
    /// (spec/05 §5.4).
    Silence,
}

pub struct EngineTick {
    block_len: usize,
    meters: Vec<ChannelMeter>,
    scratch: Vec<Vec<f32>>,
    replay_scratch: Vec<Vec<f32>>,
    frames: Vec<MeterFrame>,
    mix_scratch: Vec<[f32; 2]>,
}

impl EngineTick {
    pub fn new(channel_count: usize, block_len: usize, sample_rate: u32) -> Self {
        let meters = (0..channel_count)
            .map(|c| ChannelMeter::new(c as u32, sample_rate))
            .collect();
        let scratch = (0..channel_count)
            .map(|_| vec![0.0f32; block_len])
            .collect();
        let replay_scratch = (0..channel_count)
            .map(|_| vec![0.0f32; block_len])
            .collect();
        let frames = vec![
            MeterFrame {
                channel: 0,
                rms_db: -120.0,
                peak_db: -120.0,
                clip: false,
            };
            channel_count
        ];
        let mix_scratch = vec![[0.0f32; 2]; block_len];
        Self {
            block_len,
            meters,
            scratch,
            replay_scratch,
            frames,
            mix_scratch,
        }
    }

    pub fn channel_count(&self) -> usize {
        self.meters.len()
    }

    pub fn block_len(&self) -> usize {
        self.block_len
    }

    /// The live block last drained for channel `ch` (empty if out of range).
    /// The host's replay write path appends exactly this to the channel's
    /// `ReplayWriter` after each tick (spec/02 §2.1's "replay ring" stage).
    pub fn channel_block(&self, ch: usize) -> &[f32] {
        self.scratch.get(ch).map_or(&[], |b| b.as_slice())
    }

    /// The replay scratch block for channel `ch`, for the host to fill (from
    /// the channel's replay ring at the transport cursor) before a
    /// [`MixTap::Replay`] tick. Pre-allocated in `new`; filling it is pure
    /// stores, keeping the tick path allocation-free.
    pub fn replay_block_mut(&mut self, ch: usize) -> Option<&mut [f32]> {
        self.replay_scratch.get_mut(ch).map(|b| b.as_mut_slice())
    }

    /// One live tick: [`run_with`](Self::run_with) at the live tap, unfaded.
    pub fn run(
        &mut self,
        inputs: &[&SampleRing],
        selection: &ListenSelection,
    ) -> (&[MeterFrame], &[[f32; 2]]) {
        self.run_with(inputs, selection, MixTap::Live, (1.0, 1.0))
    }

    /// One tick. `inputs[ch]` is the ring for channel `ch`; missing/short
    /// entries underrun as silence rather than panicking. Every input ring is
    /// always drained and metered — the tap only decides what feeds the
    /// monitor mix, never what the grid shows (spec/05 §5.4: while in replay
    /// "the grid keeps showing *live* meters"). `fade` is a linear gain ramp
    /// `(start, end)` applied across the mixed block after the soft clip;
    /// the transport (`crate::transport`) uses it to make live/replay
    /// switches, seeks, and pause/resume click-free. Returns the fresh
    /// per-channel meter frames and the mixed dual-mono output block, both
    /// borrowed from buffers owned by `self`.
    pub fn run_with(
        &mut self,
        inputs: &[&SampleRing],
        selection: &ListenSelection,
        tap: MixTap,
        fade: (f32, f32),
    ) -> (&[MeterFrame], &[[f32; 2]]) {
        for ch in 0..self.scratch.len() {
            let buf = &mut self.scratch[ch];
            let n = inputs.get(ch).map_or(0, |ring| ring.pop_into(buf));
            for s in buf.iter_mut().skip(n) {
                *s = 0.0;
            }
            self.frames[ch] = self.meters[ch].process_block(buf);
        }

        for slot in self.mix_scratch.iter_mut() {
            *slot = [0.0, 0.0];
        }

        // Field-disjoint borrows: `source` borrows only the chosen scratch
        // field, so `self.mix_scratch` stays mutably borrowable below.
        let source = match tap {
            MixTap::Live => Some(&self.scratch),
            MixTap::Replay => Some(&self.replay_scratch),
            MixTap::Silence => None,
        };
        if let Some(source) = source {
            match selection {
                ListenSelection::None => {}
                ListenSelection::Solo(channel) => {
                    if let Some(buf) = source.get(*channel as usize) {
                        for (slot, &s) in self.mix_scratch.iter_mut().zip(buf.iter()) {
                            slot[0] = s;
                        }
                    }
                }
                ListenSelection::Multi(trims) => {
                    for (channel, trim) in trims {
                        if let Some(buf) = source.get(*channel as usize) {
                            for (slot, &s) in self.mix_scratch.iter_mut().zip(buf.iter()) {
                                slot[0] += s * trim;
                            }
                        }
                    }
                }
            }
        }

        // Soft clip, then the fade ramp — post-clip so a ramp-down truly
        // lands on zero at the block's last sample (the click-free contract).
        let (fade_start, fade_end) = fade;
        let denom = self.mix_scratch.len().saturating_sub(1).max(1) as f32;
        for (i, slot) in self.mix_scratch.iter_mut().enumerate() {
            let gain = fade_start + (fade_end - fade_start) * (i as f32 / denom);
            let clipped = soft_clip(slot[0]) * gain;
            *slot = [clipped, clipped];
        }

        (&self.frames, &self.mix_scratch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring_with(samples: &[f32]) -> SampleRing {
        let ring = SampleRing::new(samples.len().max(2));
        ring.push_slice(samples);
        ring
    }

    #[test]
    fn drains_each_channel_and_meters_it() {
        let ring0 = ring_with(&[0.5; 16]);
        let ring1 = ring_with(&[0.0; 16]);
        let inputs: Vec<&SampleRing> = vec![&ring0, &ring1];
        let mut tick = EngineTick::new(2, 16, 48_000);
        let (frames, _out) = tick.run(&inputs, &ListenSelection::None);
        assert_eq!(frames[0].channel, 0);
        assert_eq!(frames[1].channel, 1);
        assert!(frames[0].rms_db > frames[1].rms_db);
    }

    #[test]
    fn underrun_fills_silence_without_panicking() {
        let ring0 = ring_with(&[0.5; 4]); // shorter than block_len
        let inputs: Vec<&SampleRing> = vec![&ring0];
        let mut tick = EngineTick::new(1, 16, 48_000);
        let (frames, _out) = tick.run(&inputs, &ListenSelection::None);
        assert!(frames[0].rms_db.is_finite());
    }

    #[test]
    fn solo_mixes_only_selected_channel_dual_mono() {
        let ring0 = ring_with(&[0.3; 8]);
        let ring1 = ring_with(&[0.9; 8]);
        let inputs: Vec<&SampleRing> = vec![&ring0, &ring1];
        let mut tick = EngineTick::new(2, 8, 48_000);
        let (_frames, out) = tick.run(&inputs, &ListenSelection::solo(0));
        for frame in out {
            assert!((frame[0] - 0.3).abs() < 1e-5);
            assert_eq!(frame[0], frame[1]);
        }
    }

    #[test]
    fn replay_tap_mixes_replay_blocks_but_meters_stay_live() {
        let ring0 = ring_with(&[0.8; 8]); // hot live input
        let inputs: Vec<&SampleRing> = vec![&ring0];
        let mut tick = EngineTick::new(1, 8, 48_000);
        if let Some(block) = tick.replay_block_mut(0) {
            block.fill(0.25);
        }
        let (frames, out) = tick.run_with(
            &inputs,
            &ListenSelection::solo(0),
            MixTap::Replay,
            (1.0, 1.0),
        );
        for frame in out {
            assert!(
                (frame[0] - 0.25).abs() < 1e-5,
                "mix must come from the replay block, got {}",
                frame[0]
            );
        }
        // The grid must keep showing *now*: the meter saw the 0.8 live block.
        assert!(frames[0].peak_db > -3.0, "got {}", frames[0].peak_db);
    }

    #[test]
    fn silence_tap_outputs_zeros_despite_hot_inputs() {
        let ring0 = ring_with(&[0.9; 8]);
        let inputs: Vec<&SampleRing> = vec![&ring0];
        let mut tick = EngineTick::new(1, 8, 48_000);
        if let Some(block) = tick.replay_block_mut(0) {
            block.fill(0.9); // stale replay data must not leak either
        }
        let (_frames, out) = tick.run_with(
            &inputs,
            &ListenSelection::solo(0),
            MixTap::Silence,
            (1.0, 1.0),
        );
        assert!(out.iter().all(|f| *f == [0.0, 0.0]));
    }

    #[test]
    fn fade_ramp_hits_exact_endpoints() {
        let ring0 = ring_with(&[0.5; 8]);
        let inputs: Vec<&SampleRing> = vec![&ring0];
        let mut tick = EngineTick::new(1, 8, 48_000);
        // Ramp-down: full gain at sample 0, exactly zero at the last sample.
        let (_f, out) = tick.run_with(&inputs, &ListenSelection::solo(0), MixTap::Live, (1.0, 0.0));
        assert!((out[0][0] - 0.5).abs() < 1e-5, "got {}", out[0][0]);
        assert_eq!(out[7][0], 0.0, "ramp-down must land on exactly zero");
        // Ramp-up: exactly zero at sample 0.
        let ring0 = ring_with(&[0.5; 8]);
        let inputs: Vec<&SampleRing> = vec![&ring0];
        let (_f, out) = tick.run_with(&inputs, &ListenSelection::solo(0), MixTap::Live, (0.0, 1.0));
        assert_eq!(out[0][0], 0.0, "ramp-up must start from exactly zero");
        assert!((out[7][0] - 0.5).abs() < 1e-5, "got {}", out[7][0]);
    }

    #[test]
    fn channel_block_exposes_the_drained_live_block() {
        let ring0 = ring_with(&[0.3; 4]);
        let inputs: Vec<&SampleRing> = vec![&ring0];
        let mut tick = EngineTick::new(1, 4, 48_000);
        let _ = tick.run(&inputs, &ListenSelection::None);
        assert_eq!(tick.channel_block(0), &[0.3; 4]);
        assert!(tick.channel_block(99).is_empty(), "OOB reads as empty");
    }

    #[test]
    fn multi_sums_trimmed_channels() {
        let ring0 = ring_with(&[0.1; 4]);
        let ring1 = ring_with(&[0.1; 4]);
        let inputs: Vec<&SampleRing> = vec![&ring0, &ring1];
        let mut tick = EngineTick::new(2, 4, 48_000);
        let selection = ListenSelection::multi([(0, 1.0), (1, 0.5)]);
        let (_frames, out) = tick.run(&inputs, &selection);
        for frame in out {
            assert!((frame[0] - 0.15).abs() < 1e-5, "got {}", frame[0]);
        }
    }
}

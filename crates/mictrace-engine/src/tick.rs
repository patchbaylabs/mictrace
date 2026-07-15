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

pub struct EngineTick {
    block_len: usize,
    meters: Vec<ChannelMeter>,
    scratch: Vec<Vec<f32>>,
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

    /// One tick. `inputs[ch]` is the ring for channel `ch`; missing/short
    /// entries underrun as silence rather than panicking. Returns the fresh
    /// per-channel meter frames and the mixed dual-mono output block, both
    /// borrowed from buffers owned by `self`.
    pub fn run(
        &mut self,
        inputs: &[&SampleRing],
        selection: &ListenSelection,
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

        match selection {
            ListenSelection::None => {}
            ListenSelection::Solo(channel) => {
                if let Some(buf) = self.scratch.get(*channel as usize) {
                    for (slot, &s) in self.mix_scratch.iter_mut().zip(buf.iter()) {
                        slot[0] = s;
                    }
                }
            }
            ListenSelection::Multi(trims) => {
                for (channel, trim) in trims {
                    if let Some(buf) = self.scratch.get(*channel as usize) {
                        for (slot, &s) in self.mix_scratch.iter_mut().zip(buf.iter()) {
                            slot[0] += s * trim;
                        }
                    }
                }
            }
        }

        for slot in self.mix_scratch.iter_mut() {
            let clipped = soft_clip(slot[0]);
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

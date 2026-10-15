//! cpal output stream for client mode (spec/01-architecture.md: "Client
//! mode is the same picture minus capture: QUIC client feeds decoded Opus
//! into the monitor-mix path"; TODO M4.8). Lives at the crate root, not
//! under `net/`, mirroring `audio_stream`'s own precedent (`net`'s module
//! doc comment bars the tick/RT threads from touching anything under it) —
//! this module is squarely audio-hardware code, `net::client_audio::
//! AudioOut`'s one production consumer.
//!
//! Reuses `capture.rs`'s "`cpal::Stream` is `!Send` on macOS, so live
//! streams are kept in a thread-local `Vec`, never behind an `Arc`"
//! convention (AGENTS.md) with its **own** thread-local — server mode
//! (`capture`) and client mode (`this module`) are mutually exclusive in
//! v1 (`mictrace-desktop::app`'s "one mode at a time" design decision), but
//! nothing here assumes that, so keeping the two thread-locals independent
//! costs nothing and avoids an unnecessary coupling between them.
//!
//! Pulls decoded PCM from [`AudioOut`] (mono, spec/03 §3.4's client-side
//! downmix) and duplicates it into every output channel — "dual-mono" for
//! the common stereo case — silence on underrun (an output device draining
//! faster than decoded audio arrives; on top of whatever the jitter
//! buffer's own Opus PLC already concealed in-stream). v1 requires the
//! output device's sample rate to already be [`REQUIRED_SAMPLE_RATE`] (the
//! network feed's fixed rate, spec/03 §3.4) — resampling is out of scope
//! (spec/07-roadmap.md's post-v1 parking lot: "Output-side adaptive
//! resampler"); a mismatched device surfaces
//! [`ClientOutputError::SampleRateMismatch`] rather than silently playing
//! at the wrong pitch/speed.

use std::cell::RefCell;

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};

use crate::net::client_audio::AudioOut;

thread_local! {
    static OWNED_CLIENT_OUTPUT_STREAMS: RefCell<Vec<Stream>> = const { RefCell::new(Vec::new()) };
}

/// spec/03 §3.4: Opus/the network feed is fixed at 48 kHz. v1 output
/// devices must already run at this rate — see this module's doc comment.
pub const REQUIRED_SAMPLE_RATE: u32 = 48_000;

/// Preallocated mono scratch capacity the RT output callback pops into —
/// generously above any output callback block size a real device will
/// request (a few hundred to a couple thousand frames is typical; `net::
/// client_audio::AUDIO_OUT_CAPACITY_FRAMES` — the ring this pulls from —
/// is 4096, the same order of magnitude), so the callback itself never
/// allocates (AGENTS.md's "the audio callback is sacred": no allocation,
/// no locks, no syscalls). A device that somehow requests a larger block
/// than this in one callback just gets silence for the overflow
/// (`start`'s callback splits `data` at this capacity) rather than a
/// panic or a per-callback allocation.
const MONO_SCRATCH_CAPACITY: usize = 8192;

#[derive(Debug, thiserror::Error)]
pub enum ClientOutputError {
    #[error("cpal error: {0}")]
    Cpal(#[from] cpal::Error),
    #[error(
        "output device sample rate is {device} Hz; client-mode playback requires {required} Hz \
         (spec/03's fixed network sample rate) -- resampling isn't supported yet, pick a {required} Hz output device"
    )]
    SampleRateMismatch { device: u32, required: u32 },
    #[error("unsupported sample format {0:?} (v1 requires f32)")]
    UnsupportedSampleFormat(cpal::SampleFormat),
}

/// What a successfully opened client-mode output stream reports back —
/// just the negotiated sample rate today (always [`REQUIRED_SAMPLE_RATE`],
/// [`resolve_output_config`] rejects anything else), kept as a real struct
/// rather than a bare `()` so a caller has something to log/display
/// without reaching back into the device config itself.
pub struct ClientOutputHandle {
    pub sample_rate: u32,
}

/// Resolves `device`'s default output config against
/// [`REQUIRED_SAMPLE_RATE`]/f32 — same "use the default config, error on
/// mismatch rather than scanning for an alternate" convention `capture::
/// start` already uses for its own input/output device negotiation.
fn resolve_output_config(device: &cpal::Device) -> Result<StreamConfig, ClientOutputError> {
    let config = device.default_output_config()?;
    if config.sample_rate() != REQUIRED_SAMPLE_RATE {
        return Err(ClientOutputError::SampleRateMismatch {
            device: config.sample_rate(),
            required: REQUIRED_SAMPLE_RATE,
        });
    }
    if config.sample_format() != SampleFormat::F32 {
        return Err(ClientOutputError::UnsupportedSampleFormat(
            config.sample_format(),
        ));
    }
    Ok(config.config())
}

/// Fills one interleaved output callback block (`channels` per frame) from
/// up to `popped` valid mono samples in `mono[..popped]` (the rest of
/// `mono`, if any, is unread stale scratch), duplicating each mono sample
/// across every output channel (dual-mono, this module's doc comment) and
/// writing silence for any frame beyond `popped` — an underrun. Pure,
/// allocation-free, and total for any `mono`/`out` lengths (never panics on
/// a short `mono` as long as `popped <= mono.len()`, which every real
/// caller — [`AudioOut::pop_into`]'s own contract — guarantees), so it's
/// exercised directly by unit tests without a real audio device.
pub fn fill_dual_mono_block(out: &mut [f32], channels: usize, mono: &[f32], popped: usize) {
    if channels == 0 {
        return;
    }
    for (i, frame) in out.chunks_mut(channels).enumerate() {
        let sample = if i < popped { mono[i] } else { 0.0 };
        for s in frame.iter_mut() {
            *s = sample;
        }
    }
}

/// Opens and immediately plays a client-mode output stream on
/// `output_device`, pulling from `audio_out` (spec/01's "QUIC client feeds
/// decoded Opus into the monitor-mix path"). Unlike `capture::start`/
/// `capture::play_all_on_this_thread`'s split (which exists to avoid a
/// race against the *server's* engine-tick-thread setup), client mode has
/// no such race — `audio_out`'s ring already exists and is safe to drain
/// from the instant a `ClientSession` is created — so this plays
/// immediately rather than requiring a separate "now start it" call.
///
/// Must be called on the thread that will keep the stream alive: the
/// underlying `Stream` is stashed in a thread-local (`!Send` on macOS,
/// this module's doc comment). Call [`stop_all_on_this_thread`] to tear it
/// down — tied to the `ClientSession`'s lifecycle in `mictrace-desktop`
/// (opened on `Connected`, closed on disconnect/failure, TODO M4.8).
pub fn start(
    output_device: &cpal::Device,
    audio_out: AudioOut,
) -> Result<ClientOutputHandle, ClientOutputError> {
    let config = resolve_output_config(output_device)?;
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate;
    let mut mono_scratch = vec![0.0f32; MONO_SCRATCH_CAPACITY];

    let stream = output_device.build_output_stream(
        config,
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            if channels == 0 {
                data.fill(0.0);
                return;
            }
            let total_frames = data.len() / channels;
            let frames = total_frames.min(mono_scratch.len());
            let popped = audio_out.pop_into(&mut mono_scratch[..frames]);
            // Operator monitor volume on the decoded stream only (the chime
            // has its own level); soft-clipped so boost can't hard clip.
            let volume = mictrace_engine::mixbus::monitor_gain();
            if volume != 1.0 {
                for s in &mut mono_scratch[..popped.min(frames)] {
                    *s = mictrace_engine::mixbus::soft_clip(*s * volume);
                }
            }
            let popped = audio_out.mix_chime(&mut mono_scratch[..frames], popped);
            let (head, tail) = data.split_at_mut(frames * channels);
            fill_dual_mono_block(head, channels, &mono_scratch[..frames], popped);
            // Only ever nonempty if a device requested a block larger than
            // `MONO_SCRATCH_CAPACITY` frames in one callback -- see that
            // constant's own doc comment.
            tail.fill(0.0);
        },
        |err| tracing::error!("client-mode output stream error: {err}"),
        None,
    )?;
    stream.play()?;

    OWNED_CLIENT_OUTPUT_STREAMS.with(|streams| streams.borrow_mut().push(stream));

    Ok(ClientOutputHandle { sample_rate })
}

/// Drops every client-mode output stream owned by this thread, stopping
/// playback — the `capture::stop_all_on_this_thread` mirror for this
/// module's own thread-local.
pub fn stop_all_on_this_thread() {
    OWNED_CLIENT_OUTPUT_STREAMS.with(|streams| streams.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_dual_mono_block_duplicates_each_mono_sample_across_every_channel() {
        let mut out = vec![9.0; 6]; // 3 stereo frames
        let mono = [0.1, 0.2, 0.3];
        fill_dual_mono_block(&mut out, 2, &mono, 3);
        assert_eq!(out, vec![0.1, 0.1, 0.2, 0.2, 0.3, 0.3]);
    }

    #[test]
    fn fill_dual_mono_block_writes_silence_past_the_popped_count() {
        // Underrun: only 1 of 3 requested frames was actually available.
        let mut out = vec![9.0; 6];
        let mono = [0.5, 0.0, 0.0];
        fill_dual_mono_block(&mut out, 2, &mono, 1);
        assert_eq!(out, vec![0.5, 0.5, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn fill_dual_mono_block_total_underrun_is_all_silence() {
        let mut out = vec![9.0; 4];
        fill_dual_mono_block(&mut out, 2, &[], 0);
        assert_eq!(out, vec![0.0; 4]);
    }

    #[test]
    fn fill_dual_mono_block_handles_mono_output_one_channel() {
        let mut out = vec![9.0; 3];
        let mono = [0.7, 0.8, 0.9];
        fill_dual_mono_block(&mut out, 1, &mono, 3);
        assert_eq!(out, vec![0.7, 0.8, 0.9]);
    }

    #[test]
    fn fill_dual_mono_block_handles_multichannel_beyond_stereo() {
        // A 5.1 device, say -- every one of the 6 channels gets the same
        // mono sample duplicated into it (v1 has no per-channel pan/EQ,
        // spec/07's parking lot).
        let mut out = vec![9.0; 6]; // 1 frame, 6 channels
        let mono = [0.4];
        fill_dual_mono_block(&mut out, 6, &mono, 1);
        assert_eq!(out, vec![0.4; 6]);
    }

    #[test]
    fn fill_dual_mono_block_zero_channels_is_a_harmless_no_op() {
        let mut out = vec![9.0; 4];
        fill_dual_mono_block(&mut out, 0, &[1.0], 1);
        assert_eq!(
            out,
            vec![9.0; 4],
            "zero channels must leave `out` untouched, not panic"
        );
    }
}

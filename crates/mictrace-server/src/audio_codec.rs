//! Thin wrapper around the `opus` crate (spec/03-network-protocol.md §3.4,
//! TODO M4.6) — the *only* module in this codebase that names the `opus`
//! crate directly; `net::audio_encode` (server-side encode) and
//! `net::client_session` (client-side decode/PLC) both go through
//! [`AudioEncoder`]/[`AudioDecoder`] instead of touching it themselves, so a
//! future codec swap (or a different Opus binding) touches one file.
//!
//! `opus` was chosen over `audiopus` (the other actively-maintained Rust
//! Opus binding) mainly for its simpler, allocation-friendly
//! `encode_float`/`decode_float` surface (raw `&mut [u8]`/`&mut [f32]`
//! buffers, no extra abstraction to fight) and because its `audiopus_sys`
//! dependency vendors libopus's C source and builds it via `cmake` when no
//! system libopus is found via `pkg-config` — the common case on a fresh
//! GitHub Actions runner or a fresh dev machine, and exactly the
//! "builds cleanly cross-platform... GitHub runners have cmake" case TODO.md
//! calls out. Both `opus`/`audiopus` are on `mictrace-engine`/
//! `mictrace-proto`'s dependency ban list (AGENTS.md) but fine here —
//! `mictrace-server` is not one of the reusable, dependency-light crates.
//!
//! `audiopus_sys`'s vendored `CMakeLists.txt` still declares
//! `cmake_minimum_required(VERSION 3.1...)`; a CMake new enough to have
//! dropped support for `< 3.5` projects outright refuses to configure that
//! without a policy floor — the workspace `.cargo/config.toml` sets
//! `CMAKE_POLICY_VERSION_MINIMUM=3.5` so this builds unattended on any CMake
//! version, old or new.

use opus::{Application, Bitrate, Channels, Decoder as OpusDecoder, Encoder as OpusEncoder};
use thiserror::Error;

/// spec/03 §3.4: "Opus, 48 kHz, mono... 20 ms frames."
pub const SAMPLE_RATE_HZ: u32 = 48_000;
/// 960 samples = 20 ms @ 48 kHz mono (spec/03 §3.4's frame size).
pub const FRAME_SAMPLES: usize = 960;

/// spec/03 §3.4: "64 kbps default (adjustable 32-128 in settings)."
pub const DEFAULT_BITRATE_BPS: u32 = 64_000;
pub const MIN_BITRATE_BPS: u32 = 32_000;
pub const MAX_BITRATE_BPS: u32 = 128_000;

/// Clamps an operator/config-supplied bitrate into spec/03 §3.4's
/// documented 32-128 kbps adjustable range — never a rejected/erroring
/// config value, just silently brought into range (mirroring how most of
/// this codebase's other config clamps behave, e.g. `active_input_channels`).
pub fn clamp_bitrate_bps(bps: u32) -> u32 {
    bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS)
}

/// Generous ceiling for one encoded 20 ms frame — at the top of spec/03's
/// adjustable range (128 kbps), one frame is nominally 128_000 / 8 * 0.02 =
/// 320 bytes; this is headroom over any transient encoder overshoot, not a
/// tight bound.
const MAX_ENCODED_FRAME_BYTES: usize = 4000;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("failed to create Opus encoder: {0}")]
    CreateEncoder(#[source] opus::Error),
    #[error("Opus encode failed: {0}")]
    Encode(#[source] opus::Error),
    #[error("failed to set Opus encoder bitrate: {0}")]
    SetBitrate(#[source] opus::Error),
    #[error("failed to create Opus decoder: {0}")]
    CreateDecoder(#[source] opus::Error),
    #[error("Opus decode failed: {0}")]
    Decode(#[source] opus::Error),
}

/// One client's Opus encoder (spec/03 §3.4: "one encoder per connected
/// client, encoding that client's monitor mix"). `48 kHz, mono,
/// RESTRICTED_LOWDELAY` per spec — `Application::LowDelay` is this crate's
/// name for `OPUS_APPLICATION_RESTRICTED_LOWDELAY`.
pub struct AudioEncoder {
    inner: OpusEncoder,
    scratch: Vec<u8>,
}

impl AudioEncoder {
    pub fn new(bitrate_bps: u32) -> Result<Self, CodecError> {
        let mut inner = OpusEncoder::new(SAMPLE_RATE_HZ, Channels::Mono, Application::LowDelay)
            .map_err(CodecError::CreateEncoder)?;
        inner
            .set_bitrate(Bitrate::Bits(clamp_bitrate_bps(bitrate_bps) as i32))
            .map_err(CodecError::SetBitrate)?;
        Ok(Self {
            inner,
            scratch: vec![0u8; MAX_ENCODED_FRAME_BYTES],
        })
    }

    /// Encodes exactly one [`FRAME_SAMPLES`]-sample mono frame. `pcm` may be
    /// shorter (a caller pads with silence first — see
    /// `net::audio_encode`'s doc comment); Opus itself requires an exact
    /// frame-size match, so a caller must never pass a partial block
    /// unpadded.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, CodecError> {
        let n = self
            .inner
            .encode_float(pcm, &mut self.scratch)
            .map_err(CodecError::Encode)?;
        Ok(self.scratch[..n].to_vec())
    }
}

/// One client's Opus decoder (spec/03 §3.4's client side). Owns its own
/// scratch output buffer sized to one frame; `decode` never allocates past
/// construction (barring the returned `Vec` itself, which — like
/// `AudioEncoder::encode` — a hot path can trivially swap for a caller-
/// supplied output slice later if that ever matters; nothing here is on an
/// RT thread, this all runs on a paced tokio task, spec/03 §3.4).
pub struct AudioDecoder {
    inner: OpusDecoder,
}

impl AudioDecoder {
    pub fn new() -> Result<Self, CodecError> {
        let inner =
            OpusDecoder::new(SAMPLE_RATE_HZ, Channels::Mono).map_err(CodecError::CreateDecoder)?;
        Ok(Self { inner })
    }

    /// Decodes one frame. `packet: None` triggers Opus's built-in packet-
    /// loss concealment (spec/03 §3.4: "Opus PLC conceals single losses") —
    /// the `opus` crate's convention for this is an *empty* input slice
    /// (`Decoder::decode_float`'s own doc comment), not a literal `Option`,
    /// so this is where that translation happens. Always returns
    /// [`FRAME_SAMPLES`] samples on success (mono, mirroring the encoder's
    /// fixed 20 ms frame).
    pub fn decode(&mut self, packet: Option<&[u8]>) -> Result<Vec<f32>, CodecError> {
        let mut out = vec![0f32; FRAME_SAMPLES];
        let input = packet.unwrap_or(&[]);
        let n = self
            .inner
            .decode_float(input, &mut out, false)
            .map_err(CodecError::Decode)?;
        out.truncate(n);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    /// `frame_index`'s slice of a continuous sine wave (phase carried across
    /// frames), matching how a real 20 ms-frame encoder loop would see it.
    fn sine_frame(freq_hz: f32, amplitude: f32, frame_index: usize) -> Vec<f32> {
        let start = frame_index * FRAME_SAMPLES;
        (0..FRAME_SAMPLES)
            .map(|i| (TAU * freq_hz * (start + i) as f32 / SAMPLE_RATE_HZ as f32).sin() * amplitude)
            .collect()
    }

    #[test]
    fn clamp_bitrate_clamps_below_and_above_the_range() {
        assert_eq!(clamp_bitrate_bps(1_000), MIN_BITRATE_BPS);
        assert_eq!(clamp_bitrate_bps(1_000_000), MAX_BITRATE_BPS);
        assert_eq!(clamp_bitrate_bps(64_000), 64_000);
    }

    /// Normalized cross-correlation at zero lag.
    fn correlation(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let energy_a: f32 = a.iter().map(|s| s * s).sum();
        let energy_b: f32 = b.iter().map(|s| s * s).sum();
        dot / (energy_a.sqrt() * energy_b.sqrt()).max(1e-9)
    }

    /// Best zero-lag-or-shifted correlation between `a` and `decoded`,
    /// searching `decoded` shifted by up to `max_lag` samples either way.
    /// Opus (any codec with encoder lookahead) introduces a small, fixed
    /// algorithmic decode delay that a plain zero-lag comparison can't tell
    /// apart from real distortion — searching a small lag window is the
    /// standard way to check "this is recognizably the same waveform,
    /// just delayed" without hand-tuning an exact delay constant this test
    /// would then be pinned to.
    fn best_correlation(a: &[f32], decoded: &[f32], max_lag: usize) -> f32 {
        (0..=max_lag)
            .flat_map(|lag| [lag as isize, -(lag as isize)])
            .map(|lag| {
                let (a_slice, d_slice) = if lag >= 0 {
                    let lag = lag as usize;
                    (
                        &a[lag.min(a.len())..],
                        &decoded[..decoded.len() - lag.min(decoded.len())],
                    )
                } else {
                    let lag = (-lag) as usize;
                    (
                        &a[..a.len() - lag.min(a.len())],
                        &decoded[lag.min(decoded.len())..],
                    )
                };
                let n = a_slice.len().min(d_slice.len());
                correlation(&a_slice[..n], &d_slice[..n])
            })
            .fold(f32::MIN, f32::max)
    }

    #[test]
    fn encode_then_decode_a_sine_frame_round_trips_plausibly() {
        let mut encoder = AudioEncoder::new(DEFAULT_BITRATE_BPS).expect("new encoder");
        let mut decoder = AudioDecoder::new().expect("new decoder");

        // Opus (any codec with algorithmic lookahead) introduces a small,
        // fixed decode delay -- a single isolated 20 ms frame's decoded
        // samples are shifted a little relative to that exact frame's
        // input, which a naive zero-lag dot product over just one frame
        // can under-report as "barely correlated" even though the decode
        // is fine. Feeding several frames of a *continuous* tone through
        // and comparing the concatenated streams (which the shift is small
        // relative to) is a more realistic plausibility check, matching how
        // `net::audio_encode`/`net::client_session` actually use this in a
        // steady 20 ms-cadence loop.
        const FRAMES: usize = 8;
        let mut input = Vec::with_capacity(FRAMES * FRAME_SAMPLES);
        let mut decoded = Vec::with_capacity(FRAMES * FRAME_SAMPLES);
        for frame_index in 0..FRAMES {
            let frame = sine_frame(220.0, 0.5, frame_index);
            let encoded = encoder.encode(&frame).expect("encode");
            assert!(!encoded.is_empty(), "an Opus frame must produce some bytes");
            assert!(
                encoded.len() < frame.len() * 4,
                "an Opus frame at 64 kbps should be far smaller than raw f32 PCM"
            );
            let out = decoder.decode(Some(&encoded)).expect("decode");
            assert_eq!(out.len(), FRAME_SAMPLES);
            input.extend_from_slice(&frame);
            decoded.extend_from_slice(&out);
        }

        // Search up to a 5 ms lag (240 samples @ 48 kHz) either way --
        // generous relative to RESTRICTED_LOWDELAY's actual algorithmic
        // delay, which is on that order.
        let correlation = best_correlation(&input, &decoded, 240);
        assert!(
            correlation > 0.9,
            "decoded audio should correlate strongly with the input at some small lag, got {correlation}"
        );
    }

    #[test]
    fn decode_with_no_packet_runs_plc_and_produces_a_full_frame() {
        let mut decoder = AudioDecoder::new().expect("new decoder");
        // Prime the decoder's internal state with one real frame first --
        // PLC extrapolates from prior state, same as it would after a real
        // loss mid-stream.
        let mut encoder = AudioEncoder::new(DEFAULT_BITRATE_BPS).expect("new encoder");
        let encoded = encoder.encode(&sine_frame(440.0, 0.5, 0)).expect("encode");
        decoder.decode(Some(&encoded)).expect("decode real frame");

        let concealed = decoder.decode(None).expect("PLC decode");
        assert_eq!(concealed.len(), FRAME_SAMPLES);
    }

    #[test]
    fn encoder_and_decoder_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<AudioEncoder>();
        assert_send::<AudioDecoder>();
    }
}

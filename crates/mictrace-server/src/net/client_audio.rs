//! Client-side audio receive/decode pipeline (spec/03-network-protocol.md
//! §3.4, TODO M4.6): one task, spawned by `net::client_session::run` once a
//! connection reaches `Connected`, that owns the whole path from "raw QUIC
//! datagram" to "decoded PCM in a pull-able ring" — `connection.
//! read_datagram()` → header decode → [`crate::net::jitter::JitterBuffer`]
//! → a 20 ms-paced [`crate::audio_codec::AudioDecoder`] pop → [`AudioOut`].
//!
//! Both the datagram-receive side and the paced-decode side live in the
//! *same* task (a `tokio::select!` loop) rather than two tasks sharing a
//! `Mutex<JitterBuffer>` — `JitterBuffer` is deliberately not `Sync`-shared
//! anywhere in this codebase; one task owning it outright is simpler and
//! avoids a lock this hot a path doesn't need.
//!
//! Nothing plays [`AudioOut`]'s samples yet — wiring it to `cpal` output is
//! TODO M4.8's job (`spec/01-architecture.md`'s "Client mode... QUIC client
//! feeds decoded Opus into the monitor-mix path").

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mictrace_engine::ring::SampleRing;
use mictrace_proto::{datagram_kind, decode_datagram};
use tokio::time::MissedTickBehavior;

use crate::audio_codec::AudioDecoder;
use crate::net::jitter::{JitterBuffer, JitterStats, PopResult};

/// Same cadence the server's encoder task (`net::audio_encode`) sends at
/// (spec/03 §3.4's 20 ms frame).
const FRAME_INTERVAL: Duration = Duration::from_millis(20);

/// Ring capacity for decoded output PCM — same sizing rationale as the
/// server's per-client tap ring (`audio_stream::TAP_RING_CAPACITY_FRAMES`):
/// generous headroom over one 20 ms frame (960 samples) for whatever
/// eventually drains this (M4.8's `cpal` output callback) to fall behind by
/// a frame or two without losing samples it hasn't played yet.
const AUDIO_OUT_CAPACITY_FRAMES: usize = 4096;

/// Decoded PCM output handle (mono, 48 kHz f32) — a pull API M4.8 wires to
/// `cpal` output; nothing plays it yet. Cheap to clone (`Arc` inside).
#[derive(Clone)]
pub struct AudioOut(Arc<SampleRing>);

impl AudioOut {
    fn new() -> Self {
        Self(Arc::new(SampleRing::new(AUDIO_OUT_CAPACITY_FRAMES)))
    }

    /// Pulls up to `out.len()` decoded samples, returning how many were
    /// actually available (same underrun-as-"fewer than requested"
    /// contract as `mictrace_engine::ring::SampleRing::pop_into`).
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        self.0.pop_into(out)
    }
}

/// Shared, pollable snapshot of this connection's jitter-buffer health
/// (spec/03 §3.4, TODO M4.10's "< 1 conceal/min" acceptance check, TODO
/// M4.8's UI) — same latest-wins `Arc<Mutex<...>>` shape as
/// `engine_thread::LatestMeters`.
#[derive(Clone, Default)]
pub struct AudioStats(Arc<Mutex<JitterStats>>);

impl AudioStats {
    fn publish(&self, stats: JitterStats) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = stats;
    }

    pub fn snapshot(&self) -> JitterStats {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Builds a fresh [`AudioOut`] + [`AudioStats`] pair for a new connection —
/// `net::client_session::run` calls this once, right before spawning
/// [`run`], and keeps one side of each on [`crate::net::client_session::
/// ClientSession`] for the UI to poll.
pub fn new_handles() -> (AudioOut, AudioStats) {
    (AudioOut::new(), AudioStats::default())
}

/// Runs until `connection` closes. See this module's doc comment for the
/// full receive → jitter → decode → output pipeline.
pub async fn run(connection: quinn::Connection, out: AudioOut, stats: AudioStats) {
    let mut decoder = match AudioDecoder::new() {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::warn!(error = %err, "failed to create Opus decoder; audio playback disabled for this connection");
            return;
        }
    };
    let mut jitter = JitterBuffer::new();

    let mut interval = tokio::time::interval(FRAME_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // Debug-log an unrecognized `datagram_kind` at most once per
    // connection (TODO M4.6: "Unknown datagram kinds: log-once/debug and
    // drop") rather than once per packet, which could otherwise flood the
    // log at 30-50 Hz for the lifetime of a connection talking to a newer
    // server.
    let mut logged_unknown_kind = false;

    loop {
        tokio::select! {
            datagram = connection.read_datagram() => {
                match datagram {
                    Ok(bytes) => {
                        handle_datagram(&bytes, &mut jitter, &mut logged_unknown_kind);
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "datagram read error; audio pipeline stopping");
                        return;
                    }
                }
            }
            _ = interval.tick() => {
                let pcm = match jitter.pop_next() {
                    PopResult::Frame(payload) => decoder.decode(Some(&payload)),
                    PopResult::Missing | PopResult::Empty => decoder.decode(None),
                };
                match pcm {
                    Ok(samples) => out.0.push_slice(&samples),
                    Err(err) => {
                        tracing::debug!(error = %err, "Opus decode failed; dropping this frame");
                    }
                }
                stats.publish(jitter.stats());
            }
            reason = connection.closed() => {
                tracing::debug!(%reason, "audio receive pipeline stopping: connection closed");
                return;
            }
        }
    }
}

/// Decodes one received datagram's header and, for `datagram_kind::AUDIO`,
/// feeds its payload into `jitter`. Anything else — a malformed datagram, or
/// a `kind` this build doesn't handle yet (`METERS`/`TIMELINE`, TODO M4.7) —
/// is logged and dropped, never a reason to tear down the connection
/// (spec/03 §3.2's datagrams are inherently loss-tolerant).
fn handle_datagram(bytes: &[u8], jitter: &mut JitterBuffer, logged_unknown_kind: &mut bool) {
    match decode_datagram(bytes) {
        Ok((header, payload)) if header.kind == datagram_kind::AUDIO => {
            jitter.push(header.seq, payload.to_vec());
        }
        Ok((header, _payload)) => {
            if !*logged_unknown_kind {
                tracing::debug!(
                    kind = header.kind,
                    "received a datagram kind this build doesn't consume yet; dropping"
                );
                *logged_unknown_kind = true;
            }
        }
        Err(err) => {
            tracing::debug!(error = %err, "malformed datagram; dropping");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_handles_start_with_default_stats_and_an_empty_ring() {
        let (out, stats) = new_handles();
        let mut buf = [0.0f32; 8];
        assert_eq!(out.pop_into(&mut buf), 0);
        assert_eq!(stats.snapshot(), JitterStats::default());
    }

    #[test]
    fn handle_datagram_feeds_audio_payloads_into_the_jitter_buffer() {
        let mut jitter = JitterBuffer::new();
        let mut logged = false;
        let header = mictrace_proto::DatagramHeader::new(datagram_kind::AUDIO, 0, 0);
        let datagram = mictrace_proto::encode_datagram(header, b"opus bytes").expect("encode");
        handle_datagram(&datagram, &mut jitter, &mut logged);
        assert_eq!(jitter.buffered_len(), 1);
        assert!(
            !logged,
            "a recognized kind must not set the unknown-kind flag"
        );
    }

    #[test]
    fn handle_datagram_drops_and_logs_once_for_an_unrecognized_kind() {
        let mut jitter = JitterBuffer::new();
        let mut logged = false;
        let header = mictrace_proto::DatagramHeader::new(datagram_kind::METERS, 0, 0);
        let datagram = mictrace_proto::encode_datagram(header, b"meter bytes").expect("encode");
        handle_datagram(&datagram, &mut jitter, &mut logged);
        assert_eq!(
            jitter.buffered_len(),
            0,
            "an unrecognized kind must not reach the jitter buffer"
        );
        assert!(logged);

        // A second one shouldn't need to be logged again -- caller already
        // tracked it, `handle_datagram` just respects the flag it's given.
        handle_datagram(&datagram, &mut jitter, &mut logged);
        assert!(logged);
    }

    #[test]
    fn handle_datagram_drops_malformed_bytes_without_panicking() {
        let mut jitter = JitterBuffer::new();
        let mut logged = false;
        handle_datagram(&[], &mut jitter, &mut logged);
        assert_eq!(jitter.buffered_len(), 0);
    }
}

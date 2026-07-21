//! Per-client Opus encoder task — T3 (spec/01-architecture.md §threads:
//! "encoding happens on T3 (tokio) from a per-client SPSC tap fed by the
//! engine tick — never on the RT thread"; spec/03-network-protocol.md §3.4;
//! TODO M4.6).
//!
//! One [`run`] task per connected client, spawned by
//! `net::connection::handle_connection_inner` right after
//! `ClientAudioTaps::insert` (i.e. "after Welcome" — TODO M4.6's tap
//! lifecycle). Every 20 ms (`audio_codec::FRAME_SAMPLES` @ 48 kHz, spec/03
//! §3.4's frame size) it pops that client's tap ring, Opus-encodes, and
//! sends one `datagram_kind::AUDIO` datagram via
//! `ClientRegistry::send_datagram`.
//!
//! Lifecycle is tied to the QUIC connection rather than polled against the
//! tap table separately: this task exits as soon as `connection.closed()`
//! resolves, which is exactly the same event that drives
//! `net::connection::handle_connection_inner` to call
//! `ClientAudioTaps::remove` right after its own `control_loop` returns —
//! tying both to the one real underlying event (the connection ending)
//! rather than adding a second, separately-polled "is my tap still there"
//! signal that could only ever agree with it anyway.

use std::sync::Arc;
use std::time::Duration;

use mictrace_proto::{datagram_kind, DatagramHeader};
use tokio::time::MissedTickBehavior;

use crate::audio_codec::{AudioEncoder, FRAME_SAMPLES};
use crate::audio_stream::ClientAudioTap;
use crate::net::registry::{ClientId, ClientRegistry};

/// spec/03 §3.4's frame cadence.
const FRAME_INTERVAL: Duration = Duration::from_millis(20);

/// Runs until `connection` closes. If the tap has fewer than
/// [`FRAME_SAMPLES`] ready (the engine hasn't started yet, the session just
/// began, or this task briefly fell behind the ~5 ms tick thread) the
/// shortfall is padded with silence rather than skipping the frame —
/// simpler than a "catch up/skip" state machine, and correct: a silent
/// frame is exactly what a client should hear before its monitor mix has
/// anything real to say, and Opus encodes near-silent input to only a
/// handful of bytes at any bitrate, so padding costs nothing meaningful on
/// the wire.
pub async fn run(
    tap: Arc<ClientAudioTap>,
    registry: ClientRegistry,
    client_id: ClientId,
    connection: quinn::Connection,
    bitrate_bps: u32,
) {
    let mut encoder = match AudioEncoder::new(bitrate_bps) {
        Ok(encoder) => encoder,
        Err(err) => {
            tracing::warn!(
                client = client_id,
                error = %err,
                "failed to create Opus encoder; audio streaming disabled for this client"
            );
            return;
        }
    };

    let mut interval = tokio::time::interval(FRAME_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut pcm = vec![0f32; FRAME_SAMPLES];
    let mut seq: u32 = 0;
    // Documented monotonic sample counter (spec/03 §3.5's universal sample
    // clock is the tick thread's real one; M4.7 unifies the two) rather
    // than reading the tap ring's internal read/write cursor —
    // `mictrace_engine::ring::SampleRing` deliberately doesn't expose that
    // (spec/01 AGENTS.md: rings only expose push/pop, not their internal
    // position, to keep the RT-safe surface minimal). Every frame sent —
    // real or silence-padded — advances this by exactly `FRAME_SAMPLES`,
    // so it's at least internally consistent and monotonic for one
    // connection's lifetime, satisfying spec/03 §3.2's "sample-clock
    // timestamp" contract without depending on the real engine clock yet.
    let mut sample_clock: u64 = 0;

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            reason = connection.closed() => {
                tracing::debug!(client = client_id, %reason, "audio encoder task stopping: connection closed");
                return;
            }
        }

        let n = tap.pop_into(&mut pcm);
        for s in pcm[n..].iter_mut() {
            *s = 0.0;
        }

        match encoder.encode(&pcm) {
            Ok(payload) => {
                let header = DatagramHeader::new(datagram_kind::AUDIO, seq, sample_clock);
                // spec/03 §3.7: "a slow client only hurts itself" -- a send
                // failure (client gone, congested/closed send queue) is
                // logged-and-dropped, never fatal to this task's loop.
                if let Err(err) = registry.send_datagram(client_id, header, &payload) {
                    tracing::debug!(
                        client = client_id,
                        error = %err,
                        "audio datagram send failed; dropping this frame"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(client = client_id, error = %err, "Opus encode failed; dropping this frame");
            }
        }

        seq = seq.wrapping_add(1);
        sample_clock += FRAME_SAMPLES as u64;
    }
}

//! Per-client Opus encoder task — T3 (spec/01-architecture.md §threads:
//! "encoding happens on T3 (tokio) from a per-client SPSC tap fed by the
//! engine tick — never on the RT thread"; spec/03-network-protocol.md §3.4;
//! TODO M4.6).
//!
//! One [`run`] task per connected client **while an audio session is
//! attached**, spawned by `net::session` right after `ClientAudioTaps::insert`
//! — at client registration if a session is attached, or at attach for every
//! already-connected client (TODO M4.6's tap lifecycle, TODO M4.19). Every 20 ms (`audio_codec::FRAME_SAMPLES` @ 48 kHz, spec/03
//! §3.4's frame size) it pops that client's tap ring, Opus-encodes, and
//! sends one `datagram_kind::AUDIO` datagram via
//! `ClientRegistry::send_datagram`.
//!
//! Lifecycle: this task exits as soon as `connection.closed()` resolves
//! (the same event that drives `net::connection::handle_connection_inner`
//! to unregister the client and remove its tap), or when its session's
//! `stop` watch channel changes — detach (TODO M4.19) signals it and waits
//! for it to finish before it enqueues the stopped `Welcome`.
//!
//! The datagram `seq` counter is owned by the caller (a per-connection
//! `Arc<AtomicU32>`) so it keeps increasing across a detach/attach on one
//! connection (spec/03 §3.2); the sample clock restarts with each session.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mictrace_engine::replay::ReplayReader;
use mictrace_engine::transport::TapSource;
use mictrace_proto::{datagram_kind, DatagramHeader};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::audio_codec::{AudioEncoder, FRAME_SAMPLES};
use crate::audio_stream::{mix_replay_mono, ClientAudioTap};
use crate::net::registry::{ClientId, ClientRegistry};
use crate::net::ClockSource;

/// spec/03 §3.4's frame cadence.
const FRAME_INTERVAL: Duration = Duration::from_millis(20);

/// Runs until `connection` closes or `stop` changes. If the tap has fewer than
/// [`FRAME_SAMPLES`] ready (the engine hasn't started yet, the session just
/// began, or this task briefly fell behind the ~5 ms tick thread) the
/// shortfall is padded with silence rather than skipping the frame —
/// simpler than a "catch up/skip" state machine, and correct: a silent
/// frame is exactly what a client should hear before its monitor mix has
/// anything real to say, and Opus encodes near-silent input to only a
/// handful of bytes at any bitrate, so padding costs nothing meaningful on
/// the wire.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    tap: Arc<ClientAudioTap>,
    registry: ClientRegistry,
    client_id: ClientId,
    connection: quinn::Connection,
    bitrate_bps: u32,
    clock: Arc<dyn ClockSource>,
    // Per-channel replay readers (spec/03 §3.2 "Per-client replay
    // transport", TODO M4.14) — the *same* shared, session-wide table every
    // client's encode task reads from (one reader per channel, `None` where
    // that channel's replay ring failed to create), cheap to clone
    // (`ReplayReader`'s own doc comment) and safe to read cross-thread
    // alongside the engine tick thread's `ReplayWriter`s. `Arc` since every
    // connected client's task holds its own clone of the same table.
    replay_readers: Arc<Vec<Option<ReplayReader>>>,
    // This connection's audio-datagram `seq` (module doc comment).
    seq: Arc<AtomicU32>,
    mut stop: watch::Receiver<bool>,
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
    // Burst, not Delay: this loop's *average* firing rate must match the
    // engine's 50 frames/s production rate or the tap ring backs up and
    // overwrite-oldest silently drops audio. On Windows, an unraised timer
    // resolution quantizes a 20 ms sleep to ~31 ms — with `Delay` the missed
    // ticks are simply lost and the encoder permanently under-consumes
    // (~36% of samples dropped; caught by CI's
    // `audio_datagram_clock_is_monotonic_...` test on windows-latest).
    // `Burst` fires the missed ticks back-to-back on the next wake, so the
    // long-run rate stays 50/s on every platform; the catch-up burst is at
    // most a tick-quantum's worth of frames (1–2), well within the ring's
    // ~85 ms headroom.
    interval.set_missed_tick_behavior(MissedTickBehavior::Burst);

    let mut pcm = vec![0f32; FRAME_SAMPLES];
    let mut replay_i16_scratch = vec![0i16; FRAME_SAMPLES];

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            // A detach's `send(true)`, or the session's sender dropping.
            _ = stop.changed() => {
                tracing::debug!(client = client_id, "audio encoder task stopping: session detached");
                return;
            }
            reason = connection.closed() => {
                tracing::debug!(client = client_id, %reason, "audio encoder task stopping: connection closed");
                return;
            }
        }

        // Per-client replay transport (spec/03 §3.2 "Per-client replay
        // transport", TODO M4.14): drain queued `Command::Transport`s into
        // this tap's own `Transport` and plan this frame's source — the
        // engine tick thread is never involved (this module's own doc
        // comment), only this task's tap and the cross-thread-safe
        // `ReplayReader`s below. `live_edge` is the same shared engine
        // sample clock `sample_clock` (below) is derived from: `Transport`'s
        // `live_edge` and the replay rings' write cursor advance in lock
        // step every engine tick (`engine_thread::spawn`'s loop publishes
        // both together), so `clock.now()` is exactly the right "now" for
        // clamping a seek/jump to the live edge here too.
        let frame_seq = seq.fetch_add(1, Ordering::Relaxed);
        let live_edge = clock.now();
        let (plan, selection) = tap.plan_frame(FRAME_SAMPLES as u64, live_edge);

        match plan.source {
            TapSource::Live => {
                let n = tap.pop_into(&mut pcm);
                for s in pcm[n..].iter_mut() {
                    *s = 0.0;
                }
            }
            TapSource::Replay { start } => {
                // Keep the live ring from pinning at capacity while we
                // aren't consuming it (`ClientAudioTap::drain_stale`'s doc
                // comment) so a later snap back to `Live` resumes at the
                // true live edge instead of a permanent ~85 ms-stale offset.
                tap.drain_stale();
                // `plan_frame` only clones the selection out on this arm
                // (`ClientAudioTap::plan_frame`'s doc comment) -- always
                // `Some` here, but `unwrap_or_default` costs nothing to be
                // defensive with instead of `expect`.
                let selection = selection.unwrap_or_default();
                mix_replay_mono(
                    &selection,
                    &replay_readers,
                    start,
                    &mut replay_i16_scratch,
                    &mut pcm,
                );
            }
            TapSource::Silence => {
                tap.drain_stale();
                for s in pcm.iter_mut() {
                    *s = 0.0;
                }
            }
        }
        apply_fade(&mut pcm, plan.fade);

        // TODO M4.7: the sample-time of this frame's *first* sample,
        // derived from the shared engine clock (spec/03 §3.5's universal
        // sample-clock timestamp) rather than a per-connection counter.
        // Documented close approximation: the samples just popped were
        // mixed into this tap's ring by the tick thread roughly one frame
        // interval ago (spec/01 §threads' per-client SPSC tap, `audio_
        // stream::TAP_RING_CAPACITY_FRAMES`'s ~85 ms of headroom), so the
        // shared clock's *current* reading overstates this frame's true
        // sample-time by about one buffered frame's worth of samples —
        // backing off by exactly `FRAME_SAMPLES` corrects for that.
        // `SampleRing` deliberately doesn't expose its own fill level
        // (spec/01 AGENTS.md: rings only expose push/pop, minimal RT-safe
        // surface), so this is an approximation, not exact per-connection
        // buffer-depth accounting — but the shared clock only ever
        // advances, so `clock.now()` is monotonic nondecreasing and
        // subtracting a fixed constant preserves that: this stays
        // monotonic across frames the way spec/03 §3.2's jitter-buffer
        // ordering needs, even though it isn't perfectly exact. Unaffected
        // by which `TapSource` this frame actually played — the datagram
        // `clock` stamps *when the frame was sent*, never the replay
        // transport position (spec/03 §3.2's "header clock stamping
        // unchanged"). `saturating_sub` covers the first frame or two right
        // after the engine tick thread starts, before the shared clock has
        // advanced past `FRAME_SAMPLES` itself.
        let sample_clock = live_edge.saturating_sub(FRAME_SAMPLES as u64);

        match encoder.encode(&pcm) {
            Ok(payload) => {
                let header = DatagramHeader::new(datagram_kind::AUDIO, frame_seq, sample_clock);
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
    }
}

/// Applies a `TickPlan`'s linear in-frame gain ramp (spec/03 §3.2
/// "fades per plan") — the same click-free source-switch protocol
/// `mictrace_engine::transport`'s module doc comment describes, applied
/// once per 20 ms frame here rather than every ~5 ms engine tick (this
/// task's own coarser cadence: a full ramp spans two 20 ms frames instead
/// of two ~5 ms ticks, still well under any audible-transient threshold —
/// a documented deviation from the engine-tick-granular ramp
/// `engine_thread`'s own local mix uses, not a correctness gap). `(1.0,
/// 1.0)` (steady state, the overwhelming common case) is a no-op fast path.
fn apply_fade(pcm: &mut [f32], fade: (f32, f32)) {
    if fade == (1.0, 1.0) {
        return;
    }
    // `len - 1`, not `len`, mirroring `mictrace_engine::tick::EngineTick::
    // run_with`'s reference fade formula: `t` must reach exactly 1.0 at the
    // block's *last* sample so a ramp-down truly lands on zero there (the
    // click-free contract this module's own doc comment on `apply_fade`
    // promises), not `fade_delta / len` short of it.
    let denom = pcm.len().saturating_sub(1).max(1) as f32;
    for (i, s) in pcm.iter_mut().enumerate() {
        let t = i as f32 / denom;
        *s *= fade.0 + (fade.1 - fade.0) * t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_fade_steady_state_is_a_no_op() {
        let mut pcm = vec![0.5f32; 4];
        apply_fade(&mut pcm, (1.0, 1.0));
        assert_eq!(pcm, vec![0.5f32; 4]);
    }

    #[test]
    fn apply_fade_ramp_down_ends_at_zero_and_starts_near_full() {
        let mut pcm = vec![1.0f32; 4];
        apply_fade(&mut pcm, (1.0, 0.0));
        assert!(pcm[0] > pcm[3]);
        assert!(pcm[0] <= 1.0);
        // `len - 1` denominator (mirroring `tick.rs`'s reference fade): the
        // block's last sample must land on *exactly* zero, not a residual
        // `fade_delta / len` short of it.
        assert_eq!(pcm[3], 0.0);
    }

    #[test]
    fn apply_fade_ramp_up_starts_near_zero_and_ends_near_full() {
        let mut pcm = vec![1.0f32; 4];
        apply_fade(&mut pcm, (0.0, 1.0));
        assert!(pcm[0] < pcm[3]);
        assert_eq!(pcm[0], 0.0);
    }
}

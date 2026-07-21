//! Meters/timeline datagram broadcast — T3 task (spec/03-network-protocol.md
//! §3.2's table, TODO M4.7 wiring up the `METERS`/`TIMELINE` datagram kinds
//! M4.6 reserved). One task per [`crate::net::NetworkServer`], started by
//! [`crate::net::NetworkServer::spawn_meter_timeline_broadcast`] and torn
//! down with its runtime — no explicit stop signal, the same lifecycle
//! `net::audio_encode::run`'s per-client tasks get from their connection,
//! just at the server level instead of per-client (this module's own
//! [`run`] doc comment).
//!
//! Every ~33 ms it broadcasts the freshest [`crate::engine_thread::
//! LatestMeters`] snapshot as a `METERS` datagram, and every ~1 s the
//! freshest completed [`crate::engine_thread::LatestTimeline`] row as a
//! `TIMELINE` datagram, to every currently connected client
//! (`ClientRegistry::broadcast_datagram`, spec/03 §3.7's "a slow client only
//! hurts itself").
//!
//! ## Payload encoding (spec/03 §X.5's wire-details block)
//! Datagram payloads here are the **bare** `MeterBatch`/`TimelineBatch`
//! struct (`MeterBatch::encode`/`TimelineBatch::encode`), not wrapped in
//! `Event::Meters(...)`/`Event::Timeline(...)`. `DatagramHeader.kind`
//! already discriminates which struct follows a given datagram, so
//! re-wrapping it in `Event`'s own enum tag on a path sent up to ~30 times a
//! second per client would just spend bytes saying something the header
//! already said. `Event::Meters`/`Event::Timeline` themselves stay defined
//! (control-stream `Event` is still "the shared message vocabulary either
//! transport carries," per that enum's own doc comment) but nothing on this
//! path ever constructs one — consistent between meters and timeline.
//!
//! ## Skip-when-empty
//! Both cadences check [`ClientRegistry::is_empty`] first and skip the
//! snapshot/encode/broadcast entirely when nobody's connected — the same
//! "empty-table sessions pay one cheap lock" cost `ClientAudioTaps::
//! mix_tick` already pays every ~5 ms tick, just on this task's own 33 ms/
//! 1 s cadence instead.

use std::sync::Arc;
use std::time::Duration;

use mictrace_proto::{
    datagram_kind, DatagramHeader, MeterBatch, TimelineBatch, TimelineChannelPoint,
};
use tokio::time::MissedTickBehavior;

use crate::engine_thread::{LatestMeters, LatestTimeline};
use crate::net::registry::ClientRegistry;
use crate::net::ClockSource;

/// spec/03 §3.2's ~30 Hz meters cadence — matches `engine_thread::
/// METER_EMIT_INTERVAL` (the rate [`LatestMeters`] is itself refreshed at),
/// so this task never re-broadcasts a stale duplicate as if it were fresh.
const METERS_INTERVAL: Duration = Duration::from_millis(1000 / 30);
/// spec/03 §3.2's 1 Hz timeline cadence.
const TIMELINE_INTERVAL: Duration = Duration::from_secs(1);

/// `mictrace_engine::meters::MeterFrame` (engine, `u32` channel) -> its wire
/// mirror (`u16` channel). Lives here rather than `mictrace_core::wire`
/// (proto <-> core only, never touches `mictrace_engine` types directly) —
/// same rationale `audio_stream::from_engine_selection`'s doc comment gives
/// for keeping engine-type conversions in `mictrace-server` itself. The
/// narrowing is lossless at the spec's 128-channel ceiling; a channel index
/// that somehow exceeds `u16::MAX` (never legitimately reachable) saturates
/// rather than panicking, mirroring that same precedent.
fn meter_frame_to_proto(frame: &mictrace_engine::meters::MeterFrame) -> mictrace_proto::MeterFrame {
    mictrace_proto::MeterFrame {
        channel: u16::try_from(frame.channel).unwrap_or(u16::MAX),
        rms_db: frame.rms_db,
        peak_db: frame.peak_db,
        clip: frame.clip,
    }
}

/// `mictrace_engine::decimate::TimelinePoint` (engine, no channel id of its
/// own) plus the channel index `LatestTimeline::latest_row` associates it
/// with -> the wire mirror. Same narrowing/lives-here rationale as
/// [`meter_frame_to_proto`].
fn timeline_point_to_proto(
    channel: usize,
    point: &mictrace_engine::decimate::TimelinePoint,
) -> TimelineChannelPoint {
    TimelineChannelPoint {
        channel: u16::try_from(channel).unwrap_or(u16::MAX),
        rms_db: point.rms_db,
        peak_db: point.peak_db,
        fd_score: point.fd_score,
    }
}

/// Encodes `batch` and broadcasts it under `kind` at `clock`, advancing
/// `seq` (wrapping, per `DatagramHeader::is_stale`'s own contract) whether
/// or not the send actually reached anyone — a per-kind sequence counter
/// that skipped numbers on a failed broadcast would make a receiver's
/// staleness check misread a perfectly fresh next datagram as having a gap
/// behind it.
fn broadcast_batch<T>(
    registry: &ClientRegistry,
    kind: u8,
    seq: &mut u32,
    clock: u64,
    batch: &T,
    encode: impl FnOnce(&T) -> Result<Vec<u8>, mictrace_proto::ProtoError>,
) {
    let payload = match encode(batch) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(kind, error = %err, "failed to encode broadcast datagram payload; skipping");
            return;
        }
    };
    let header = DatagramHeader::new(kind, *seq, clock);
    if let Err(err) = registry.broadcast_datagram(header, &payload) {
        tracing::debug!(kind, error = %err, "meters/timeline broadcast failed");
    }
    *seq = seq.wrapping_add(1);
}

/// Runs until the tokio runtime it's spawned on shuts down — no separate
/// stop signal (this module's own doc comment), matching this task's "tied
/// to `NetworkServer`" lifecycle.
pub(crate) async fn run(
    registry: ClientRegistry,
    meters: LatestMeters,
    timeline: LatestTimeline,
    clock: Arc<dyn ClockSource>,
) {
    // `Delay` is deliberate here, unlike `audio_encode`/`client_audio`'s
    // rate-critical `Burst` intervals: these sends are latest-wins
    // *snapshots*, so a missed tick loses nothing that the next tick won't
    // supersede anyway — bursting would just send back-to-back duplicates
    // of the same snapshot. On a coarse-timer platform (Windows ~15.6 ms
    // quantum) meters degrade gracefully to ~25–30 Hz; no backlog can build.
    let mut meters_tick = tokio::time::interval(METERS_INTERVAL);
    meters_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut timeline_tick = tokio::time::interval(TIMELINE_INTERVAL);
    timeline_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut meters_seq: u32 = 0;
    let mut timeline_seq: u32 = 0;

    loop {
        tokio::select! {
            _ = meters_tick.tick() => {
                if registry.is_empty() {
                    continue;
                }
                let frames: Vec<mictrace_proto::MeterFrame> =
                    meters.snapshot().iter().map(meter_frame_to_proto).collect();
                let batch = MeterBatch::new(frames);
                broadcast_batch(
                    &registry,
                    datagram_kind::METERS,
                    &mut meters_seq,
                    clock.now(),
                    &batch,
                    MeterBatch::encode,
                );
            }
            _ = timeline_tick.tick() => {
                if registry.is_empty() {
                    continue;
                }
                let (index, points) = timeline.latest_row();
                let wire_points: Vec<TimelineChannelPoint> = points
                    .iter()
                    .enumerate()
                    .map(|(channel, point)| timeline_point_to_proto(channel, point))
                    .collect();
                let batch = TimelineBatch::new(index, wire_points);
                broadcast_batch(
                    &registry,
                    datagram_kind::TIMELINE,
                    &mut timeline_seq,
                    clock.now(),
                    &batch,
                    TimelineBatch::encode,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_engine::decimate::TimelinePoint;
    use mictrace_engine::meters::MeterFrame;

    #[test]
    fn meter_frame_to_proto_narrows_the_channel_losslessly() {
        let frame = MeterFrame {
            channel: 42,
            rms_db: -18.0,
            peak_db: -6.0,
            clip: true,
        };
        let wire = meter_frame_to_proto(&frame);
        assert_eq!(wire.channel, 42);
        assert_eq!(wire.rms_db, -18.0);
        assert_eq!(wire.peak_db, -6.0);
        assert!(wire.clip);
    }

    #[test]
    fn timeline_point_to_proto_attaches_the_channel_index() {
        let point = TimelinePoint {
            rms_db: -20.0,
            peak_db: -8.0,
            fd_score: 33.0,
        };
        let wire = timeline_point_to_proto(7, &point);
        assert_eq!(wire.channel, 7);
        assert_eq!(wire.rms_db, -20.0);
        assert_eq!(wire.peak_db, -8.0);
        assert_eq!(wire.fd_score, 33.0);
    }

    /// A registry with nobody connected: `ClientRegistry::broadcast_datagram`
    /// itself is already covered as a harmless no-op
    /// (`registry::tests::broadcast_datagram_on_an_empty_registry_is_a_
    /// harmless_no_op`) — this test locks in the specific check this
    /// module's `run` loop guards both cadences with before ever touching
    /// `meters`/`timeline`/encoding at all (this module's "skip-when-empty"
    /// doc comment), which is what actually keeps a client-less session from
    /// doing any of that work every 33 ms/1 s.
    #[test]
    fn empty_registry_is_the_cheap_check_the_broadcast_loop_gates_on() {
        let registry = ClientRegistry::default();
        assert!(registry.is_empty());
    }
}

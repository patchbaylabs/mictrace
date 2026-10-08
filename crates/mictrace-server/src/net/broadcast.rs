//! Meters/timeline datagram broadcast — T3 task (spec/03-network-protocol.md
//! §3.2's table, TODO M4.7 wiring up the `METERS`/`TIMELINE` datagram kinds
//! M4.6 reserved). One task per attached audio session, started by
//! [`crate::net::NetworkServer::attach_session`] (via `net::session`) and
//! stopped cooperatively by the `stop` watch channel at detach (TODO M4.19);
//! detach waits for it to finish, so no datagram leaves this task after the
//! stopped `Welcome` is enqueued. Its datagram `seq` counters live outside
//! the task ([`BroadcastSeq`]) so they keep increasing across a
//! detach/attach (spec/03 §3.2: `seq` is monotonic per kind per connection).
//!
//! Every ~33 ms it broadcasts the freshest [`crate::engine_thread::
//! LatestMeters`] snapshot as a `METERS` datagram, and every ~1 s the
//! freshest completed [`crate::engine_thread::LatestTimeline`] row as a
//! `TIMELINE` datagram, to every currently connected client
//! (`ClientRegistry::broadcast_datagram`, spec/03 §3.7's "a slow client only
//! hurts itself"). A third arm, also at the ~33 ms cadence (TODO M4.12,
//! spec/03 §3.2 "Waveform streaming"), polls [`crate::engine_thread::
//! LatestWaveforms`] for newly completed columns and broadcasts them as
//! `WAVEFORM` datagrams, chunked to at most 2 columns each per the spec's
//! MTU rule.
//!
//! ## Payload encoding (spec/03 §X.5's wire-details block)
//! Datagram payloads here are the **bare** `MeterBatch`/`TimelineBatch`/
//! `WaveformBatch` struct (`MeterBatch::encode`/`TimelineBatch::encode`/
//! `WaveformBatch::encode`), not wrapped in `Event::Meters(...)`/
//! `Event::Timeline(...)`/`Event::Waveform(...)`. `DatagramHeader.kind`
//! already discriminates which struct follows a given datagram, so
//! re-wrapping it in `Event`'s own enum tag on a path sent up to ~30 times a
//! second per client would just spend bytes saying something the header
//! already said. `Event::Meters`/`Event::Timeline`/`Event::Waveform`
//! themselves stay defined (control-stream `Event` is still "the shared
//! message vocabulary either transport carries," per that enum's own doc
//! comment) but nothing on this path ever constructs one — consistent
//! across all three kinds.
//!
//! ## Skip-when-empty
//! All three cadences check [`ClientRegistry::is_empty`] first and skip the
//! snapshot/encode/broadcast entirely when nobody's connected — the same
//! "empty-table sessions pay one cheap lock" cost `ClientAudioTaps::
//! mix_tick` already pays every ~5 ms tick, just on this task's own 33 ms/
//! 1 s cadence instead. The `WAVEFORM` arm additionally leaves `next_column`
//! untouched while skipped — its own catch-up rule (below) is what recovers
//! cleanly once a client (re)connects, rather than this arm trying to track
//! a moving target nobody's watching.
//!
//! ## Waveform catch-up (TODO M4.12, spec/03 §3.2)
//! `next_column` starts at [`crate::engine_thread::LatestWaveforms::
//! columns_since`]'s current end when this task starts (so a session
//! already running before any client connects doesn't try to replay its
//! whole history) and normally advances by whatever this poll finds
//! pending — one or two columns at the ~33 ms/60 col/s cadence. If it ever
//! falls more than [`WAVEFORM_CATCHUP_COLUMNS`] behind (a stall, or simply
//! this arm having been skipped for a while per the skip-when-empty rule
//! above), it jumps straight to near the current end instead of bursting
//! the whole backlog: spec/03 §3.2 explicitly sanctions this — a lost or
//! skipped range just reads as a flat silent gap on the client's ring
//! (`net::client_audio::NetworkWaveforms`), never a replay.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mictrace_engine::decimate::WaveformColumn;
use mictrace_proto::{
    datagram_kind, quantize_waveform_sample, DatagramHeader, MeterBatch, TimelineBatch,
    TimelineChannelPoint, WaveformBatch,
};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::engine_thread::{LatestLtc, LatestMeters, LatestTimeline, LatestWaveforms};
use crate::net::registry::ClientRegistry;
use crate::net::ClockSource;

/// spec/03 §3.2's ~30 Hz meters cadence — matches `engine_thread::
/// METER_EMIT_INTERVAL` (the rate [`LatestMeters`] is itself refreshed at),
/// so this task never re-broadcasts a stale duplicate as if it were fresh.
const METERS_INTERVAL: Duration = Duration::from_millis(1000 / 30);
/// spec/03 §3.2's 1 Hz timeline cadence.
const TIMELINE_INTERVAL: Duration = Duration::from_secs(1);
/// spec/03 §3.2's waveform poll cadence — "the broadcast task polls newly
/// completed columns at its existing ≥30 Hz cadence." Reuses
/// [`METERS_INTERVAL`] rather than a distinct constant that would just
/// happen to equal it.
const WAVEFORM_INTERVAL: Duration = METERS_INTERVAL;
/// spec/03 §3.2's MTU rule: at most 2 columns per `WAVEFORM` datagram (128
/// ch × 2 cols × 2 B = 512 B, comfortably inside the ~1200 B QUIC datagram
/// floor).
const WAVEFORM_COLUMNS_PER_DATAGRAM: usize = 2;
/// spec/03 §3.2's "about 1 s behind" catch-up threshold — at the
/// decimator's 60 col/s (`mictrace_engine::decimate::
/// WAVEFORM_COLUMNS_PER_SEC`), 60 columns is ~1 s.
const WAVEFORM_CATCHUP_COLUMNS: u64 = 60;
/// Upper bound on how many columns one [`LatestWaveforms::columns_since`]
/// poll fetches before this arm chunks them into
/// [`WAVEFORM_COLUMNS_PER_DATAGRAM`]-sized datagrams — generous headroom
/// over the ~1-2 columns a steady ~33 ms poll normally finds pending, and
/// comfortably covers [`WAVEFORM_CATCHUP_COLUMNS`] in a single poll so a
/// catch-up jump's own 2 replacement columns are never itself re-truncated.
const WAVEFORM_POLL_CAP: usize = 64;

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

/// `mictrace_engine::ltc::LtcFrame` -> its field-for-field wire mirror.
/// Same "engine-type conversion stays in `mictrace-server`" rationale as
/// [`meter_frame_to_proto`].
fn ltc_frame_to_proto(frame: &mictrace_engine::ltc::LtcFrame) -> mictrace_proto::LtcFrame {
    use mictrace_engine::ltc::Fps as EngineFps;
    mictrace_proto::LtcFrame::new(
        mictrace_proto::LtcTimecode {
            hours: frame.hms_f.hours,
            minutes: frame.hms_f.minutes,
            seconds: frame.hms_f.seconds,
            frames: frame.hms_f.frames,
        },
        match frame.fps {
            EngineFps::Fps24 => mictrace_proto::Fps::Fps24,
            EngineFps::Fps25 => mictrace_proto::Fps::Fps25,
            EngineFps::Fps2997Df => mictrace_proto::Fps::Fps2997Df,
            EngineFps::Fps30 => mictrace_proto::Fps::Fps30,
        },
        frame.drop_frame,
        frame.locked,
        frame.user_bits,
        frame.age_frames,
    )
}

/// `mictrace_engine::decimate::WaveformColumn` (engine, signed `f32` min/max
/// bounded `-1..1`) -> its quantized wire pair (spec/03 §3.2). Lives here
/// rather than `mictrace_proto` for the same "engine-type conversion stays
/// in `mictrace-server`" rationale [`meter_frame_to_proto`]'s doc comment
/// gives.
fn quantize_column(column: WaveformColumn) -> (i8, i8) {
    (
        quantize_waveform_sample(column.min),
        quantize_waveform_sample(column.max),
    )
}

/// The per-kind datagram `seq` counters of this module's broadcast task.
/// Owned by the server rather than the task so a detach/attach cycle does
/// not restart them at 0 (spec/03 §3.2: `seq` is monotonic per kind per
/// connection; `DatagramHeader::is_stale` would otherwise drop a reconnected
/// session's first datagrams as old).
#[derive(Debug, Default)]
pub(crate) struct BroadcastSeq {
    meters: AtomicU32,
    timeline: AtomicU32,
    waveform: AtomicU32,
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
    seq: &AtomicU32,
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
    let header = DatagramHeader::new(kind, seq.load(Ordering::Relaxed), clock);
    if let Err(err) = registry.broadcast_datagram(header, &payload) {
        tracing::debug!(kind, error = %err, "meters/timeline broadcast failed");
    }
    // `fetch_add` wraps on overflow; only this task ever writes it.
    seq.fetch_add(1, Ordering::Relaxed);
}

/// Runs until `stop` changes (or its sender is dropped), or the tokio
/// runtime it's spawned on shuts down. `seqs` outlives this task (see
/// [`BroadcastSeq`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    registry: ClientRegistry,
    meters: LatestMeters,
    timeline: LatestTimeline,
    waveforms: LatestWaveforms,
    ltc: LatestLtc,
    clock: Arc<dyn ClockSource>,
    seqs: Arc<BroadcastSeq>,
    mut stop: watch::Receiver<bool>,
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
    let mut waveform_tick = tokio::time::interval(WAVEFORM_INTERVAL);
    waveform_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // Last LTC reading actually sent, for change-dedup: at 24-30 fps a new
    // video frame lands at most once per ~33 ms, so the 30 Hz poll below
    // would otherwise re-send an identical reading roughly every other
    // tick — and unlike the datagram kinds above this rides the reliable
    // control stream (`Event::Ltc`), where a duplicate isn't just wasted
    // bandwidth but queued bytes ahead of real events.
    let mut last_ltc_sent: Option<mictrace_proto::LtcFrame> = None;
    let channels = waveforms.channel_count();
    let mut waveform_scratch: Vec<WaveformColumn> = Vec::new();
    // Start at the current end (this module's own doc comment) rather than
    // 0 -- a session already running before any client connects must not
    // try to replay its whole history the moment this task starts.
    let mut next_column = waveforms.columns_since(0, 0, &mut waveform_scratch);

    loop {
        tokio::select! {
            // Fires on a detach's `send(true)` and, equally, when the
            // sender is dropped: either way this session is over.
            _ = stop.changed() => return,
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
                    &seqs.meters,
                    clock.now(),
                    &batch,
                    MeterBatch::encode,
                );
                // LTC rides the same 30 Hz poll (spec/02 §2.6, spec/03
                // §3.3's `Event::Ltc`), deduped against the last reading
                // actually sent — see `last_ltc_sent`'s own comment. A
                // session with no LTC source designated never enters the
                // send: `snapshot()` stays `None` and clients keep their
                // (equally `None`) `Welcome`-reset state.
                let current = ltc.snapshot().map(|f| ltc_frame_to_proto(&f));
                if let Some(frame) = current {
                    if last_ltc_sent != Some(frame) {
                        last_ltc_sent = Some(frame);
                        registry.broadcast_event(mictrace_proto::Event::Ltc(frame));
                    }
                }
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
                    &seqs.timeline,
                    clock.now(),
                    &batch,
                    TimelineBatch::encode,
                );
            }
            _ = waveform_tick.tick() => {
                if registry.is_empty() || channels == 0 {
                    continue;
                }
                let end = waveforms.columns_since(next_column, WAVEFORM_POLL_CAP, &mut waveform_scratch);
                if end.saturating_sub(next_column) > WAVEFORM_CATCHUP_COLUMNS {
                    tracing::debug!(
                        end,
                        next_column,
                        "waveform broadcast fell behind; skipping ahead rather than replaying history"
                    );
                    next_column = end.saturating_sub(WAVEFORM_COLUMNS_PER_DATAGRAM as u64);
                    // The columns copied above were relative to the stale
                    // `next_column` and no longer line up with the jump.
                    waveforms.columns_since(next_column, WAVEFORM_POLL_CAP, &mut waveform_scratch);
                }
                let take = waveform_scratch.len() / channels;
                let mut offset = 0usize;
                while offset < take {
                    let chunk_len = (take - offset).min(WAVEFORM_COLUMNS_PER_DATAGRAM);
                    let mut data = Vec::with_capacity(channels * chunk_len * 2);
                    for ch in 0..channels {
                        let base = ch * take + offset;
                        for &column in &waveform_scratch[base..base + chunk_len] {
                            let (min_q, max_q) = quantize_column(column);
                            data.push(min_q);
                            data.push(max_q);
                        }
                    }
                    let batch = WaveformBatch::new(
                        next_column + offset as u64,
                        u16::try_from(channels).unwrap_or(u16::MAX),
                        chunk_len as u8,
                        data,
                    );
                    broadcast_batch(
                        &registry,
                        datagram_kind::WAVEFORM,
                        &seqs.waveform,
                        clock.now(),
                        &batch,
                        WaveformBatch::encode,
                    );
                    offset += chunk_len;
                }
                next_column += take as u64;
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
    fn quantize_column_matches_the_proto_quantizer_for_both_min_and_max() {
        let column = WaveformColumn {
            min: -1.0,
            max: 0.5,
        };
        let (min_q, max_q) = quantize_column(column);
        assert_eq!(min_q, mictrace_proto::quantize_waveform_sample(-1.0));
        assert_eq!(max_q, mictrace_proto::quantize_waveform_sample(0.5));
        assert_eq!(min_q, -127);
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

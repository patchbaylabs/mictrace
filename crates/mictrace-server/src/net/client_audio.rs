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
//!
//! ## Meters/timeline (TODO M4.7)
//! The same datagram-receive loop also handles `datagram_kind::METERS`/
//! `TIMELINE` (spec/03 §3.2's table; reserved at M4.6, wired up here):
//! per-kind stale/duplicate drop via `DatagramHeader::is_stale` (each kind
//! keeps its own last-seen sequence, per that method's own doc comment —
//! never compared across kinds), then decode the **bare** `MeterBatch`/
//! `TimelineBatch` payload (`net::broadcast`'s doc comment covers why
//! there's no `Event` wrapper on this path) into [`NetworkMeters`] (latest-
//! wins) or [`NetworkTimeline`] (a bounded per-channel ring, mirroring
//! `engine_thread::LatestTimeline`'s shape). Each stored row carries the
//! datagram header's server-clock timestamp so `mictrace-desktop`'s M4.8
//! rendering can map it onto local time via `client_session`'s
//! `ClockEstimator` (spec/03 §3.5's whole point) — no UI painting happens
//! in this crate, just data + the clock-mapping input it needs.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mictrace_engine::ring::SampleRing;
use mictrace_proto::{
    datagram_kind, decode_datagram, MeterBatch, TimelineBatch, TimelineChannelPoint,
};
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

    /// Back to `JitterStats::default()` (TODO M4.8's reconnect epoch reset,
    /// spec/03 §3.7's "sample clock restarts and clients discard cached
    /// timeline history" — this crate's own jitter-buffer analog). A fresh
    /// `net::jitter::JitterBuffer` is created naturally every time
    /// `client_audio::run` is spawned for a new connection attempt; this
    /// clears the *last-published* stats snapshot so a reconnecting UI
    /// doesn't keep showing the previous connection's concealment/depth
    /// counters until the new pipeline's first 20 ms publish overwrites
    /// them.
    pub fn reset(&self) {
        self.publish(JitterStats::default());
    }
}

/// One `MeterBatch` datagram's payload plus the server-clock timestamp its
/// `DatagramHeader` carried (spec/03 §3.5) — what [`NetworkMeters::snapshot`]
/// hands back.
#[derive(Debug, Clone, PartialEq)]
pub struct MetersSnapshot {
    pub clock: u64,
    pub batch: MeterBatch,
}

/// Latest-wins received `MeterBatch` (TODO M4.7) — client-side mirror of
/// `engine_thread::LatestMeters`'s shape, one level removed (a single batch,
/// not a per-channel structure, since `MeterBatch` already carries every
/// channel's frame together). Cheap to clone (`Arc` inside).
#[derive(Clone, Default)]
pub struct NetworkMeters(Arc<Mutex<Option<MetersSnapshot>>>);

impl NetworkMeters {
    fn publish(&self, clock: u64, batch: MeterBatch) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(MetersSnapshot { clock, batch });
    }

    /// `None` until the first `METERS` datagram has ever arrived.
    pub fn snapshot(&self) -> Option<MetersSnapshot> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Clears the latest-wins snapshot back to `None` (TODO M4.8's epoch
    /// reset on every fresh `Welcome`, spec/03 §3.7: a server restart is a
    /// new sample-clock epoch, so a stale pre-restart meter reading must
    /// never be mistaken for current data — see `ClientMirror`'s epoch
    /// handling doc comment in `client_session.rs`).
    pub fn reset(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// Points retained per channel in [`NetworkTimeline`]'s ring — generous
/// (5 min at the spec's 1 Hz cadence) relative to what M4.8's UI plausibly
/// scrubs back through over a network connection, matching the server's own
/// most common `--replay-seconds` default. A fixed client-side constant
/// rather than the server's *actual* configured window: `Event::Welcome`
/// doesn't carry that value (TODO.md scope cut, doc'd here rather than
/// plumbing a new wire field for it) — a differently-configured server's
/// client just gets a shorter- or longer-than-ideal ring, never a crash
/// (the ring bounds itself regardless of how it compares to the truth).
pub const TIMELINE_RING_LEN: usize = 300;

/// One retained point in [`NetworkTimeline`]'s per-channel ring: the
/// channel's [`TimelineChannelPoint`] plus the absolute 1 Hz `index` and the
/// server-clock timestamp the whole `TimelineBatch` carried (spec/03 §3.5) —
/// every channel in one batch shares the same `index`/`clock`, so both are
/// duplicated per-row rather than factored out, trading a few redundant
/// bytes for each row being self-contained (what M4.8's UI wants to plot
/// against the local-time-mapped clock estimate).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimelineRow {
    pub index: u64,
    pub clock: u64,
    pub point: TimelineChannelPoint,
}

/// Bounded per-channel 1 Hz timeline history (TODO M4.7) — client-side
/// mirror of `engine_thread::LatestTimeline`'s per-channel-ring shape, keyed
/// by a `HashMap` rather than a pre-sized `Vec` since (unlike the server,
/// which always knows its own channel count up front) this client doesn't
/// know how many channels exist until `Event::Welcome`'s snapshot arrives,
/// and even that count could in principle differ from what shows up in
/// datagrams. Never RT-adjacent (this is a tokio task, not the engine tick
/// thread), so a `HashMap` plus a bounded `VecDeque` per entry is the
/// simplest correct shape rather than the server's fixed-size, allocation-
/// free ring.
#[derive(Clone, Default)]
pub struct NetworkTimeline(Arc<Mutex<HashMap<u16, VecDeque<TimelineRow>>>>);

impl NetworkTimeline {
    fn push(&self, clock: u64, batch: &TimelineBatch) {
        let mut map = self.0.lock().unwrap_or_else(|p| p.into_inner());
        for point in &batch.points {
            let ring = map.entry(point.channel).or_default();
            ring.push_back(TimelineRow {
                index: batch.index,
                clock,
                point: *point,
            });
            while ring.len() > TIMELINE_RING_LEN {
                ring.pop_front();
            }
        }
    }

    /// Oldest-first snapshot of one channel's currently retained window —
    /// empty if that channel has never appeared in a received
    /// `TimelineBatch`. `out` is cleared first and reused across calls, the
    /// same reused-output-buffer convention `engine_thread::LatestTimeline::
    /// snapshot_channel` uses.
    pub fn snapshot_channel(&self, channel: u16, out: &mut Vec<TimelineRow>) {
        out.clear();
        let map = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ring) = map.get(&channel) {
            out.extend(ring.iter().copied());
        }
    }

    /// Drops every channel's retained ring (TODO M4.8's epoch reset — see
    /// [`NetworkMeters::reset`]'s doc comment for the same rationale
    /// applied here). Rings a client reconnects into afterward start empty
    /// and re-fill from the fresh connection's own `TimelineBatch`
    /// datagrams, so a Timeline/card sparkline can never straddle two
    /// different sample-clock epochs.
    pub fn reset(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

/// Builds a fresh [`AudioOut`] + [`AudioStats`] + [`NetworkMeters`] +
/// [`NetworkTimeline`] set for a new connection — `net::client_session::run`
/// calls this once, right before spawning [`run`], and keeps one side of
/// each on [`crate::net::client_session::ClientSession`] for the UI to poll.
pub fn new_handles() -> (AudioOut, AudioStats, NetworkMeters, NetworkTimeline) {
    (
        AudioOut::new(),
        AudioStats::default(),
        NetworkMeters::default(),
        NetworkTimeline::default(),
    )
}

/// Datagram-loop-local bookkeeping [`handle_datagram`] needs across calls:
/// the "logged the unknown kind once already" flag (unchanged from before
/// TODO M4.7) plus a last-seen sequence number *per kind*
/// (`DatagramHeader::is_stale`'s own doc comment: never compare sequence
/// numbers across two different kinds — `AUDIO` doesn't need one of these
/// since `JitterBuffer::push` already does its own stale/duplicate
/// filtering keyed by sequence internally).
#[derive(Default)]
struct DatagramState {
    logged_unknown_kind: bool,
    meters_last_seq: Option<u32>,
    timeline_last_seq: Option<u32>,
}

/// Runs until `connection` closes. See this module's doc comment for the
/// full receive → jitter → decode → output pipeline (and the meters/
/// timeline side path).
pub async fn run(
    connection: quinn::Connection,
    out: AudioOut,
    stats: AudioStats,
    meters: NetworkMeters,
    timeline: NetworkTimeline,
) {
    let mut decoder = match AudioDecoder::new() {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::warn!(error = %err, "failed to create Opus decoder; audio playback disabled for this connection");
            return;
        }
    };
    let mut jitter = JitterBuffer::new();

    let mut interval = tokio::time::interval(FRAME_INTERVAL);
    // Burst, not Delay — same reasoning as `audio_encode::run`'s interval:
    // this loop must *average* 50 pops/s to keep pace with the 50 frames/s
    // the server sends, or the jitter buffer overflows into a permanent
    // late-drop/concealment storm on platforms with coarse timer
    // granularity (Windows quantizes a 20 ms sleep to ~31 ms). `Burst`
    // replays missed ticks back-to-back so the long-run consumption rate
    // holds everywhere; a catch-up pop against an empty buffer just runs
    // PLC, which is exactly what the output ring needs to stay fed.
    interval.set_missed_tick_behavior(MissedTickBehavior::Burst);

    let mut datagram_state = DatagramState::default();

    loop {
        tokio::select! {
            datagram = connection.read_datagram() => {
                match datagram {
                    Ok(bytes) => {
                        handle_datagram(&bytes, &mut jitter, &meters, &timeline, &mut datagram_state);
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

/// Decodes one received datagram's header and dispatches by
/// `datagram_kind` (spec/03 §3.2's table): `AUDIO` feeds `jitter`; `METERS`/
/// `TIMELINE` (TODO M4.7) each check their own per-kind stale/duplicate
/// sequence first (spec/03 §3.2: "receivers drop stale packets rather than
/// reorder") before decoding the **bare** batch payload (no `Event`
/// wrapper — `net::broadcast`'s doc comment) into `meters`/`timeline`.
/// Anything else — a malformed datagram, or a `kind` this build doesn't
/// recognize at all — is logged and dropped, never a reason to tear down
/// the connection (spec/03 §3.2's datagrams are inherently loss-tolerant).
fn handle_datagram(
    bytes: &[u8],
    jitter: &mut JitterBuffer,
    meters: &NetworkMeters,
    timeline: &NetworkTimeline,
    state: &mut DatagramState,
) {
    match decode_datagram(bytes) {
        Ok((header, payload)) if header.kind == datagram_kind::AUDIO => {
            jitter.push(header.seq, payload.to_vec());
        }
        Ok((header, payload)) if header.kind == datagram_kind::METERS => {
            if state
                .meters_last_seq
                .is_some_and(|last| header.is_stale(last))
            {
                return;
            }
            state.meters_last_seq = Some(header.seq);
            match MeterBatch::decode(payload) {
                Ok(batch) => meters.publish(header.clock, batch),
                Err(err) => {
                    tracing::debug!(error = %err, "malformed MeterBatch payload; dropping");
                }
            }
        }
        Ok((header, payload)) if header.kind == datagram_kind::TIMELINE => {
            if state
                .timeline_last_seq
                .is_some_and(|last| header.is_stale(last))
            {
                return;
            }
            state.timeline_last_seq = Some(header.seq);
            match TimelineBatch::decode(payload) {
                Ok(batch) => timeline.push(header.clock, &batch),
                Err(err) => {
                    tracing::debug!(error = %err, "malformed TimelineBatch payload; dropping");
                }
            }
        }
        Ok((header, _payload)) => {
            if !state.logged_unknown_kind {
                tracing::debug!(
                    kind = header.kind,
                    "received a datagram kind this build doesn't consume yet; dropping"
                );
                state.logged_unknown_kind = true;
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
    use mictrace_proto::{encode_datagram, DatagramHeader, MeterFrame};

    /// A `kind` byte none of `AUDIO`/`METERS`/`TIMELINE` claim — used to
    /// exercise the still-unrecognized-kind path now that `METERS`/
    /// `TIMELINE` are both handled.
    const UNRECOGNIZED_KIND: u8 = 99;

    fn helpers() -> (JitterBuffer, NetworkMeters, NetworkTimeline, DatagramState) {
        (
            JitterBuffer::new(),
            NetworkMeters::default(),
            NetworkTimeline::default(),
            DatagramState::default(),
        )
    }

    #[test]
    fn new_handles_start_empty() {
        let (out, stats, meters, timeline) = new_handles();
        let mut buf = [0.0f32; 8];
        assert_eq!(out.pop_into(&mut buf), 0);
        assert_eq!(stats.snapshot(), JitterStats::default());
        assert_eq!(meters.snapshot(), None);
        let mut rows = Vec::new();
        timeline.snapshot_channel(0, &mut rows);
        assert!(rows.is_empty());
    }

    #[test]
    fn handle_datagram_feeds_audio_payloads_into_the_jitter_buffer() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        let header = DatagramHeader::new(datagram_kind::AUDIO, 0, 0);
        let datagram = encode_datagram(header, b"opus bytes").expect("encode");
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);
        assert_eq!(jitter.buffered_len(), 1);
        assert!(
            !state.logged_unknown_kind,
            "a recognized kind must not set the unknown-kind flag"
        );
    }

    #[test]
    fn handle_datagram_drops_and_logs_once_for_an_unrecognized_kind() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        let header = DatagramHeader::new(UNRECOGNIZED_KIND, 0, 0);
        let datagram = encode_datagram(header, b"mystery bytes").expect("encode");
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);
        assert_eq!(
            jitter.buffered_len(),
            0,
            "an unrecognized kind must not reach the jitter buffer"
        );
        assert!(state.logged_unknown_kind);

        // A second one shouldn't need to be logged again -- caller already
        // tracked it, `handle_datagram` just respects the flag it's given.
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);
        assert!(state.logged_unknown_kind);
    }

    #[test]
    fn handle_datagram_drops_malformed_bytes_without_panicking() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        handle_datagram(&[], &mut jitter, &meters, &timeline, &mut state);
        assert_eq!(jitter.buffered_len(), 0);
        assert_eq!(meters.snapshot(), None);
    }

    fn meter_batch() -> MeterBatch {
        MeterBatch::new(vec![MeterFrame {
            channel: 3,
            rms_db: -18.0,
            peak_db: -6.0,
            clip: false,
        }])
    }

    #[test]
    fn handle_datagram_stores_a_meters_batch_latest_wins() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        let batch = meter_batch();
        let header = DatagramHeader::new(datagram_kind::METERS, 0, 480_000);
        let datagram = encode_datagram(header, &batch.encode().expect("encode batch"))
            .expect("encode datagram");
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);

        let snapshot = meters.snapshot().expect("a batch was published");
        assert_eq!(snapshot.clock, 480_000);
        assert_eq!(snapshot.batch, batch);
        assert!(!state.logged_unknown_kind);

        // A fresher batch replaces the stored one (latest-wins, not
        // accumulated).
        let second = MeterBatch::new(vec![MeterFrame {
            channel: 3,
            rms_db: -10.0,
            peak_db: -2.0,
            clip: true,
        }]);
        let header2 = DatagramHeader::new(datagram_kind::METERS, 1, 480_960);
        let datagram2 = encode_datagram(header2, &second.encode().expect("encode batch"))
            .expect("encode datagram");
        handle_datagram(&datagram2, &mut jitter, &meters, &timeline, &mut state);
        let snapshot2 = meters.snapshot().expect("a batch was published");
        assert_eq!(snapshot2.clock, 480_960);
        assert_eq!(snapshot2.batch, second);
    }

    #[test]
    fn handle_datagram_drops_a_stale_or_duplicate_meters_datagram() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        let batch = meter_batch();
        let fresh = DatagramHeader::new(datagram_kind::METERS, 10, 1_000);
        let datagram = encode_datagram(fresh, &batch.encode().unwrap()).unwrap();
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);
        assert_eq!(meters.snapshot().unwrap().clock, 1_000);

        // A duplicate of the same sequence, and an older one, must both be
        // dropped without disturbing the stored snapshot.
        let duplicate = DatagramHeader::new(datagram_kind::METERS, 10, 2_000);
        let stale = DatagramHeader::new(datagram_kind::METERS, 5, 3_000);
        for header in [duplicate, stale] {
            let datagram = encode_datagram(header, &batch.encode().unwrap()).unwrap();
            handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);
        }
        assert_eq!(
            meters.snapshot().unwrap().clock,
            1_000,
            "stale/duplicate METERS datagrams must not overwrite the latest-wins snapshot"
        );

        // A genuinely newer sequence still gets through.
        let newer = DatagramHeader::new(datagram_kind::METERS, 11, 4_000);
        let datagram = encode_datagram(newer, &batch.encode().unwrap()).unwrap();
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);
        assert_eq!(meters.snapshot().unwrap().clock, 4_000);
    }

    fn timeline_point(channel: u16, fd_score: f32) -> TimelineChannelPoint {
        TimelineChannelPoint {
            channel,
            rms_db: -20.0,
            peak_db: -8.0,
            fd_score,
        }
    }

    #[test]
    fn handle_datagram_appends_a_timeline_batch_to_each_channels_ring() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        let batch = TimelineBatch::new(5, vec![timeline_point(1, 10.0), timeline_point(2, 20.0)]);
        let header = DatagramHeader::new(datagram_kind::TIMELINE, 0, 240_000);
        let datagram = encode_datagram(header, &batch.encode().unwrap()).unwrap();
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);

        let mut rows = Vec::new();
        timeline.snapshot_channel(1, &mut rows);
        assert_eq!(
            rows,
            vec![TimelineRow {
                index: 5,
                clock: 240_000,
                point: timeline_point(1, 10.0),
            }]
        );
        timeline.snapshot_channel(2, &mut rows);
        assert_eq!(rows[0].point, timeline_point(2, 20.0));
        // A channel that never appeared in any batch reads empty.
        timeline.snapshot_channel(9, &mut rows);
        assert!(rows.is_empty());
    }

    #[test]
    fn handle_datagram_drops_a_stale_or_duplicate_timeline_datagram() {
        let (mut jitter, meters, timeline, mut state) = helpers();
        let first = TimelineBatch::new(1, vec![timeline_point(0, 1.0)]);
        let header = DatagramHeader::new(datagram_kind::TIMELINE, 3, 1_000);
        let datagram = encode_datagram(header, &first.encode().unwrap()).unwrap();
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);

        let stale = DatagramHeader::new(datagram_kind::TIMELINE, 2, 500);
        let datagram = encode_datagram(stale, &first.encode().unwrap()).unwrap();
        handle_datagram(&datagram, &mut jitter, &meters, &timeline, &mut state);

        let mut rows = Vec::new();
        timeline.snapshot_channel(0, &mut rows);
        assert_eq!(
            rows.len(),
            1,
            "a stale TIMELINE datagram must not append a second row"
        );
    }

    #[test]
    fn audio_stats_reset_clears_a_published_snapshot() {
        let stats = AudioStats::default();
        stats.publish(JitterStats {
            concealments: 4,
            late_drops: 1,
            depth: 3,
        });
        assert_ne!(stats.snapshot(), JitterStats::default());
        stats.reset();
        assert_eq!(stats.snapshot(), JitterStats::default());
    }

    #[test]
    fn network_meters_reset_clears_a_published_snapshot() {
        let meters = NetworkMeters::default();
        meters.publish(1_000, meter_batch());
        assert!(meters.snapshot().is_some());
        meters.reset();
        assert_eq!(meters.snapshot(), None);
    }

    #[test]
    fn network_timeline_reset_clears_every_channels_ring() {
        let timeline = NetworkTimeline::default();
        timeline.push(0, &TimelineBatch::new(0, vec![timeline_point(1, 5.0)]));
        timeline.push(1, &TimelineBatch::new(1, vec![timeline_point(2, 6.0)]));
        timeline.reset();
        let mut rows = Vec::new();
        timeline.snapshot_channel(1, &mut rows);
        assert!(rows.is_empty());
        timeline.snapshot_channel(2, &mut rows);
        assert!(rows.is_empty());
    }

    #[test]
    fn network_timeline_ring_is_bounded_and_evicts_oldest_first() {
        let timeline = NetworkTimeline::default();
        for i in 0..(TIMELINE_RING_LEN as u64 + 5) {
            timeline.push(i, &TimelineBatch::new(i, vec![timeline_point(0, i as f32)]));
        }
        let mut rows = Vec::new();
        timeline.snapshot_channel(0, &mut rows);
        assert_eq!(rows.len(), TIMELINE_RING_LEN);
        // Oldest surviving row is index 5 (the first 5 evicted); newest is
        // the last one pushed.
        assert_eq!(rows.first().unwrap().index, 5);
        assert_eq!(rows.last().unwrap().index, TIMELINE_RING_LEN as u64 + 4);
    }
}

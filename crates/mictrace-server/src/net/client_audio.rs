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
//!
//! ## Waveform (TODO M4.12)
//! `datagram_kind::WAVEFORM` (spec/03 §3.2 "Waveform streaming") gets the
//! same per-kind stale/duplicate treatment, then decodes the bare
//! `WaveformBatch` into [`NetworkWaveforms`] — a per-channel **fixed** ring
//! addressed by absolute column index, deliberately not a compacting
//! `VecDeque` (unlike [`NetworkTimeline`]'s `HashMap<u16, VecDeque<..>>>` —
//! see [`NetworkWaveforms`]'s own doc comment for why TODO M4.11's lesson
//! rules that shape out here specifically).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mictrace_engine::decimate::WaveformColumn;
use mictrace_engine::ring::SampleRing;
use mictrace_proto::{
    datagram_kind, decode_datagram, dequantize_waveform_sample, ChannelId, FrameDecoder,
    HistoryBackfillBody, MeterBatch, TimelineBatch, TimelineChannelPoint, TimelineHistoryPoint,
    UniStreamHeader, WaveformBatch,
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
pub struct AudioOut(Arc<SampleRing>, Arc<Mutex<VecDeque<f32>>>);

/// Upper bound on queued local chime samples (~0.6 s at 48 kHz), matching
/// the server's `engine_thread` chime queue.
const MAX_QUEUED_CHIME_SAMPLES: usize = 28_800;

impl AudioOut {
    fn new() -> Self {
        Self(
            Arc::new(SampleRing::new(AUDIO_OUT_CAPACITY_FRAMES)),
            Arc::new(Mutex::new(VecDeque::new())),
        )
    }

    /// Queues a locally synthesized alert chime (mono, 48 kHz) to be summed
    /// onto the decoded monitor feed by [`Self::mix_chime`]. Dropped when it
    /// would exceed the queue cap.
    pub fn queue_chime(&self, samples: &[f32]) {
        let mut buf = self.1.lock().unwrap_or_else(|p| p.into_inner());
        if buf.len() + samples.len() <= MAX_QUEUED_CHIME_SAMPLES {
            buf.extend(samples.iter().copied());
        }
    }

    /// Sums queued chime samples onto `mono[..]`, where `mono[..popped]`
    /// holds decoded audio and the rest is stale scratch (zeroed here when
    /// a chime extends past it). Returns the new valid-sample count. Uses
    /// `try_lock` so the RT callback never blocks; a contended block just
    /// plays the chime one callback later.
    pub fn mix_chime(&self, mono: &mut [f32], popped: usize) -> usize {
        let Ok(mut buf) = self.1.try_lock() else {
            return popped;
        };
        let mut valid = popped;
        for (i, slot) in mono.iter_mut().enumerate() {
            let Some(c) = buf.pop_front() else { break };
            if i >= valid {
                *slot = 0.0;
                valid = i + 1;
            }
            *slot += c;
        }
        valid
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

/// [`NetworkTimeline`]'s inner state: the per-channel rings plus the
/// currently configured capacity (points per channel) — a plain `usize`
/// rather than a second `HashMap` field per channel, since every channel
/// shares the one server-wide replay window (spec/03 §3.2, TODO M4.14).
struct TimelineInner {
    map: HashMap<u16, VecDeque<TimelineRow>>,
    capacity: usize,
}

impl Default for TimelineInner {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            capacity: TIMELINE_RING_LEN,
        }
    }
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
/// free ring. Capacity defaults to [`TIMELINE_RING_LEN`] (this struct's own
/// pre-`Event::ReplayConfig` fallback, TODO M4.14's doc'd default) and grows
/// or shrinks to the server's actual window once `Event::ReplayConfig`
/// lands ([`resize`](Self::resize)).
#[derive(Clone, Default)]
pub struct NetworkTimeline(Arc<Mutex<TimelineInner>>);

impl NetworkTimeline {
    fn push(&self, clock: u64, batch: &TimelineBatch) {
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let capacity = inner.capacity;
        for point in &batch.points {
            let ring = inner.map.entry(point.channel).or_default();
            ring.push_back(TimelineRow {
                index: batch.index,
                clock,
                point: *point,
            });
            while ring.len() > capacity {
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
        let inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ring) = inner.map.get(&channel) {
            out.extend(ring.iter().copied());
        }
    }

    /// Drops every channel's retained ring (TODO M4.8's epoch reset — see
    /// [`NetworkMeters::reset`]'s doc comment for the same rationale
    /// applied here). Rings a client reconnects into afterward start empty
    /// and re-fill from the fresh connection's own `TimelineBatch`
    /// datagrams, so a Timeline/card sparkline can never straddle two
    /// different sample-clock epochs. Capacity is left as-is — `resize` (a
    /// fresh `Event::ReplayConfig`, sent right after the `Welcome` that also
    /// triggers this reset) sets it back explicitly.
    pub fn reset(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).map.clear();
    }

    /// Sets every channel's retained-points capacity to `points` and drops
    /// whatever was already buffered (spec/03 §3.2, TODO M4.14: `Event::
    /// ReplayConfig`'s `window_secs`, called right after the epoch-reset
    /// [`reset`](Self::reset) that already cleared every ring, so there is
    /// nothing to preserve) — clearing rather than truncating keeps this
    /// simple and correct: the fresh connection's own `TimelineBatch`
    /// datagrams re-fill the new capacity in real time, same as a reconnect
    /// already does. `points.max(1)` guards the same degenerate-zero case
    /// [`crate::engine_thread::LatestWaveforms::new`]'s own `.max(1)` guards.
    pub fn resize(&self, points: usize) {
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        inner.capacity = points.max(1);
        inner.map.clear();
    }

    /// Merges one channel's `HistoryBackfill` points (spec/03 §3.2, TODO
    /// M4.15) — `points[k]`'s absolute 1 Hz index is `first_index + k`,
    /// matching `TimelineBatch::index`'s own indexing so backfilled rows
    /// and live-datagram rows place onto the identical timeline. An index
    /// this ring already holds (a live `TIMELINE` datagram arrived — before
    /// or concurrently with this one-shot backfill decoding, spec/03's
    /// "datagrams win on index collision, they're newer or equal") is left
    /// untouched rather than overwritten; every other backfilled point is
    /// inserted in sorted order and the ring is capped back down to its
    /// configured capacity, keeping only the newest points (oldest
    /// backfilled rows are dropped first, same "keep the freshest window"
    /// rule `push`'s own bounded-ring eviction follows).
    ///
    /// `TimelineHistoryPoint` carries no per-point clock (unlike a live
    /// `TimelineRow`, whose `clock` comes from that datagram's own
    /// `DatagramHeader`) — a backfilled row's `clock` is `0`, a value
    /// nothing in this codebase currently reads for a `TimelineRow` outside
    /// tests (`TimelineRow`'s own doc comment lists what each field is
    /// for).
    pub fn merge_backfill(
        &self,
        channel: ChannelId,
        first_index: u64,
        points: &[TimelineHistoryPoint],
    ) {
        if points.is_empty() {
            return;
        }
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let capacity = inner.capacity;
        let ring = inner.map.entry(channel).or_default();
        let existing: std::collections::HashSet<u64> = ring.iter().map(|row| row.index).collect();

        let mut combined: Vec<TimelineRow> = ring.iter().copied().collect();
        for (k, point) in points.iter().enumerate() {
            let index = first_index + k as u64;
            if existing.contains(&index) {
                continue;
            }
            combined.push(TimelineRow {
                index,
                clock: 0,
                point: TimelineChannelPoint {
                    channel,
                    rms_db: point.rms_db,
                    peak_db: point.peak_db,
                    fd_score: point.fd_score,
                },
            });
        }
        combined.sort_by_key(|row| row.index);
        let drop = combined.len().saturating_sub(capacity);
        ring.clear();
        ring.extend(combined.into_iter().skip(drop));
    }
}

/// Columns retained per channel in [`NetworkWaveforms`]'s ring before
/// `Event::ReplayConfig` ever lands (TODO M4.12, spec/03 §3.2 "Waveform
/// streaming") — 60 s at the decimator's 60 col/s
/// (`mictrace_engine::decimate::WAVEFORM_COLUMNS_PER_SEC`), matching the
/// server-mode card's own window (`crate::engine_thread::
/// CARD_WAVEFORM_SECS`). TODO M4.14 grows this ring to the server's actual
/// replay window once `Event::ReplayConfig` arrives
/// ([`NetworkWaveforms::resize`]) — `mictrace-desktop`'s client-mode card
/// render slices the newest `CARD_WAVEFORM_COLUMNS` back out of that larger
/// window before painting, the same way the server-mode card already slices
/// its own full-window `LatestWaveforms` snapshot (spec/05 §5.2's
/// "client-mode card parity"), so this constant now only describes the
/// *pre-`ReplayConfig`* fallback size, not the card's display width.
pub const WAVEFORM_RING_LEN: usize = 3600;

/// One channel's received waveform window: a fixed ring addressed by the
/// decimator's absolute column index (`slot = index % len`), the exact
/// shape `engine_thread::LatestWaveforms`'s own `WaveformSlot` uses
/// server-side — appends are pure overwrites, eviction of the oldest
/// column is implicit, and reading it back is O(1) per column rather than
/// a `VecDeque`'s O(n) shift. Unwritten slots read `{0.0, 0.0}` (the same
/// silent-baseline convention every ring in this codebase uses).
struct WaveformRing {
    columns: Vec<WaveformColumn>,
    /// One past the newest received column's absolute index.
    end: u64,
    /// Parallel to `columns` (same length, same `index % len` slot
    /// addressing): `true` for a slot a live `WaveformBatch` has actually
    /// written a real column into, `false` for a slot that's either never
    /// been touched or was gap-filled with invented silence (`push`'s own
    /// "a gap must read as silence" doc comment). This is deliberately
    /// **not** derivable from `end` alone: `end` also advances across
    /// gap-filled indices (a lost datagram, or — for the very first push on
    /// a fresh ring, whose `end` starts at 0 — the entire span from 0 up to
    /// wherever real time happens to be when this connection's first
    /// datagram lands), so "`index < end`" can be true for thousands of
    /// indices no live datagram ever actually carried data for.
    /// [`merge_backfill`](NetworkWaveforms::merge_backfill) needs exactly
    /// this per-slot liveness bit — not `end` — to know which indices are
    /// still free to fill with real history, mirroring
    /// `NetworkTimeline::merge_backfill`'s exact per-index collision check
    /// (there, "is this index in the ring at all" is precise for the same
    /// reason: a `VecDeque` only ever holds rows something genuinely pushed
    /// — no silence entries exist to falsely collide with).
    live: Vec<bool>,
}

impl WaveformRing {
    fn new(len: usize) -> Self {
        let len = len.max(1);
        Self {
            columns: vec![WaveformColumn { min: 0.0, max: 0.0 }; len],
            end: 0,
            live: vec![false; len],
        }
    }
}

/// [`NetworkWaveforms`]'s inner state: the per-channel rings plus the
/// currently configured per-channel column capacity — every channel shares
/// the one server-wide replay window (spec/03 §3.2, TODO M4.14), same shape
/// as [`TimelineInner`].
struct WaveformsInner {
    map: HashMap<u16, WaveformRing>,
    columns: usize,
}

impl Default for WaveformsInner {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            columns: WAVEFORM_RING_LEN,
        }
    }
}

/// Received per-channel waveform history (TODO M4.12) — client-side mirror
/// of `engine_thread::LatestWaveforms`'s shape, **deliberately not** a
/// compacting `VecDeque` like [`NetworkTimeline`]'s ring: TODO M4.11's own
/// root-cause writeup is exactly this mistake one level up (a compacting
/// deque stretched across a fixed pixel width silently time-zooms a young
/// or lossy window instead of showing a flat gap) — `spec/05 §5.2`'s
/// "client-mode card parity" rule and this module's own doc comment call
/// this out explicitly so waveform streaming doesn't repeat it. Keyed by a
/// `HashMap` rather than a pre-sized `Vec` for the same "this client
/// doesn't know the channel count up front" reason [`NetworkTimeline`]'s
/// doc comment gives; each channel's own ring is still the fixed,
/// index-addressed shape [`snapshot_channel`](Self::snapshot_channel)'s
/// contract depends on. Cheap to clone (`Arc` inside).
#[derive(Clone, Default)]
pub struct NetworkWaveforms(Arc<Mutex<WaveformsInner>>);

impl NetworkWaveforms {
    /// Decodes and stores one `WaveformBatch`'s columns (dequantized —
    /// spec/03 §3.2's `q / 127.0`) into each channel's ring at their
    /// absolute indices `batch.first_column..batch.first_column +
    /// batch.cols`. A payload whose `data` is shorter than `channels *
    /// cols * 2` (malformed/truncated) stops at the last channel it can
    /// fully read rather than panicking on an out-of-bounds slice — datagram
    /// payloads are never trusted to be well-formed (spec/03 §3.2's
    /// loss-tolerant, best-effort framing).
    ///
    /// `pub` — unlike `NetworkMeters::publish`/`NetworkTimeline::push`
    /// (private; every other crate builds test input via their public
    /// `TimelineRow`/`MetersSnapshot` fields instead), this one has no such
    /// escape hatch for `mictrace-desktop`'s TODO M4.12 view-model test
    /// (`viewmodel::network_waveforms_snapshot_feeds_card_waveform_
    /// amplitudes_with_the_same_shape_a_server_side_snapshot_does`), which
    /// needs a genuinely populated `NetworkWaveforms` to prove the real
    /// ring — not a hand-built stand-in — renders identically to server
    /// mode. In production only `net::client_audio::handle_datagram` calls
    /// this.
    pub fn push(&self, batch: &WaveformBatch) {
        let cols = batch.cols as usize;
        if cols == 0 {
            return;
        }
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let ring_columns = inner.columns;
        for channel in 0..batch.channels {
            let base = (channel as usize) * cols * 2;
            let Some(pairs) = batch.data.get(base..base + cols * 2) else {
                break;
            };
            let ring = inner
                .map
                .entry(channel)
                .or_insert_with(|| WaveformRing::new(ring_columns));
            let len = ring.columns.len() as u64;
            // A gap between the ring's current end and this batch's first
            // column (a lost datagram, or the server's catch-up jump in
            // `net::broadcast` — this module's own doc comment) must read as
            // silence, not whatever this ring's wrapped-around slots still
            // hold from exactly one window ago (spec/03 §3.2: "a lost
            // datagram ... reads as silence {0, 0}"; spec/05 §5.2's same
            // rule for the client-mode card). Only the newest `len` skipped
            // indices can still be visible in the window at all, so a gap
            // spanning the whole ring or more just clears it outright rather
            // than looping `len` times to the same effect. Gap-filled slots
            // are explicitly marked *not* live (`WaveformRing::live`'s own
            // doc comment) -- this silence was never claimed by a real
            // datagram, so `merge_backfill` must still be free to overwrite
            // it with genuine history later.
            if batch.first_column > ring.end {
                let gap = batch.first_column - ring.end;
                let silence = WaveformColumn { min: 0.0, max: 0.0 };
                if gap >= len {
                    ring.columns.fill(silence);
                    ring.live.fill(false);
                } else {
                    for idx in ring.end..batch.first_column {
                        let slot = (idx % len) as usize;
                        ring.columns[slot] = silence;
                        ring.live[slot] = false;
                    }
                }
            }
            for k in 0..cols {
                let index = batch.first_column + k as u64;
                let column = WaveformColumn {
                    min: dequantize_waveform_sample(pairs[k * 2]),
                    max: dequantize_waveform_sample(pairs[k * 2 + 1]),
                };
                let slot = (index % len) as usize;
                ring.columns[slot] = column;
                ring.live[slot] = true;
            }
            ring.end = ring.end.max(batch.first_column + cols as u64);
        }
    }

    /// Snapshot for the UI's view-model layer, following
    /// `engine_thread::LatestWaveforms::snapshot_channel`'s exact contract:
    /// copies channel `channel`'s full [`WAVEFORM_RING_LEN`]-column window
    /// into `out` (cleared first), oldest column first — right edge = now.
    /// Columns never received (a young connection, a lost datagram, or a
    /// channel this connection has never seen a `WaveformBatch` for at all)
    /// read as `{0.0, 0.0}`. Returns one past the newest received column's
    /// absolute index; an unknown channel leaves `out` empty and returns 0
    /// — same as the server-side method, so `card_waveform_amplitudes`
    /// renders identically fed from either (spec/05 §5.2's "client-mode
    /// card parity").
    pub fn snapshot_channel(&self, channel: u16, out: &mut Vec<WaveformColumn>) -> u64 {
        out.clear();
        let inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(ring) = inner.map.get(&channel) else {
            return 0;
        };
        let len = ring.columns.len() as u64;
        for j in 0..len {
            out.push(ring.columns[((ring.end + j) % len) as usize]);
        }
        ring.end
    }

    /// Drops every channel's received ring (TODO M4.8/M4.12's epoch reset —
    /// see [`NetworkMeters::reset`]'s doc comment for the shared rationale).
    /// A client reconnecting afterward starts every channel's half-waveform
    /// flat and re-fills in real time from the fresh connection's own
    /// `WaveformBatch` datagrams, matching spec/03 §3.2's own "no backfill"
    /// design. Capacity is left as-is — [`resize`](Self::resize) (a fresh
    /// `Event::ReplayConfig`, sent right after the `Welcome` that also
    /// triggers this reset) sets it back explicitly.
    pub fn reset(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).map.clear();
    }

    /// Sets every channel's retained-columns capacity to `columns` and
    /// drops whatever was already buffered (spec/03 §3.2, TODO M4.14:
    /// `Event::ReplayConfig`'s `window_secs * WAVEFORM_COLUMNS_PER_SEC`,
    /// called right after the epoch-reset [`reset`](Self::reset) that
    /// already cleared every ring, so there is nothing to preserve) —
    /// clearing rather than resizing each existing ring in place keeps this
    /// simple and correct: the fresh connection's own `WaveformBatch`
    /// datagrams re-fill the new capacity in real time, same as a reconnect
    /// already does (this struct's own "no backfill" design note).
    /// `columns.max(1)` guards the same degenerate-zero case
    /// [`WaveformRing::new`] itself already guards.
    pub fn resize(&self, columns: usize) {
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        inner.columns = columns.max(1);
        inner.map.clear();
    }

    /// Merges one channel's `HistoryBackfill` waveform columns (spec/03
    /// §3.2, TODO M4.15) — the wire's flat quantized `(min, max)` i8 pair
    /// layout (`ChannelHistory::waveform`, `columns.len() / 2` actual
    /// columns), dequantized and written starting at absolute index
    /// `first_column`, the same indexing [`push`](Self::push) uses for a
    /// live `WaveformBatch`. An index whose slot [`WaveformRing::live`]
    /// marks `true` — a live `WaveformBatch` has genuinely written a real
    /// column there, as opposed to `push`'s own gap-fill invented silence —
    /// is left untouched: spec/03's "datagram columns win on index
    /// collision, they're newer or equal, and loss-tolerant freshness beats
    /// a one-shot snapshot." Deliberately **not** gated on `ring.end`
    /// (unlike this method's own pre-fix version): `end` also advances
    /// across gap-filled indices, so "index `<` end" is true for spans of
    /// indices no live datagram ever actually carried data for — gating on
    /// that would treat invented silence as a "collision" and let it
    /// permanently blot out real backfilled history underneath it. This
    /// mirrors `NetworkTimeline::merge_backfill`'s own per-index collision
    /// check (there, "is this index in the ring at all" is precise for the
    /// same reason: nothing but a genuine push ever puts a row in that
    /// `VecDeque`, so there's no silence to falsely collide with).
    pub fn merge_backfill(&self, channel: ChannelId, first_column: u64, columns: &[i8]) {
        let pairs = columns.len() / 2;
        if pairs == 0 {
            return;
        }
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let ring_columns = inner.columns;
        let ring = inner
            .map
            .entry(channel)
            .or_insert_with(|| WaveformRing::new(ring_columns));
        let len = ring.columns.len() as u64;
        for k in 0..pairs {
            let index = first_column + k as u64;
            let slot = (index % len) as usize;
            if ring.live[slot] {
                continue;
            }
            let column = WaveformColumn {
                min: dequantize_waveform_sample(columns[k * 2]),
                max: dequantize_waveform_sample(columns[k * 2 + 1]),
            };
            ring.columns[slot] = column;
        }
        ring.end = ring.end.max(first_column + pairs as u64);
    }
}

/// One completed `ReplayAudio` uni-stream reply (spec/03 §3.2, TODO
/// M4.15) — a `Command::RequestReplay`'s clamped-truth header plus the raw
/// i16 mono PCM that followed it, exactly as received (this is the replay
/// ring's own native lossless format, unlike the Opus listen path — the
/// header's own doc comment). `mictrace-desktop`'s client-mode Timeline
/// Window Export flow is the eventual consumer, via
/// [`ReplayExports::take`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayAudioResult {
    pub channel: ChannelId,
    pub start: u64,
    pub sample_rate: u32,
    pub samples: Vec<i16>,
}

/// Per-channel pending-request table for `ReplayAudio` uni-stream replies
/// (spec/03 §3.2, TODO M4.15) — latest-wins per channel, matching the
/// server's own "one in-flight request per channel per client, newer
/// supersedes" rule (`net::registry::ClientRegistry::supersede_replay_task`):
/// a second `Command::RequestReplay` for a channel whose first reply hasn't
/// arrived yet simply overwrites whatever slot this table holds for that
/// channel once *either* reply lands, so only the newest request's result
/// is ever there to [`take`](Self::take). Cheap to clone (`Arc` inside).
#[derive(Clone, Default)]
pub struct ReplayExports(Arc<Mutex<HashMap<ChannelId, ReplayAudioResult>>>);

impl ReplayExports {
    fn store(&self, result: ReplayAudioResult) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(result.channel, result);
    }

    /// Removes and returns `channel`'s completed replay export, if one has
    /// arrived — `mictrace-desktop`'s Export flow polls this once per frame
    /// per pending request (non-blocking UI, same "poll a shared handle
    /// every frame" convention every other async client-mode state in this
    /// codebase uses); `None` means "still waiting" (or nothing was ever
    /// requested for that channel). Removing on read means a result is
    /// delivered to its poller exactly once, never re-delivered stale on a
    /// later frame.
    pub fn take(&self, channel: ChannelId) -> Option<ReplayAudioResult> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&channel)
    }

    /// Drops every pending/completed result (TODO M4.8's epoch reset, same
    /// rationale as `NetworkMeters::reset`'s doc comment) — a reconnect's
    /// fresh connection has no relationship to whatever a previous attempt
    /// might have had in flight.
    pub fn reset(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

/// Ceiling on one `ActorPhoto` uni stream's payload. The server downscales
/// headshots to card size before sending (typically well under 200 KiB), so
/// this only exists to refuse a corrupt or hostile stream without
/// allocating up to [`MAX_UNI_PAYLOAD_BYTES`].
pub const MAX_ACTOR_PHOTO_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Default)]
struct ActorPhotosInner {
    ready: HashMap<u64, Arc<Vec<u8>>>,
    pending: HashSet<u64>,
}

/// Client-side store for server-sent actor headshots (spec/03 §3.2 "Actor
/// photo transfer"), keyed by `ActorProfileEntry::photo_id`. Holds the
/// encoded (JPEG/PNG) bytes exactly as received; decoding into a texture is
/// the UI's job. Cheap to clone (`Arc` inside).
///
/// Unlike [`ReplayExports`], completed photos survive a reconnect: the id
/// is a version key, so a reconnect to the same show finds them still valid
/// and skips the re-download, while a different show simply never asks for
/// the old ids. Only the *pending* set is cleared on reconnect
/// ([`reset_pending`](Self::reset_pending)) — a request that was in flight
/// on the dead connection will never be answered.
#[derive(Clone, Default)]
pub struct ActorPhotos(Arc<Mutex<ActorPhotosInner>>);

impl ActorPhotos {
    fn store(&self, photo_id: u64, bytes: Vec<u8>) {
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        inner.pending.remove(&photo_id);
        inner.ready.insert(photo_id, Arc::new(bytes));
    }

    /// The photo's encoded bytes, if they've arrived.
    pub fn get(&self, photo_id: u64) -> Option<Arc<Vec<u8>>> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ready
            .get(&photo_id)
            .cloned()
    }

    /// Records that `photo_id` is wanted. `true` means it is neither
    /// downloaded nor already requested, so the caller should now send
    /// `Command::RequestActorPhoto` — exactly once per id per connection.
    pub fn mark_requested(&self, photo_id: u64) -> bool {
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if inner.ready.contains_key(&photo_id) {
            return false;
        }
        inner.pending.insert(photo_id)
    }

    /// Forgets in-flight requests (see the type's doc comment). Downloaded
    /// photos are kept.
    pub fn reset_pending(&self) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .clear();
    }
}

/// Whether an `ActorPhoto` payload may be stored: exactly the promised
/// length (a short read means a truncated image), non-empty, and within
/// [`MAX_ACTOR_PHOTO_BYTES`].
fn actor_photo_payload_ok(promised_len: u64, payload: &[u8]) -> bool {
    promised_len > 0
        && promised_len <= MAX_ACTOR_PHOTO_BYTES
        && payload.len() as u64 == promised_len
}

/// Builds a fresh [`AudioOut`] + [`AudioStats`] + [`NetworkMeters`] +
/// [`NetworkTimeline`] + [`NetworkWaveforms`] + [`ReplayExports`] +
/// [`ActorPhotos`] set for a
/// new connection — `net::client_session::run` calls this once, right
/// before spawning [`run`], and keeps one side of each on
/// [`crate::net::client_session::ClientSession`] for the UI to poll.
pub fn new_handles() -> (
    AudioOut,
    AudioStats,
    NetworkMeters,
    NetworkTimeline,
    NetworkWaveforms,
    ReplayExports,
    ActorPhotos,
) {
    (
        AudioOut::new(),
        AudioStats::default(),
        NetworkMeters::default(),
        NetworkTimeline::default(),
        NetworkWaveforms::default(),
        ReplayExports::default(),
        ActorPhotos::default(),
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
    waveform_last_seq: Option<u32>,
}

/// Runs until `connection` closes. See this module's doc comment for the
/// full receive → jitter → decode → output pipeline (and the meters/
/// timeline/waveform side paths).
pub async fn run(
    connection: quinn::Connection,
    out: AudioOut,
    stats: AudioStats,
    meters: NetworkMeters,
    timeline: NetworkTimeline,
    waveforms: NetworkWaveforms,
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
                        handle_datagram(&bytes, &mut jitter, &meters, &timeline, &waveforms, &mut datagram_state);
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
/// `TIMELINE`/`WAVEFORM` (TODO M4.7 / M4.12) each check their own per-kind
/// stale/duplicate sequence first (spec/03 §3.2: "receivers drop stale
/// packets rather than reorder") before decoding the **bare** batch payload
/// (no `Event` wrapper — `net::broadcast`'s doc comment) into
/// `meters`/`timeline`/`waveforms`. Anything else — a malformed datagram,
/// or a `kind` this build doesn't recognize at all — is logged and
/// dropped, never a reason to tear down the connection (spec/03 §3.2's
/// datagrams are inherently loss-tolerant).
fn handle_datagram(
    bytes: &[u8],
    jitter: &mut JitterBuffer,
    meters: &NetworkMeters,
    timeline: &NetworkTimeline,
    waveforms: &NetworkWaveforms,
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
        Ok((header, payload)) if header.kind == datagram_kind::WAVEFORM => {
            if state
                .waveform_last_seq
                .is_some_and(|last| header.is_stale(last))
            {
                return;
            }
            state.waveform_last_seq = Some(header.seq);
            match WaveformBatch::decode(payload) {
                Ok(batch) => waveforms.push(&batch),
                Err(err) => {
                    tracing::debug!(error = %err, "malformed WaveformBatch payload; dropping");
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

/// Read buffer size for pulling bytes off a fresh uni stream while hunting
/// for its length-prefixed [`UniStreamHeader`] — same size as `net::
/// connection::READ_BUF_SIZE`/`net::client_session`'s own control-stream
/// read buffer, for the same reason (generous relative to one header,
/// small relative to per-stream memory).
const UNI_HEADER_READ_BUF_SIZE: usize = 8 * 1024;

/// Ceiling on one uni stream's raw payload, read via `RecvStream::
/// read_to_end` once the header's been decoded — generous over the spec's
/// worst-case `ReplayAudio` export (a full 300 s window at 48 kHz i16 mono,
/// ~27.5 MiB) and `HistoryBackfill` body (~4.6 MB at the 128-channel
/// ceiling), while still rejecting a corrupt/hostile stream well short of
/// an unbounded allocation attempt — the uni-stream analog of
/// `mictrace_proto::framing::MAX_FRAME_LEN`'s control-frame cap.
const MAX_UNI_PAYLOAD_BYTES: usize = 40 * 1024 * 1024;

/// One `accept_uni` loop per connection (spec/03 §3.2, TODO M4.15 — the
/// first uni streams in the protocol), running alongside [`run`]'s existing
/// datagram loop rather than folded into it: `accept_uni`/`read_datagram`
/// are unrelated QUIC receive primitives on the same `Connection`, and a
/// uni stream (a bulk, reliable transfer that can take a while to fully
/// arrive) must never stall the 20 ms-paced audio/meters/timeline datagram
/// loop, or vice versa. Each accepted stream is handled on its own spawned
/// task (rather than sequentially in this loop) so one slow/large transfer
/// (e.g. a full `ReplayAudio` export) can't delay accepting whatever uni
/// stream the server opens next (e.g. a supersede for a different channel,
/// or a late `HistoryBackfill`). Ends once `accept_uni` itself errors — the
/// connection closing, same "no further recovery on this connection"
/// convention [`run`]'s own datagram-read-error arm uses.
pub(crate) async fn run_uni(
    connection: quinn::Connection,
    network_waveforms: NetworkWaveforms,
    network_timeline: NetworkTimeline,
    replay_exports: ReplayExports,
    actor_photos: ActorPhotos,
) {
    loop {
        let recv = match connection.accept_uni().await {
            Ok(recv) => recv,
            Err(err) => {
                tracing::debug!(error = %err, "uni-stream accept ended; stopping this connection's uni-stream loop");
                return;
            }
        };
        let network_waveforms = network_waveforms.clone();
        let network_timeline = network_timeline.clone();
        let replay_exports = replay_exports.clone();
        let actor_photos = actor_photos.clone();
        tokio::spawn(async move {
            handle_uni_stream(
                recv,
                &network_waveforms,
                &network_timeline,
                &replay_exports,
                &actor_photos,
            )
            .await;
        });
    }
}

/// Reads one uni stream to completion: its length-prefixed
/// [`UniStreamHeader`] (the same 4-byte-LE-`u32`-prefix framing a
/// control-stream frame uses — `mictrace_proto::framing`'s module doc
/// comment), then the raw payload that header describes, running to the
/// stream's own EOF. Routes by header kind (`ReplayAudio` ->
/// `replay_exports`; `HistoryBackfill` -> merged into
/// `network_waveforms`/`network_timeline`); an unrecognized kind (`#[non_
/// exhaustive]`, forward-compat) is drained (the read below already
/// consumed it) and dropped, the same "decodes fine, nothing to apply yet"
/// philosophy `StateDelta::Unknown` established control-stream-side. Every
/// failure (a stream that closes before a complete header arrives, a
/// header that doesn't decode, an oversized length prefix) is logged and
/// this task just ends — scoped to this one stream, never the connection.
async fn handle_uni_stream(
    mut recv: quinn::RecvStream,
    network_waveforms: &NetworkWaveforms,
    network_timeline: &NetworkTimeline,
    replay_exports: &ReplayExports,
    actor_photos: &ActorPhotos,
) {
    let mut decoder = FrameDecoder::new();
    let header = loop {
        match decoder.next_frame() {
            Ok(Some(frame)) => match UniStreamHeader::decode(&frame) {
                Ok(header) => break header,
                Err(err) => {
                    tracing::debug!(error = %err, "malformed uni-stream header; dropping stream");
                    return;
                }
            },
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(error = %err, "uni-stream header length prefix rejected; dropping stream");
                return;
            }
        }
        let mut buf = [0u8; UNI_HEADER_READ_BUF_SIZE];
        match recv.read(&mut buf).await {
            Ok(Some(n)) => decoder.push(&buf[..n]),
            Ok(None) => {
                tracing::debug!("uni stream closed before a complete header arrived; dropping");
                return;
            }
            Err(err) => {
                tracing::debug!(error = %err, "uni-stream read error while awaiting the header; dropping");
                return;
            }
        }
    };

    // Whatever's already buffered past the header frame is the *start* of
    // the raw payload (`FrameDecoder::take_remaining`'s own doc comment) --
    // must be prepended, not discarded, or the payload would be silently
    // truncated by however many bytes happened to land in the same read as
    // the header's tail.
    let mut payload = decoder.take_remaining();
    let remaining_budget = MAX_UNI_PAYLOAD_BYTES.saturating_sub(payload.len());
    match recv.read_to_end(remaining_budget).await {
        Ok(rest) => payload.extend_from_slice(&rest),
        Err(err) => {
            // `read_to_end` returning `Err` (a stream reset — e.g.
            // `net::registry::ClientRegistry::supersede_replay_task`
            // canceling a superseded `ReplayAudio` stream — or an
            // over-length payload) discards *everything* accumulated for
            // this stream, not just what's left to read: quinn's own
            // `read_to_end` doc comment. There is nothing left to route or
            // store here — falling through with whatever's in `payload` so
            // far would store a bogus near-empty (or, for `HistoryBackfill`,
            // a truncated/malformed) result under this stream's header,
            // which for `ReplayAudio` can silently overwrite (or later be
            // taken as) a *newer*, superseding request's reply. A stream
            // that finishes normally but short (a clean `FIN`, e.g. the
            // server's own mid-export ring age-out) is a different, still
            // legitimate case and never reaches this arm.
            tracing::debug!(error = %err, "uni-stream payload read error; discarding this stream, not storing a partial result");
            return;
        }
    }

    match header {
        UniStreamHeader::ReplayAudio {
            channel,
            start,
            samples,
            sample_rate,
        } => {
            let expected_bytes = (samples as usize).saturating_mul(2);
            if payload.len() < expected_bytes {
                tracing::debug!(
                    channel,
                    expected_bytes,
                    got = payload.len(),
                    "ReplayAudio payload shorter than its header promised; using what arrived"
                );
            }
            let pcm: Vec<i16> = payload
                .chunks_exact(2)
                .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
                .collect();
            replay_exports.store(ReplayAudioResult {
                channel,
                start,
                sample_rate,
                samples: pcm,
            });
        }
        UniStreamHeader::HistoryBackfill { .. } => match HistoryBackfillBody::decode(&payload) {
            Ok(body) => {
                for channel in body.channels {
                    network_waveforms.merge_backfill(
                        channel.channel,
                        channel.waveform_first_column,
                        &channel.waveform,
                    );
                    network_timeline.merge_backfill(
                        channel.channel,
                        channel.timeline_first_index,
                        &channel.timeline,
                    );
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "malformed HistoryBackfillBody payload; dropping");
            }
        },
        UniStreamHeader::ActorPhoto { photo_id, len } => {
            if actor_photo_payload_ok(len, &payload) {
                actor_photos.store(photo_id, payload);
            } else {
                tracing::debug!(
                    photo_id,
                    promised = len,
                    got = payload.len(),
                    "ActorPhoto payload doesn't match its header (or is oversized); dropping"
                );
            }
        }
        _ => {
            tracing::debug!("unrecognized uni-stream header kind; dropping");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_proto::{encode_datagram, DatagramHeader, MeterFrame};

    #[test]
    fn mix_chime_sums_onto_audio_and_extends_past_underrun() {
        let out = AudioOut::new();
        out.queue_chime(&[1.0, 1.0, 1.0]);
        let mut mono = [0.5, 9.0, 9.0, 9.0];
        let valid = out.mix_chime(&mut mono, 1);
        assert_eq!(valid, 3);
        assert_eq!(&mono[..3], &[1.5, 1.0, 1.0]);
        assert_eq!(out.mix_chime(&mut mono, 0), 0); // queue drained
    }

    /// A `kind` byte none of `AUDIO`/`METERS`/`TIMELINE` claim — used to
    /// exercise the still-unrecognized-kind path now that `METERS`/
    /// `TIMELINE` are both handled.
    const UNRECOGNIZED_KIND: u8 = 99;

    fn helpers() -> (
        JitterBuffer,
        NetworkMeters,
        NetworkTimeline,
        NetworkWaveforms,
        DatagramState,
    ) {
        (
            JitterBuffer::new(),
            NetworkMeters::default(),
            NetworkTimeline::default(),
            NetworkWaveforms::default(),
            DatagramState::default(),
        )
    }

    #[test]
    fn new_handles_start_empty() {
        let (out, stats, meters, timeline, waveforms, replay_exports, actor_photos) = new_handles();
        let mut buf = [0.0f32; 8];
        assert_eq!(out.pop_into(&mut buf), 0);
        assert_eq!(stats.snapshot(), JitterStats::default());
        assert_eq!(meters.snapshot(), None);
        let mut rows = Vec::new();
        timeline.snapshot_channel(0, &mut rows);
        assert!(rows.is_empty());
        let mut columns = Vec::new();
        assert_eq!(waveforms.snapshot_channel(0, &mut columns), 0);
        assert!(columns.is_empty());
        assert!(replay_exports.take(0).is_none());
        assert!(actor_photos.get(1).is_none());
    }

    #[test]
    fn handle_datagram_feeds_audio_payloads_into_the_jitter_buffer() {
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let header = DatagramHeader::new(datagram_kind::AUDIO, 0, 0);
        let datagram = encode_datagram(header, b"opus bytes").expect("encode");
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );
        assert_eq!(jitter.buffered_len(), 1);
        assert!(
            !state.logged_unknown_kind,
            "a recognized kind must not set the unknown-kind flag"
        );
    }

    #[test]
    fn handle_datagram_drops_and_logs_once_for_an_unrecognized_kind() {
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let header = DatagramHeader::new(UNRECOGNIZED_KIND, 0, 0);
        let datagram = encode_datagram(header, b"mystery bytes").expect("encode");
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );
        assert_eq!(
            jitter.buffered_len(),
            0,
            "an unrecognized kind must not reach the jitter buffer"
        );
        assert!(state.logged_unknown_kind);

        // A second one shouldn't need to be logged again -- caller already
        // tracked it, `handle_datagram` just respects the flag it's given.
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );
        assert!(state.logged_unknown_kind);
    }

    #[test]
    fn handle_datagram_drops_malformed_bytes_without_panicking() {
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        handle_datagram(&[], &mut jitter, &meters, &timeline, &waveforms, &mut state);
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
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let batch = meter_batch();
        let header = DatagramHeader::new(datagram_kind::METERS, 0, 480_000);
        let datagram = encode_datagram(header, &batch.encode().expect("encode batch"))
            .expect("encode datagram");
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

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
        handle_datagram(
            &datagram2,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );
        let snapshot2 = meters.snapshot().expect("a batch was published");
        assert_eq!(snapshot2.clock, 480_960);
        assert_eq!(snapshot2.batch, second);
    }

    #[test]
    fn handle_datagram_drops_a_stale_or_duplicate_meters_datagram() {
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let batch = meter_batch();
        let fresh = DatagramHeader::new(datagram_kind::METERS, 10, 1_000);
        let datagram = encode_datagram(fresh, &batch.encode().unwrap()).unwrap();
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );
        assert_eq!(meters.snapshot().unwrap().clock, 1_000);

        // A duplicate of the same sequence, and an older one, must both be
        // dropped without disturbing the stored snapshot.
        let duplicate = DatagramHeader::new(datagram_kind::METERS, 10, 2_000);
        let stale = DatagramHeader::new(datagram_kind::METERS, 5, 3_000);
        for header in [duplicate, stale] {
            let datagram = encode_datagram(header, &batch.encode().unwrap()).unwrap();
            handle_datagram(
                &datagram,
                &mut jitter,
                &meters,
                &timeline,
                &waveforms,
                &mut state,
            );
        }
        assert_eq!(
            meters.snapshot().unwrap().clock,
            1_000,
            "stale/duplicate METERS datagrams must not overwrite the latest-wins snapshot"
        );

        // A genuinely newer sequence still gets through.
        let newer = DatagramHeader::new(datagram_kind::METERS, 11, 4_000);
        let datagram = encode_datagram(newer, &batch.encode().unwrap()).unwrap();
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );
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
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let batch = TimelineBatch::new(5, vec![timeline_point(1, 10.0), timeline_point(2, 20.0)]);
        let header = DatagramHeader::new(datagram_kind::TIMELINE, 0, 240_000);
        let datagram = encode_datagram(header, &batch.encode().unwrap()).unwrap();
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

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
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let first = TimelineBatch::new(1, vec![timeline_point(0, 1.0)]);
        let header = DatagramHeader::new(datagram_kind::TIMELINE, 3, 1_000);
        let datagram = encode_datagram(header, &first.encode().unwrap()).unwrap();
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

        let stale = DatagramHeader::new(datagram_kind::TIMELINE, 2, 500);
        let datagram = encode_datagram(stale, &first.encode().unwrap()).unwrap();
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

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

    /// spec/03 §3.2, TODO M4.14: `Event::ReplayConfig`'s ring-resize path —
    /// a smaller capacity is respected by subsequent pushes (bounded to the
    /// new size, not the old default) and existing content is dropped.
    #[test]
    fn network_timeline_resize_clears_and_rebounds_the_ring() {
        let timeline = NetworkTimeline::default();
        timeline.push(0, &TimelineBatch::new(0, vec![timeline_point(1, 5.0)]));
        timeline.resize(3);
        let mut rows = Vec::new();
        timeline.snapshot_channel(1, &mut rows);
        assert!(rows.is_empty(), "resize must drop existing content");

        for i in 0..10u64 {
            timeline.push(i, &TimelineBatch::new(i, vec![timeline_point(1, i as f32)]));
        }
        timeline.snapshot_channel(1, &mut rows);
        assert_eq!(rows.len(), 3, "ring must respect the new, smaller capacity");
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

    /// The value stored/read back through [`NetworkWaveforms`] round-trips
    /// through `quantize_waveform_sample`/`dequantize_waveform_sample`
    /// (spec/03 §3.2), so a test's *expected* column must go through the
    /// same lossy round trip rather than comparing against the untouched
    /// `f32` input -- exactly what this helper does.
    fn waveform_column(min: f32, max: f32) -> WaveformColumn {
        WaveformColumn {
            min: mictrace_proto::dequantize_waveform_sample(
                mictrace_proto::quantize_waveform_sample(min),
            ),
            max: mictrace_proto::dequantize_waveform_sample(
                mictrace_proto::quantize_waveform_sample(max),
            ),
        }
    }

    fn quantized_pair(min: f32, max: f32) -> [i8; 2] {
        [
            mictrace_proto::quantize_waveform_sample(min),
            mictrace_proto::quantize_waveform_sample(max),
        ]
    }

    #[test]
    fn network_waveforms_push_dequantizes_and_places_columns_channel_major() {
        let waveforms = NetworkWaveforms::default();
        // 2 channels, 2 columns each, channel-major.
        let mut data = Vec::new();
        data.extend(quantized_pair(-1.0, 1.0)); // channel 0, col 0
        data.extend(quantized_pair(-0.5, 0.5)); // channel 0, col 1
        data.extend(quantized_pair(0.0, 0.0)); // channel 1, col 0
        data.extend(quantized_pair(-0.25, 0.25)); // channel 1, col 1
        let batch = WaveformBatch::new(10, 2, 2, data);
        waveforms.push(&batch);

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 12);
        assert_eq!(out.len(), WAVEFORM_RING_LEN);
        assert_eq!(out[WAVEFORM_RING_LEN - 2], waveform_column(-1.0, 1.0));
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(-0.5, 0.5));

        waveforms.snapshot_channel(1, &mut out);
        assert_eq!(out[WAVEFORM_RING_LEN - 2], waveform_column(0.0, 0.0));
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(-0.25, 0.25));

        // A channel never mentioned in any batch reads empty.
        assert_eq!(waveforms.snapshot_channel(2, &mut out), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn network_waveforms_snapshot_pads_the_unfilled_left_edge_with_silence() {
        let waveforms = NetworkWaveforms::default();
        let mut data = Vec::new();
        data.extend(quantized_pair(-0.3, 0.1));
        data.extend(quantized_pair(-0.1, 0.7));
        waveforms.push(&WaveformBatch::new(0, 1, 2, data));

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 2);
        assert_eq!(out.len(), WAVEFORM_RING_LEN);
        assert_eq!(out[WAVEFORM_RING_LEN - 2], waveform_column(-0.3, 0.1));
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(-0.1, 0.7));
        assert!(out[..WAVEFORM_RING_LEN - 2]
            .iter()
            .all(|c| *c == waveform_column(0.0, 0.0)));
    }

    #[test]
    fn network_waveforms_ring_wraps_and_keeps_only_the_newest_columns() {
        let waveforms = NetworkWaveforms::default();
        let total = WAVEFORM_RING_LEN as u64 + 5;
        for i in 0..total {
            let data = quantized_pair(-1.0, 1.0).to_vec();
            waveforms.push(&WaveformBatch::new(i, 1, 1, data));
        }
        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, total);
        assert_eq!(out.len(), WAVEFORM_RING_LEN);
    }

    #[test]
    fn network_waveforms_push_reads_a_post_wrap_gap_as_silence_not_a_stale_echo() {
        // Fill the ring exactly once around so `ring.end` sits right at the
        // wrap boundary with every slot holding real (non-silent) data --
        // the scenario this fix targets: without it, a later gap would land
        // on slots still holding this same data from exactly one window ago
        // (spec/03 §3.2's "a lost datagram ... reads as silence {0, 0}").
        let waveforms = NetworkWaveforms::default();
        for i in 0..WAVEFORM_RING_LEN as u64 {
            waveforms.push(&WaveformBatch::new(
                i,
                1,
                1,
                quantized_pair(-1.0, 1.0).to_vec(),
            ));
        }

        // A batch arrives after a 10-column gap (a lost datagram, or the
        // server's catch-up jump in `net::broadcast`) -- exactly the slots
        // that gap skips (absolute indices `ring.end..first_column`, which
        // wrap to slots 0..10, the very slots that just held real data) must
        // read back as silence, not that stale echo.
        let gap = 10u64;
        let first_column = WAVEFORM_RING_LEN as u64 + gap;
        waveforms.push(&WaveformBatch::new(
            first_column,
            1,
            1,
            quantized_pair(0.4, 0.4).to_vec(),
        ));

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, first_column + 1);
        assert_eq!(out.len(), WAVEFORM_RING_LEN);

        // Absolute indices [ring_end_before_gap, first_column) == [3600,
        // 3610) are the gap; their offset into the oldest-first `out` is
        // `index - (end - len)`.
        let window_start = end - WAVEFORM_RING_LEN as u64;
        for index in (WAVEFORM_RING_LEN as u64)..first_column {
            let offset = (index - window_start) as usize;
            assert_eq!(
                out[offset],
                waveform_column(0.0, 0.0),
                "gap column at absolute index {index} must read as silence, not a stale echo"
            );
        }

        // The freshly-written column at the tail must still read as the new
        // data, not silence.
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(0.4, 0.4));
    }

    #[test]
    fn network_waveforms_reset_clears_every_channels_ring() {
        let waveforms = NetworkWaveforms::default();
        waveforms.push(&WaveformBatch::new(
            0,
            1,
            1,
            quantized_pair(-1.0, 1.0).to_vec(),
        ));
        waveforms.reset();
        let mut out = Vec::new();
        assert_eq!(waveforms.snapshot_channel(0, &mut out), 0);
        assert!(out.is_empty());
    }

    /// spec/03 §3.2, TODO M4.14: `Event::ReplayConfig`'s ring-resize path —
    /// a channel ring created *after* `resize` picks up the new column
    /// count, and any content buffered before the resize is dropped.
    #[test]
    fn network_waveforms_resize_clears_existing_rings_and_changes_future_ring_size() {
        let waveforms = NetworkWaveforms::default();
        waveforms.push(&WaveformBatch::new(
            0,
            1,
            1,
            quantized_pair(-1.0, 1.0).to_vec(),
        ));
        waveforms.resize(5);
        let mut out = Vec::new();
        assert_eq!(
            waveforms.snapshot_channel(0, &mut out),
            0,
            "resize must drop existing content"
        );
        assert!(out.is_empty());

        waveforms.push(&WaveformBatch::new(
            0,
            1,
            1,
            quantized_pair(-0.5, 0.5).to_vec(),
        ));
        waveforms.snapshot_channel(0, &mut out);
        assert_eq!(out.len(), 5, "new ring must use the resized column count");
    }

    #[test]
    fn network_waveforms_push_ignores_a_channel_whose_data_is_truncated() {
        let waveforms = NetworkWaveforms::default();
        // Claims 2 channels but only carries data for one -- must not panic.
        let batch = WaveformBatch::new(0, 2, 2, quantized_pair(-1.0, 1.0).to_vec());
        waveforms.push(&batch);
        let mut out = Vec::new();
        // Channel 0 never got a full 2-column pair either (data.len() == 2,
        // need 4), so nothing should have been written at all.
        assert_eq!(waveforms.snapshot_channel(0, &mut out), 0);
        assert!(out.is_empty());
    }

    fn waveform_batch(header: DatagramHeader, batch: &WaveformBatch) -> Vec<u8> {
        encode_datagram(header, &batch.encode().expect("encode batch")).expect("encode datagram")
    }

    #[test]
    fn handle_datagram_stores_a_waveform_batch() {
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let batch = WaveformBatch::new(5, 1, 1, quantized_pair(-0.6, 0.6).to_vec());
        let header = DatagramHeader::new(datagram_kind::WAVEFORM, 0, 240_000);
        let datagram = waveform_batch(header, &batch);
        handle_datagram(
            &datagram,
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 6);
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(-0.6, 0.6));
        assert!(!state.logged_unknown_kind);
    }

    #[test]
    fn handle_datagram_drops_a_stale_or_duplicate_waveform_datagram() {
        let (mut jitter, meters, timeline, waveforms, mut state) = helpers();
        let batch = WaveformBatch::new(0, 1, 1, quantized_pair(-1.0, 1.0).to_vec());
        let fresh = DatagramHeader::new(datagram_kind::WAVEFORM, 3, 1_000);
        handle_datagram(
            &waveform_batch(fresh, &batch),
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

        let stale = DatagramHeader::new(datagram_kind::WAVEFORM, 2, 500);
        let stale_batch = WaveformBatch::new(1, 1, 1, quantized_pair(0.9, 0.9).to_vec());
        handle_datagram(
            &waveform_batch(stale, &stale_batch),
            &mut jitter,
            &meters,
            &timeline,
            &waveforms,
            &mut state,
        );

        // The stale datagram's column must not have overwritten anything.
        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 1, "a stale WAVEFORM datagram must not be applied");
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(-1.0, 1.0));
    }

    // --- TODO M4.15: HistoryBackfill merge ----------------------------------

    #[test]
    fn network_waveforms_merge_backfill_writes_columns_into_an_empty_ring() {
        let waveforms = NetworkWaveforms::default();
        let columns: Vec<i8> = quantized_pair(-1.0, 1.0)
            .into_iter()
            .chain(quantized_pair(0.5, 0.5))
            .collect();
        waveforms.merge_backfill(0, 10, &columns);

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 12);
        assert_eq!(out[WAVEFORM_RING_LEN - 2], waveform_column(-1.0, 1.0));
        assert_eq!(out[WAVEFORM_RING_LEN - 1], waveform_column(0.5, 0.5));
    }

    #[test]
    fn network_waveforms_merge_backfill_never_overwrites_an_index_live_data_already_reached() {
        let waveforms = NetworkWaveforms::default();
        // Live datagram writes index 0 first, advancing `ring.end` to 1.
        let live_batch = WaveformBatch::new(0, 1, 1, quantized_pair(0.9, 0.9).to_vec());
        waveforms.push(&live_batch);

        // A backfill for the same index (0) plus one index the ring hasn't
        // reached yet (1) arrives afterward -- index 0 must be left alone
        // (live wins on collision), index 1 must be written.
        let backfill: Vec<i8> = quantized_pair(-1.0, -1.0)
            .into_iter()
            .chain(quantized_pair(0.3, 0.3))
            .collect();
        waveforms.merge_backfill(0, 0, &backfill);

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 2);
        assert_eq!(
            out[WAVEFORM_RING_LEN - 2],
            waveform_column(0.9, 0.9),
            "live datagram's column at an already-reached index must survive the backfill merge"
        );
        assert_eq!(
            out[WAVEFORM_RING_LEN - 1],
            waveform_column(0.3, 0.3),
            "an index the live ring hadn't reached yet must be filled in by the backfill"
        );
    }

    #[test]
    fn network_waveforms_merge_backfill_of_an_empty_column_list_is_a_harmless_no_op() {
        let waveforms = NetworkWaveforms::default();
        waveforms.merge_backfill(0, 0, &[]);
        let mut out = Vec::new();
        assert_eq!(waveforms.snapshot_channel(0, &mut out), 0);
    }

    /// The realistic late-join shape a review panel flagged as broken: the
    /// first live datagram this connection ever sees lands at a large
    /// absolute column index (real time has been running long before this
    /// client connected), so `push`'s gap-fill silences the *entire* span
    /// from a fresh ring's `end` (0) up to that index. A one-shot
    /// `HistoryBackfill` covering that same pre-connect window must still
    /// be able to fill it with real history afterward — gap-filled silence
    /// must never be mistaken for a live "collision" that permanently
    /// blocks the backfill (this method's own doc comment).
    #[test]
    fn network_waveforms_merge_backfill_still_fills_history_below_a_late_joining_live_batchs_first_column(
    ) {
        let waveforms = NetworkWaveforms::default();

        // The first live datagram this connection ever sees starts at a
        // large absolute index -- `push`'s gap-fill silences everything
        // from 0 up to here, none of it genuinely live.
        const LIVE_START: u64 = 500_000;
        let live_batch = WaveformBatch::new(LIVE_START, 1, 1, quantized_pair(0.7, 0.7).to_vec());
        waveforms.push(&live_batch);

        // The backfill covers a window entirely below the live edge --
        // must land intact despite the gap-fill above having already
        // advanced `ring.end` past every one of these indices.
        let backfill_start = LIVE_START - 2;
        let backfill: Vec<i8> = quantized_pair(-0.5, 0.5)
            .into_iter()
            .chain(quantized_pair(-0.2, 0.2))
            .collect();
        waveforms.merge_backfill(0, backfill_start, &backfill);

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, LIVE_START + 1);
        assert_eq!(
            out[WAVEFORM_RING_LEN - 3],
            waveform_column(-0.5, 0.5),
            "backfilled history below the live floor must survive a late-arriving live push's gap-fill"
        );
        assert_eq!(
            out[WAVEFORM_RING_LEN - 2],
            waveform_column(-0.2, 0.2),
            "backfilled history below the live floor must survive a late-arriving live push's gap-fill"
        );
        assert_eq!(
            out[WAVEFORM_RING_LEN - 1],
            waveform_column(0.7, 0.7),
            "the live datagram's own column must still win at its own index"
        );
    }

    #[test]
    fn network_timeline_merge_backfill_inserts_points_into_an_empty_ring() {
        let timeline = NetworkTimeline::default();
        let points = vec![
            TimelineHistoryPoint {
                rms_db: -20.0,
                peak_db: -6.0,
                fd_score: 1.0,
            },
            TimelineHistoryPoint {
                rms_db: -18.0,
                peak_db: -4.0,
                fd_score: 2.0,
            },
        ];
        timeline.merge_backfill(3, 100, &points);

        let mut rows = Vec::new();
        timeline.snapshot_channel(3, &mut rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].index, 100);
        assert_eq!(rows[0].point.fd_score, 1.0);
        assert_eq!(rows[1].index, 101);
        assert_eq!(rows[1].point.fd_score, 2.0);
    }

    #[test]
    fn network_timeline_merge_backfill_never_overwrites_an_index_live_data_already_holds() {
        let timeline = NetworkTimeline::default();
        // Live datagram writes index 5 first.
        timeline.push(1_000, &TimelineBatch::new(5, vec![timeline_point(2, 42.0)]));

        // Backfill offers index 5 (collision -- must lose) and index 6 (new
        // -- must be added).
        let points = vec![
            TimelineHistoryPoint {
                rms_db: -99.0,
                peak_db: -99.0,
                fd_score: -1.0,
            },
            TimelineHistoryPoint {
                rms_db: -10.0,
                peak_db: -2.0,
                fd_score: 7.0,
            },
        ];
        timeline.merge_backfill(2, 5, &points);

        let mut rows = Vec::new();
        timeline.snapshot_channel(2, &mut rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].index, 5);
        assert_eq!(
            rows[0].point.fd_score, 42.0,
            "live datagram's point at an already-held index must survive the backfill merge"
        );
        assert_eq!(rows[1].index, 6);
        assert_eq!(rows[1].point.fd_score, 7.0);
    }

    #[test]
    fn network_timeline_merge_backfill_respects_the_rings_configured_capacity() {
        let timeline = NetworkTimeline::default();
        timeline.resize(2);
        let points = vec![
            TimelineHistoryPoint {
                rms_db: -1.0,
                peak_db: -1.0,
                fd_score: 1.0,
            },
            TimelineHistoryPoint {
                rms_db: -2.0,
                peak_db: -2.0,
                fd_score: 2.0,
            },
            TimelineHistoryPoint {
                rms_db: -3.0,
                peak_db: -3.0,
                fd_score: 3.0,
            },
        ];
        timeline.merge_backfill(0, 0, &points);

        let mut rows = Vec::new();
        timeline.snapshot_channel(0, &mut rows);
        assert_eq!(rows.len(), 2, "must not exceed the configured capacity");
        // The oldest point (index 0) is the one dropped, keeping the two
        // newest.
        assert_eq!(rows[0].index, 1);
        assert_eq!(rows[1].index, 2);
    }

    #[test]
    fn network_timeline_merge_backfill_of_an_empty_point_list_is_a_harmless_no_op() {
        let timeline = NetworkTimeline::default();
        timeline.merge_backfill(0, 0, &[]);
        let mut rows = Vec::new();
        timeline.snapshot_channel(0, &mut rows);
        assert!(rows.is_empty());
    }

    #[test]
    fn actor_photo_payload_must_match_its_header_and_the_size_cap() {
        assert!(actor_photo_payload_ok(3, &[1, 2, 3]));
        assert!(!actor_photo_payload_ok(4, &[1, 2, 3]), "truncated");
        assert!(!actor_photo_payload_ok(2, &[1, 2, 3]), "trailing bytes");
        assert!(!actor_photo_payload_ok(0, &[]), "empty");
        let big = vec![0u8; MAX_ACTOR_PHOTO_BYTES as usize + 1];
        assert!(!actor_photo_payload_ok(big.len() as u64, &big), "over cap");
        let max = vec![0u8; MAX_ACTOR_PHOTO_BYTES as usize];
        assert!(actor_photo_payload_ok(max.len() as u64, &max));
    }

    #[test]
    fn actor_photos_request_once_then_serve_and_survive_a_pending_reset() {
        let photos = ActorPhotos::default();
        assert!(
            photos.mark_requested(7),
            "first ask should trigger a request"
        );
        assert!(!photos.mark_requested(7), "already pending");
        photos.reset_pending();
        assert!(photos.mark_requested(7), "reconnect re-requests lost ones");

        photos.store(7, vec![1, 2, 3]);
        assert_eq!(photos.get(7).as_deref(), Some(&vec![1, 2, 3]));
        assert!(!photos.mark_requested(7), "downloaded: never re-request");
        photos.reset_pending();
        assert!(photos.get(7).is_some(), "reset_pending keeps downloads");
    }

    #[test]
    fn replay_exports_take_removes_the_stored_result_exactly_once() {
        let exports = ReplayExports::default();
        assert!(exports.take(0).is_none());
        exports.store(ReplayAudioResult {
            channel: 0,
            start: 1_000,
            sample_rate: 48_000,
            samples: vec![1, 2, 3],
        });
        let result = exports.take(0).expect("a result was stored");
        assert_eq!(result.samples, vec![1, 2, 3]);
        assert!(
            exports.take(0).is_none(),
            "take must remove the result, not just read it"
        );
    }

    #[test]
    fn replay_exports_reset_clears_every_pending_result() {
        let exports = ReplayExports::default();
        exports.store(ReplayAudioResult {
            channel: 0,
            start: 0,
            sample_rate: 48_000,
            samples: vec![7],
        });
        exports.reset();
        assert!(exports.take(0).is_none());
    }
}

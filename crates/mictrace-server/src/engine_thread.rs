//! Engine tick thread — T1 (spec/01-architecture.md §threads): a plain OS
//! thread (not async), woken every ~5 ms with elevated priority. Each wake:
//! drains input rings through `EngineTick` (meters + mix), appends each
//! channel's drained block to its in-RAM replay ring (spec/02 §2.1's replay
//! stage — no flusher thread, nothing to sync to disk), feeds the monitor
//! mix from either the live tap or the local listener's
//! replay cursor (spec/02 §2.3, M2.3), writes the mixed block to the output
//! ring (clock-slip compensation happens inside `OutputRings::push_frame`),
//! runs each channel's FD feature extraction + fusion over the same
//! drained block (spec/02 §2.5, TODO M3.15 — this is the "per-channel
//! pipeline" `mictrace_engine::fd`'s own module doc, and every M3.9-M3.14
//! task built on top of it, deferred wiring up until now) and decimator
//! (spec/02 §2.7, publishing completed waveform columns to
//! [`LatestWaveforms`] for the card half-waveform (M2.6) and completed 1 Hz
//! timeline points — now carrying the fused FD score alongside RMS/peak —
//! to [`LatestTimeline`] for the card FD sparkline and Timeline window's
//! FD lane), and republishes `MeterFrame`s + the transport state to
//! latest-wins slots at 30 Hz — decoupled from the tick rate so a busy UI
//! drops frames instead of lagging (spec/05-desktop-ui.md §5.10). FD scores
//! themselves publish every tick via [`LatestFd`] (no 30 Hz decoupling —
//! see its own doc comment), feeding `mictrace-desktop`'s alert evaluation
//! the live score `AlertKind::Fd` has been "fully wired end-to-end ... for
//! the moment something feeds it a score" (TODO M3.12) since M3.9.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mictrace_core::patch::Patch;
use mictrace_engine::decimate::{
    ChannelDecimator, TimelinePoint, WaveformColumn, WAVEFORM_COLUMNS_PER_SEC,
};
use mictrace_engine::fd::{FdChannel, FdFusion, FdScore};
use mictrace_engine::ltc::{Fps, LtcDecoder, LtcFrame};
use mictrace_engine::meters::MeterFrame;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::{i16_to_f32, FrozenClip, ReplayWriter};
use mictrace_engine::ring::{InputDriftCompensator, SampleRing};
use mictrace_engine::tick::{EngineTick, MixTap};
use mictrace_engine::transport::{TapSource, Transport, TransportCommand, TransportState};

use crate::audio_stream::ClientAudioTaps;
use crate::capture::OutputRings;

/// Live-editable patch, shared between whatever UI thread owns the patch
/// editor and this tick thread. The lock is only ever held for the O(channel
/// count) lookup that builds this tick's channel->ring mapping — never across
/// `EngineTick::run` — so an in-progress UI edit can't stall the RT thread.
pub type SharedPatch = Arc<Mutex<Patch>>;

pub const TICK_INTERVAL: Duration = Duration::from_millis(5);
pub const METER_EMIT_INTERVAL: Duration = Duration::from_millis(1000 / 30);

/// Latest-wins snapshot of the most recent per-channel meter frames
/// (05 §5.10: frame channels are latest-wins, never an unboundedly queued
/// backlog). Cheap to clone; every clone shares the same underlying slot.
#[derive(Clone, Default)]
pub struct LatestMeters(Arc<Mutex<Vec<MeterFrame>>>);

impl LatestMeters {
    /// Replaces the snapshot. The engine tick is the only production
    /// writer; public so a consumer's tests (the desktop's alert thread)
    /// can feed a known snapshot without running an engine.
    pub fn publish(&self, frames: &[MeterFrame]) {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        slot.clear();
        slot.extend_from_slice(frames);
    }

    /// Snapshot for the UI's `ViewModel` layer: never blocks on core locks
    /// held across painting.
    pub fn snapshot(&self) -> Vec<MeterFrame> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Latest-wins snapshot of every channel's most recent fused FD score
/// (spec/02 §2.5, TODO M3.15) — same `Arc<Mutex<Vec<_>>>` shape as
/// [`LatestMeters`], so `mictrace-desktop`'s alert thread can join it
/// against `LatestMeters`' own snapshot by channel exactly the way it
/// already joins `MeterFrame`s, closing the "for the moment something feeds
/// it a score" cut `AlertKind::Fd` has carried since M3.9/M3.12. Published
/// every tick (see [`Self::publish`]'s doc comment), unlike
/// [`LatestMeters`]/[`LatestTransport`] which wait for the 30 Hz meter-emit
/// gate.
#[derive(Clone, Default)]
pub struct LatestFd(Arc<Mutex<Vec<FdScore>>>);

impl LatestFd {
    /// Tick-thread side. Every channel's fusion state must advance every
    /// tick regardless of the 30 Hz UI-facing cadence (the hysteresis/
    /// moisture windows are wall-clock-time integrators, not something that
    /// can skip ticks) — publishing the result here every tick too, rather
    /// than gating it behind [`METER_EMIT_INTERVAL`] like [`LatestMeters`],
    /// keeps this the single freshest-possible source rather than a second,
    /// independently-stale copy. An O(channel_count) `Vec` copy at 200 Hz
    /// (≤128 channels) is the same cost class [`LatestWaveforms::append`]
    /// already pays unconditionally every tick.
    fn publish(&self, scores: &[FdScore]) {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        slot.clear();
        slot.extend_from_slice(scores);
    }

    /// Snapshot for the UI's `ViewModel` layer: never blocks on core locks
    /// held across painting.
    pub fn snapshot(&self) -> Vec<FdScore> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Live-editable LTC source designation + manual frame-rate override
/// (spec/02 §2.6, spec/04 §4.2's project-level `ltc` block): the UI thread
/// writes on every Patch-editor edit, the tick thread reads once per tick.
/// Plain relaxed atomics rather than a `Mutex` — unlike [`SharedPatch`]
/// there's no multi-field consistency to protect (a tick that sees a new
/// source with the previous override, or vice versa, self-corrects next
/// tick), and the tick thread never blocks on a UI-held lock.
#[derive(Debug, Default)]
pub struct LtcControl {
    /// Designated raw device-input index **plus one**; `0` = no LTC source.
    /// Offset encoding keeps the whole struct `Default`-constructible to
    /// "off" without a sentinel constant.
    source_plus_one: AtomicU32,
    /// Manual fps override: `0` = auto-detect, `1..=4` = the
    /// [`Fps`] variants in declaration order (24, 25, 29.97DF, 30).
    fps_override: AtomicU8,
}

impl LtcControl {
    /// UI-thread side: applies a whole settings edit at once.
    pub fn set(&self, source_input: Option<u16>, fps_override: Option<Fps>) {
        let encoded = source_input.map_or(0, |input| u32::from(input) + 1);
        self.source_plus_one.store(encoded, Ordering::Relaxed);
        let fps = match fps_override {
            None => 0,
            Some(Fps::Fps24) => 1,
            Some(Fps::Fps25) => 2,
            Some(Fps::Fps2997Df) => 3,
            Some(Fps::Fps30) => 4,
        };
        self.fps_override.store(fps, Ordering::Relaxed);
    }

    fn source(&self) -> Option<usize> {
        match self.source_plus_one.load(Ordering::Relaxed) {
            0 => None,
            n => Some((n - 1) as usize),
        }
    }

    fn fps_override_value(&self) -> Option<Fps> {
        match self.fps_override.load(Ordering::Relaxed) {
            1 => Some(Fps::Fps24),
            2 => Some(Fps::Fps25),
            3 => Some(Fps::Fps2997Df),
            4 => Some(Fps::Fps30),
            _ => None,
        }
    }
}

pub type SharedLtcControl = Arc<LtcControl>;

/// Latest-wins snapshot of the most recent LTC reading (spec/02 §2.6) —
/// same `Arc<Mutex<..>>` shape as [`LatestMeters`]. `None` while no LTC
/// source is designated (or before the first decoded/freewheeled frame),
/// which the UI renders as the dashed "no signal" readout. Published every
/// tick like [`LatestFd`] (a single `Option` copy, far below that one's
/// already-accepted cost class).
#[derive(Clone, Default)]
pub struct LatestLtc(Arc<Mutex<Option<LtcFrame>>>);

impl LatestLtc {
    fn publish(&self, frame: Option<LtcFrame>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = frame;
    }

    /// Snapshot for the UI's `ViewModel` layer: never blocks on core locks
    /// held across painting.
    pub fn snapshot(&self) -> Option<LtcFrame> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Card half-waveform window (spec/05 §5.2: "last ~60 s").
pub const CARD_WAVEFORM_SECS: u32 = 60;
/// Columns retained per channel for the card window (60 s × 60 col/s).
pub const CARD_WAVEFORM_COLUMNS: usize = (CARD_WAVEFORM_SECS * WAVEFORM_COLUMNS_PER_SEC) as usize;

/// One channel's published waveform window: a fixed ring addressed by the
/// decimator's absolute column index (`slot = index % len`), so appends are
/// pure overwrites and eviction of the oldest column is implicit.
struct WaveformSlot {
    columns: Vec<WaveformColumn>,
    /// One past the newest published column's absolute index.
    end: u64,
}

/// Latest-wins snapshot of every channel's card waveform window (05 §5.10:
/// frame channels are latest-wins, never an unboundedly queued backlog) —
/// the same pattern as [`LatestMeters`], but as per-channel fixed rings
/// rather than a whole-frame `Vec` because columns arrive one at a time
/// (~60/s per channel) and the UI only ever wants the current window, not a
/// backlog of deltas. Cheap to clone; every clone shares the same slots.
#[derive(Clone)]
pub struct LatestWaveforms(Arc<Mutex<Vec<WaveformSlot>>>);

impl LatestWaveforms {
    /// One fixed ring per channel — `window_secs * WAVEFORM_COLUMNS_PER_SEC`
    /// columns, matching the session's actual replay window (M2.2's
    /// `--replay-seconds`) rather than the card's fixed ~60 s view — sized
    /// up front so appends and snapshots never grow anything. Unwritten
    /// slots hold `{0.0, 0.0}` — a session younger than the window reads as
    /// silence on the left, which the card (and the per-channel scrub
    /// window, M2.7's spec/05 §5.3 slice) draw as the flat baseline. The
    /// card takes only the newest [`CARD_WAVEFORM_COLUMNS`] of whatever
    /// `snapshot_channel` returns — the ring itself is sized to the whole
    /// window so the scrub window can see all of it.
    pub fn new(channel_count: usize, window_secs: u32) -> Self {
        // `.max(1)`: mirrors `ChannelDecimator::new`'s guard — a zero
        // window would make `columns.len()` zero and every `% len` in
        // `append`/`snapshot_channel` a division by zero.
        let window_columns = (window_secs.max(1) as usize) * (WAVEFORM_COLUMNS_PER_SEC as usize);
        let slots = (0..channel_count)
            .map(|_| WaveformSlot {
                columns: vec![WaveformColumn { min: 0.0, max: 0.0 }; window_columns],
                end: 0,
            })
            .collect();
        Self(Arc::new(Mutex::new(slots)))
    }

    /// Tick-thread side: publishes freshly completed columns with absolute
    /// indices `first..first + columns.len()`. The lock brackets only this
    /// O(columns-this-tick) copy — at ~60 columns/s per channel that's one
    /// or two stores per call, never the whole window — so it can't stall
    /// the RT path behind a UI snapshot for longer than one window memcpy.
    fn append(&self, channel: usize, first: u64, columns: &[WaveformColumn]) {
        let mut slots = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = slots.get_mut(channel) else {
            return;
        };
        let len = slot.columns.len() as u64;
        for (k, &column) in columns.iter().enumerate() {
            let index = first + k as u64;
            slot.columns[(index % len) as usize] = column;
        }
        slot.end = slot.end.max(first + columns.len() as u64);
    }

    /// Snapshot for the UI's `ViewModel` layer: copies channel `channel`'s
    /// full window into `out` (cleared first; capacity is retained, so a
    /// buffer reused across frames makes this allocation-free once it has
    /// grown to the window size), oldest column first — right edge = now.
    /// Columns not yet emitted read as `{0.0, 0.0}` (flat baseline). Returns
    /// one past the newest column's absolute index; an unknown channel
    /// leaves `out` empty and returns 0.
    pub fn snapshot_channel(&self, channel: u32, out: &mut Vec<WaveformColumn>) -> u64 {
        out.clear();
        let slots = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = slots.get(channel as usize) else {
            return 0;
        };
        let len = slot.columns.len() as u64;
        // The window is [end - len, end); absolute index `i` lives in slot
        // `i % len`, and `(end + j) % len` walks those slots oldest→newest.
        for j in 0..len {
            out.push(slot.columns[((slot.end + j) % len) as usize]);
        }
        slot.end
    }

    /// Channel count this window was sized for — `net::broadcast`'s
    /// `WAVEFORM` arm (TODO M4.12) needs this to reshape [`columns_since`]'s
    /// flat channel-major `out` buffer back into per-channel slices before
    /// chunking it into datagrams: the encoded `mictrace_proto::
    /// WaveformBatch` doesn't carry per-channel ids (spec/03 §3.2), so
    /// sender and receiver must agree on the same dense `0..channels`
    /// indexing [`new`](Self::new) established.
    pub fn channel_count(&self) -> usize {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// Broadcast-task reader (TODO M4.12, spec/03 §3.2 "Waveform
    /// streaming"): copies up to `max_cols` newly completed columns
    /// starting at absolute index `first_column`, for **every** channel,
    /// channel-major (channel 0's columns, then channel 1's, …), into `out`
    /// — the exact layout `mictrace_proto::WaveformBatch::data` wants.
    /// Returns the current end: one past the newest column index every
    /// channel has completed (the *min* of each channel's own `end`, not
    /// the max — a column isn't "ready to send" until every channel has
    /// actually published it; in practice every channel's decimator
    /// advances on the same tick, so this is exact, not an approximation,
    /// mirroring [`LatestTimeline::latest_row`]'s identical "channels roll
    /// over together" note). `max_cols` bounds how many columns are
    /// actually copied — the caller (`net::broadcast`) chunks those into
    /// multiple ≤2-column datagrams per spec/03's MTU rule — but the
    /// returned end reflects the true current end regardless of how much
    /// `max_cols` truncated, so a caller can still detect (and catch up on)
    /// a large backlog with a small `max_cols`. `first_column` older than
    /// what any channel's ring still retains reads as the silent baseline
    /// `{0.0, 0.0}` (this struct's own eviction convention, same as
    /// [`snapshot_channel`](Self::snapshot_channel)'s unwritten-slot
    /// reading) rather than stale wrapped-around ring contents. The lock
    /// brackets only this O(channels · min(max_cols, pending)) copy — no
    /// encoding happens while it's held, same short-hold discipline
    /// [`append`](Self::append) already follows.
    pub fn columns_since(
        &self,
        first_column: u64,
        max_cols: usize,
        out: &mut Vec<WaveformColumn>,
    ) -> u64 {
        out.clear();
        let slots = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let end = slots.iter().map(|slot| slot.end).min().unwrap_or(0);
        let take = end.saturating_sub(first_column).min(max_cols as u64);
        for slot in slots.iter() {
            let len = slot.columns.len() as u64;
            for k in 0..take {
                let index = first_column + k;
                // Valid only inside this channel's retained window,
                // [slot.end - len, slot.end) -- anything else (not yet
                // published by this channel, or evicted by wraparound)
                // reads as silence rather than stale ring contents from a
                // completely different absolute index.
                let column = if index < slot.end && slot.end - index <= len {
                    slot.columns[(index % len) as usize]
                } else {
                    WaveformColumn { min: 0.0, max: 0.0 }
                };
                out.push(column);
            }
        }
        end
    }
}

/// A silent, no-fault `TimelinePoint` — what an unwritten [`TimelineSlot`]
/// entry reads as (a session younger than the window hasn't recorded that
/// far back yet), mirroring [`WaveformSlot`]'s `{0.0, 0.0}` convention one
/// resolution level up. Not `mictrace_engine::meters::FLOOR_DB` (that
/// constant is `pub(crate)` to the engine crate) — the same `-120.0` value,
/// spelled out locally.
const SILENT_TIMELINE_POINT: TimelinePoint = TimelinePoint {
    rms_db: -120.0,
    peak_db: -120.0,
    fd_score: 0.0,
};

/// One channel's published 1 Hz timeline window: a fixed ring addressed by
/// the decimator's absolute point index — the same shape as [`WaveformSlot`],
/// one resolution level up (spec/02 §2.7's two decimator outputs, waveform
/// columns and timeline points, each publish through a parallel structure).
struct TimelineSlot {
    points: Vec<TimelinePoint>,
    /// One past the newest published point's absolute index.
    end: u64,
}

/// Latest-wins snapshot of every channel's 1 Hz timeline series — RMS/peak
/// plus, as of TODO M3.15, the fused FD score — feeding the card FD
/// sparkline (spec/05 §5.2) and the Timeline window's FD lane (spec/05
/// §5.3). Same pattern as [`LatestWaveforms`], just at the decimator's 1
/// point/s resolution instead of ~60 columns/s.
#[derive(Clone)]
pub struct LatestTimeline(Arc<Mutex<Vec<TimelineSlot>>>);

impl LatestTimeline {
    /// One fixed ring per channel, `window_secs` points long — matching the
    /// session's actual replay window (M2.2's `--replay-seconds`), same
    /// convention as [`LatestWaveforms::new`]. Unwritten slots read as
    /// [`SILENT_TIMELINE_POINT`].
    pub fn new(channel_count: usize, window_secs: u32) -> Self {
        let window_points = window_secs.max(1) as usize;
        let slots = (0..channel_count)
            .map(|_| TimelineSlot {
                points: vec![SILENT_TIMELINE_POINT; window_points],
                end: 0,
            })
            .collect();
        Self(Arc::new(Mutex::new(slots)))
    }

    /// Tick-thread side: publishes freshly completed points with absolute
    /// indices `first..first + points.len()`. At 1 point/s per channel this
    /// is at most one store per channel per tick — far cheaper than
    /// [`LatestWaveforms::append`]'s own already-cheap column path.
    fn append(&self, channel: usize, first: u64, points: &[TimelinePoint]) {
        let mut slots = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = slots.get_mut(channel) else {
            return;
        };
        let len = slot.points.len() as u64;
        for (k, &point) in points.iter().enumerate() {
            let index = first + k as u64;
            slot.points[(index % len) as usize] = point;
        }
        slot.end = slot.end.max(first + points.len() as u64);
    }

    /// Snapshot for the UI's `ViewModel` layer: copies channel `channel`'s
    /// full window into `out` (cleared first; capacity is retained, so a
    /// buffer reused across frames makes this allocation-free once it has
    /// grown to the window size), oldest point first — right edge = now.
    /// Points not yet emitted read as [`SILENT_TIMELINE_POINT`]. Returns one
    /// past the newest point's absolute index; an unknown channel leaves
    /// `out` empty and returns 0.
    pub fn snapshot_channel(&self, channel: u32, out: &mut Vec<TimelinePoint>) -> u64 {
        out.clear();
        let slots = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = slots.get(channel as usize) else {
            return 0;
        };
        let len = slot.points.len() as u64;
        for j in 0..len {
            out.push(slot.points[((slot.end + j) % len) as usize]);
        }
        slot.end
    }

    /// The single most-recently-completed 1 Hz row across every channel —
    /// TODO M4.7's TIMELINE datagram broadcast (`net::broadcast`) wants only
    /// this one row every second, not a copy of each channel's whole
    /// retained window (`snapshot_channel`'s cost, worth paying once per
    /// opened scrub window, not once a second regardless of whether anyone's
    /// looking). Each channel contributes its own newest point independent
    /// of the others; a channel that hasn't published anything yet (`end ==
    /// 0` — never actually reachable once the tick loop is running, since
    /// every channel's decimator advances every tick, kept here only so this
    /// can't panic on a session younger than one tick) reads as
    /// [`SILENT_TIMELINE_POINT`]. The returned index is the highest `end`
    /// seen across channels — in practice they roll over on the same tick
    /// (every channel processes the identical block cadence), so this is
    /// exact, not an approximation.
    pub fn latest_row(&self) -> (u64, Vec<TimelinePoint>) {
        let slots = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let index = slots.iter().map(|slot| slot.end).max().unwrap_or(0);
        let points = slots
            .iter()
            .map(|slot| {
                if slot.end == 0 {
                    SILENT_TIMELINE_POINT
                } else {
                    let len = slot.points.len() as u64;
                    slot.points[((slot.end - 1) % len) as usize]
                }
            })
            .collect();
        (index, points)
    }
}

/// The local operator's live listen selection. The UI's `UiCommand` path
/// writes here; the tick thread reads it once per tick. A `Multi` selection's
/// `HashMap` is cloned on that read — a handful of entries at 200 Hz is not a
/// real cost, so this stays a plain `Mutex` rather than a lock-free
/// triple-buffer (unlike the per-channel DSP path, this isn't the thing
/// M1.11's bench gates).
#[derive(Clone, Default)]
pub struct SharedSelection(Arc<Mutex<ListenSelection>>);

impl SharedSelection {
    pub fn set(&self, selection: ListenSelection) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = selection;
    }

    fn get(&self) -> ListenSelection {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The "paused ring" a Timeline window is currently holding, if any
/// (spec/05-desktop-ui.md §5.3): one channel's replay ring copied out into an
/// immutable [`FrozenClip`], so replay playback reads a range that cannot age
/// out while the operator snips a fault out of it for a fixture.
///
/// **Only playback is redirected.** The live rings never stop being written —
/// fault detection, alerts, meters, waveforms and every other channel run
/// against live audio exactly as before, because halting the writer to hold a
/// range still would starve all of them. "Pause the ring" is a monitoring and
/// annotation concept, not an engine one.
///
/// Scoped to a single channel deliberately: a Timeline window is per-channel
/// and freezing all 128 would pin ~3.7 GB, where one costs the 28.8 MB
/// `replay::ram_bytes_for`'s own worked example describes.
///
/// Same plain-`Mutex`-read-once-per-tick shape as [`SharedSelection`] above,
/// and cheaper than it: the tick-side read clones an `Arc` and a channel
/// number, never sample data.
/// The frozen channel and its snapshot — named so [`SharedFrozenClip`]'s own
/// type doesn't spell out a triple-nested generic inline.
pub type FrozenChannel = (u32, Arc<FrozenClip>);

#[derive(Clone, Default)]
pub struct SharedFrozenClip(Arc<Mutex<Option<FrozenChannel>>>);

impl SharedFrozenClip {
    /// Pins `clip` as `channel`'s playback source until [`Self::clear`].
    /// Replaces whatever was frozen before — only one channel is ever held,
    /// so freezing a second Timeline window thaws the first rather than
    /// accumulating snapshots.
    pub fn set(&self, channel: u32, clip: Arc<FrozenClip>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some((channel, clip));
    }

    /// Back to the live ring, releasing the snapshot's memory.
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// The frozen channel and its clip, for the UI to render/annotate
    /// against the same audio playback is reading.
    pub fn get(&self) -> Option<FrozenChannel> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The server's real sample clock (spec/03-network-protocol.md §3.5: "samples
/// since engine start," the universal timestamp meters/alerts/timeline/replay/
/// LTC are all relative to; TODO M4.7 replaces `net::PlaceholderClock` with
/// this). Publishes the exact same quantity the tick loop already tracks as
/// `live_edge` (see `spawn`'s loop body) — a lock-free `AtomicU64` mirror of
/// it rather than a second, independently-incremented counter, so there's
/// only one definition of "samples since engine start" to keep consistent.
///
/// Published every tick, unlike [`LatestTransport`] (which republishes
/// `live_edge` too, but only at the 30 Hz [`METER_EMIT_INTERVAL`] cadence,
/// behind a `Mutex`): `net::client_session`'s Pong replies and the
/// meters/timeline broadcast task (TODO M4.7) both want the freshest
/// possible reading, not one up to 33 ms stale, and an atomic load is cheap
/// enough to pay every ~5 ms tick unconditionally.
#[derive(Clone, Default)]
pub struct EngineClock(Arc<AtomicU64>);

impl EngineClock {
    /// Tick-thread side.
    fn publish(&self, samples: u64) {
        self.0.store(samples, Ordering::Relaxed);
    }

    /// `Relaxed` is enough on both sides of this atomic: every reader only
    /// ever wants "roughly the current sample count for a timestamp" —
    /// nothing here needs to establish a happens-before relationship with
    /// any *other* memory this touches, unlike `ring.rs`'s hand-rolled
    /// index+data pair, where ordering is load-bearing for correctness, not
    /// just freshness. `net::mod.rs` implements `net::ClockSource` for this
    /// type (kept out of this module so `engine_thread` doesn't need to
    /// know `net` exists at all, matching this crate's `net`-module doc
    /// comment's "tick thread never touches `net`, directly or indirectly").
    pub fn samples(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Octaves in the tick-load histogram's log-scale bucketing (TODO X.25) —
/// `2^27` ns ≈ 134 ms comfortably covers any tick worth distinguishing from
/// any other (the 5 ms budget itself sits around octave 22); a tick that
/// stalls into the hundreds of milliseconds is a different class of problem
/// entirely and simply lands in the clamped top bucket rather than growing
/// the table to give it its own precise slot.
const TICK_LOAD_HISTOGRAM_OCTAVES: u32 = 27;
/// Linear subdivisions within each octave (HDR-histogram style), trading a
/// few more `AtomicU64`s (27 × 4 = 108 total, ~864 bytes) for tighter
/// percentile boundaries than a bare power-of-two scale would give. Must be
/// a power of two — [`tick_load_bucket_index`] extracts the sub-bucket via a
/// bit mask, not a division.
const TICK_LOAD_HISTOGRAM_SUBBUCKETS: u32 = 4;
const TICK_LOAD_HISTOGRAM_SUB_BITS: u32 = 2; // log2(TICK_LOAD_HISTOGRAM_SUBBUCKETS)
const TICK_LOAD_HISTOGRAM_BUCKETS: usize =
    (TICK_LOAD_HISTOGRAM_OCTAVES * TICK_LOAD_HISTOGRAM_SUBBUCKETS) as usize;

/// Maps a tick duration in nanoseconds to its histogram bucket. Log-scale,
/// HDR-histogram-style: `octave = floor(log2(ns))` via `u64::leading_zeros`
/// (a single branch-free instruction on every target that matters here),
/// then the `TICK_LOAD_HISTOGRAM_SUB_BITS` bits directly below the leading
/// one select which of `TICK_LOAD_HISTOGRAM_SUBBUCKETS` equal-width linear
/// steps within that octave `ns` falls into. Never allocates, never panics,
/// never indexes out of bounds — durations at or beyond the top octave clamp
/// into the last bucket instead, same "no panics on an RT path" discipline
/// `mictrace-engine` enforces via its clippy lints, applied here even though
/// this crate isn't `mictrace-engine` itself (this runs from `record`, on
/// the tick thread).
fn tick_load_bucket_index(ns: u64) -> usize {
    if ns == 0 {
        return 0;
    }
    let octave = 63 - ns.leading_zeros(); // floor(log2(ns)); ns >= 1 here
    if octave >= TICK_LOAD_HISTOGRAM_OCTAVES {
        return TICK_LOAD_HISTOGRAM_BUCKETS - 1;
    }
    let sub = if octave >= TICK_LOAD_HISTOGRAM_SUB_BITS {
        (ns >> (octave - TICK_LOAD_HISTOGRAM_SUB_BITS))
            & u64::from((1u32 << TICK_LOAD_HISTOGRAM_SUB_BITS) - 1)
    } else {
        0
    };
    (octave * TICK_LOAD_HISTOGRAM_SUBBUCKETS) as usize + sub as usize
}

/// Inverse of [`tick_load_bucket_index`]: the UPPER bound (in ns) of the
/// range a bucket index covers, i.e. the smallest value that would NOT map
/// into this bucket. Percentile reads report this rather than the bucket's
/// midpoint or lower bound specifically so the figure is conservative —
/// bucketing can only make a percentile read *higher* than the true value,
/// never lower, which is the safer direction to be wrong in for a latency
/// readout.
///
/// Worst-case relative error of the reported bound vs. the true value inside
/// that bucket is `1 / TICK_LOAD_HISTOGRAM_SUBBUCKETS` (25% at the current
/// value of 4), hit when the true value sits just above the bucket's own
/// lower edge. Callers must present this as approximate/bucketed, never as a
/// precise measurement.
///
/// The one exception: the clamp bucket (index
/// `TICK_LOAD_HISTOGRAM_BUCKETS - 1`) also catches every duration at or
/// beyond the top octave, so its reported bound (~134 ms) is a floor, not a
/// true ceiling, for whatever pathological stall actually landed there —
/// acceptable since a percentile landing in that bucket at all already means
/// the tick thread is having a very bad time regardless of the exact number.
fn tick_load_bucket_upper_bound_ns(index: usize) -> u64 {
    let octave = (index / TICK_LOAD_HISTOGRAM_SUBBUCKETS as usize) as u32;
    let sub = (index % TICK_LOAD_HISTOGRAM_SUBBUCKETS as usize) as u64;
    let base = 1u64 << octave;
    base + (base * (sub + 1)) / u64::from(TICK_LOAD_HISTOGRAM_SUBBUCKETS)
}

struct TickLoadInner {
    /// The last tick's own duration — the original, still-instantaneous
    /// reading the panel's headline "Tick load: N%" line uses.
    last_ns: AtomicU64,
    /// Highest tick duration observed since the last reset. Deliberately
    /// NOT special-cased for the cold-start outlier (the very first tick
    /// after stream start — device negotiation/first-block warmup, not
    /// representative of steady state): with the percentile histogram
    /// alongside it, a single outlier sample can't meaningfully move p99 or
    /// p99.9 (one sample out of ~1.44M ticks in a 2h show), so the
    /// percentiles already give a robust, outlier-resistant read even
    /// though `peak` keeps its plain meaning — the literal highest tick,
    /// cold start included. An operator who sees `peak` far above `p99.9`
    /// has exactly the signal that *is* a one-off outlier, which is more
    /// useful than an elaborate warm-up special case silently discarding it.
    peak_ns: AtomicU64,
    /// Nanosecond sum for the running mean — see `TickLoad::average_duration`
    /// for why the division happens on read, not here.
    sum_ns: AtomicU64,
    tick_count: AtomicU64,
    /// Exact count of ticks whose elapsed duration exceeded `TICK_INTERVAL`
    /// (strictly greater than — a tick landing exactly on the budget is not
    /// "over" it; the budget is a ceiling the tick is allowed to reach, not
    /// a floor it must stay under). Computed directly from the raw duration
    /// right here in `record`, deliberately never derived from `histogram`
    /// below: that histogram's bucket boundaries don't land on exactly
    /// `TICK_INTERVAL`, so a count derived from it would only be
    /// approximate — and this is the headline actionable number ("how many
    /// times did we actually blow the budget"), which should not be fuzzy.
    over_budget_count: AtomicU64,
    /// Log-scale bucket counts backing the approximate p50/p99/p99.9 reads —
    /// see [`tick_load_bucket_index`]/[`tick_load_bucket_upper_bound_ns`].
    /// A mean alone (`sum_ns`/`tick_count`) hides the exact failure mode
    /// this exists to catch: over a 2h show at 5ms ticks (~1.44M ticks), a
    /// handful of multi-millisecond stalls dilute to nothing in an average —
    /// field evidence had the tick thread reading 1% average load while the
    /// input ring had peaked at 97% occupancy and 5304 xruns had happened,
    /// with nothing in the old single-sample/mean readout able to show it.
    histogram: [AtomicU64; TICK_LOAD_HISTOGRAM_BUCKETS],
    /// TODO X.37: exact count of times the tick loop's `next_tick = now`
    /// forgiveness branch fired, i.e. the tick fell behind its own deadline
    /// and the loop resynced instead of sleeping. This is X.23's
    /// scheduling-deficit phenomenon measured directly, rather than inferred
    /// from the load histogram above — it stays correct no matter where in
    /// the loop `record` sits, which the histogram-derived reasoning could
    /// not (see TODO.md's X.29(m)).
    deficit_count: AtomicU64,
    /// Cumulative `now - next_tick` discarded across every deficit tick
    /// since the last reset, in nanoseconds.
    deficit_cumulative_ns: AtomicU64,
    /// Largest single discard (`now - next_tick`) since the last reset, in
    /// nanoseconds.
    deficit_max_ns: AtomicU64,
}

impl Default for TickLoadInner {
    fn default() -> Self {
        Self {
            last_ns: AtomicU64::new(0),
            peak_ns: AtomicU64::new(0),
            sum_ns: AtomicU64::new(0),
            tick_count: AtomicU64::new(0),
            over_budget_count: AtomicU64::new(0),
            histogram: std::array::from_fn(|_| AtomicU64::new(0)),
            deficit_count: AtomicU64::new(0),
            deficit_cumulative_ns: AtomicU64::new(0),
            deficit_max_ns: AtomicU64::new(0),
        }
    }
}

/// Live tick-timing stats for the Diagnostics window (X.4: "xruns, tick
/// load, client list, log ring"; extended by TODO X.25 with peak/average/
/// percentiles/over-budget count, and by TODO X.37 with the scheduling-
/// deficit counters below). Stores the last tick's wall-clock processing
/// time plus the running aggregates above — plain relaxed atomics
/// throughout, one writer (the tick thread), any number of readers, no
/// lock, matching [`DriftStats`]'s own shape and reasoning: the tick thread
/// runs at elevated priority (`elevate_to_realtime`) and must not allocate,
/// lock, or block to report any of this.
///
/// **Measurement window (TODO X.37).** `record` is called immediately
/// before the loop's end-of-tick sleep arithmetic, so this covers
/// *everything* between deadlines: the ring drain, `EngineTick::run`,
/// output push, `audio_taps.mix_tick`, the replay `append` loop, the
/// per-channel FD + decimation loop, and `latest_fd.publish` — only the
/// sleep itself is excluded. Before TODO X.37 landed, `record` was called
/// right after the output push, so the histogram/percentiles/over-budget
/// count described only that drain/meter/output portion of the tick, and
/// the per-channel FD/decimation work (a substantial fraction of the tick,
/// and the only place three of the six mutexes TODO.md's X.29(a) names
/// ever get touched) was invisible to it — see TODO.md's X.29(m) for the
/// full write-up. Expect reported load to have risen substantially across
/// that change; the pre-X.37 figures are not a baseline to compare against.
#[derive(Clone, Default)]
pub struct TickLoad(Arc<TickLoadInner>);

impl TickLoad {
    fn record(&self, elapsed: Duration) {
        // `Duration::as_nanos` returns u128; every tick duration that will
        // ever actually occur (even a multi-second stall) fits a u64
        // nanosecond count many times over, so the truncating cast is safe
        // in practice — `Duration` doesn't offer a nanos-as-u64 accessor
        // directly.
        let ns = elapsed.as_nanos() as u64;
        self.0.last_ns.store(ns, Ordering::Relaxed);
        self.0.peak_ns.fetch_max(ns, Ordering::Relaxed);
        self.0.sum_ns.fetch_add(ns, Ordering::Relaxed);
        self.0.tick_count.fetch_add(1, Ordering::Relaxed);
        if ns > TICK_INTERVAL.as_nanos() as u64 {
            self.0.over_budget_count.fetch_add(1, Ordering::Relaxed);
        }
        let bucket = tick_load_bucket_index(ns);
        self.0.histogram[bucket].fetch_add(1, Ordering::Relaxed);
    }

    /// TODO X.37: tick-thread side of the scheduling-deficit counters —
    /// called from the loop's `next_tick = now` forgiveness branch with the
    /// amount of schedule just discarded (`now - next_tick`). Same
    /// conventions as [`Self::record`]: plain relaxed atomics, tick thread
    /// only, no allocation/lock/log.
    fn record_deficit(&self, discarded: Duration) {
        let ns = discarded.as_nanos() as u64;
        self.0.deficit_count.fetch_add(1, Ordering::Relaxed);
        self.0
            .deficit_cumulative_ns
            .fetch_add(ns, Ordering::Relaxed);
        self.0.deficit_max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    pub fn last_duration(&self) -> Duration {
        Duration::from_nanos(self.0.last_ns.load(Ordering::Relaxed))
    }

    /// Fraction of the ~5 ms tick budget the last tick actually used
    /// (spec/01-architecture.md §CPU budget). >1.0 means the thread is
    /// falling behind and resyncing rather than sleeping at all.
    pub fn load_fraction(&self) -> f32 {
        self.last_duration().as_secs_f32() / TICK_INTERVAL.as_secs_f32()
    }

    /// Highest tick duration since the last reset — see
    /// [`TickLoadInner::peak_ns`]'s doc comment for why this isn't
    /// cold-start-adjusted.
    pub fn peak_duration(&self) -> Duration {
        Duration::from_nanos(self.0.peak_ns.load(Ordering::Relaxed))
    }

    /// Running mean tick duration since the last reset. The division
    /// happens here, on read, never in `record` on the tick thread (a
    /// division per tick is unnecessary RT-path cost when only Diagnostics'
    /// ~4 Hz refresh ever needs the result). `sum_ns` is a plain `u64`
    /// nanosecond accumulator: even a pathological 20h show at 5ms ticks
    /// averaging 100ms/tick sums to ~1.4e15 ns, nowhere near `u64::MAX`
    /// (~1.8e19) — overflow isn't a practical concern here and isn't
    /// guarded against. Integer division truncates any sub-nanosecond
    /// remainder, which is immaterial at the millisecond scale this is
    /// displayed at.
    pub fn average_duration(&self) -> Duration {
        let count = self.0.tick_count.load(Ordering::Relaxed);
        if count == 0 {
            return Duration::ZERO;
        }
        let sum = self.0.sum_ns.load(Ordering::Relaxed);
        Duration::from_nanos(sum / count)
    }

    /// Ticks recorded since the last reset — the denominator for
    /// [`Self::over_budget_count`]'s rate and [`Self::average_duration`].
    pub fn tick_count(&self) -> u64 {
        self.0.tick_count.load(Ordering::Relaxed)
    }

    /// Exact count of ticks that exceeded `TICK_INTERVAL` since the last
    /// reset — see [`TickLoadInner::over_budget_count`]'s doc comment for
    /// why this is exact rather than histogram-derived.
    pub fn over_budget_count(&self) -> u64 {
        self.0.over_budget_count.load(Ordering::Relaxed)
    }

    /// TODO X.37: exact count of times the tick loop's `next_tick = now`
    /// forgiveness branch fired since the last reset — see
    /// [`TickLoadInner::deficit_count`]'s doc comment.
    pub fn deficit_count(&self) -> u64 {
        self.0.deficit_count.load(Ordering::Relaxed)
    }

    /// TODO X.37: cumulative schedule discarded by the forgiveness branch
    /// since the last reset.
    pub fn deficit_cumulative(&self) -> Duration {
        Duration::from_nanos(self.0.deficit_cumulative_ns.load(Ordering::Relaxed))
    }

    /// TODO X.37: largest single discard the forgiveness branch made since
    /// the last reset.
    pub fn deficit_max(&self) -> Duration {
        Duration::from_nanos(self.0.deficit_max_ns.load(Ordering::Relaxed))
    }

    /// Approximate percentile tick duration from the log-scale histogram.
    /// `fraction` is e.g. `0.99` for p99. `None` before any tick has been
    /// recorded. Walks buckets low-to-high accumulating counts until the
    /// running total reaches `ceil(tick_count * fraction)`, then returns
    /// that bucket's UPPER bound — see [`tick_load_bucket_upper_bound_ns`]
    /// for why the upper bound and its worst-case error bound. O(buckets)
    /// (108 iterations at current sizing), cheap enough for a ~4 Hz UI-side
    /// refresh; never called from the tick thread.
    ///
    /// `tick_count`/`histogram` are read as separate atomics with no shared
    /// transaction, so a refresh racing `record` can (harmlessly) see a
    /// `tick_count` slightly ahead of the histogram counts that back it —
    /// same "best-effort snapshot" convention as `SampleRing::len`. If that
    /// race ever left every bucket's cumulative count short of the target,
    /// the loop falls through to the top bucket's bound rather than
    /// panicking or returning a false `None`.
    pub fn percentile_duration(&self, fraction: f64) -> Option<Duration> {
        let total = self.tick_count();
        if total == 0 {
            return None;
        }
        let target = ((total as f64) * fraction).ceil().max(1.0) as u64;
        let mut cumulative = 0u64;
        for (index, bucket) in self.0.histogram.iter().enumerate() {
            cumulative += bucket.load(Ordering::Relaxed);
            if cumulative >= target {
                return Some(Duration::from_nanos(tick_load_bucket_upper_bound_ns(index)));
            }
        }
        Some(Duration::from_nanos(tick_load_bucket_upper_bound_ns(
            TICK_LOAD_HISTOGRAM_BUCKETS - 1,
        )))
    }

    /// Diagnostics' "Reset stats" button. Every field here is a running
    /// tally since some starting point, unlike `DriftStats::last_pass_end`
    /// (a correlatable timestamp that deliberately survives its own type's
    /// reset) — there's nothing here worth preserving across a reset, so
    /// this clears all of it, `last_ns` included.
    pub fn reset(&self) {
        self.0.last_ns.store(0, Ordering::Relaxed);
        self.0.peak_ns.store(0, Ordering::Relaxed);
        self.0.sum_ns.store(0, Ordering::Relaxed);
        self.0.tick_count.store(0, Ordering::Relaxed);
        self.0.over_budget_count.store(0, Ordering::Relaxed);
        for bucket in &self.0.histogram {
            bucket.store(0, Ordering::Relaxed);
        }
        self.0.deficit_count.store(0, Ordering::Relaxed);
        self.0.deficit_cumulative_ns.store(0, Ordering::Relaxed);
        self.0.deficit_max_ns.store(0, Ordering::Relaxed);
    }
}

/// Input-ring drift-correction activity, published from the tick thread for
/// Diagnostics (TODO X.22). Same shape and reasoning as [`TickLoad`] above —
/// plain relaxed atomics, one writer (the tick thread), any number of
/// readers, no lock — because the tick thread runs at elevated priority
/// (`elevate_to_realtime`) and must not log, allocate or block to report
/// this. The UI reads these and does the formatting and log-line emission on
/// its own thread.
///
/// Exists because a correction pass is otherwise invisible after the fact: it
/// removes one sample per tick from every drained ring (resampled away since
/// TODO X.27, not discarded — see `apply_input_drift_correction`'s doc
/// comment), and an operator asking "was the engine re-centring when FD
/// fired?" — or a tech sending a diagnostics dump to someone who can answer
/// that — has nothing to point at. `last_pass_end`
/// is on the engine-start sample clock (`EngineClock`, the same clock alerts
/// and the timeline are keyed to per `transport.rs`), which is what makes a
/// pass correlatable against an alert rather than merely countable.
#[derive(Clone, Default)]
pub struct DriftStats(Arc<DriftStatsInner>);

struct DriftStatsInner {
    passes: AtomicU64,
    samples_discarded: AtomicU64,
    last_pass_samples: AtomicU64,
    /// Engine-clock sample time the last completed pass ended. `u64::MAX`
    /// means "no pass has completed yet" — a sentinel rather than an
    /// `Option`, since these have to be plain atomics.
    last_pass_end: AtomicU64,
    correcting: AtomicBool,
    /// The controller's drift estimate in ppm (TODO X.30), as `f32` bits —
    /// plain atomics only, like everything else here.
    estimated_ppm_bits: AtomicU32,
    /// Passes that have *finished* (unlatched) since the last reset —
    /// incremented once, in [`DriftStats::record_pass_end`], on the same
    /// tick that call is made. Deliberately distinct from `passes` (which
    /// counts passes *starting*, for the panel's in-flight count): the UI's
    /// edge-triggered log line needs to fire when a pass's completion data
    /// (`last_pass_samples`/`last_pass_end`) actually becomes valid, not one
    /// tick earlier when the *next* pass starts and stamps over it. See
    /// TODO.md's X.22 fix-up note for the bug this replaced.
    completed_passes: AtomicU64,
}

// Hand-written rather than derived: `last_pass_end` must start at the
// `NO_PASS_YET` sentinel, and a derived `Default` would start it at 0 —
// indistinguishable from "a pass ended at engine-clock zero".
impl Default for DriftStatsInner {
    fn default() -> Self {
        Self {
            passes: AtomicU64::new(0),
            samples_discarded: AtomicU64::new(0),
            last_pass_samples: AtomicU64::new(0),
            last_pass_end: AtomicU64::new(NO_PASS_YET),
            correcting: AtomicBool::new(false),
            estimated_ppm_bits: AtomicU32::new(0),
            completed_passes: AtomicU64::new(0),
        }
    }
}

/// Sentinel for [`DriftStats::last_pass_end`] before any pass has finished.
const NO_PASS_YET: u64 = u64::MAX;

impl DriftStats {
    fn publish(&self, compensator: &InputDriftCompensator) {
        self.0.passes.store(compensator.passes(), Ordering::Relaxed);
        self.0
            .samples_discarded
            .store(compensator.samples_discarded(), Ordering::Relaxed);
        self.0
            .last_pass_samples
            .store(compensator.last_pass_samples(), Ordering::Relaxed);
        self.0
            .correcting
            .store(compensator.is_correcting(), Ordering::Relaxed);
        self.0.estimated_ppm_bits.store(
            compensator.estimated_drift_ppm().to_bits(),
            Ordering::Relaxed,
        );
    }

    /// The controller's current input-clock drift estimate, in ppm (TODO
    /// X.30). Positive = input device producing faster than the tick thread
    /// drains. Estimated from input occupancy only.
    pub fn estimated_drift_ppm(&self) -> f32 {
        f32::from_bits(self.0.estimated_ppm_bits.load(Ordering::Relaxed))
    }

    /// Called by the tick thread on the tick a pass finishes, with the engine
    /// clock at that moment. This is the single call site that means "a
    /// pass's completion data — `last_pass_samples`/`last_pass_end`, both
    /// already stored by [`Self::publish`]/this call before
    /// `completed_passes` moves — is now valid to read," so it's also where
    /// `completed_passes` increments; the UI edge-triggers its one-line-per-
    /// completed-pass log off that counter rather than off `passes` (which
    /// moves a tick earlier, at pass *start*).
    fn record_pass_end(&self, live_edge: u64) {
        self.0.last_pass_end.store(live_edge, Ordering::Relaxed);
        self.0.completed_passes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn passes(&self) -> u64 {
        self.0.passes.load(Ordering::Relaxed)
    }

    /// Samples removed per channel since the last reset — also exactly the
    /// input latency recovered, in samples. Resampled away since TODO X.27,
    /// not discarded (name kept for API stability — see
    /// `InputDriftCompensator::samples_discarded`'s own doc comment).
    pub fn samples_discarded(&self) -> u64 {
        self.0.samples_discarded.load(Ordering::Relaxed)
    }

    pub fn last_pass_samples(&self) -> u64 {
        self.0.last_pass_samples.load(Ordering::Relaxed)
    }

    /// Engine-clock sample time the last completed pass ended, or `None` if
    /// none has.
    pub fn last_pass_end(&self) -> Option<u64> {
        match self.0.last_pass_end.load(Ordering::Relaxed) {
            NO_PASS_YET => None,
            samples => Some(samples),
        }
    }

    pub fn is_correcting(&self) -> bool {
        self.0.correcting.load(Ordering::Relaxed)
    }

    /// Passes that have *finished* since the last reset — see
    /// [`Self::record_pass_end`] for why this, not [`Self::passes`], is what
    /// the UI's log-line edge-trigger reads.
    pub fn completed_passes(&self) -> u64 {
        self.0.completed_passes.load(Ordering::Relaxed)
    }

    /// Diagnostics' "Reset stats" button. Clears the counters but leaves
    /// `last_pass_end` alone — that one is a timestamp an operator may still
    /// be correlating an alert against, not a running tally.
    ///
    /// `completed_passes` clears along with `passes`/`samples_discarded`
    /// (it's a running tally too, not a timestamp) — callers that
    /// edge-trigger off it (the UI's `drift_passes_logged` high-water mark)
    /// must reset their own mark to match, or a completed pass after reset
    /// can silently fail to log until `completed_passes` climbs back past
    /// the old mark. See `refresh_diagnostics_stats`/
    /// `reset_diagnostics_counters` in `mictrace-desktop::app`.
    pub fn reset(&self) {
        self.0.passes.store(0, Ordering::Relaxed);
        self.0.samples_discarded.store(0, Ordering::Relaxed);
        self.0.last_pass_samples.store(0, Ordering::Relaxed);
        self.0.completed_passes.store(0, Ordering::Relaxed);
    }
}

/// The local listener's transport command queue (spec/05 §5.4's strip;
/// spec/05 §5.10: every UI action is a `UiCommand`, and transport ones land
/// here). The UI pushes; the tick thread drains the whole queue once per
/// tick into its `Transport` — the lock brackets only that O(few-commands)
/// hand-off, never the tick's DSP or an msync. A queue rather than a
/// latest-wins slot because commands compose (seek then pause must do both).
#[derive(Clone, Default)]
pub struct TransportControl(Arc<Mutex<Vec<TransportCommand>>>);

impl TransportControl {
    pub fn send(&self, cmd: TransportCommand) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(cmd);
    }

    /// Tick-thread side: applies and clears every queued command.
    /// `Vec::drain` frees nothing (`TransportCommand` is `Copy` and the
    /// capacity is kept), so this stays allocation-free on the RT path.
    fn apply_to(&self, transport: &mut Transport, live_edge: u64) {
        let mut queue = self.0.lock().unwrap_or_else(|p| p.into_inner());
        for cmd in queue.drain(..) {
            transport.command(cmd, live_edge);
        }
    }
}

/// What the transport strip renders (spec/05 §5.4): the listener's state
/// plus the live edge, so "how far behind now" is plain arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransportSnapshot {
    pub state: TransportState,
    /// Absolute sample time of "now" on the replay clock.
    pub live_edge: u64,
}

/// Latest-wins snapshot of the transport state, published at the meter
/// cadence (same pattern as [`LatestMeters`]).
#[derive(Clone, Default)]
pub struct LatestTransport(Arc<Mutex<TransportSnapshot>>);

impl LatestTransport {
    fn publish(&self, snapshot: TransportSnapshot) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = snapshot;
    }

    pub fn snapshot(&self) -> TransportSnapshot {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A latency-test impulse waiting to be written to the output ring by the
/// tick thread itself, rather than by whatever thread ran the test. The tick
/// thread is `OutputRings`' one and only producer, every tick — a second
/// thread calling `output.push_frame` directly (the loopback test's original
/// design) raced it: two producers pushing into the same ring at once, which
/// showed up as a burst of watermark-triggered slips clustered around every
/// test run (the burst overshoots the high watermark almost immediately) and
/// briefly disturbed whatever was actually being monitored live. Queuing the
/// impulse here and having the tick loop drain it into its own existing
/// `output.push_frame` calls (see `spawn`) keeps the single-producer
/// invariant intact and — as a side effect — naturally paces the impulse
/// across ticks instead of dumping it all at once.
///
/// Alert chimes ride alongside it on a second, *additive* queue
/// ([`Self::queue_chime`]): a chime is summed onto the live monitor mix
/// rather than replacing it (replacing cut the mix to zero for the chime's
/// length, a step discontinuity at both edges that sounded like a click on
/// the monitored mics), and a chime requested while another is still
/// playing is appended after it instead of truncating it mid-waveform
/// (every chime fades to zero at its ends, so back-to-back chimes stay
/// continuous).
#[derive(Clone, Default)]
pub struct PendingImpulse {
    impulse: Arc<Mutex<VecDeque<f32>>>,
    chime: Arc<Mutex<VecDeque<f32>>>,
}

/// Upper bound on queued chime samples (~0.6 s at 48 kHz) so mashing a
/// preview button can't build an ever-growing backlog; requests past it
/// are dropped.
const MAX_QUEUED_CHIME_SAMPLES: usize = 28_800;

impl PendingImpulse {
    /// Queues an alert chime to be mixed onto the output after anything
    /// already queued; dropped if the backlog is already at the cap.
    pub fn queue_chime(&self, samples: &[f32]) {
        let mut buf = self.chime.lock().unwrap_or_else(|p| p.into_inner());
        if buf.len() + samples.len() <= MAX_QUEUED_CHIME_SAMPLES {
            buf.extend(samples.iter().copied());
        }
    }

    fn take_chime(&self) -> Option<f32> {
        self.chime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    }

    /// Queues `samples` for the tick thread to write out, replacing any
    /// impulse still in flight (a fresh test supersedes a stale one).
    pub fn queue(&self, samples: &[f32]) {
        let mut buf = self.impulse.lock().unwrap_or_else(|p| p.into_inner());
        buf.clear();
        buf.extend(samples.iter().copied());
    }

    fn take_next(&self) -> Option<f32> {
        self.impulse
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    }
}

pub struct EngineThreadHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl EngineThreadHandle {
    /// Signals the thread to stop after its current tick and joins it.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Requests real-time POSIX scheduling (`SCHED_FIFO`, not just top priority
/// within the default timeshare class) for the calling thread. Plain
/// `ThreadPriority::Max` alone stays in whatever scheduling policy the
/// thread already has — a freshly spawned thread defaults to the same
/// normal/timeshare class as everything else, UI rendering included — so
/// under real CPU pressure (e.g. the window-server work during a live
/// window drag) the OS can still starve it for a stretch. `cpal`'s own
/// audio callback runs on a genuinely real-time OS thread and keeps
/// producing/consuming at the hardware rate regardless, so a starved tick
/// thread shows up as input ring overruns (no cushion on that side) while
/// `OutputRings`' watermark compensator quietly masks the same stall as
/// slips instead of audible underruns — i.e. exactly a stall like this is
/// what silently blows through the M1.12 "zero xruns" bar without ever
/// being audible. Falls back to `ThreadPriority::Max` in the default policy
/// if `SCHED_FIFO` can't be obtained (e.g. sandboxed/restricted builds),
/// logging either way rather than failing spawn.
fn elevate_to_realtime() {
    // SCHED_FIFO is a POSIX scheduling policy; thread-priority only exposes
    // `ThreadSchedulePolicy`/`set_thread_priority_and_policy` on cfg(unix)
    // builds. Windows has no equivalent concept, so it goes straight to the
    // same max-priority-in-default-policy fallback used here when SCHED_FIFO
    // can't be obtained.
    #[cfg(unix)]
    {
        use thread_priority::{RealtimeThreadSchedulePolicy, ThreadPriority, ThreadSchedulePolicy};

        let result = thread_priority::set_thread_priority_and_policy(
            thread_priority::thread_native_id(),
            ThreadPriority::Max,
            ThreadSchedulePolicy::Realtime(RealtimeThreadSchedulePolicy::Fifo),
        );
        if let Err(err) = result {
            tracing::warn!(
                "could not get real-time (SCHED_FIFO) scheduling for engine tick thread, falling \
                 back to max priority in the default policy — expect input xruns under CPU \
                 pressure (e.g. window dragging) since this thread can now be starved: {err:?}"
            );
            if let Err(err) = thread_priority::set_current_thread_priority(ThreadPriority::Max) {
                tracing::warn!("could not elevate engine tick thread priority at all: {err:?}");
            }
        }
    }

    #[cfg(not(unix))]
    {
        if let Err(err) =
            thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Max)
        {
            tracing::warn!(
                "could not elevate engine tick thread priority — expect input xruns under CPU \
                 pressure (e.g. window dragging) since this thread can now be starved: {err:?}"
            );
        }
    }
}

/// Fills the tick's replay scratch for every channel in `selection` from its
/// replay ring at absolute time `start` (spec/02 §2.3: the replay cursor
/// feeds the monitor mix instead of the live tap). Reads go through the
/// same-thread `ReplayWriter`s — no cross-thread reader, no synchronization.
/// Missing writers or short reads (the seek aged out of the 300 s window, or
/// the cursor is holding at the live edge) pad with silence, never panic.
fn fill_replay_blocks(
    tick: &mut EngineTick,
    writers: &[Option<ReplayWriter>],
    frozen: Option<&FrozenChannel>,
    selection: &ListenSelection,
    start: u64,
    i16_scratch: &mut [i16],
) {
    match selection {
        ListenSelection::None => {}
        ListenSelection::Solo(channel) => {
            fill_replay_block(tick, writers, frozen, *channel, start, i16_scratch);
        }
        ListenSelection::Multi(trims) => {
            for &channel in trims.keys() {
                fill_replay_block(tick, writers, frozen, channel, start, i16_scratch);
            }
        }
    }
}

fn fill_replay_block(
    tick: &mut EngineTick,
    writers: &[Option<ReplayWriter>],
    frozen: Option<&FrozenChannel>,
    channel: u32,
    start: u64,
    i16_scratch: &mut [i16],
) {
    let Some(block) = tick.replay_block_mut(channel as usize) else {
        return;
    };
    // A frozen channel plays from its snapshot instead of its live ring
    // (`SharedFrozenClip`) — same `read_at` contract, so a seek past either
    // end still pads with silence below rather than wrapping. Only the frozen
    // channel is redirected; anything else in a `Multi` selection keeps
    // playing live.
    let n = match frozen {
        Some((frozen_channel, clip)) if *frozen_channel == channel => {
            clip.read_at(start, i16_scratch)
        }
        _ => writers
            .get(channel as usize)
            .and_then(|w| w.as_ref())
            .map_or(0, |w| w.read_at(start, i16_scratch)),
    };
    for (slot, &sample) in block.iter_mut().zip(i16_scratch[..n].iter()) {
        *slot = i16_to_f32(sample);
    }
    for slot in block[n..].iter_mut() {
        *slot = 0.0;
    }
}

/// Rebuilds this tick's channel->ring fan-out into `refs` (cleared first,
/// same slots reused every tick — no per-tick allocation) from `patch`, and
/// separately records the *distinct device rings* actually mapped to a
/// channel into `drained_device_inputs` (also cleared first).
///
/// The second output exists for [`apply_input_drift_correction`]: every
/// channel with no current patch entry maps to the single shared
/// `silent_ring` in `refs`, so walking `refs` itself to find "the rings this
/// tick drained" would count `silent_ring` once per unpatched channel and,
/// worse, would apply a correction meant for one real device ring to a
/// buffer nothing else reads. `Patch::set`'s own invariant (a device input
/// feeds at most one channel) means `drained_device_inputs` never needs
/// deduplicating — each index it records came from a distinct patch entry.
///
/// The third output, `channel_device_index`, is `refs`' own indexing
/// translated into device-ring space: `channel_device_index[ch]` is
/// `Some(device_index)` when channel `ch` is patched to a real device ring
/// (the same `device_index` that would appear in `drained_device_inputs`),
/// `None` when it falls back to `silent_ring`. `apply_input_drift_correction`
/// needs this (not just `drained_device_inputs`) to know *which channel* the
/// one extra sample it pops from a given device ring belongs to, so it can
/// hand that sample to the right slot of `EngineTick::run_with`'s
/// `extra_lead` (TODO X.27) rather than the ring itself carrying it.
fn fan_out_refs<'a>(
    patch: &Patch,
    channel_count: usize,
    device_rings: &'a [Arc<SampleRing>],
    silent_ring: &'a SampleRing,
    refs: &mut Vec<&'a SampleRing>,
    drained_device_inputs: &mut Vec<usize>,
    channel_device_index: &mut Vec<Option<usize>>,
) {
    refs.clear();
    drained_device_inputs.clear();
    channel_device_index.clear();
    for ch in 0..channel_count {
        let mapped = patch.input_for_channel(ch as u16).and_then(|input| {
            device_rings
                .get(input as usize)
                .map(|ring| (input as usize, ring.as_ref()))
        });
        match mapped {
            Some((device_index, ring)) => {
                refs.push(ring);
                drained_device_inputs.push(device_index);
                channel_device_index.push(Some(device_index));
            }
            None => {
                refs.push(silent_ring);
                channel_device_index.push(None);
            }
        }
    }
}

/// Input-ring drift compensation (TODO X.8, resample mechanism landed under
/// TODO X.27), called once per tick *before* `EngineTick::run_with`'s
/// fixed-size drain, so the correction below is reflected in what that drain
/// actually reads this tick.
///
/// Makes exactly one correction decision per tick — off the single worst-case
/// (highest occupancy fraction) ring among `drained_device_inputs` — and
/// applies it uniformly to every one of those rings, never an independent
/// per-ring watermark machine. That's a hard constraint, not a simplification
/// of convenience: the input rings feed everything downstream (meters, replay
/// writer, decimator, FD, and eventually LTC) off one shared absolute-sample-
/// time clock, and up to 128 channels each crossing their own watermark on a
/// slightly different tick would let channels drift out of phase with each
/// other — cross-channel alignment is load-bearing once LTC/FD land, more so
/// than the sub-sample latency this correction trims. See
/// [`InputDriftCompensator`]'s doc comment for the per-tick decision itself
/// (including why it latches rather than stopping at the watermark) and
/// TODO.md's X.8 entry for the field evidence (ppm arithmetic) that motivated
/// it. `compensator` carries that latch across ticks, so it must be the same
/// instance for the life of the tick thread, not one built per tick.
///
/// **Mechanism (TODO X.27).** On a correcting tick this used to pop the extra
/// sample straight off each device ring and throw it away — a hard splice
/// that measured -28.5 dB THD+N at 1 kHz, almost entirely inharmonic
/// sidebands at the correction's own ~199 Hz repetition rate rather than
/// harmonic distortion (TODO.md's X.26 entry). It still pops exactly one
/// extra sample per drained ring when `InputDriftCompensator::tick` says to —
/// the rate/latch behavior is unchanged — but now hands each popped sample
/// into `pending_lead[ch]` instead of discarding it, keyed to the channel
/// that ring feeds (via `channel_device_index`, from [`fan_out_refs`]) rather
/// than the ring itself. The caller then passes `pending_lead` straight into
/// `EngineTick::run_with`'s `extra_lead` parameter, which prepends it to that
/// channel's normal `block_len` drain and resamples the resulting
/// `block_len + 1` raw samples down to `block_len` via
/// [`mictrace_engine::resample::resample_drop_one`] (Catmull-Rom cubic) —
/// removing the same one sample's worth of time, smoothly, instead of
/// splicing it out at a single point. `pending_lead[ch]` is `None` on a
/// non-correcting tick (the overwhelming majority), which reduces to the
/// original plain `pop_into` path with zero behavior change.
///
/// Must be called with `drained_device_inputs`/`channel_device_index` from
/// [`fan_out_refs`], not a walk over `refs` — see that function's doc comment
/// for why (the shared `silent_ring` trap).
//
// Eight arguments: each is a distinct, individually-owned input/output with
// exactly one production call site (`spawn`'s tick loop) plus a handful of
// direct-unit-test call sites that exercise the decision without a whole
// tick thread — same reasoning as `spawn`'s own `#[allow]` just below in
// this file. `pending_lead` is an output parameter (not returned) to reuse
// the caller's pre-allocated `Vec` across ticks, matching `refs`/
// `drained_device_inputs`/`channel_device_index`'s own convention.
#[allow(clippy::too_many_arguments)]
fn apply_input_drift_correction(
    device_rings: &[Arc<SampleRing>],
    drained_device_inputs: &[usize],
    channel_device_index: &[Option<usize>],
    compensator: &mut InputDriftCompensator,
    block_len: usize,
    stats: &DriftStats,
    live_edge: u64,
    pending_lead: &mut Vec<Option<f32>>,
) {
    pending_lead.clear();
    let was_correcting = compensator.is_correcting();
    // `get` rather than indexing: these indices come from `fan_out_refs`,
    // which already bounds-checked them, but this runs on the tick thread
    // where a panic takes the whole engine down — cheap insurance against a
    // future caller sourcing them some other way.
    let worst = drained_device_inputs
        .iter()
        .filter_map(|&index| device_rings.get(index))
        .map(|ring| (ring.len(), ring.capacity()))
        .max_by(|(len_a, cap_a), (len_b, cap_b)| {
            let frac_a = *len_a as f32 / (*cap_a).max(1) as f32;
            let frac_b = *len_b as f32 / (*cap_b).max(1) as f32;
            frac_a.total_cmp(&frac_b)
        });
    let Some((occupancy, capacity)) = worst else {
        return;
    };
    let discard = compensator.tick(occupancy, capacity, block_len);
    // Published every tick, not just correcting ones, so the readout tracks
    // `is_correcting` going false as promptly as it tracks it going true.
    stats.publish(compensator);
    if was_correcting && !compensator.is_correcting() {
        // A pass just finished on this tick — stamp it with the engine clock
        // so it can be lined up against alert/timeline times, which share
        // that clock (`transport.rs`).
        stats.record_pass_end(live_edge);
    }
    if discard == 0 {
        // `pending_lead` stays empty: `run_with`'s `extra_lead.get(ch)`
        // reads `None` for every channel, which is the original plain-drain
        // path, unchanged.
        return;
    }
    // `InputDriftCompensator::tick` only ever returns 0 or 1 (see its own
    // doc comment: "at most one sample per tick"), so this is a single pass
    // over the channels, uniform across every drained ring in this same
    // tick, not just the worst-case one — see this function's own doc
    // comment for why. A channel that fell back to the shared `silent_ring`
    // (`None` here) gets no lead and no pop, matching
    // `apply_input_drift_correction_never_multiply_drains_the_shared_silent_ring`.
    for &dev_index in channel_device_index {
        let lead = dev_index
            .and_then(|index| device_rings.get(index))
            .and_then(|ring| ring.pop());
        pending_lead.push(lead);
    }
}

/// Spawns T1. `device_rings[i]` is the ring for physical device input `i`;
/// each tick, the patch is consulted to fan those out into `channel_count`
/// logical channels for `EngineTick` (spec/04-data-model.md §Patch: "editing
/// the patch is safe live... applied at the engine-tick fan-out"). An
/// unpatched channel reads a permanently-empty ring, which `EngineTick`
/// already treats as silence. The mixed output goes to `output.push_frame`
/// each tick.
///
/// `replay_writers[ch]` is channel `ch`'s replay ring (created by the host
/// before spawn; `None` disables replay for that channel, e.g. its
/// allocation was refused). The tick thread owns the writers outright —
/// appends *and* playback reads happen here, on this one thread, which is
/// what keeps the replay ring free of cross-thread write/read races. Writers
/// drop when the thread exits; any [`ReplayHandle`](mictrace_engine::replay::ReplayHandle)
/// a caller kept (e.g. for the export worker) keeps the ring's memory alive
/// past that.
///
/// `replay_window_secs` must match the window `replay_writers` were actually
/// created with (M2.2's `--replay-seconds`) — it sizes the decimators',
/// [`LatestWaveforms`]', and [`LatestTimeline`]'s retained history to the
/// same span, so the per-channel scrub window (spec/05 §5.3) can plot
/// exactly what the replay ring still holds instead of a window that runs
/// short or pads with stale zeros.
//
// Ten arguments: each is a distinct, individually-owned wire into the tick
// loop with exactly one production call site (`app.rs`); a bundling struct
// would only move the same ten names one level down. Revisit if T1 grows
// more inputs (LTC lands through M3; the FD/decimator state is owned
// inside the thread and surfaces only as the returned `LatestFd`/
// `LatestWaveforms`/`LatestTimeline`).
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    device_rings: Vec<Arc<SampleRing>>,
    patch: SharedPatch,
    channel_count: usize,
    output: Arc<OutputRings>,
    sample_rate: u32,
    block_len: usize,
    replay_window_secs: u32,
    selection: SharedSelection,
    replay_writers: Vec<Option<ReplayWriter>>,
    transport_control: TransportControl,
    // Per-client audio taps (spec/01 §threads, TODO M4.6) — moved into
    // this thread; the caller keeps its own clone (`ClientAudioTaps` is a
    // shared `Arc`-backed handle) to hand to `NetworkServer::spawn` and to
    // `net::connection`'s insert/remove path. A session with no connected
    // clients (or `--no-network`) still passes an empty table here — see
    // `ClientAudioTaps::mix_tick`'s doc comment for why that's cheap.
    audio_taps: ClientAudioTaps,
    // Live-editable LTC source/override (spec/02 §2.6) — the "LTC lands
    // through M3" seam this argument list's own comment reserved. Shared
    // like `patch`; a session with no LTC source designated passes a
    // default ("off") control and pays one relaxed load per tick.
    ltc_control: SharedLtcControl,
    // The "paused ring" snapshot a Timeline window may be holding (spec/05
    // §5.3) — see `SharedFrozenClip`. Shared like `selection`; a session that
    // never pauses pays one uncontended lock per *replay* tick and nothing at
    // all while listening live.
    frozen_clip: SharedFrozenClip,
) -> (
    EngineThreadHandle,
    LatestMeters,
    TickLoad,
    PendingImpulse,
    LatestTransport,
    LatestWaveforms,
    LatestFd,
    LatestTimeline,
    EngineClock,
    DriftStats,
    LatestLtc,
) {
    let meters = LatestMeters::default();
    let meters_for_thread = meters.clone();
    let waveforms = LatestWaveforms::new(channel_count, replay_window_secs);
    let waveforms_for_thread = waveforms.clone();
    let timeline = LatestTimeline::new(channel_count, replay_window_secs);
    let timeline_for_thread = timeline.clone();
    let latest_fd = LatestFd::default();
    let latest_fd_for_thread = latest_fd.clone();
    let tick_load = TickLoad::default();
    let tick_load_for_thread = tick_load.clone();
    let pending_impulse = PendingImpulse::default();
    let pending_impulse_for_thread = pending_impulse.clone();
    let latest_transport = LatestTransport::default();
    let latest_transport_for_thread = latest_transport.clone();
    let engine_clock = EngineClock::default();
    let engine_clock_for_thread = engine_clock.clone();
    let drift_stats = DriftStats::default();
    let drift_stats_for_thread = drift_stats.clone();
    let latest_ltc = LatestLtc::default();
    let latest_ltc_for_thread = latest_ltc.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = stop.clone();

    let join = std::thread::Builder::new()
        .name("mictrace-engine-tick".into())
        .spawn(move || {
            elevate_to_realtime();

            let mut tick = EngineTick::new(channel_count, block_len, sample_rate);
            // Never pushed to; pop() always returns None, i.e. silence — the
            // stand-in ring for any channel with no current patch entry.
            let silent_ring = SampleRing::new(2);
            let mut refs: Vec<&SampleRing> = Vec::with_capacity(channel_count);
            // Scratch for `fan_out_refs`'s second/third outputs — see that
            // function's doc comment. Reused every tick, same as `refs`.
            let mut drained_device_inputs: Vec<usize> = Vec::with_capacity(channel_count);
            let mut channel_device_index: Vec<Option<usize>> = Vec::with_capacity(channel_count);
            // Lives for the whole thread, not per tick: it carries the
            // correction latch that keeps a pass running past the high
            // watermark down to target (see `InputDriftCompensator`).
            let mut drift_compensator = InputDriftCompensator::new();
            // `apply_input_drift_correction`'s per-channel output (TODO
            // X.27): the one extra sample it popped from a correcting
            // channel's ring this tick, to be resampled rather than
            // discarded — see that function's own doc comment. Reused every
            // tick like `refs`/`drained_device_inputs`, empty (not merely
            // all-`None`) on every non-correcting tick, the overwhelming
            // majority.
            let mut pending_lead: Vec<Option<f32>> = Vec::with_capacity(channel_count);

            let mut writers = replay_writers;
            // Per-channel decimators (spec/02 §2.7), fully sized in `new` so
            // `process_block` never allocates on this thread (M2.5's
            // no_alloc coverage).
            let mut decimators: Vec<ChannelDecimator> = (0..channel_count)
                .map(|ch| {
                    ChannelDecimator::new(ch as u32, sample_rate, block_len, replay_window_secs)
                })
                .collect();
            // Per-channel FD feature extraction + fusion (spec/02 §2.5,
            // TODO M3.15): one `FdChannel`/`FdFusion` pair per channel,
            // fed the same live-drained block the meters/decimator see,
            // every tick — the fusion layer's attack/release hysteresis and
            // `moisture`'s 60 s sliding window are wall-clock integrators
            // that must advance continuously, not something a UI-cadence
            // caller could drive instead (unlike `LatestFd::publish`'s own
            // per-tick-vs-30-Hz choice, computing this *can't* be decoupled
            // from the tick rate). `carrier_present: None` always — no
            // telemetry source is bound to any channel yet (spec/02 §2.5's
            // "optional input"; `mute_stuck` simply never fires without
            // one), matching every other pre-M5.1 telemetry placeholder in
            // this codebase.
            let mut fd_channels: Vec<FdChannel> = (0..channel_count)
                .map(|ch| FdChannel::new(ch as u32, sample_rate))
                .collect();
            let mut fd_fusion: Vec<FdFusion> = (0..channel_count)
                .map(|ch| FdFusion::new(ch as u32))
                .collect();
            let mut fd_scores: Vec<FdScore> = (0..channel_count)
                .map(|ch| FdScore {
                    channel: ch as u32,
                    score: 0.0,
                    moisture: false,
                    alert: false,
                })
                .collect();
            // Fixed per spawn (`block_len`/`sample_rate` never change for a
            // session), so this is computed once rather than every tick.
            let dt_s = block_len as f32 / sample_rate.max(1) as f32;
            // Each tick's per-channel `rms_db`, copied out of `frames`
            // before the FD/decimation loop needs to reborrow `tick`
            // (`frames` ties an exclusive borrow of `tick` to its own
            // lifetime via `run_with`'s `&mut self`, so it can't still be
            // read once something else borrows `tick` again — see the
            // snapshot's own call site).
            let mut rms_snapshot: Vec<f32> = vec![0.0; channel_count];
            let mut transport = Transport::new();
            let mut replay_i16 = vec![0i16; block_len];
            // LTC decode state (spec/02 §2.6, §2.1's "only on the designated
            // LTC channel"). The scratch is sized to drain faster than the
            // callback fills (4 blocks out vs. 1 in per tick), so a ring
            // that accumulated backlog while undesignated — nothing drains
            // an unpatched input's ring until it becomes the LTC source —
            // catches up to the live edge within a few ticks instead of
            // decoding stale audio forever.
            let mut ltc_decoder = LtcDecoder::new(sample_rate);
            let mut ltc_active_source: Option<usize> = None;
            let mut ltc_active_override: Option<Fps> = None;
            let mut ltc_last_frame: Option<LtcFrame> = None;
            let mut ltc_scratch = vec![0.0f32; block_len * 4];
            // The absolute sample clock (u64 samples since engine start,
            // spec/02 §2.3) — one block per tick, shared with the writers'
            // cursors since each gets exactly one block appended per tick.
            let mut live_edge: u64 = writers
                .iter()
                .flatten()
                .map(ReplayWriter::write_cursor)
                .max()
                .unwrap_or(0);

            let mut next_tick = Instant::now();
            let mut next_meter_emit = Instant::now();

            while !stop_for_thread.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                {
                    let patch_guard = patch.lock().unwrap_or_else(|p| p.into_inner());
                    fan_out_refs(
                        &patch_guard,
                        channel_count,
                        &device_rings,
                        &silent_ring,
                        &mut refs,
                        &mut drained_device_inputs,
                        &mut channel_device_index,
                    );
                }
                // Before the tick's own fixed-size drain, so the correction
                // is reflected in what that drain reads this tick — see
                // `apply_input_drift_correction`'s doc comment.
                apply_input_drift_correction(
                    &device_rings,
                    &drained_device_inputs,
                    &channel_device_index,
                    &mut drift_compensator,
                    block_len,
                    &drift_stats_for_thread,
                    live_edge,
                    &mut pending_lead,
                );

                let current_selection = selection.get();
                transport_control.apply_to(&mut transport, live_edge);
                let plan = transport.tick(block_len as u64, live_edge);
                let tap = match plan.source {
                    TapSource::Live => MixTap::Live,
                    TapSource::Silence => MixTap::Silence,
                    TapSource::Replay { start } => {
                        // Read only on the replay path: a session that never
                        // pauses never touches this lock (`SharedFrozenClip`).
                        let frozen = frozen_clip.get();
                        fill_replay_blocks(
                            &mut tick,
                            &writers,
                            frozen.as_ref(),
                            &current_selection,
                            start,
                            &mut replay_i16,
                        );
                        MixTap::Replay
                    }
                };
                let (frames, mix) =
                    tick.run_with(&refs, &current_selection, tap, plan.fade, &pending_lead);

                // Copies each channel's `rms_db` out of `frames` right away,
                // before anything below needs to reborrow `tick` (see
                // `rms_snapshot`'s own doc comment) — `FdFusion::process`
                // needs it (spec/02 §2.5's `moisture` reads the host's
                // block RMS rather than computing a second one), but by the
                // time the FD/decimation loop runs, `frames` can no longer
                // be read.
                for (ch, frame) in frames.iter().enumerate() {
                    if let Some(slot) = rms_snapshot.get_mut(ch) {
                        *slot = frame.rms_db;
                    }
                }

                // A queued latency-test impulse takes priority over the real
                // mix, sample-for-sample, until it's drained — see
                // `PendingImpulse`'s doc comment for why this is the tick
                // thread's job rather than a second thread writing directly.
                for &frame in mix {
                    match pending_impulse_for_thread.take_next() {
                        Some(sample) => output.push_frame([sample, sample]),
                        None => match pending_impulse_for_thread.take_chime() {
                            Some(c) => output.push_frame([
                                (frame[0] + c).clamp(-1.0, 1.0),
                                (frame[1] + c).clamp(-1.0, 1.0),
                            ]),
                            None => output.push_frame(frame),
                        },
                    }
                }

                let now = Instant::now();
                if now >= next_meter_emit {
                    meters_for_thread.publish(frames);
                    latest_transport_for_thread.publish(TransportSnapshot {
                        state: transport.state(),
                        live_edge,
                    });
                    next_meter_emit = now + METER_EMIT_INTERVAL;
                }

                // Per-client audio taps (spec/01 §threads, spec/02 §2.8,
                // spec/03 §3.4, TODO M4.6): mix this tick's freshly drained
                // live blocks into each connected client's mono monitor mix
                // and push it into that client's ring for the T3 encoder
                // task to pop. `frames`/`mix`'s borrow of `tick` has already
                // ended above (their last use was the meter publish/output
                // loop just before this), so `&tick` is free to reborrow
                // here -- same pattern the replay-write and FD/decimation
                // loops below rely on.
                audio_taps.mix_tick(&tick);

                // Replay write path (spec/02 §2.1): append each channel's
                // just-drained block. After `run_with` returns, its borrows
                // have ended, so `channel_block` is free to re-borrow.
                for (ch, writer) in writers.iter_mut().enumerate() {
                    if let Some(writer) = writer {
                        writer.append(tick.channel_block(ch));
                    }
                }

                // FD + decimation (spec/02 §2.5, §2.7): the card waveform,
                // card FD sparkline, and Timeline window's level/FD lanes
                // all see the same live drained block the meters and replay
                // ring saw — the grid keeps showing *live* even while a
                // listener is in replay (spec/05 §5.4). Each channel's fused
                // FD score is computed first (it needs this tick's meter
                // `rms_db`, already available in `frames`) and fed straight
                // into the decimator's `fd_score` parameter so it joins the
                // same 1 Hz timeline point as RMS/peak (TODO M3.15).
                // Completed waveform columns/timeline points publish
                // immediately; they arrive at ~60/s and ~1/s per channel
                // respectively, so both are already self-paced — no 30 Hz
                // decoupling needed (`LatestFd` below is the one that
                // deliberately skips it in the other direction — every
                // tick, not just on completion — see its own doc comment).
                for ch in 0..channel_count {
                    let block = tick.channel_block(ch);
                    let features = fd_channels[ch].process_block(block, None);
                    let score = fd_fusion[ch].process(&features, rms_snapshot[ch], dt_s);
                    fd_scores[ch] = score;
                    let decimated = decimators[ch].process_block(block, score.score);
                    if !decimated.columns.is_empty() {
                        waveforms_for_thread.append(ch, decimated.first_column, decimated.columns);
                    }
                    if !decimated.points.is_empty() {
                        timeline_for_thread.append(ch, decimated.first_point, decimated.points);
                    }
                }
                latest_fd_for_thread.publish(&fd_scores);

                // LTC decode (spec/02 §2.6): run the designated device
                // input's samples through the streaming decoder. All
                // branches are allocation-free — `LtcDecoder::new` on a
                // source change is a handful of scalars, not a heap
                // construction — so this obeys the tick thread's own RT
                // rules despite living behind a per-tick settings read.
                let ltc_source = ltc_control.source();
                if ltc_source != ltc_active_source {
                    // Fresh decoder per source: bit-clock/sync state from
                    // the previous input must not bleed into the new one.
                    ltc_decoder = LtcDecoder::new(sample_rate);
                    ltc_decoder.set_fps_override(ltc_active_override);
                    ltc_active_source = ltc_source;
                    ltc_last_frame = None;
                }
                let ltc_override = ltc_control.fps_override_value();
                if ltc_override != ltc_active_override {
                    ltc_active_override = ltc_override;
                    ltc_decoder.set_fps_override(ltc_override);
                }
                if let Some(input) = ltc_source {
                    let decoded = if let Some(ch) =
                        channel_device_index.iter().position(|d| *d == Some(input))
                    {
                        // The LTC input is also patched to a channel: its
                        // samples were already drained into that channel's
                        // live block this tick (draining the ring again
                        // would fight the fan-out for the same SPSC
                        // consumer side), so decode the block. Stays live
                        // even while a listener scrubs replay — channel
                        // blocks are always the live drain (spec/05 §5.4).
                        ltc_decoder.process_block(tick.channel_block(ch))
                    } else if let Some(ring) = device_rings.get(input) {
                        // Unpatched (the recommended designation): nothing
                        // else consumes this ring, so drain whatever has
                        // arrived — self-pacing against callback-vs-tick
                        // drift, since a fixed-size drain would slowly lag
                        // or starve.
                        let mut n = 0;
                        while n < ltc_scratch.len() {
                            match ring.pop() {
                                Some(sample) => {
                                    ltc_scratch[n] = sample;
                                    n += 1;
                                }
                                None => break,
                            }
                        }
                        ltc_decoder.process_block(&ltc_scratch[..n])
                    } else {
                        // Designated input beyond the device's channel
                        // count (e.g. the show file moved to a smaller
                        // interface): nothing to decode; the stale `None`
                        // publish below reads as "no signal", which is
                        // true.
                        None
                    };
                    if decoded.is_some() {
                        ltc_last_frame = decoded;
                    }
                    latest_ltc_for_thread.publish(ltc_last_frame);
                } else {
                    latest_ltc_for_thread.publish(None);
                }

                live_edge += block_len as u64;
                // Published every tick, unconditionally — see
                // `EngineClock`'s own doc comment for why this doesn't wait
                // for the 30 Hz `next_meter_emit` gate the way
                // `LatestTransport` does.
                engine_clock_for_thread.publish(live_edge);

                // TODO X.37: recorded here, immediately before the sleep
                // arithmetic, so the histogram/percentiles/over-budget count
                // cover everything between deadlines — the ring drain,
                // `EngineTick::run`, output push, `audio_taps.mix_tick`, the
                // replay `append` loop, and the entire FD + decimation loop
                // above, not just the drain/meter/output portion this used
                // to stop measuring after. See `TickLoad`'s own doc comment.
                tick_load_for_thread.record(tick_start.elapsed());

                next_tick += TICK_INTERVAL;
                let now = Instant::now();
                if next_tick > now {
                    std::thread::sleep(next_tick - now);
                } else {
                    // Fell behind (e.g. a scheduler hiccup); resync instead
                    // of spinning to catch up all at once. TODO X.37: this is
                    // the scheduling-deficit "forgiveness" branch — it
                    // discards `now - next_tick` of schedule rather than
                    // trying to catch up, which is the right call (see the
                    // comment above), but it used to be invisible: a tick
                    // whose overrun happened in the part of the loop
                    // `tick_load` didn't cover yet was both forgiven here and
                    // reported as under budget by the (then-partial) load
                    // histogram. Counted directly so it stays correct
                    // regardless of where `record` sits.
                    tick_load_for_thread.record_deficit(now - next_tick);
                    next_tick = now;
                }
            }
        })
        .expect("failed to spawn engine tick thread");

    (
        EngineThreadHandle {
            stop,
            join: Some(join),
        },
        meters,
        tick_load,
        pending_impulse,
        latest_transport,
        waveforms,
        latest_fd,
        timeline,
        engine_clock,
        drift_stats,
        latest_ltc,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_engine::ring::SampleRing;

    #[test]
    fn latest_meters_publishes_and_snapshots() {
        let meters = LatestMeters::default();
        assert!(meters.snapshot().is_empty());
        let frames = vec![MeterFrame {
            channel: 0,
            rms_db: -20.0,
            peak_db: -10.0,
            clip: false,
        }];
        meters.publish(&frames);
        assert_eq!(meters.snapshot(), frames);
    }

    #[test]
    fn shared_selection_round_trips() {
        let selection = SharedSelection::default();
        assert_eq!(selection.get(), ListenSelection::None);
        selection.set(ListenSelection::solo(5));
        assert_eq!(selection.get(), ListenSelection::Solo(5));
    }

    #[test]
    fn tick_load_records_and_reports_fraction() {
        let load = TickLoad::default();
        assert_eq!(load.last_duration(), Duration::ZERO);
        load.record(TICK_INTERVAL / 2);
        assert!((load.load_fraction() - 0.5).abs() < 1e-6);
    }

    // --- TODO X.25: tick-load peak/average/percentiles/over-budget count.
    // These test the histogram/aggregate machinery directly (not through the
    // UI, which only formats what `TickLoad` already computed) — same
    // rationale as the X.8 `apply_input_drift_correction` tests above.

    #[test]
    fn tick_load_bucket_index_and_upper_bound_are_inverse_and_conservative() {
        // A handful of known nanosecond values, checked against the bucket
        // they land in and that the bucket's reported upper bound is (a)
        // strictly greater than the value that produced it (conservative:
        // never understates) and (b) within the documented worst-case 25%
        // relative error (`1 / TICK_LOAD_HISTOGRAM_SUBBUCKETS`).
        for &ns in &[1u64, 2, 1_000, 5_000_000, 5_000_001, 134_217_727] {
            let bucket = tick_load_bucket_index(ns);
            assert!(bucket < TICK_LOAD_HISTOGRAM_BUCKETS);
            let upper = tick_load_bucket_upper_bound_ns(bucket);
            assert!(
                upper >= ns,
                "bucket upper bound must never understate the value that produced it \
                 (ns={ns}, upper={upper})"
            );
            // Worst case (subbucket 0 of an octave): lower = upper * N/(N+1),
            // i.e. (upper-lower)/lower = 1/N = 25% at N=4. `0.99` is slack
            // for integer-division rounding, not a looser bound.
            let n = f64::from(TICK_LOAD_HISTOGRAM_SUBBUCKETS);
            let lower = upper as f64 * n / (n + 1.0);
            assert!(
                ns as f64 >= lower * 0.99,
                "value {ns} fell further than the documented ~25% bucket width below \
                 its reported upper bound {upper}"
            );
        }
    }

    #[test]
    fn tick_load_bucket_index_clamps_absurdly_large_durations_into_the_top_bucket() {
        let top = TICK_LOAD_HISTOGRAM_BUCKETS - 1;
        assert_eq!(tick_load_bucket_index(u64::MAX), top);
        assert_eq!(tick_load_bucket_index(1_000_000_000_000), top); // 1000s, absurd for a tick
                                                                    // Sanity: the *last valid, non-clamped* octave (26) must NOT clamp
                                                                    // early -- only octave 27 and beyond should hit the top bucket.
        let last_valid_octave_start = 1u64 << (TICK_LOAD_HISTOGRAM_OCTAVES - 1); // 2^26
        assert_ne!(
            tick_load_bucket_index(last_valid_octave_start),
            top,
            "the last real octave must still get its own bucket, not clamp early"
        );
        let first_clamped_octave_start = 1u64 << TICK_LOAD_HISTOGRAM_OCTAVES; // 2^27
        assert_eq!(
            tick_load_bucket_index(first_clamped_octave_start),
            top,
            "the first out-of-range octave must clamp into the top bucket"
        );
    }

    #[test]
    fn tick_load_bucket_index_never_panics_on_zero() {
        // `ns == 0` is the one input that can't take `leading_zeros`-based
        // log2 (undefined for 0) — must be handled explicitly, not just
        // happen not to panic today.
        assert_eq!(tick_load_bucket_index(0), 0);
    }

    #[test]
    fn tick_load_over_budget_count_is_exact_and_boundary_equal_does_not_count() {
        let load = TickLoad::default();
        load.record(TICK_INTERVAL - Duration::from_nanos(1)); // just under: not over
        load.record(TICK_INTERVAL); // exactly on the budget: not over -- the
                                    // budget is a ceiling the tick is
                                    // allowed to reach, not a floor it must
                                    // stay strictly under.
        load.record(TICK_INTERVAL + Duration::from_nanos(1)); // just over: over
        load.record(TICK_INTERVAL * 3); // way over: over
        assert_eq!(
            load.over_budget_count(),
            2,
            "only the two ticks that strictly exceeded TICK_INTERVAL must count"
        );
        assert_eq!(load.tick_count(), 4);
    }

    #[test]
    fn tick_load_average_and_peak_track_a_known_distribution() {
        let load = TickLoad::default();
        // 990 fast ticks at 0.05ms, 10 slow ones at 8ms -- mirrors the field
        // scenario this exists for: rare multi-ms stalls diluted to near
        // nothing by an average over mostly-healthy ticks.
        for _ in 0..990 {
            load.record(Duration::from_micros(50));
        }
        for _ in 0..10 {
            load.record(Duration::from_millis(8));
        }
        assert_eq!(load.tick_count(), 1000);
        assert_eq!(load.peak_duration(), Duration::from_millis(8));
        let avg_ms = load.average_duration().as_secs_f64() * 1000.0;
        // (990*0.05 + 10*8) / 1000 = 0.1295 ms -- reads as "basically
        // nothing," which is exactly the blind spot a mean alone has.
        assert!(
            (avg_ms - 0.1295).abs() < 0.001,
            "average should be ~0.13ms, got {avg_ms}"
        );
        assert!(
            avg_ms < 1.0,
            "average must stay far below the 8ms stall size -- that's the whole point of also \
             having percentiles"
        );
    }

    #[test]
    fn tick_load_percentiles_surface_a_rare_stall_a_mean_would_hide() {
        let load = TickLoad::default();
        for _ in 0..990 {
            load.record(Duration::from_micros(50)); // fast, healthy ticks
        }
        for _ in 0..10 {
            load.record(Duration::from_millis(8)); // rare stalls: exactly 1%
        }
        // p50 must land among the 990 fast ticks -- nowhere near the stalls.
        let p50 = load
            .percentile_duration(0.50)
            .expect("must have data after 1000 recorded ticks");
        assert!(
            p50 < Duration::from_millis(1),
            "p50 should read from the fast 99%, got {p50:?}"
        );
        // The slow ticks are exactly the top 1% (indices 991..1000 of 1000),
        // so p99 (target = ceil(1000*0.99) = 990) sits right at the
        // boundary and may land on either side depending on ordering within
        // the target bucket; p99.9 (target = 999) must land in the slow
        // bucket -- one of only 10/1000 = 1% of ticks, comfortably past the
        // 99.9th.
        let p999 = load
            .percentile_duration(0.999)
            .expect("must have data after 1000 recorded ticks");
        assert!(
            p999 >= Duration::from_millis(8),
            "p99.9 must surface the rare 8ms stall a plain mean hides entirely, got {p999:?}"
        );
        // Reported value is a bucket upper bound, so it must never
        // understate the true 8ms stall it's reporting on.
        assert!(p999.as_nanos() as u64 >= 8_000_000);
    }

    #[test]
    fn tick_load_percentile_duration_is_none_before_any_tick_recorded() {
        let load = TickLoad::default();
        assert_eq!(load.percentile_duration(0.5), None);
    }

    #[test]
    fn tick_load_reset_zeroes_everything() {
        let load = TickLoad::default();
        load.record(TICK_INTERVAL * 2); // one over-budget, high-load tick
        assert_eq!(load.tick_count(), 1);
        assert!(load.peak_duration() > Duration::ZERO);
        assert_eq!(load.over_budget_count(), 1);
        assert!(load.percentile_duration(0.5).is_some());
        load.record_deficit(Duration::from_millis(3));
        assert_eq!(load.deficit_count(), 1);

        load.reset();

        assert_eq!(load.tick_count(), 0);
        assert_eq!(load.last_duration(), Duration::ZERO);
        assert_eq!(load.peak_duration(), Duration::ZERO);
        assert_eq!(load.average_duration(), Duration::ZERO);
        assert_eq!(load.over_budget_count(), 0);
        assert_eq!(
            load.percentile_duration(0.5),
            None,
            "histogram must be zeroed too, not just the scalar counters"
        );
        assert_eq!(
            load.deficit_count(),
            0,
            "deficit counters must be zeroed by the same reset as everything else (TODO X.37)"
        );
        assert_eq!(load.deficit_cumulative(), Duration::ZERO);
        assert_eq!(load.deficit_max(), Duration::ZERO);
    }

    // --- TODO X.37: scheduling-deficit ("forgiveness branch") counters.

    #[test]
    fn tick_load_deficit_starts_at_zero_and_a_normal_tick_does_not_move_it() {
        let load = TickLoad::default();
        // A perfectly healthy tick only ever calls `record`, never
        // `record_deficit` -- confirm the counters stay untouched by that
        // alone, matching the loop body where `record_deficit` is called
        // exclusively from the `next_tick = now` branch.
        load.record(TICK_INTERVAL / 2);
        assert_eq!(load.deficit_count(), 0);
        assert_eq!(load.deficit_cumulative(), Duration::ZERO);
        assert_eq!(load.deficit_max(), Duration::ZERO);
    }

    #[test]
    fn tick_load_deficit_counts_cumulative_and_max() {
        let load = TickLoad::default();
        load.record_deficit(Duration::from_millis(2));
        load.record_deficit(Duration::from_millis(7));
        load.record_deficit(Duration::from_millis(1));
        assert_eq!(load.deficit_count(), 3);
        assert_eq!(load.deficit_cumulative(), Duration::from_millis(10));
        assert_eq!(
            load.deficit_max(),
            Duration::from_millis(7),
            "max must track the largest single discard, not the running sum"
        );
    }

    // Regression coverage for the output-ring producer race fix: the
    // latency test used to write its impulse directly to `OutputRings` from
    // its own thread, racing the tick thread's real-time writes there every
    // tick. `PendingImpulse` exists so the tick thread stays the sole
    // producer — these tests lock in its queue/drain contract, which
    // `spawn`'s tick loop (see `take_next` in the loop body) depends on.
    #[test]
    fn pending_impulse_drains_in_order() {
        let pending = PendingImpulse::default();
        pending.queue(&[1.0, 2.0, 3.0]);
        assert_eq!(pending.take_next(), Some(1.0));
        assert_eq!(pending.take_next(), Some(2.0));
        assert_eq!(pending.take_next(), Some(3.0));
        assert_eq!(pending.take_next(), None);
    }

    #[test]
    fn pending_impulse_queue_replaces_whatever_was_still_in_flight() {
        let pending = PendingImpulse::default();
        pending.queue(&[1.0, 2.0, 3.0]);
        pending.take_next(); // partially drain, as the tick loop would mid-test
        pending.queue(&[9.0, 9.0]); // a fresh test run supersedes the stale one
        assert_eq!(pending.take_next(), Some(9.0));
        assert_eq!(pending.take_next(), Some(9.0));
        assert_eq!(pending.take_next(), None);
    }

    #[test]
    fn pending_chime_appends_instead_of_truncating_and_is_capped() {
        let pending = PendingImpulse::default();
        pending.queue_chime(&[1.0, 2.0]);
        pending.take_chime(); // mid-chime
        pending.queue_chime(&[3.0]);
        assert_eq!(pending.take_chime(), Some(2.0));
        assert_eq!(pending.take_chime(), Some(3.0));
        assert_eq!(pending.take_chime(), None);
        pending.queue_chime(&vec![0.0; MAX_QUEUED_CHIME_SAMPLES]);
        pending.queue_chime(&[1.0]); // over the cap: dropped
        assert_eq!(
            pending.chime.lock().unwrap().len(),
            MAX_QUEUED_CHIME_SAMPLES
        );
    }

    fn column(min: f32, max: f32) -> WaveformColumn {
        WaveformColumn { min, max }
    }

    #[test]
    fn latest_waveforms_snapshot_is_oldest_first_with_silent_left_padding() {
        let waveforms = LatestWaveforms::new(1, CARD_WAVEFORM_SECS);
        waveforms.append(0, 0, &[column(-0.3, 0.1), column(-0.1, 0.7)]);

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, 2);
        assert_eq!(out.len(), CARD_WAVEFORM_COLUMNS);
        // Right edge = now: the two published columns are the newest two.
        assert_eq!(out[CARD_WAVEFORM_COLUMNS - 2], column(-0.3, 0.1));
        assert_eq!(out[CARD_WAVEFORM_COLUMNS - 1], column(-0.1, 0.7));
        // Everything older than the session reads as the silent baseline.
        assert!(out[..CARD_WAVEFORM_COLUMNS - 2]
            .iter()
            .all(|c| *c == column(0.0, 0.0)));
    }

    #[test]
    fn latest_waveforms_window_wraps_and_keeps_only_the_newest_columns() {
        let waveforms = LatestWaveforms::new(1, CARD_WAVEFORM_SECS);
        let total = CARD_WAVEFORM_COLUMNS as u64 + 5;
        for i in 0..total {
            let v = i as f32 / total as f32;
            waveforms.append(0, i, &[column(-v, v)]);
        }

        let mut out = Vec::new();
        let end = waveforms.snapshot_channel(0, &mut out);
        assert_eq!(end, total);
        assert_eq!(out.len(), CARD_WAVEFORM_COLUMNS);
        // Oldest surviving column is absolute index 5; newest is total - 1.
        assert_eq!(out[0], column(-(5.0 / total as f32), 5.0 / total as f32));
        let newest = (total - 1) as f32 / total as f32;
        assert_eq!(out[CARD_WAVEFORM_COLUMNS - 1], column(-newest, newest));
    }

    #[test]
    fn latest_waveforms_unknown_channel_reads_empty() {
        let waveforms = LatestWaveforms::new(1, CARD_WAVEFORM_SECS);
        // Stale contents must be cleared even when the channel is unknown.
        let mut out = vec![column(1.0, 1.0)];
        assert_eq!(waveforms.snapshot_channel(7, &mut out), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn latest_waveforms_channel_count_matches_new() {
        let waveforms = LatestWaveforms::new(5, CARD_WAVEFORM_SECS);
        assert_eq!(waveforms.channel_count(), 5);
    }

    #[test]
    fn columns_since_returns_channel_major_layout_and_end() {
        let waveforms = LatestWaveforms::new(2, CARD_WAVEFORM_SECS);
        waveforms.append(0, 0, &[column(-0.1, 0.1), column(-0.2, 0.2)]);
        waveforms.append(1, 0, &[column(-0.3, 0.3), column(-0.4, 0.4)]);

        let mut out = Vec::new();
        let end = waveforms.columns_since(0, 10, &mut out);
        assert_eq!(end, 2);
        // Channel-major: channel 0's 2 columns, then channel 1's 2.
        assert_eq!(
            out,
            vec![
                column(-0.1, 0.1),
                column(-0.2, 0.2),
                column(-0.3, 0.3),
                column(-0.4, 0.4),
            ]
        );
    }

    #[test]
    fn columns_since_caps_the_copy_at_max_cols_but_still_reports_the_true_end() {
        let waveforms = LatestWaveforms::new(1, CARD_WAVEFORM_SECS);
        for i in 0..10u64 {
            waveforms.append(0, i, &[column(-(i as f32), i as f32)]);
        }

        let mut out = Vec::new();
        let end = waveforms.columns_since(0, 3, &mut out);
        assert_eq!(end, 10, "end reflects the true backlog, not the copy cap");
        assert_eq!(
            out,
            vec![column(0.0, 0.0), column(-1.0, 1.0), column(-2.0, 2.0)]
        );
    }

    #[test]
    fn columns_since_reads_evicted_columns_as_silent() {
        // A 1 s window (60 columns) so eviction is reachable without a huge loop.
        let waveforms = LatestWaveforms::new(1, 1);
        let total = 70u64;
        for i in 0..total {
            waveforms.append(0, i, &[column(-1.0, 1.0)]);
        }

        // Column 0 is long since evicted (window only retains the newest 60).
        let mut out = Vec::new();
        let end = waveforms.columns_since(0, 5, &mut out);
        assert_eq!(end, total);
        assert_eq!(
            out,
            vec![column(0.0, 0.0); 5],
            "columns older than the retained window must read as silent, not stale wrapped data"
        );
    }

    #[test]
    fn columns_since_end_is_the_min_across_channels_not_the_max() {
        let waveforms = LatestWaveforms::new(2, CARD_WAVEFORM_SECS);
        waveforms.append(0, 0, &[column(-1.0, 1.0); 10]);
        waveforms.append(1, 0, &[column(-1.0, 1.0); 4]);

        let mut out = Vec::new();
        let end = waveforms.columns_since(0, 100, &mut out);
        assert_eq!(end, 4, "a column isn't ready until every channel has it");
        // Only 4 columns' worth per channel should have been copied.
        assert_eq!(out.len(), 2 * 4);
    }

    #[test]
    fn columns_since_before_any_publish_returns_empty_with_zero_end() {
        let waveforms = LatestWaveforms::new(2, CARD_WAVEFORM_SECS);
        let mut out = vec![column(1.0, 1.0)];
        let end = waveforms.columns_since(0, 10, &mut out);
        assert_eq!(end, 0);
        assert!(out.is_empty());
    }

    fn fd_score(channel: u32, score: f32) -> FdScore {
        FdScore {
            channel,
            score,
            moisture: false,
            alert: score > 60.0,
        }
    }

    #[test]
    fn latest_fd_publishes_and_snapshots() {
        let latest = LatestFd::default();
        assert!(latest.snapshot().is_empty());
        let scores = vec![fd_score(0, 12.5), fd_score(1, 87.0)];
        latest.publish(&scores);
        assert_eq!(latest.snapshot(), scores);
    }

    #[test]
    fn latest_fd_publish_overwrites_the_previous_tick_rather_than_accumulating() {
        let latest = LatestFd::default();
        latest.publish(&[fd_score(0, 12.5)]);
        latest.publish(&[fd_score(0, 99.0), fd_score(1, 1.0)]);
        assert_eq!(latest.snapshot(), vec![fd_score(0, 99.0), fd_score(1, 1.0)]);
    }

    fn point(rms_db: f32, peak_db: f32, fd_score: f32) -> TimelinePoint {
        TimelinePoint {
            rms_db,
            peak_db,
            fd_score,
        }
    }

    #[test]
    fn latest_timeline_snapshot_is_oldest_first_with_silent_left_padding() {
        let timeline = LatestTimeline::new(1, 4);
        timeline.append(0, 0, &[point(-10.0, -5.0, 20.0), point(-8.0, -4.0, 65.0)]);

        let mut out = Vec::new();
        let end = timeline.snapshot_channel(0, &mut out);
        assert_eq!(end, 2);
        assert_eq!(out.len(), 4);
        // Right edge = now: the two published points are the newest two.
        assert_eq!(out[2], point(-10.0, -5.0, 20.0));
        assert_eq!(out[3], point(-8.0, -4.0, 65.0));
        // Everything older than the session reads as the silent baseline —
        // including a `fd_score` of 0.0, the "no fault" default.
        assert!(out[..2].iter().all(|p| *p == SILENT_TIMELINE_POINT));
    }

    #[test]
    fn latest_timeline_window_wraps_and_keeps_only_the_newest_points() {
        let timeline = LatestTimeline::new(1, 4);
        let total = 7u64;
        for i in 0..total {
            timeline.append(0, i, &[point(0.0, 0.0, i as f32)]);
        }

        let mut out = Vec::new();
        let end = timeline.snapshot_channel(0, &mut out);
        assert_eq!(end, total);
        assert_eq!(out.len(), 4);
        // Oldest surviving point is absolute index 3; newest is 6.
        assert_eq!(out[0].fd_score, 3.0);
        assert_eq!(out[3].fd_score, 6.0);
    }

    #[test]
    fn latest_timeline_unknown_channel_reads_empty() {
        let timeline = LatestTimeline::new(1, 4);
        // Stale contents must be cleared even when the channel is unknown.
        let mut out = vec![point(1.0, 1.0, 1.0)];
        assert_eq!(timeline.snapshot_channel(7, &mut out), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn latest_timeline_latest_row_reads_silent_before_anything_publishes() {
        let timeline = LatestTimeline::new(2, 4);
        let (index, points) = timeline.latest_row();
        assert_eq!(index, 0);
        assert_eq!(points, vec![SILENT_TIMELINE_POINT; 2]);
    }

    #[test]
    fn latest_timeline_latest_row_returns_each_channels_newest_point_only() {
        let timeline = LatestTimeline::new(2, 4);
        timeline.append(0, 0, &[point(-10.0, -5.0, 1.0), point(-9.0, -4.0, 2.0)]);
        timeline.append(1, 0, &[point(-20.0, -15.0, 3.0)]);

        let (index, points) = timeline.latest_row();
        // Channel 0 published through absolute index 2, channel 1 only
        // through index 1 -- the row's index is the highest of the two, and
        // each channel still contributes only its own newest point.
        assert_eq!(index, 2);
        assert_eq!(
            points,
            vec![point(-9.0, -4.0, 2.0), point(-20.0, -15.0, 3.0)]
        );
    }

    #[test]
    fn spawn_publishes_card_waveform_columns() {
        // A loud alternating signal: the first completed column (800 drained
        // samples at 48 kHz) must show both extremes.
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(8192))];
        for i in 0..4800 {
            device_rings[0].push(if i % 2 == 0 { 0.8 } else { -0.8 });
        }
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));

        let (
            handle,
            _meters,
            _tick_load,
            _pending_impulse,
            _transport,
            waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            SharedSelection::default(),
            vec![],
            TransportControl::default(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        // Wait (bounded) for the tick thread to complete and publish a column.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut columns = Vec::new();
        let mut loud = false;
        while !loud && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            waveforms.snapshot_channel(0, &mut columns);
            loud = columns.iter().any(|c| c.max > 0.5 && c.min < -0.5);
        }
        handle.stop();

        assert!(
            loud,
            "the tick thread should have published a waveform column showing the signal"
        );
        assert_eq!(columns.len(), CARD_WAVEFORM_COLUMNS);
    }

    #[test]
    fn spawn_decodes_ltc_from_an_unpatched_designated_input() {
        use mictrace_engine::ltc::{encode_frames, LtcTimecode};

        // Input 0 is the one patched (silent) mic channel; input 1 carries
        // LTC and is deliberately NOT patched — the recommended designation
        // (spec/02 §2.6), exercising the tick loop's direct ring drain.
        let sample_rate = 48_000u32;
        let fps = Fps::Fps25;
        let samples_per_bit = sample_rate as f32 / (fps.nominal() * 80.0);
        let mut frames = Vec::new();
        let mut tc = LtcTimecode {
            hours: 10,
            minutes: 20,
            seconds: 30,
            frames: 0,
        };
        for _ in 0..50 {
            frames.push((tc, 0));
            tc = tc.increment(fps, false);
        }
        let signal = encode_frames(&frames, false, samples_per_bit, 0.5, false);

        let ltc_ring = Arc::new(SampleRing::new(1 << 17));
        for &sample in &signal {
            ltc_ring.push(sample);
        }
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(8192)), ltc_ring];
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));
        let ltc_control = SharedLtcControl::default();
        ltc_control.set(Some(1), None);

        let (
            handle,
            _meters,
            _tick_load,
            _pending_impulse,
            _transport,
            _waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            sample_rate,
            240,
            CARD_WAVEFORM_SECS,
            SharedSelection::default(),
            vec![],
            TransportControl::default(),
            ClientAudioTaps::new(240),
            ltc_control,
            SharedFrozenClip::default(),
        );

        // Wait (bounded) for the tick thread to drain the ring far enough
        // for the decoder to lock and publish a fresh (non-freewheel) frame.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frame = None;
        while frame.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            frame = latest_ltc
                .snapshot()
                .filter(|f| f.locked && f.age_frames == 0);
        }
        handle.stop();

        let frame = frame.expect("LatestLtc never published a locked, freshly-decoded frame");
        assert_eq!(frame.fps, fps);
        assert_eq!(frame.hms_f.hours, 10);
        assert_eq!(frame.hms_f.minutes, 20);
    }

    /// TODO M3.15's own wiring test: the tick loop must actually run FD
    /// feature extraction + fusion on the live block and join the result
    /// into both `LatestFd` (every tick) and the decimator's 1 Hz timeline
    /// series (`LatestTimeline`), not just leave those structures at their
    /// all-zero defaults. A sustained DC bias — no legitimate program audio
    /// has one — drives the `dc_offset` feature (and therefore the fused
    /// score) toward its saturation point deterministically and keeps it
    /// there for as long as the signal persists, unlike an edge-triggered
    /// feature (`dropout`, clicks) whose exact timing within the bounded
    /// wait below would be harder to pin down.
    #[test]
    fn spawn_publishes_a_nonzero_fd_score_and_a_matching_timeline_point() {
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(1 << 17))];
        for _ in 0..96_000u32 {
            device_rings[0].push(0.3);
        }
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));

        let (
            handle,
            _meters,
            _tick_load,
            _pending_impulse,
            _transport,
            _waveforms,
            fd,
            timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            240,
            2,
            SharedSelection::default(),
            vec![],
            TransportControl::default(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut points = Vec::new();
        let mut nonzero_score = false;
        while !nonzero_score && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            timeline.snapshot_channel(0, &mut points);
            nonzero_score = points.iter().any(|p| p.fd_score > 0.0);
        }
        let scores = fd.snapshot();
        handle.stop();

        assert!(
            nonzero_score,
            "a sustained DC-biased signal should drive a timeline point's fd_score above zero"
        );
        assert_eq!(
            scores.len(),
            1,
            "LatestFd should have one entry per channel"
        );
        assert_eq!(scores[0].channel, 0);
        assert!(
            scores[0].score > 0.0 && scores[0].score.is_finite(),
            "got {}",
            scores[0].score
        );
    }

    #[test]
    fn spawn_runs_ticks_and_stops_cleanly() {
        let device_rings: Vec<Arc<SampleRing>> =
            (0..2).map(|_| Arc::new(SampleRing::new(1024))).collect();
        for ring in &device_rings {
            for i in 0..480 {
                ring.push((i as f32 * 0.01).sin() * 0.2);
            }
        }
        let mut patch = Patch::new();
        patch.map_one_to_one(2);
        let patch = Arc::new(Mutex::new(patch));

        let output = Arc::new(OutputRings::new(1024));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));

        let (
            handle,
            meters,
            _tick_load,
            _pending_impulse,
            _transport,
            _waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            2,
            output.clone(),
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            selection,
            vec![],
            TransportControl::default(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        // Give it a few tick intervals to actually run.
        std::thread::sleep(TICK_INTERVAL * 10);
        handle.stop();

        // Something must have made it to the output ring and/or the meters.
        assert!(output.pop_frame() != [0.0, 0.0] || !meters.snapshot().is_empty());
    }

    /// TODO M4.7's own tick-thread wiring test (M3.15's "live tick loop"
    /// convention): `EngineClock` must actually advance by `block_len` per
    /// tick, not just sit at its `Default` zero forever -- the same "prove
    /// the wiring, not just the type" bar every other `spawn`-returned
    /// handle in this module gets.
    #[test]
    fn engine_clock_advances_by_block_len_per_tick() {
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(1 << 17))];
        for i in 0..96_000u32 {
            device_rings[0].push((i as f32 * 0.01).sin() * 0.2);
        }
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));
        let block_len = 240;

        let (
            handle,
            _meters,
            _tick_load,
            _pending_impulse,
            _transport,
            _waveforms,
            _fd,
            _timeline,
            engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            block_len,
            CARD_WAVEFORM_SECS,
            SharedSelection::default(),
            vec![],
            TransportControl::default(),
            ClientAudioTaps::new(block_len),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        // No assertion on the clock's value here: the tick thread starts
        // ticking immediately after `spawn` returns, with no synchronization
        // point guaranteeing this thread observes it before the first tick
        // lands, so an "== 0" check would be racy against thread scheduling
        // (flaked on a loaded CI runner as `left: 240, right: 0`).

        // Wait (bounded) for at least one tick to publish.
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine_clock.samples() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = engine_clock.samples();
        assert!(first > 0, "engine clock never advanced past zero");
        assert_eq!(
            first % block_len as u64,
            0,
            "engine clock must always be a whole number of blocks, got {first}"
        );

        // A further bounded wait must show real forward progress, exactly
        // mirroring `live_edge`'s own per-tick advance.
        std::thread::sleep(TICK_INTERVAL * 10);
        let second = engine_clock.samples();
        handle.stop();

        assert!(
            second > first,
            "engine clock should keep advancing tick over tick, got {first} then {second}"
        );
        assert_eq!(
            second % block_len as u64,
            0,
            "engine clock must always be a whole number of blocks, got {second}"
        );
    }

    /// TODO M4.6's own tick-thread wiring test (M3.15's "live tick loop"
    /// convention, same as `spawn_publishes_a_nonzero_fd_score_and_a_
    /// matching_timeline_point` above): a registered client tap must have
    /// its ring filled with the client's selected channel's live signal
    /// every tick, and a session with no taps registered at all must run
    /// exactly as before (the empty-table case every other test in this
    /// module already exercises implicitly by passing `ClientAudioTaps::
    /// new(_)` with nothing ever inserted into it).
    #[test]
    fn spawn_mixes_registered_client_taps_from_the_live_tick_loop() {
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(1 << 17))];
        // A loud, sustained tone -- long enough that it's still arriving
        // throughout the bounded wait below, so whenever the tap ring is
        // checked it should have *something* recent to show.
        for i in 0..96_000u32 {
            device_rings[0].push(if i % 2 == 0 { 0.6 } else { -0.6 });
        }
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));

        let audio_taps = ClientAudioTaps::new(240);
        // A tap the local operator's own `selection` never touches (kept at
        // `ListenSelection::None` for the grid) -- proves the tap's mix is
        // independent of the local monitor mix, per spec/02 §2.8
        // ("selections are fully independent").
        let tap = audio_taps.insert(1);
        audio_taps.set_listen(1, &mictrace_proto::ListenSelection::solo(0));

        let (
            handle,
            _meters,
            _tick_load,
            _pending_impulse,
            _transport,
            _waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            SharedSelection::default(),
            vec![],
            TransportControl::default(),
            audio_taps,
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        // Wait (bounded) for the tap's ring to actually fill with loud
        // samples -- proves the tick loop's `ClientAudioTaps::mix_tick`
        // call is really wired in, not just present and never reached.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_loud_samples = false;
        while !got_loud_samples && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            let mut buf = [0.0f32; 64];
            let n = tap.pop_into(&mut buf);
            got_loud_samples = buf[..n].iter().any(|s| s.abs() > 0.3);
        }
        handle.stop();

        assert!(
            got_loud_samples,
            "a registered tap's ring should fill with the client's selected channel's live signal"
        );
    }

    #[test]
    fn replay_writers_record_and_transport_reports_replay_state() {
        use mictrace_engine::replay::{ReplayReader, ReplayWriter};
        use mictrace_engine::transport::TransportState;

        let (writer, ring_handle) = ReplayWriter::create_with_capacity(48_000, 48_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));

        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(4096))];
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));
        let control = TransportControl::default();

        let (
            handle,
            _meters,
            _tick_load,
            _pending_impulse,
            latest_transport,
            _waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            selection,
            vec![Some(writer)],
            control.clone(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        // Let a few ticks record, then scrub back to the start.
        std::thread::sleep(TICK_INTERVAL * 10);
        control.send(TransportCommand::Seek(0));

        // Wait (bounded) for the 30 Hz publisher to show the replay state.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut snapshot = latest_transport.snapshot();
        while !matches!(snapshot.state, TransportState::Replay { .. }) && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
            snapshot = latest_transport.snapshot();
        }
        assert!(
            matches!(snapshot.state, TransportState::Replay { playing: true, .. }),
            "transport should report replay after a seek, got {:?}",
            snapshot.state
        );
        assert!(snapshot.live_edge > 0, "live edge should have advanced");

        handle.stop();

        // stop() joined the thread and dropped the writer; the handle keeps
        // the ring's memory alive so a reader still sees everything appended.
        let reader = ReplayReader::open(&ring_handle);
        assert!(
            reader.write_cursor() > 0,
            "the tick loop should have appended blocks to the replay ring"
        );
        assert_eq!(reader.write_cursor() % 240, 0, "whole blocks only");
    }

    /// Spec/05 §5.3's "pause the ring": once a channel is frozen, replay
    /// playback must read the snapshot rather than that channel's live ring.
    ///
    /// The two sources are deliberately opposites so the test discriminates:
    /// the device input feeds silence (so the live replay ring records
    /// silence, and a seek into it plays silence), while the frozen clip
    /// holds loud DC. Anything audible on the output can therefore only have
    /// come from the snapshot.
    #[test]
    fn a_frozen_channel_plays_from_its_snapshot_instead_of_its_live_ring() {
        use mictrace_engine::replay::{FrozenClip, ReplayWriter};

        let (writer, _ring_handle) = ReplayWriter::create_with_capacity(48_000, 48_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));

        // Device input stays silent -- never written to.
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(4096))];
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));
        let control = TransportControl::default();

        let frozen_clip = SharedFrozenClip::default();
        frozen_clip.set(0, Arc::new(FrozenClip::new(0, vec![20_000i16; 48_000])));

        let (handle, ..) = spawn(
            device_rings,
            patch,
            1,
            output.clone(),
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            selection,
            vec![Some(writer)],
            control.clone(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            frozen_clip.clone(),
        );

        std::thread::sleep(TICK_INTERVAL * 5);
        control.send(TransportCommand::Seek(0));

        // Drain until the frozen audio shows up (bounded) -- the transport
        // fades between sources, so the first replay ticks ramp up from 0.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut heard_frozen = false;
        while Instant::now() < deadline && !heard_frozen {
            for _ in 0..4_096 {
                let [l, r] = output.pop_frame();
                if l.abs() > 0.3 || r.abs() > 0.3 {
                    heard_frozen = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.stop();

        assert!(
            heard_frozen,
            "a frozen channel's replay playback must read the snapshot; the live ring \
             recorded only silence, so audible output can only come from the clip"
        );
    }

    // Spec/05 §5.4: "While in replay, the grid keeps showing *live* meters
    // (you must never lose sight of now)" — the meter path taps the drained
    // live blocks regardless of what the transport feeds the monitor mix.
    //
    // The recorded history and the live signal are deliberately *different*
    // so the test discriminates: the ring starts empty, so the first ticks
    // drain (and record) silence; only then does loud live audio arrive, and
    // the listener seeks back to the silent start and pauses there. The
    // transport therefore never feeds the monitor mix anything loud — an
    // implementation that metered the replay scratch or the monitor mix
    // instead of the drained live blocks would read silence and fail.
    //
    // One trap the assertion must dodge: the RMS meter integrates a 300 ms
    // sliding window (meters::RMS_WINDOW_MS), so for ~300 ms after the
    // transition into replay the meters read loud from *pre-transition* live
    // audio no matter what they tap. Sampling `in_replay && loud` at the
    // first instant both hold would pass on that leaked window alone; the
    // test instead waits until replay is reported and then a further 2× the
    // window, so any loudness it then sees can only come from blocks metered
    // while the transport was already in replay.
    #[test]
    fn meters_keep_showing_live_audio_while_transport_is_in_replay() {
        use mictrace_engine::replay::ReplayWriter;
        use mictrace_engine::transport::TransportState;

        let (writer, _handle) = ReplayWriter::create_with_capacity(48_000, 48_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));

        // Starts empty: the tick thread underruns to silence, so the replay
        // ring's opening region records as silence.
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(1 << 20))];
        let device_rings_pusher = Arc::clone(&device_rings[0]);
        let mut patch = Patch::new();
        patch.map_one_to_one(1);
        let patch = Arc::new(Mutex::new(patch));
        let output = Arc::new(OutputRings::new(4096));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));
        let control = TransportControl::default();

        let (
            handle,
            meters,
            _tick_load,
            _pending_impulse,
            latest_transport,
            _waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            selection,
            vec![Some(writer)],
            control.clone(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );

        // Let a few ticks record silence, then make the live input loud:
        // 10 s of a ±0.5 square wave (the tick thread drains 48 k samples/s,
        // so it stays loud for the whole bounded wait below).
        std::thread::sleep(TICK_INTERVAL * 10);
        for i in 0..480_000 {
            device_rings_pusher.push(if i % 2 == 0 { 0.5 } else { -0.5 });
        }

        // Scrub back into the silent opening region and pause there, pinning
        // the replay cursor on history that never gets loud.
        control.send(TransportCommand::Seek(0));
        control.send(TransportCommand::TogglePlay);

        // Wait (bounded) until the transport reports the paused replay.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut in_replay = false;
        while !in_replay && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            in_replay = matches!(
                latest_transport.snapshot().state,
                TransportState::Replay { playing: false, .. }
            );
        }
        assert!(in_replay, "transport never reported the paused replay");

        // Outlast the leaked pre-transition window (see the comment above):
        // 2× the 300 ms RMS window means every sample still integrated was
        // metered while in replay. The 10 s of pushed live audio drains at
        // 48 k samples/s, so the live signal is still loud long past this.
        std::thread::sleep(Duration::from_millis(600));

        // ±0.5 square ≈ -6 dB RMS with the window full; -20 dB leaves
        // headroom. Snapshot the meters before stop() so both reads see the
        // running tick thread, then re-check we were still in replay.
        let loud = meters
            .snapshot()
            .iter()
            .any(|f| f.channel == 0 && f.rms_db > -20.0);
        let still_in_replay = matches!(
            latest_transport.snapshot().state,
            TransportState::Replay { playing: false, .. }
        );
        handle.stop();

        assert!(still_in_replay, "transport left replay during the wait");
        assert!(
            loud,
            "the grid's meters must keep showing the live signal while the listener's \
             transport is in replay (spec/05 §5.4)"
        );
    }

    #[test]
    fn transport_control_queues_and_snapshot_defaults_to_live() {
        use mictrace_engine::transport::TransportState;

        let control = TransportControl::default();
        control.send(TransportCommand::Seek(1_000));
        control.send(TransportCommand::TogglePlay);
        let mut transport = Transport::new();
        control.apply_to(&mut transport, 48_000);
        // Both commands applied in order: seek then pause.
        assert!(matches!(
            transport.tick(240, 48_000).source,
            TapSource::Live // ramp-down tick of the old (live) source
        ));
        // Queue drained: a second apply is a no-op.
        control.apply_to(&mut transport, 48_000);

        let latest = LatestTransport::default();
        assert_eq!(
            latest.snapshot(),
            TransportSnapshot {
                state: TransportState::Live,
                live_edge: 0
            }
        );
    }

    #[test]
    fn unpatched_channel_reads_silence_not_the_wrong_device_input() {
        let device_rings: Vec<Arc<SampleRing>> =
            (0..1).map(|_| Arc::new(SampleRing::new(1024))).collect();
        for _ in 0..480 {
            device_rings[0].push(1.0); // loud, to make cross-talk obvious if it leaked
        }
        // Channel 0 is unpatched (no device input maps to it); channel 1
        // isn't referenced by the patch either. channel_count = 2 but the
        // patch is empty.
        let patch = Arc::new(Mutex::new(Patch::new()));

        let output = Arc::new(OutputRings::new(1024));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));

        let (
            handle,
            meters,
            _tick_load,
            _pending_impulse,
            _transport,
            _waveforms,
            _fd,
            _timeline,
            _engine_clock,
            _drift_stats,
            _latest_ltc,
        ) = spawn(
            device_rings,
            patch,
            2,
            output.clone(),
            48_000,
            240,
            CARD_WAVEFORM_SECS,
            selection,
            vec![],
            TransportControl::default(),
            ClientAudioTaps::new(240),
            SharedLtcControl::default(),
            SharedFrozenClip::default(),
        );
        std::thread::sleep(TICK_INTERVAL * 10);
        handle.stop();

        let snapshot = meters.snapshot();
        if let Some(frame) = snapshot.iter().find(|f| f.channel == 0) {
            assert!(
                frame.rms_db <= -100.0,
                "unpatched channel should read silence, got rms_db={}",
                frame.rms_db
            );
        }
    }

    // --- X.8 input-ring drift compensation: `fan_out_refs`/
    // `apply_input_drift_correction` are plain pure-ish functions over
    // `Patch`/`Vec<Arc<SampleRing>>`, so these exercise them directly rather
    // than through a spawned thread (unlike the `spawn`-level tests above,
    // which need the real thread to prove the *wiring*; these need only
    // prove the *decision*).

    #[test]
    fn fan_out_refs_collects_only_patched_device_rings_not_the_shared_silent_ring() {
        let device_rings: Vec<Arc<SampleRing>> =
            (0..3).map(|_| Arc::new(SampleRing::new(16))).collect();
        let mut patch = Patch::new();
        patch.set(0, 0); // device 0 -> channel 0
        patch.set(2, 2); // device 2 -> channel 2
                         // Channel 1 is deliberately left unpatched.
        let silent_ring = SampleRing::new(2);
        let mut refs: Vec<&SampleRing> = Vec::new();
        let mut drained_device_inputs: Vec<usize> = Vec::new();
        let mut channel_device_index: Vec<Option<usize>> = Vec::new();

        fan_out_refs(
            &patch,
            3,
            &device_rings,
            &silent_ring,
            &mut refs,
            &mut drained_device_inputs,
            &mut channel_device_index,
        );

        assert_eq!(refs.len(), 3, "one ring reference per logical channel");
        assert!(
            std::ptr::eq(refs[1], &silent_ring),
            "unpatched channel 1 must fall back to the shared silent_ring"
        );
        let mut sorted = drained_device_inputs.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec![0, 2],
            "only the actually-patched device inputs, no entry standing in for the shared silent_ring"
        );
        assert_eq!(
            channel_device_index,
            vec![Some(0), None, Some(2)],
            "per-channel device index must mirror refs' own patched/unpatched split"
        );
    }

    /// A compensator already saturated at its one-sample-per-tick ceiling, for
    /// tests of a *single* tick's uniform-application behavior. A fresh PI
    /// controller (TODO X.30) deliberately ramps in with the error rather
    /// than removing a sample on tick one; one huge-occupancy warm-up tick
    /// seeds its smoothed occupancy far enough above any test ring that the
    /// next tick removes a sample regardless of the ring under test.
    fn saturated_compensator() -> InputDriftCompensator {
        let mut c = InputDriftCompensator::new();
        assert_eq!(c.tick(1 << 20, 1 << 21, 8), 1);
        c
    }

    #[test]
    fn apply_input_drift_correction_converges_a_backlogged_ring_toward_nominal_occupancy() {
        let capacity = 128; // power of two, matches SampleRing::new's own rounding
        let block_len = 8;
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(capacity))];
        // Simulate the field backlog build: well above the 75% high
        // watermark.
        for i in 0..115 {
            device_rings[0].push(i as f32);
        }
        let mut patch = Patch::new();
        patch.set(0, 0);
        let silent_ring = SampleRing::new(2);
        let mut refs: Vec<&SampleRing> = Vec::new();
        let mut drained_device_inputs: Vec<usize> = Vec::new();
        let mut channel_device_index: Vec<Option<usize>> = Vec::new();
        let mut compensator = InputDriftCompensator::new();
        let mut pending_lead: Vec<Option<f32>> = Vec::new();

        let high = capacity * 3 / 4;
        let target = block_len * mictrace_engine::ring::INPUT_DRIFT_TARGET_BLOCKS;
        let mut ticks = 0;
        while compensator.is_correcting() || ticks == 0 {
            fan_out_refs(
                &patch,
                1,
                &device_rings,
                &silent_ring,
                &mut refs,
                &mut drained_device_inputs,
                &mut channel_device_index,
            );
            apply_input_drift_correction(
                &device_rings,
                &drained_device_inputs,
                &channel_device_index,
                &mut compensator,
                block_len,
                &DriftStats::default(),
                0,
                &mut pending_lead,
            );
            ticks += 1;
            assert!(ticks < 1000, "must terminate");
        }
        // The point of the latch: it keeps going past the watermark all the
        // way down to the block-based target. Stopping at `high` would leave
        // the ring parked at 75% of capacity — on the real 8192-sample rings
        // that is ~128ms of standing latency that never recovers.
        // The episode ends within a block of the setpoint (smoothed-occupancy
        // hysteresis), well short of the old parking spot at `high`.
        let landed = device_rings[0].len();
        assert!(
            (target..=target + 2 * block_len).contains(&landed),
            "must land near target, not the {high} watermark: {landed} after {ticks} ticks"
        );
        // At most one sample discarded per tick, so this is a gradual walk,
        // not an instant snap-to-target.
        assert!(
            ticks > 115 - target,
            "must converge gradually, not in a single over-correcting tick"
        );
    }

    #[test]
    fn apply_input_drift_correction_applies_the_same_discard_to_every_drained_ring() {
        let capacity = 128;
        let device_rings: Vec<Arc<SampleRing>> = (0..3)
            .map(|_| Arc::new(SampleRing::new(capacity)))
            .collect();
        // Ring 0 is way over the watermark; rings 1 and 2 are comfortably
        // under it and would get `None`/0 if judged on their own occupancy.
        for i in 0..120 {
            device_rings[0].push(i as f32);
        }
        for i in 0..10 {
            device_rings[1].push(i as f32);
        }
        for i in 0..20 {
            device_rings[2].push(i as f32);
        }
        let before: Vec<usize> = device_rings.iter().map(|r| r.len()).collect();

        let mut patch = Patch::new();
        patch.set(0, 0);
        patch.set(1, 1);
        patch.set(2, 2);
        let silent_ring = SampleRing::new(2);
        let mut refs: Vec<&SampleRing> = Vec::new();
        let mut drained_device_inputs: Vec<usize> = Vec::new();
        let mut channel_device_index: Vec<Option<usize>> = Vec::new();
        let mut pending_lead: Vec<Option<f32>> = Vec::new();
        fan_out_refs(
            &patch,
            3,
            &device_rings,
            &silent_ring,
            &mut refs,
            &mut drained_device_inputs,
            &mut channel_device_index,
        );
        apply_input_drift_correction(
            &device_rings,
            &drained_device_inputs,
            &channel_device_index,
            &mut saturated_compensator(),
            8,
            &DriftStats::default(),
            0,
            &mut pending_lead,
        );

        let after: Vec<usize> = device_rings.iter().map(|r| r.len()).collect();
        // The single correction decision is off ring 0's worst-case
        // occupancy, but it must apply to *every* drained ring uniformly --
        // that's what keeps all three channels sample-aligned with each
        // other, per `apply_input_drift_correction`'s doc comment.
        for (channel, (b, a)) in before.iter().zip(after.iter()).enumerate() {
            assert_eq!(
                b - a,
                1,
                "channel {channel} must have exactly one sample popped this tick (now handed to \
                 pending_lead for resampling, not discarded), uniformly with the others"
            );
        }
        // TODO X.27: the popped samples must be handed back via
        // `pending_lead`, keyed by channel, not thrown away.
        assert_eq!(
            pending_lead.len(),
            3,
            "one pending_lead slot per logical channel"
        );
        assert!(
            pending_lead.iter().all(Option::is_some),
            "every one of the 3 patched channels must have a real popped sample waiting, got {pending_lead:?}"
        );
    }

    #[test]
    fn apply_input_drift_correction_never_multiply_drains_the_shared_silent_ring() {
        let capacity = 128;
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(capacity))];
        for i in 0..120 {
            device_rings[0].push(i as f32);
        }

        let mut patch = Patch::new();
        patch.set(0, 0); // only channel 0 is patched
                         // Channels 1..4 are left unpatched -- three logical channels all
                         // fall back to the one shared silent_ring in `refs`. The trap this
                         // guards against: naively looping over `refs` (rather than the
                         // distinct `drained_device_inputs`) would apply the correction once
                         // per unpatched channel too.
        let silent_ring = SampleRing::new(2);
        let mut refs: Vec<&SampleRing> = Vec::new();
        let mut drained_device_inputs: Vec<usize> = Vec::new();
        let mut channel_device_index: Vec<Option<usize>> = Vec::new();
        let mut pending_lead: Vec<Option<f32>> = Vec::new();
        fan_out_refs(
            &patch,
            4,
            &device_rings,
            &silent_ring,
            &mut refs,
            &mut drained_device_inputs,
            &mut channel_device_index,
        );
        assert_eq!(
            drained_device_inputs,
            vec![0],
            "only the one real patched device ring, never a stand-in for the shared silent_ring"
        );
        assert_eq!(
            refs.iter()
                .filter(|r| std::ptr::eq(**r, &silent_ring))
                .count(),
            3,
            "sanity: 3 channels really do share silent_ring in refs"
        );

        apply_input_drift_correction(
            &device_rings,
            &drained_device_inputs,
            &channel_device_index,
            &mut saturated_compensator(),
            8,
            &DriftStats::default(),
            0,
            &mut pending_lead,
        );

        // Correction applied exactly once to the one real ring -- not three
        // or four times over.
        assert_eq!(device_rings[0].len(), 119);
        // TODO X.27: only channel 0 (the one real patched ring) gets a
        // pending lead sample; the three channels sharing `silent_ring` must
        // never be resampled -- the exact same trap this test's name is
        // about, one layer further down the pipeline.
        assert_eq!(
            pending_lead,
            vec![Some(0.0), None, None, None],
            "only the real patched channel gets a lead sample (the ring's oldest unread sample, \
             FIFO) -- silent_ring channels get none"
        );
    }

    /// Regression test for the X.22 log-line off-by-one (fixed 2026-07-25).
    ///
    /// The bug: the UI used to edge-trigger its one-tracing-line-per-pass log
    /// on `DriftStats::passes()`, which increments the moment a pass
    /// *latches* (i.e. the next pass starting) rather than when the previous
    /// one's completion fields (`last_pass_samples`/`last_pass_end`) actually
    /// became valid. That fired the log line one pass late: the first pass
    /// of a session printed 0 samples and the `NO_PASS_YET` em-dash
    /// sentinel (nothing had completed yet), and the final pass of a session
    /// never got a line at all (nothing ever started a next pass to trigger
    /// the read). `completed_passes` fixes this by incrementing on the same
    /// tick `record_pass_end` stamps the completion fields.
    ///
    /// This drives the same `fan_out_refs`/`apply_input_drift_correction`
    /// pair the tick thread calls, through two full latch/unlatch cycles,
    /// and mirrors `app.rs::refresh_diagnostics_stats`'s own edge-trigger
    /// (`drift_passes_logged`) to assert the *observable log sequence* a UI
    /// would produce, not just the underlying counters.
    #[test]
    fn drift_stats_edge_triggers_one_line_per_completed_pass_with_real_data() {
        let capacity = 128; // power of two, matches SampleRing::new's own rounding
        let block_len = 8;
        let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(capacity))];
        let mut patch = Patch::new();
        patch.set(0, 0);
        let silent_ring = SampleRing::new(2);
        let mut refs: Vec<&SampleRing> = Vec::new();
        let mut drained_device_inputs: Vec<usize> = Vec::new();
        let mut channel_device_index: Vec<Option<usize>> = Vec::new();
        let mut pending_lead: Vec<Option<f32>> = Vec::new();
        let mut compensator = InputDriftCompensator::new();
        let stats = DriftStats::default();

        let high = capacity * 3 / 4; // 96
        let target = block_len * mictrace_engine::ring::INPUT_DRIFT_TARGET_BLOCKS; // 24

        // Mirrors `app.rs`'s `drift_passes_logged` high-water mark: one
        // recorded "log line" per observed increase in `completed_passes`,
        // each carrying whatever `last_pass_samples`/`last_pass_end` read at
        // that exact instant -- the same data a real `tracing::info!` line
        // would embed.
        let mut logged = 0u64;
        let mut log_lines: Vec<(u64, u64)> = Vec::new(); // (samples, engine-clock end)
        let mut live_edge: u64 = 0;

        // --- Pass 1: fill well above the high watermark, then drive ticks
        // until the compensator latches and fully unlatches.
        let pass1_fill = high + 20;
        for i in 0..pass1_fill {
            device_rings[0].push(i as f32);
        }
        let mut ticks = 0;
        while compensator.is_correcting() || ticks == 0 {
            fan_out_refs(
                &patch,
                1,
                &device_rings,
                &silent_ring,
                &mut refs,
                &mut drained_device_inputs,
                &mut channel_device_index,
            );
            apply_input_drift_correction(
                &device_rings,
                &drained_device_inputs,
                &channel_device_index,
                &mut compensator,
                block_len,
                &stats,
                live_edge,
                &mut pending_lead,
            );
            live_edge += block_len as u64;
            let completed = stats.completed_passes();
            if completed > logged {
                let end = stats
                    .last_pass_end()
                    .expect("a just-completed pass must have a real end stamp, not NO_PASS_YET");
                log_lines.push((stats.last_pass_samples(), end));
                logged = completed;
            }
            ticks += 1;
            assert!(ticks < 1000, "must terminate");
        }
        assert!(
            (target..=target + 2 * block_len).contains(&device_rings[0].len()),
            "pass 1 must land near target, got {}",
            device_rings[0].len()
        );

        // Exactly one line so far, produced the instant the pass finished --
        // not deferred until a second pass starts.
        assert_eq!(
            log_lines.len(),
            1,
            "the first completed pass must be reported without waiting for a second pass to start"
        );
        let pass1_samples = (pass1_fill - device_rings[0].len()) as u64;
        assert_eq!(
            log_lines[0].0, pass1_samples,
            "first pass must report its own real sample count"
        );
        assert_ne!(
            log_lines[0].0, 0,
            "must not be the 0-samples reading the old passes()-triggered log produced for pass 1"
        );

        // --- Pass 2: push the ring back over the watermark (this overflows
        // capacity, which is fine -- only occupancy re-crossing `high`
        // matters here) and run a second full latch/unlatch cycle. This half
        // covers the other symptom: under the old logic, a session's *final*
        // pass never got a line because nothing started a third pass to
        // trigger the read.
        for i in 0..(high + 20) {
            device_rings[0].push(i as f32);
        }
        let pass2_fill = device_rings[0].len(); // capped at capacity by overwrite-oldest
        let mut ticks2 = 0;
        // The smoothed occupancy (TODO X.30) lags a step by a few ticks, so
        // wait on the pass *completing*, not on `is_correcting` (which isn't
        // yet true on the first tick after the jump).
        while stats.completed_passes() < 2 {
            fan_out_refs(
                &patch,
                1,
                &device_rings,
                &silent_ring,
                &mut refs,
                &mut drained_device_inputs,
                &mut channel_device_index,
            );
            apply_input_drift_correction(
                &device_rings,
                &drained_device_inputs,
                &channel_device_index,
                &mut compensator,
                block_len,
                &stats,
                live_edge,
                &mut pending_lead,
            );
            live_edge += block_len as u64;
            let completed = stats.completed_passes();
            if completed > logged {
                let end = stats
                    .last_pass_end()
                    .expect("a just-completed pass must have a real end stamp");
                log_lines.push((stats.last_pass_samples(), end));
                logged = completed;
            }
            ticks2 += 1;
            // A 128-sample test ring never saturates the proportional term, so
            // the tail is exponential (~400-tick time constant): bound loosely.
            assert!(ticks2 < 10_000, "must terminate");
        }

        assert_eq!(
            log_lines.len(),
            2,
            "the second completed pass must be reported the moment it finishes, without a third \
             pass needing to start -- this is the case the old passes()-triggered log dropped \
             entirely for a session's final pass"
        );
        let pass2_samples = (pass2_fill - device_rings[0].len()) as u64;
        assert_eq!(log_lines[1].0, pass2_samples);
        assert!(
            log_lines[1].1 > log_lines[0].1,
            "second pass's engine-clock end must be later than the first's"
        );
        assert_eq!(stats.completed_passes(), 2);
        // `passes()` (started-count, the panel's in-flight number) also
        // reads 2 here since both passes both started and finished this
        // test -- this fix leaves that counter's own semantics untouched.
        assert_eq!(stats.passes(), 2);
    }

    // === TODO X.26/X.27: THD+N baseline for `apply_input_drift_correction`'s
    // correction path ===
    //
    // Ported from a standalone scratchpad harness (TODO.md's X.26 entry) that
    // first quantified what the one-sample-per-241 hard splice this path used
    // to do (a bare `ring.pop()` discard, once per correcting tick) actually
    // cost in THD+N terms, so a future interpolated replacement would have
    // committed numbers to beat rather than a vague "it sounds fine". TODO
    // X.27 is that replacement: `apply_input_drift_correction` now hands the
    // popped sample to `EngineTick::run_with` instead of discarding it, and
    // `run_with` resamples via `mictrace_engine::resample::resample_drop_one`
    // (Catmull-Rom cubic) — so column B below has moved from the splice
    // numbers to the resampled ones, and the *size of that move* is the
    // proof X.27 worked. The pre-X.27 splice numbers are preserved in
    // TODO.md's X.26 entry for the record.
    //
    // Four columns, matching the scratchpad:
    //   A  uncorrected reference          -- this measurement's own numerical
    //                                         floor, not a real signal path.
    //   B  the real correction path       -- what ships. Driven through the
    //                                         *real* `SampleRing` +
    //                                         `InputDriftCompensator` +
    //                                         `apply_input_drift_correction`
    //                                         + `EngineTick::run_with`
    //                                         (`resampled_via_real_correction`),
    //                                         not a hand-rolled re-simulation
    //                                         -- a re-simulation would keep
    //                                         passing even if the real
    //                                         mechanism's behavior changed.
    //   C  linear-interpolation ASRC      -- same 241/240 ratio, cheapest
    //   D  Catmull-Rom cubic ASRC            possible resampler, both pure
    //                                         hand-computed references (the
    //                                         `asrc` helper below) rather
    //                                         than calling the real
    //                                         `resample_drop_one` — kept as
    //                                         an independent model to compare
    //                                         column B against, not a
    //                                         wrapper around the same code
    //                                         under test.
    //
    // What "THD+N of -28.5 dB at 1 kHz" (pre-X.27 path B) meant concretely:
    // THD+N is 10*log10(residual power / fundamental power), so -28.5 dB is a
    // residual/fundamental power ratio of ~1.4e-3, i.e. an RMS ratio (THD+N
    // percentage) of sqrt(1.4e-3) ~= 3.8%. For reference, "hi-fi" audio
    // equipment is typically < 0.01% (-80 dB); 3.8% is squarely in "audibly
    // distorted" territory. And the artifact was NOT harmonic distortion
    // (2nd/3rd-harmonic overtones a listener's ear is used to from any real
    // gear): it was a pair of *inharmonic* sidebands flanking the fundamental
    // at +-199 Hz -- the 48000/241 = 199.2 Hz deletion rate -- roughly -33 dB
    // relative to the fundamental at 1 kHz. Inharmonic sidebands read as
    // buzzy/gritty rather than merely "warm", and don't get masked by the
    // fundamental the way harmonic distortion does. X.27's resample path
    // removes the same net sample count on the same cadence, so residual
    // energy is still expected in the same neighborhood of the spectrum —
    // see BASELINE's new column B — just far smaller, because it is a smooth
    // interpolation error each block rather than a discontinuity.
    //
    // Methodology notes that are load-bearing and easy to break if this ever
    // gets refactored:
    //   - Notch the *actual* fundamental (find the FFT bin with the most
    //     power), not the nominal test frequency. Every one of these paths
    //     (B/C/D) shifts pitch by ~7.2 cents (241/240 samples out for 240 in
    //     is a durationstretch, hence a pitch shift) -- notching at the
    //     nominal frequency would leave the shifted tone sitting in the
    //     "residual" bucket and wildly overstate distortion.
    //   - Blackman-Harris window (-92 dB sidelobes), not Hann. Hann's ~-70 dB
    //     sidelobe floor sits close enough to some of these artifacts (e.g.
    //     path D's -55 dB at 8 kHz) to be mistaken for signal.
    mod thdn {
        use super::super::*;
        use mictrace_engine::ring::DEFAULT_CAPACITY_FRAMES;
        use std::f64::consts::PI;

        const FS: f64 = 48_000.0;
        /// Engine tick's fixed drain size (matches `DEFAULT_BLOCK_LEN`
        /// elsewhere in the workspace, duplicated here as a plain `usize`
        /// since this module works in `f64` throughout and pulling in
        /// `mictrace_engine::fixture_gate` for one constant isn't worth it).
        const BLOCK: usize = 240;
        const NFFT: usize = 8192;
        /// Bins zeroed either side of the fundamental when computing the
        /// residual -- wide enough to swallow the ~7.2-cent pitch shift the
        /// splice/ASRC paths all introduce (see this section's own doc
        /// comment).
        const NOTCH: usize = 8;
        /// -20 dBFS: 10^(-20/20), a realistic program level rather than 0
        /// dBFS.
        const AMP: f64 = 0.1;

        fn fft(re: &mut [f64], im: &mut [f64]) {
            let n = re.len();
            let mut j = 0usize;
            for i in 1..n {
                let mut bit = n >> 1;
                while j & bit != 0 {
                    j ^= bit;
                    bit >>= 1;
                }
                j |= bit;
                if i < j {
                    re.swap(i, j);
                    im.swap(i, j);
                }
            }
            let mut len = 2;
            while len <= n {
                let ang = -2.0 * std::f64::consts::PI / (len as f64);
                let (wr, wi) = (ang.cos(), ang.sin());
                let mut i = 0;
                while i < n {
                    let (mut cr, mut ci) = (1.0f64, 0.0f64);
                    for k in 0..len / 2 {
                        let ur = re[i + k];
                        let ui = im[i + k];
                        let vr = re[i + k + len / 2] * cr - im[i + k + len / 2] * ci;
                        let vi = re[i + k + len / 2] * ci + im[i + k + len / 2] * cr;
                        re[i + k] = ur + vr;
                        im[i + k] = ui + vi;
                        re[i + k + len / 2] = ur - vr;
                        im[i + k + len / 2] = ui - vi;
                        let ncr = cr * wr - ci * wi;
                        ci = cr * wi + ci * wr;
                        cr = ncr;
                    }
                    i += len;
                }
                len <<= 1;
            }
        }

        /// 4-term Blackman-Harris: -92 dB sidelobes, so the measurement floor
        /// sits far below any artifact this module cares about. A Hann
        /// window would floor out around -70 dB (see this section's own doc
        /// comment).
        fn window(n: usize, big_n: usize) -> f64 {
            let a = [0.35875, 0.48829, 0.14128, 0.01168];
            let x = 2.0 * std::f64::consts::PI * (n as f64) / (big_n as f64);
            a[0] - a[1] * x.cos() + a[2] * (2.0 * x).cos() - a[3] * (3.0 * x).cos()
        }

        fn tone(f: f64, amp: f64, n: usize) -> Vec<f64> {
            (0..n)
                .map(|i| amp * (2.0 * PI * f * i as f64 / FS).sin())
                .collect()
        }

        /// THD+N: notch the actual fundamental (wherever it landed) and
        /// ratio the remaining power against it. Returns the THD+N in dB and
        /// the top spurs (frequency, dB relative to the fundamental) for
        /// spectrum-shape assertions.
        fn thdn_db(sig: &[f64]) -> (f64, Vec<(f64, f64)>) {
            let start = FS as usize / 4;
            let seg = &sig[start..start + NFFT]; // steady state
            let mut re: Vec<f64> = seg
                .iter()
                .enumerate()
                .map(|(i, s)| s * window(i, NFFT))
                .collect();
            let mut im = vec![0.0; NFFT];
            fft(&mut re, &mut im);

            let half = NFFT / 2;
            let pow: Vec<f64> = (0..half).map(|k| re[k] * re[k] + im[k] * im[k]).collect();

            let peak = (NOTCH..half)
                .max_by(|&a, &b| pow[a].total_cmp(&pow[b]))
                .expect("half > NOTCH for NFFT=8192");
            let mut fund = 0.0;
            let mut resid = 0.0;
            let mut spurs: Vec<(f64, f64)> = Vec::new();
            for (k, &p) in pow.iter().enumerate() {
                let is_fund = (k as i64 - peak as i64).unsigned_abs() as usize <= NOTCH;
                let is_dc = k <= NOTCH;
                if is_fund {
                    fund += p;
                } else if !is_dc {
                    resid += p;
                    spurs.push((k as f64 * FS / NFFT as f64, p));
                }
            }
            spurs.sort_by(|a, b| b.1.total_cmp(&a.1));
            let peak_pow = pow[peak];
            let top: Vec<(f64, f64)> = spurs
                .iter()
                .take(6)
                .map(|&(f, p)| (f, 10.0 * (p / peak_pow).log10()))
                .collect();
            (10.0 * (resid / fund).log10(), top)
        }

        /// Path B, driven for real: primes a real `SampleRing` above the
        /// high watermark, then walks ticks through the actual
        /// `fan_out_refs` + `apply_input_drift_correction` +
        /// `EngineTick::run_with` chain the tick thread calls (TODO X.27's
        /// resample path, not a hand re-simulation of it -- a re-simulation
        /// would keep passing even if the real mechanism's behavior
        /// changed), replenishing the ring with fresh input samples after
        /// each tick to keep occupancy pinned above the watermark -- i.e. a
        /// correction pass that never finishes, matching the scratchpad's
        /// "always correcting" model for path B. `input` must be long enough
        /// to prime the ring and then supply `want_out` kept samples' worth
        /// of ticks (see `resampled_via_real_correction`'s caller for the
        /// sizing).
        fn resampled_via_real_correction(input: &[f64], want_out: usize) -> Vec<f64> {
            let capacity = DEFAULT_CAPACITY_FRAMES;
            let block_len = BLOCK;
            let high = capacity * 3 / 4;
            // Comfortably above `high` but far enough under `capacity` that
            // the constant replenish-after-drain below never wraps into
            // overwrite-oldest territory.
            let prime_len = high + 512;
            assert!(
                prime_len + block_len < capacity,
                "prime_len must leave headroom under capacity"
            );

            let input_f32: Vec<f32> = input.iter().map(|&s| s as f32).collect();
            assert!(
                input_f32.len() > prime_len + (want_out / block_len + 2) * (block_len + 1),
                "caller must supply enough input to prime the ring and run enough ticks"
            );

            let device_rings: Vec<Arc<SampleRing>> = vec![Arc::new(SampleRing::new(capacity))];
            for &s in &input_f32[..prime_len] {
                device_rings[0].push(s);
            }
            let mut cursor = prime_len;

            let mut patch = Patch::new();
            patch.set(0, 0);
            let silent_ring = SampleRing::new(2);
            let mut refs: Vec<&SampleRing> = Vec::new();
            let mut drained_device_inputs: Vec<usize> = Vec::new();
            let mut channel_device_index: Vec<Option<usize>> = Vec::new();
            let mut pending_lead: Vec<Option<f32>> = Vec::new();
            let mut compensator = InputDriftCompensator::new();
            let stats = DriftStats::default();
            // The real per-tick drain/resample machinery -- same type,
            // same `run_with` call, the tick thread uses.
            let mut tick = EngineTick::new(1, block_len, FS as u32);
            let selection = ListenSelection::None;

            let mut out: Vec<f32> = Vec::with_capacity(want_out + block_len);
            let mut live_edge = 0u64;
            while out.len() < want_out {
                let discarded_before = compensator.samples_discarded();
                fan_out_refs(
                    &patch,
                    1,
                    &device_rings,
                    &silent_ring,
                    &mut refs,
                    &mut drained_device_inputs,
                    &mut channel_device_index,
                );
                apply_input_drift_correction(
                    &device_rings,
                    &drained_device_inputs,
                    &channel_device_index,
                    &mut compensator,
                    block_len,
                    &stats,
                    live_edge,
                    &mut pending_lead,
                );
                let discard = (compensator.samples_discarded() - discarded_before) as usize;
                assert!(
                    compensator.is_correcting(),
                    "priming above the high watermark and replenishing exactly what's \
                     consumed must keep the pass perpetually active -- if this fails, \
                     the priming/replenish arithmetic above needs revisiting"
                );

                // The exact call `engine_thread::spawn`'s tick loop makes:
                // `pending_lead` carries this tick's one popped-but-not-
                // discarded sample (TODO X.27), which `run_with` resamples
                // into `channel_block(0)` alongside the plain block_len
                // drain.
                let _ = tick.run_with(&refs, &selection, MixTap::Live, (1.0, 1.0), &pending_lead);
                out.extend_from_slice(tick.channel_block(0));

                let replenish_n = discard + block_len;
                for _ in 0..replenish_n {
                    let Some(&s) = input_f32.get(cursor) else {
                        break;
                    };
                    device_rings[0].push(s);
                    cursor += 1;
                }
                live_edge += block_len as u64;
            }
            out.truncate(want_out);
            out.into_iter().map(f64::from).collect()
        }

        /// Paths C/D: resample by the identical net ratio (241/240) so the
        /// same total number of samples is removed -- only the splice method
        /// differs. Pure math, no real ASRC exists in this codebase to
        /// drive.
        fn asrc(input: &[f64], cubic: bool) -> Vec<f64> {
            let ratio = (BLOCK + 1) as f64 / BLOCK as f64;
            let n_out = ((input.len() as f64) / ratio) as usize;
            let mut out = Vec::with_capacity(n_out);
            for n in 0..n_out {
                let pos = n as f64 * ratio;
                let i = pos.floor() as usize;
                let t = pos - i as f64;
                if i + 2 >= input.len() || i < 1 {
                    continue;
                }
                let v = if cubic {
                    let (p0, p1, p2, p3) = (input[i - 1], input[i], input[i + 1], input[i + 2]);
                    let a0 = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
                    let a1 = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
                    let a2 = -0.5 * p0 + 0.5 * p2;
                    ((a0 * t + a1) * t + a2) * t + p1
                } else {
                    input[i] * (1.0 - t) + input[i + 1] * t
                };
                out.push(v);
            }
            out
        }

        /// One row of the committed baseline table: measured (today, 2026-07)
        /// THD+N in dB for a given tone, all four columns. Regenerated by
        /// running this module's `print_full_table` test with
        /// `--nocapture` if the correction mechanism ever legitimately
        /// changes and these numbers need to move.
        struct Baseline {
            freq_hz: f64,
            a_ref_db: f64,
            /// TODO X.27: this is the *resampled* path now (Catmull-Rom
            /// cubic via `resample::resample_drop_one`, driven through the
            /// real `apply_input_drift_correction` + `EngineTick::run_with`
            /// chain). The pre-X.27 hard-splice numbers this column replaced
            /// are preserved in TODO.md's X.26 entry for the historical
            /// record -- see this test's own delta assertion below for the
            /// size of the move, which is the proof X.27 worked.
            b_resampled_db: f64,
            c_linear_db: f64,
            d_cubic_db: f64,
        }

        /// Committed baseline. Columns A/C/D are unchanged from the scratchpad
        /// harness this module was ported from (TODO.md's X.26 entry);
        /// column B was remeasured for TODO X.27 (the resample landing) --
        /// see `Baseline::b_resampled_db`'s own doc comment. `TOLERANCE_DB`
        /// (below) is how far a measurement may drift from these before the
        /// test fails -- generous enough to absorb minor floating-point/
        /// windowing differences between runs, tight enough to still catch a
        /// real regression in the correction mechanism.
        const BASELINE: &[Baseline] = &[
            Baseline {
                freq_hz: 100.0,
                a_ref_db: -107.8,
                b_resampled_db: -101.4,
                c_linear_db: -100.3,
                d_cubic_db: -101.6,
            },
            Baseline {
                freq_hz: 440.0,
                a_ref_db: -102.3,
                b_resampled_db: -91.6,
                c_linear_db: -78.1,
                d_cubic_db: -92.0,
            },
            Baseline {
                freq_hz: 1000.0,
                a_ref_db: -92.8,
                b_resampled_db: -87.9,
                c_linear_db: -63.9,
                d_cubic_db: -89.0,
            },
            Baseline {
                freq_hz: 2000.0,
                a_ref_db: -92.8,
                b_resampled_db: -73.4,
                c_linear_db: -51.8,
                d_cubic_db: -73.5,
            },
            Baseline {
                freq_hz: 4000.0,
                a_ref_db: -92.8,
                b_resampled_db: -55.0,
                c_linear_db: -39.5,
                d_cubic_db: -55.0,
            },
            Baseline {
                freq_hz: 8000.0,
                a_ref_db: -92.8,
                b_resampled_db: -35.5,
                c_linear_db: -26.7,
                d_cubic_db: -35.5,
            },
        ];

        /// A few dB, not exact-float equality: the gap between the old
        /// hard-splice numbers and the new resampled ones is 25-73 dB (see
        /// `OLD_SPLICE_B_DB` below), so this is tight enough to catch a real
        /// regression while absorbing harmless measurement noise (this port
        /// runs the correction through real ring/tick-count arithmetic
        /// rather than the scratchpad's direct array slicing, so exact
        /// bit-for-bit reproduction isn't expected).
        const TOLERANCE_DB: f64 = 3.0;

        /// TODO X.26's committed hard-splice measurements for column B, kept
        /// here (not just in TODO.md) so the delta this test prints/asserts
        /// is self-contained proof that TODO X.27's resample landed, not a
        /// claim someone has to go cross-reference `TODO.md` to verify.
        /// Order matches `BASELINE`: 100/440/1000/2000/4000/8000 Hz.
        const OLD_SPLICE_B_DB: [f64; 6] = [-50.8, -35.9, -28.5, -22.4, -16.4, -10.2];

        #[test]
        fn input_drift_resample_thdn_matches_committed_baseline() {
            let n_in = FS as usize * 2;
            // Comfortably more than enough original samples to prime the
            // ring and run every tick this test needs across all
            // frequencies (each frequency re-primes its own fresh ring).
            let n_for_splice = n_in + (DEFAULT_CAPACITY_FRAMES) + 20_000;

            for (b, &old_splice_db) in BASELINE.iter().zip(OLD_SPLICE_B_DB.iter()) {
                let clean = tone(b.freq_hz, AMP, n_for_splice.max(n_in));
                let (a_db, _) = thdn_db(&clean[..n_in]);

                let resampled = resampled_via_real_correction(&clean, n_in);
                let (b_db, spurs) = thdn_db(&resampled);

                let linear = asrc(&clean, false);
                let (c_db, _) = thdn_db(&linear);
                let cubic = asrc(&clean, true);
                let (d_db, _) = thdn_db(&cubic);

                // THE PROOF: how much X.27's resample improved on X.26's
                // committed hard-splice measurement, at this tone. THD+N is
                // negative dB, more negative is better (less residual), so
                // "old minus new" is positive exactly when the fix helped.
                let improvement_db = old_splice_db - b_db;
                println!(
                    "{:>7.0}Hz  A(ref)={a_db:>7.1}dB  B(resample, real code)={b_db:>7.1}dB  \
                     [was {old_splice_db:>6.1}dB pre-X.27, {improvement_db:+.1}dB]  \
                     C(linear)={c_db:>7.1}dB  D(cubic)={d_db:>7.1}dB",
                    b.freq_hz
                );

                assert!(
                    (a_db - b.a_ref_db).abs() < TOLERANCE_DB,
                    "{}Hz path A (reference floor) drifted from baseline: got {a_db:.1} dB, \
                     expected ~{:.1} dB",
                    b.freq_hz,
                    b.a_ref_db
                );
                assert!(
                    (b_db - b.b_resampled_db).abs() < TOLERANCE_DB,
                    "{}Hz path B (resampled, real code) drifted from baseline: got {b_db:.1} \
                     dB, expected ~{:.1} dB -- if `apply_input_drift_correction`/`run_with`'s \
                     resample mechanism changed on purpose, update BASELINE and this comment, \
                     don't just widen the tolerance",
                    b.freq_hz,
                    b.b_resampled_db
                );
                assert!(
                    improvement_db > 20.0,
                    "{}Hz: expected the resample path to beat the old hard-splice measurement \
                     ({old_splice_db:.1} dB) by a wide margin, got only {improvement_db:+.1} dB \
                     (resampled = {b_db:.1} dB) -- this is the headline proof TODO X.27 worked, \
                     so a shrinking margin here is a real regression even if the absolute \
                     BASELINE check above still passes",
                    b.freq_hz
                );
                assert!(
                    (c_db - b.c_linear_db).abs() < TOLERANCE_DB,
                    "{}Hz path C (linear ASRC reference) drifted: got {c_db:.1} dB, expected \
                     ~{:.1} dB",
                    b.freq_hz,
                    b.c_linear_db
                );
                assert!(
                    (d_db - b.d_cubic_db).abs() < TOLERANCE_DB,
                    "{}Hz path D (cubic ASRC reference) drifted: got {d_db:.1} dB, expected \
                     ~{:.1} dB",
                    b.freq_hz,
                    b.d_cubic_db
                );

                // Spectrum-shape assertion at 1 kHz: with the hard splice
                // (pre-X.27), the worst spur sat at the ~199.2 Hz deletion
                // rate (an inharmonic sideband, the splice's own repetition
                // frequency). TODO X.27's real `resample::resample_drop_one`
                // path removes the same net sample count over the same
                // 241-in/240-out cadence, so the dominant spur is still
                // expected near that same offset -- just far lower (~-79 dB
                // relative to the fundamental, measured, versus the splice's
                // ~-33 dB) because it's a smooth interpolation error each
                // block rather than a discontinuity.
                if (b.freq_hz - 1000.0).abs() < 1.0 {
                    let deletion_rate = FS / (BLOCK + 1) as f64;
                    let worst = spurs
                        .first()
                        .expect("resample path must still produce spurs");
                    let offset_from_fund = (worst.0 - 1000.0).abs();
                    println!(
                        "  1kHz worst spur: {:.1} Hz ({:.1} dB rel. fundamental), deletion_rate={:.1} Hz",
                        worst.0, worst.1, deletion_rate
                    );
                    assert!(
                        (offset_from_fund - deletion_rate).abs() < 20.0,
                        "expected the worst 1kHz spur ~{deletion_rate:.0} Hz from the \
                         fundamental (the correction's own repetition rate), got it \
                         {offset_from_fund:.0} Hz away (spur list: {spurs:?})"
                    );
                    assert!(
                        worst.1 < -60.0,
                        "expected the resample path's worst 1kHz spur to sit well below the old \
                         splice's ~-33 dB (relative to the fundamental), got {:.1} dB -- this is \
                         the spectral-shape half of the THD+N proof above",
                        worst.1
                    );
                }
            }
        }
    }
}

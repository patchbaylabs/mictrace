//! Per-client audio tap (spec/01-architecture.md §threads: "encoding
//! happens on T3 from a per-client SPSC tap fed by the engine tick — never
//! on the RT thread"; spec/02-audio-engine.md §2.8; spec/03-network-
//! protocol.md §3.4; TODO M4.6).
//!
//! A **tap** is one connected client's live monitor-mix feed: a mono
//! `SampleRing` the engine tick thread ([`crate::engine_thread`]) pushes
//! into every tick, and a per-client encoder task on the network runtime's
//! T3 ([`crate::net::audio_encode`]) pops from at its own 20 ms cadence.
//! This module is deliberately a plain, synchronous, engine-adjacent module
//! at the crate root rather than living under [`crate::net`]: `net`'s own
//! module doc comment draws a hard line — "the audio callback ([RT]) and
//! engine tick ([T1]) threads never touch anything in \[net\], directly or
//! indirectly" — and the engine tick thread *must* call into this module
//! every tick, so this module (and the `mictrace_engine` dependency it
//! carries) sits beside `net`/`engine_thread`, not inside either.
//!
//! ## Lifecycle
//! A tap is created when a client completes its handshake
//! (`net::connection::handle_connection_inner`, right after
//! `ClientRegistry::insert` — "after Welcome" per TODO M4.6) and destroyed
//! when it disconnects (same function, alongside `ClientRegistry::remove`).
//! Every buffer a tap owns (mix scratch, ring) is allocated in
//! [`ClientAudioTaps::insert`] on the connection task's tokio worker thread
//! — *never* on the engine tick thread, which only ever reads/writes into
//! buffers that already exist by the time it runs (mirroring
//! `mictrace_engine::tick::EngineTick`'s own "every buffer allocated once in
//! `new`" contract).
//!
//! ## Per-tick mixing
//! [`ClientAudioTaps::mix_tick`] runs once per engine tick, right after that
//! tick's live blocks are drained (`engine_thread::spawn`'s loop, right
//! after `EngineTick::run_with` returns): it briefly locks the tap table —
//! the same "O(taps) work under a brief lock, never held across the whole
//! tick" precedent `engine_thread`'s per-tick patch-fan-out lookup already
//! established — and, for each connected client, sums that tick's freshly
//! drained per-channel blocks per the tap's `ListenSelection` (identical
//! solo/multi/trim semantics to the local operator's own mix, spec/02 §2.8)
//! then runs the result through `mixbus::soft_clip` — the exact DSP kernel
//! `EngineTick::run_with` itself calls, reused rather than re-derived — and
//! pushes the mono result into the tap's ring. Mono, not dual-mono: spec/03
//! §3.4 is explicit that a network listener's mix downmixes to mono before
//! encoding. A session with zero connected clients (or `--no-network`) pays
//! only the cost of locking an empty table.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mictrace_engine::mixbus::{self, ListenSelection};
use mictrace_engine::replay::{i16_to_f32, ReplayReader};
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::EngineTick;
use mictrace_engine::transport::{TapSource, TickPlan, Transport, TransportCommand};

pub type ClientId = u64;

/// Ring capacity for a tap (mono samples). One 20 ms Opus frame is 960
/// samples (spec/03 §3.4); rounded up to the next power of two
/// (`SampleRing::new`), this is ~85 ms of headroom — generous relative to
/// the ~5 ms tick cadence that fills it and the 20 ms cadence that drains
/// it, so an ordinary (non-realtime-scheduled) T3 encoder task falling a
/// tick or two behind never loses samples it hasn't encoded yet. Trivially
/// small either way: 4096 × 4 B = 16 KiB per connected client.
pub const TAP_RING_CAPACITY_FRAMES: usize = 4096;

struct TapState {
    selection: ListenSelection,
    /// Pre-allocated in [`ClientAudioTaps::insert`] — the engine tick
    /// thread only ever writes into slots that already exist here.
    mix_scratch: Vec<f32>,
    /// This client's own replay transport (spec/03 §3.2 "Per-client replay
    /// transport", TODO M4.14) — a pure per-listener state machine, exactly
    /// like the local operator's `engine_thread::TransportControl` wraps,
    /// but owned by the tap rather than the tick thread: this client's
    /// scrub never affects anyone else's audio, live mix included. Driven
    /// by [`ClientAudioTap::plan_frame`] on the T3 encode task's 20 ms
    /// cadence (`net::audio_encode::run`), never the engine tick thread.
    transport: Transport,
    /// Wire `TransportCommand`s queued by `dispatch_command`'s
    /// `Command::Transport` arm, drained into `transport` by
    /// [`ClientAudioTap::plan_frame`] — same drain-per-firing pattern as
    /// `engine_thread::TransportControl::apply_to`, just queued per-tap
    /// instead of on a shared control handle (this client's commands only
    /// ever touch this client's own transport).
    pending_transport: Vec<TransportCommand>,
}

/// One connected client's live monitor-mix feed. Cheap to clone (`Arc`
/// inside via [`ClientAudioTaps`]'s table) — the T3 encoder task
/// (`net::audio_encode::run`) holds its own clone of the `Arc` returned by
/// [`ClientAudioTaps::insert`] for the lifetime of that connection.
pub struct ClientAudioTap {
    id: ClientId,
    state: Mutex<TapState>,
    ring: SampleRing,
}

impl ClientAudioTap {
    pub fn id(&self) -> ClientId {
        self.id
    }

    /// Updates this tap's `ListenSelection` — the single place a client's
    /// current selection lives (TODO M4.6's design decision: previously
    /// stored a second time on `net::registry::ClientRegistry`'s own
    /// `Entry`, which nothing but this tap actually needed to read).
    /// Converts from the wire type; the tick-thread mix loop only ever
    /// touches `mictrace_engine::mixbus::ListenSelection`.
    pub fn set_listen(&self, selection: &mictrace_proto::ListenSelection) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .selection = to_engine_selection(selection);
    }

    /// The wire form of this tap's current selection — read-back surface
    /// for tests and any future diagnostics/UI use, mirroring what
    /// `ClientRegistry::listen_selection` used to expose directly.
    pub fn listen_selection(&self) -> mictrace_proto::ListenSelection {
        from_engine_selection(
            &self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .selection,
        )
    }

    /// T3 side (`net::audio_encode`): pops up to `out.len()` mono samples,
    /// returning how many were actually available. A caller wanting
    /// "silence on underrun" zero-fills the remainder itself, matching
    /// `SampleRing::pop_into`'s own documented contract.
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        self.ring.pop_into(out)
    }

    /// T3 side (`net::audio_encode`): discards every sample currently
    /// buffered in this tap's live ring without copying it anywhere.
    /// `mix_tick` (the engine tick thread) pushes fresh 240-sample live
    /// blocks into every tap's ring every ~5 ms *unconditionally*, whether
    /// or not this frame's `TickPlan::source` is actually `Live` (this
    /// module's own doc comment: the tick thread never looks at a tap's
    /// transport). While the plan is `Replay`/`Silence`, `net::audio_encode`
    /// never calls [`pop_into`](Self::pop_into), so without this the ring
    /// pins at capacity (overwrite-oldest silently dropping the *oldest*
    /// live samples, not the newest) and stays exactly that full forever:
    /// when the plan later returns to `Live`, `pop_into` resumes at
    /// whatever position `push`'s overwrite-oldest last force-advanced
    /// `read` to, which is permanently `TAP_RING_CAPACITY_FRAMES` samples
    /// (~85 ms) behind the write cursor — the client never catches back up
    /// to the true live edge, and phase jitter between the ~5 ms tick and
    /// this task's 20 ms cadence keeps the ring pinned at capacity, so
    /// overwrite-oldest keeps firing indefinitely (periodic 240-sample
    /// glitches), not just once at the seek. Calling this every firing
    /// while the plan isn't `Live` keeps the ring near-empty, so a snap
    /// back to `Live` resumes `pop_into` at (approximately) the true live
    /// edge instead of a fixed ~85 ms-stale offset. Loops `SampleRing::pop`
    /// directly rather than through `pop_into` so there's no scratch buffer
    /// to size against the ring's capacity.
    pub fn drain_stale(&self) {
        while self.ring.pop().is_some() {}
    }

    /// This tap's live ring's overrun count (`SampleRing::overruns`) —
    /// Diagnostics/test surface (mirrors [`ClientAudioTaps::len`]'s own
    /// "diagnostics and tests" framing): a healthy, flowing tap should show
    /// this staying flat once connected, the same "no more concealments
    /// once flowing" invariant `net::audio_encode`'s loopback tests already
    /// check for decode-side drops, just at the tick→tap boundary instead.
    pub fn ring_overruns(&self) -> u64 {
        self.ring.overruns()
    }

    /// Queues a wire `Command::Transport` (spec/03 §3.2, TODO M4.14) onto
    /// this tap for [`plan_frame`](Self::plan_frame) to drain on the next
    /// 20 ms firing — called from `mictrace-desktop`'s `dispatch_command`
    /// chokepoint (`Command::Transport` arm) via
    /// [`ClientAudioTaps::queue_transport`].
    pub fn queue_transport(&self, cmd: mictrace_proto::TransportCommand) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_transport
            .push(to_engine_transport_command(cmd));
    }

    /// T3 side (`net::audio_encode`): drains every queued
    /// [`queue_transport`](Self::queue_transport) command into this tap's
    /// `Transport` (in order, so a seek-then-pause pair still composes
    /// correctly) and then ticks it exactly once for a `block_len`-sample
    /// frame at `live_edge` — one call per 20 ms encoder firing, mirroring
    /// `engine_thread::TransportControl::apply_to` + `Transport::tick`'s own
    /// per-engine-tick pairing, just at this task's coarser cadence
    /// (spec/03 §3.2's "the engine tick thread is untouched"). Returns the
    /// resulting [`TickPlan`] plus a snapshot of this tap's current
    /// `ListenSelection` (engine type, not narrowed to the wire's `u16`) —
    /// *only* when `plan.source` is [`TapSource::Replay`], the one arm
    /// `net::audio_encode::run`'s caller actually reads it in
    /// (`TapSource::Live` pops straight off the ring, `TapSource::Silence`
    /// zero-fills; neither ever looks at the selection). Skipping the clone
    /// on those two arms avoids a `HashMap` allocation (`Multi` selections)
    /// on every 20 ms firing while this tap's state mutex — the same lock
    /// the engine tick thread's `mix_tick` contends every ~5 ms — is held.
    /// Both the plan and the (possibly cloned) selection are still taken
    /// under that one lock, so the caller never mixes a `TickPlan` against a
    /// selection that changed in between.
    pub fn plan_frame(
        &self,
        block_len: u64,
        live_edge: u64,
    ) -> (TickPlan, Option<ListenSelection>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let TapState {
            transport,
            pending_transport,
            selection,
            ..
        } = &mut *state;
        for cmd in pending_transport.drain(..) {
            transport.command(cmd, live_edge);
        }
        let plan = transport.tick(block_len, live_edge);
        let selection = matches!(plan.source, TapSource::Replay { .. }).then(|| selection.clone());
        (plan, selection)
    }
}

/// Shared handle: every clone refers to the same underlying tap table
/// (`Arc` inside), matching `net::registry::ClientRegistry`'s shared-handle
/// shape.
#[derive(Clone)]
pub struct ClientAudioTaps {
    inner: Arc<Mutex<HashMap<ClientId, Arc<ClientAudioTap>>>>,
    block_len: usize,
}

impl ClientAudioTaps {
    /// `block_len` is the engine tick's block size (spec/02 §2.1, fixed for
    /// the life of a session) — every tap's `mix_scratch` is pre-sized to
    /// it so [`mix_tick`](Self::mix_tick) never reallocates.
    pub fn new(block_len: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            block_len,
        }
    }

    /// Creates a fresh tap for a just-`Welcome`d client. Every buffer is
    /// allocated here, on the caller's thread (the connection task's tokio
    /// worker in production) — never on the engine tick thread. Returns the
    /// tap so the caller can hand it straight to the per-client encoder
    /// task.
    pub fn insert(&self, id: ClientId) -> Arc<ClientAudioTap> {
        let tap = Arc::new(ClientAudioTap {
            id,
            state: Mutex::new(TapState {
                selection: ListenSelection::None,
                mix_scratch: vec![0.0; self.block_len],
                transport: Transport::new(),
                pending_transport: Vec::new(),
            }),
            ring: SampleRing::new(TAP_RING_CAPACITY_FRAMES),
        });
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, tap.clone());
        tap
    }

    /// Destroys `id`'s tap. A no-op if `id` was never registered or was
    /// already removed — the same "client already gone" race every other
    /// per-client method in this codebase's network layer tolerates.
    pub fn remove(&self, id: ClientId) {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }

    pub fn set_listen(&self, id: ClientId, selection: &mictrace_proto::ListenSelection) {
        if let Some(tap) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
        {
            tap.set_listen(selection);
        }
    }

    pub fn listen_selection(&self, id: ClientId) -> Option<mictrace_proto::ListenSelection> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .map(|tap| tap.listen_selection())
    }

    /// `id`'s tap's [`ClientAudioTap::ring_overruns`] — `None` if `id` was
    /// never registered or has already disconnected, same convention as
    /// [`listen_selection`](Self::listen_selection).
    pub fn ring_overruns(&self, id: ClientId) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .map(|tap| tap.ring_overruns())
    }

    /// Queues `id`'s `Command::Transport` onto its tap (spec/03 §3.2, TODO
    /// M4.14) — a no-op if `id` was never registered or has already
    /// disconnected, same harmless-if-gone convention as
    /// [`set_listen`](Self::set_listen).
    pub fn queue_transport(&self, id: ClientId, cmd: mictrace_proto::TransportCommand) {
        if let Some(tap) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
        {
            tap.queue_transport(cmd);
        }
    }

    /// How many taps are currently registered — Diagnostics/test surface,
    /// same shape as `ClientRegistry::len`.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Engine-tick-thread side: see this module's doc comment for the full
    /// "brief lock, O(taps) work, no allocation" contract.
    pub fn mix_tick(&self, tick: &EngineTick) {
        let taps = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for tap in taps.values() {
            let mut state = tap.state.lock().unwrap_or_else(|p| p.into_inner());
            let TapState {
                selection,
                mix_scratch,
                ..
            } = &mut *state;
            mix_mono(tick, selection, mix_scratch);
            tap.ring.push_slice(mix_scratch);
        }
    }
}

/// The per-tap DSP itself (spec/02 §2.8, spec/03 §3.4): sum this tick's live
/// per-channel blocks per `selection`'s solo/multi/trim, then
/// `mixbus::soft_clip` — the same kernel `EngineTick::run_with` calls for
/// the local operator's own dual-mono mix, reused here rather than
/// re-derived, just kept mono (spec/03 §3.4: "mono (dual-mono selections
/// downmix)") instead of duplicated into `[L, R]`. `out.len()` must equal
/// the tick's `block_len` (guaranteed by construction: `mix_scratch` is
/// sized to it in [`ClientAudioTaps::insert`]) — a missing/short channel
/// block still can't panic here, `zip` just stops early, same as
/// `EngineTick::run_with`'s own contract for a dropped-out channel.
fn mix_mono(tick: &EngineTick, selection: &ListenSelection, out: &mut [f32]) {
    for s in out.iter_mut() {
        *s = 0.0;
    }
    match selection {
        ListenSelection::None => {}
        ListenSelection::Solo(channel) => {
            let block = tick.channel_block(*channel as usize);
            for (slot, &s) in out.iter_mut().zip(block.iter()) {
                *slot = s;
            }
        }
        ListenSelection::Multi(trims) => {
            for (channel, trim) in trims {
                let block = tick.channel_block(*channel as usize);
                for (slot, &s) in out.iter_mut().zip(block.iter()) {
                    *slot += s * trim;
                }
            }
        }
    }
    for s in out.iter_mut() {
        *s = mixbus::soft_clip(*s);
    }
}

/// `mictrace_proto::ListenSelection` (wire) → `mictrace_engine::mixbus::
/// ListenSelection` (engine). Lives here rather than `mictrace_core::wire`
/// (which only ever converts proto ↔ core types, never engine types — a
/// `ListenSelection` is per-listener transient session state, not part of
/// `StateSnapshot`); `mictrace-server` already depends on both leaf crates
/// directly (`engine ← core ← server`, `proto ← core`), so the conversion
/// has a natural home here. `u16` wire channel ids widen losslessly to the
/// engine's `u32`.
pub fn to_engine_selection(selection: &mictrace_proto::ListenSelection) -> ListenSelection {
    match selection {
        mictrace_proto::ListenSelection::None => ListenSelection::None,
        mictrace_proto::ListenSelection::Solo(channel) => {
            ListenSelection::Solo(u32::from(*channel))
        }
        mictrace_proto::ListenSelection::Multi(trims) => ListenSelection::Multi(
            trims
                .iter()
                .map(|(channel, trim)| (u32::from(*channel), *trim))
                .collect(),
        ),
        // `ListenSelection` is `#[non_exhaustive]` (a leaf-crate forward-
        // compat forcing function, `mictrace-proto`'s crate doc comment) --
        // a wire variant this build predates reads as "nothing selected"
        // rather than failing to compile against a future addition.
        _ => ListenSelection::None,
    }
}

/// Inverse of [`to_engine_selection`] — narrows the engine's `u32` channel
/// index back to the wire's `u16`, lossless at the spec's 128-channel
/// ceiling (mirroring `mictrace-proto::types::ListenSelection`'s own doc
/// comment on this exact narrowing); a channel index that somehow exceeds
/// `u16::MAX` — never legitimately reachable — saturates to `u16::MAX`
/// rather than panicking.
pub fn from_engine_selection(selection: &ListenSelection) -> mictrace_proto::ListenSelection {
    match selection {
        ListenSelection::None => mictrace_proto::ListenSelection::None,
        ListenSelection::Solo(channel) => {
            mictrace_proto::ListenSelection::Solo(u16::try_from(*channel).unwrap_or(u16::MAX))
        }
        ListenSelection::Multi(trims) => mictrace_proto::ListenSelection::Multi(
            trims
                .iter()
                .map(|(channel, trim)| (u16::try_from(*channel).unwrap_or(u16::MAX), *trim))
                .collect(),
        ),
    }
}

/// `mictrace_proto::TransportCommand` (wire) → `mictrace_engine::transport::
/// TransportCommand` (engine) — same field-for-field, no-narrowing shape as
/// `TransportCommand`'s own doc comment describes (every payload is already
/// a plain `u64`). Lives here rather than `mictrace_core::wire` for the same
/// reason [`to_engine_selection`]'s doc comment gives: per-listener
/// transient session state, not part of `StateSnapshot`.
pub fn to_engine_transport_command(cmd: mictrace_proto::TransportCommand) -> TransportCommand {
    match cmd {
        mictrace_proto::TransportCommand::Live => TransportCommand::Live,
        mictrace_proto::TransportCommand::Seek(t) => TransportCommand::Seek(t),
        mictrace_proto::TransportCommand::JumpBack(n) => TransportCommand::JumpBack(n),
        mictrace_proto::TransportCommand::JumpForward(n) => TransportCommand::JumpForward(n),
        mictrace_proto::TransportCommand::TogglePlay => TransportCommand::TogglePlay,
        // `TransportCommand` is `#[non_exhaustive]` — a wire variant this
        // build predates reads as `Live` (the least surprising fallback:
        // "do nothing to the currently-playing state" isn't available here
        // since every variant *does* something, so snapping to live is the
        // safest no-op-ish default) rather than failing to compile against
        // a future addition.
        _ => TransportCommand::Live,
    }
}

/// Sources one client tap's replay frame (spec/03 §3.2 "Per-client replay
/// transport", TODO M4.14): per `selection`'s solo/multi-trim channels,
/// [`ReplayReader::read_at`] at absolute time `start` — the same wait-free
/// seqlock read `engine_thread::fill_replay_block` uses server-side for the
/// local operator's own replay, safely callable cross-thread
/// (`ReplayReader`'s own doc comment) from this T3 encode task rather than
/// the engine tick thread — then the identical solo/multi-trim +
/// `mixbus::soft_clip` mix semantics [`mix_mono`] uses for the live tap.
/// `out` is cleared (zeroed) first. A channel with no reader (that ring
/// failed to create) or a torn/short read (the seek aged out of the window,
/// or a concurrent writer overwrote a copied slot mid-read) contributes
/// silence for that channel rather than panicking — the exact same
/// missing-writer/short-read tolerance `fill_replay_block` documents.
/// `i16_scratch` is reused across channels within one call (each channel's
/// read is fully accumulated into `out` before the next channel's read
/// reuses it), so its length only needs to cover one channel's block, not
/// every selected channel's.
pub fn mix_replay_mono(
    selection: &ListenSelection,
    readers: &[Option<ReplayReader>],
    start: u64,
    i16_scratch: &mut [i16],
    out: &mut [f32],
) {
    for s in out.iter_mut() {
        *s = 0.0;
    }
    match selection {
        ListenSelection::None => {}
        ListenSelection::Solo(channel) => {
            mix_replay_channel(readers, *channel, start, 1.0, i16_scratch, out);
        }
        ListenSelection::Multi(trims) => {
            for (&channel, &trim) in trims {
                mix_replay_channel(readers, channel, start, trim, i16_scratch, out);
            }
        }
    }
    for s in out.iter_mut() {
        *s = mixbus::soft_clip(*s);
    }
}

fn mix_replay_channel(
    readers: &[Option<ReplayReader>],
    channel: u32,
    start: u64,
    trim: f32,
    i16_scratch: &mut [i16],
    out: &mut [f32],
) {
    let Some(reader) = readers.get(channel as usize).and_then(Option::as_ref) else {
        return;
    };
    let n = reader.read_at(start, i16_scratch);
    for (slot, &sample) in out.iter_mut().zip(i16_scratch[..n].iter()) {
        *slot += i16_to_f32(sample) * trim;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_engine::ring::SampleRing as EngineSampleRing;

    fn tick_with_blocks(channel_blocks: &[(usize, &[f32])], block_len: usize) -> EngineTick {
        let max_ch = channel_blocks.iter().map(|(ch, _)| *ch).max().unwrap_or(0);
        let rings: Vec<EngineSampleRing> = (0..=max_ch)
            .map(|ch| {
                let ring = EngineSampleRing::new(block_len.max(2));
                if let Some((_, block)) = channel_blocks.iter().find(|(c, _)| *c == ch) {
                    ring.push_slice(block);
                }
                ring
            })
            .collect();
        let refs: Vec<&EngineSampleRing> = rings.iter().collect();
        let mut tick = EngineTick::new(max_ch + 1, block_len, 48_000);
        let _ = tick.run(&refs, &ListenSelection::None);
        // `EngineTick::channel_block` reads back `tick`'s own internal
        // scratch (populated by `run` above), not anything borrowed from
        // `rings` -- safe to drop `rings`/`refs` here and return `tick` on
        // its own.
        tick
    }

    #[test]
    fn insert_creates_a_tap_with_none_selection_and_removable() {
        let taps = ClientAudioTaps::new(240);
        assert!(taps.is_empty());
        let tap = taps.insert(1);
        assert_eq!(tap.id(), 1);
        assert_eq!(taps.len(), 1);
        assert_eq!(
            tap.listen_selection(),
            mictrace_proto::ListenSelection::None
        );
        taps.remove(1);
        assert!(taps.is_empty());
    }

    #[test]
    fn remove_on_unknown_id_is_a_harmless_no_op() {
        let taps = ClientAudioTaps::new(240);
        taps.remove(999);
        assert!(taps.is_empty());
    }

    #[test]
    fn set_listen_and_listen_selection_round_trip_through_the_wire_type() {
        let taps = ClientAudioTaps::new(240);
        let tap = taps.insert(1);
        let selection = mictrace_proto::ListenSelection::multi([(1, 1.0), (2, 0.5)]);
        taps.set_listen(1, &selection);
        assert_eq!(
            taps.listen_selection(1).map(normalized),
            Some(normalized(selection.clone()))
        );
        assert_eq!(normalized(tap.listen_selection()), normalized(selection));
    }

    #[test]
    fn set_listen_on_unknown_id_is_a_harmless_no_op() {
        let taps = ClientAudioTaps::new(240);
        taps.set_listen(999, &mictrace_proto::ListenSelection::solo(3));
        assert_eq!(taps.listen_selection(999), None);
    }

    /// Sorts a `Multi` selection's trim pairs by channel so two selections
    /// that differ only in the engine `HashMap`'s (unspecified) iteration
    /// order still compare equal -- `to_engine_selection`/
    /// `from_engine_selection` round-trip through exactly that HashMap, so
    /// pair order isn't preserved by construction, only the pair *set* is.
    fn normalized(selection: mictrace_proto::ListenSelection) -> mictrace_proto::ListenSelection {
        match selection {
            mictrace_proto::ListenSelection::Multi(mut trims) => {
                trims.sort_by_key(|(channel, _)| *channel);
                mictrace_proto::ListenSelection::Multi(trims)
            }
            other => other,
        }
    }

    #[test]
    fn listen_selection_conversion_round_trips_every_shape() {
        let cases = [
            mictrace_proto::ListenSelection::None,
            mictrace_proto::ListenSelection::solo(12),
            mictrace_proto::ListenSelection::multi([(1, 1.0), (2, 0.5)]),
        ];
        for case in cases {
            let engine = to_engine_selection(&case);
            let back = from_engine_selection(&engine);
            assert_eq!(normalized(back), normalized(case));
        }
    }

    #[test]
    fn mix_mono_solo_matches_the_selected_channel_soft_clipped() {
        let block_len = 4;
        let ch0: Vec<f32> = vec![0.9; block_len]; // above the soft-clip knee
        let tick = tick_with_blocks(&[(0, &ch0)], block_len);
        let mut out = vec![0.0f32; block_len];
        mix_mono(&tick, &ListenSelection::Solo(0), &mut out);
        let expected = mixbus::soft_clip(0.9);
        for &s in &out {
            assert!((s - expected).abs() < 1e-6, "got {s}, expected {expected}");
        }
    }

    #[test]
    fn mix_mono_none_selection_is_silence() {
        let block_len = 4;
        let ch0: Vec<f32> = vec![0.9; block_len];
        let tick = tick_with_blocks(&[(0, &ch0)], block_len);
        let mut out = vec![1.0f32; block_len]; // pre-dirtied, must be zeroed
        mix_mono(&tick, &ListenSelection::None, &mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn mix_mono_multi_sums_trims_and_soft_clips_like_mixbus() {
        let block_len = 4;
        let ch0: Vec<f32> = vec![0.5; block_len];
        let ch1: Vec<f32> = vec![0.5; block_len];
        let tick = tick_with_blocks(&[(0, &ch0), (1, &ch1)], block_len);
        let selection = ListenSelection::multi([(0, 1.0), (1, 1.0)]);
        let mut out = vec![0.0f32; block_len];
        mix_mono(&tick, &selection, &mut out);

        // Parity check against `mixbus::mix`'s own reference dual-mono
        // output for the identical selection/blocks (the "reuse-vs-
        // duplicate" check TODO M4.6 asks for): the mono result here must
        // equal that reference's `L` (== `R`) channel exactly.
        let mut channel_blocks = std::collections::HashMap::new();
        channel_blocks.insert(0u32, ch0.as_slice());
        channel_blocks.insert(1u32, ch1.as_slice());
        let wire_selection = mixbus::ListenSelection::multi([(0, 1.0), (1, 1.0)]);
        let reference = mixbus::mix(&wire_selection, &channel_blocks, block_len);

        for (mono, stereo) in out.iter().zip(reference.iter()) {
            assert_eq!(stereo[0], stereo[1], "mixbus::mix must be dual-mono");
            assert!(
                (mono - stereo[0]).abs() < 1e-6,
                "tap mono mix {mono} must match mixbus::mix's channel, got {}",
                stereo[0]
            );
        }
        // 0.5 + 0.5 = 1.0, above the clip threshold -- confirms this test
        // actually exercises the soft-clip branch, not just the linear one.
        assert!(out[0] < 1.0 && out[0] > 0.9, "got {}", out[0]);
    }

    #[test]
    fn mix_mono_missing_channel_contributes_silence_not_panic() {
        let block_len = 4;
        let ch0: Vec<f32> = vec![0.3; block_len];
        let tick = tick_with_blocks(&[(0, &ch0)], block_len);
        // Channel 99 doesn't exist in this tick's scratch at all.
        let selection = ListenSelection::multi([(0, 1.0), (99, 1.0)]);
        let mut out = vec![0.0f32; block_len];
        mix_mono(&tick, &selection, &mut out);
        for &s in &out {
            assert!((s - 0.3).abs() < 1e-6, "got {s}");
        }
    }

    #[test]
    fn mix_tick_pushes_a_mixed_block_into_each_registered_taps_ring() {
        let block_len = 4;
        let ch0: Vec<f32> = vec![0.4; block_len];
        let tick = tick_with_blocks(&[(0, &ch0)], block_len);

        let taps = ClientAudioTaps::new(block_len);
        let tap_a = taps.insert(1);
        let tap_b = taps.insert(2);
        taps.set_listen(1, &mictrace_proto::ListenSelection::solo(0));
        // tap_b keeps the default `None` selection -- must read back silence.

        taps.mix_tick(&tick);

        let mut out_a = vec![0.0f32; block_len];
        assert_eq!(tap_a.pop_into(&mut out_a), block_len);
        for &s in &out_a {
            assert!((s - 0.4).abs() < 1e-6, "got {s}");
        }

        let mut out_b = vec![-1.0f32; block_len];
        assert_eq!(tap_b.pop_into(&mut out_b), block_len);
        assert!(out_b.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn mix_tick_on_an_empty_tap_table_is_a_harmless_no_op() {
        let block_len = 4;
        let tick = tick_with_blocks(&[], block_len);
        let taps = ClientAudioTaps::new(block_len);
        taps.mix_tick(&tick); // must not panic
        assert!(taps.is_empty());
    }

    #[test]
    fn to_engine_transport_command_mirrors_every_wire_shape() {
        assert_eq!(
            to_engine_transport_command(mictrace_proto::TransportCommand::Live),
            TransportCommand::Live
        );
        assert_eq!(
            to_engine_transport_command(mictrace_proto::TransportCommand::Seek(42)),
            TransportCommand::Seek(42)
        );
        assert_eq!(
            to_engine_transport_command(mictrace_proto::TransportCommand::JumpBack(10)),
            TransportCommand::JumpBack(10)
        );
        assert_eq!(
            to_engine_transport_command(mictrace_proto::TransportCommand::JumpForward(10)),
            TransportCommand::JumpForward(10)
        );
        assert_eq!(
            to_engine_transport_command(mictrace_proto::TransportCommand::TogglePlay),
            TransportCommand::TogglePlay
        );
    }

    #[test]
    fn plan_frame_defaults_to_live_with_no_fade() {
        let taps = ClientAudioTaps::new(4);
        let tap = taps.insert(1);
        let (plan, selection) = tap.plan_frame(240, 10_000);
        assert_eq!(plan.source, mictrace_engine::transport::TapSource::Live);
        assert_eq!(plan.fade, (1.0, 1.0));
        // `Live` never reads the selection back -- `plan_frame` skips the
        // clone entirely on this arm.
        assert_eq!(selection, None);
    }

    #[test]
    fn plan_frame_drains_queued_transport_commands_in_order() {
        let taps = ClientAudioTaps::new(4);
        let tap = taps.insert(1);
        taps.queue_transport(1, mictrace_proto::TransportCommand::Seek(48_000));
        // First tick after a seek: the ramp-down of the old (Live) source.
        // Still ramping down `Live` -- no selection clone yet.
        let (plan1, selection1) = tap.plan_frame(240, 100_000);
        assert_eq!(plan1.fade, (1.0, 0.0));
        assert_eq!(selection1, None);
        // Second tick: the new Replay source ramps in and the selection is
        // now cloned out for the caller.
        let (plan2, selection2) = tap.plan_frame(240, 100_000);
        assert_eq!(
            plan2.source,
            mictrace_engine::transport::TapSource::Replay { start: 48_000 }
        );
        assert_eq!(plan2.fade, (0.0, 1.0));
        assert_eq!(selection2, Some(ListenSelection::None));
    }

    #[test]
    fn plan_frame_only_clones_the_selection_on_the_replay_arm() {
        let taps = ClientAudioTaps::new(4);
        let tap = taps.insert(1);
        taps.set_listen(1, &mictrace_proto::ListenSelection::solo(3));
        // Still Live (no transport command queued): selection stays `None`.
        let (plan, selection) = tap.plan_frame(240, 10_000);
        assert_eq!(plan.source, mictrace_engine::transport::TapSource::Live);
        assert_eq!(selection, None);
    }

    #[test]
    fn drain_stale_empties_the_ring_without_returning_anything() {
        let taps = ClientAudioTaps::new(4);
        let tap = taps.insert(1);
        let block_len = 4;
        let ch0 = vec![0.4f32; block_len];
        let tick = tick_with_blocks(&[(0, &ch0)], block_len);
        taps.set_listen(1, &mictrace_proto::ListenSelection::solo(0));
        taps.mix_tick(&tick);
        taps.mix_tick(&tick);

        tap.drain_stale();

        let mut out = vec![-1.0f32; 16];
        assert_eq!(
            tap.pop_into(&mut out),
            0,
            "ring must be empty after drain_stale"
        );
    }

    /// The bug this guards against: `mix_tick` keeps pushing fresh live
    /// blocks into the ring every tick regardless of the transport plan's
    /// source, so if a caller (like `net::audio_encode::run`) stops calling
    /// `pop_into` while replaying/silent without draining, the ring pins at
    /// `TAP_RING_CAPACITY_FRAMES` and every further push overruns
    /// (overwrite-oldest). Calling `drain_stale` every firing instead
    /// (this test's own loop) must keep the overrun counter flat.
    #[test]
    fn drain_stale_called_every_tick_prevents_the_ring_from_ever_overrunning() {
        let taps = ClientAudioTaps::new(4);
        let tap = taps.insert(1);
        let block_len = 4;
        let ch0 = vec![0.4f32; block_len];
        let tick = tick_with_blocks(&[(0, &ch0)], block_len);
        taps.set_listen(1, &mictrace_proto::ListenSelection::solo(0));

        // Many more ticks than the ring's capacity could ever hold -- if
        // nothing drained the ring, this would overrun many times over.
        for _ in 0..(TAP_RING_CAPACITY_FRAMES / block_len) * 4 {
            taps.mix_tick(&tick);
            tap.drain_stale();
        }

        assert_eq!(
            tap.ring_overruns(),
            0,
            "draining every tick must keep the ring from ever pinning at capacity"
        );
    }

    #[test]
    fn queue_transport_on_unknown_id_is_a_harmless_no_op() {
        let taps = ClientAudioTaps::new(4);
        taps.queue_transport(999, mictrace_proto::TransportCommand::Live); // must not panic
        assert!(taps.is_empty());
    }

    /// Scripted-ring replay mix correctness (M4.14's test list): writes a
    /// known per-channel pattern into real `ReplayWriter`s (the same test
    /// seam `mictrace_engine::replay`'s own tests use), reads it back
    /// through [`mix_replay_mono`] via cross-thread [`ReplayReader`]s, and
    /// checks the result matches [`mixbus::mix`]'s reference dual-mono
    /// output for the identical selection/samples — the same parity check
    /// [`mix_mono_multi_sums_trims_and_soft_clips_like_mixbus`] makes for
    /// the live path.
    #[test]
    fn mix_replay_mono_reads_a_scripted_pattern_and_matches_mixbus_reference() {
        use mictrace_engine::replay::ReplayWriter;

        let block_len = 4;
        let ch0_samples: [f32; 4] = [0.5, 0.5, 0.5, 0.5];
        let ch1_samples: [f32; 4] = [0.5, 0.5, 0.5, 0.5];

        let (mut writer0, handle0) = ReplayWriter::create_with_capacity(48_000, 1_000).unwrap();
        let (mut writer1, handle1) = ReplayWriter::create_with_capacity(48_000, 1_000).unwrap();
        writer0.append(&ch0_samples);
        writer1.append(&ch1_samples);
        let start = 0u64;

        let readers = vec![
            Some(ReplayReader::open(&handle0)),
            Some(ReplayReader::open(&handle1)),
        ];
        let selection = ListenSelection::multi([(0, 1.0), (1, 1.0)]);
        let mut i16_scratch = vec![0i16; block_len];
        let mut out = vec![0.0f32; block_len];
        mix_replay_mono(&selection, &readers, start, &mut i16_scratch, &mut out);

        let mut channel_blocks = std::collections::HashMap::new();
        channel_blocks.insert(0u32, ch0_samples.as_slice());
        channel_blocks.insert(1u32, ch1_samples.as_slice());
        let wire_selection = mixbus::ListenSelection::multi([(0, 1.0), (1, 1.0)]);
        let reference = mixbus::mix(&wire_selection, &channel_blocks, block_len);

        for (mono, stereo) in out.iter().zip(reference.iter()) {
            // f32 -> i16 -> f32 through the replay ring loses a little
            // precision (`i16_to_f32`/`f32_to_i16`'s own quantization) —
            // the mixbus reference has no such round trip, so this
            // tolerance is a touch looser than the live-path test's 1e-6.
            assert!(
                (mono - stereo[0]).abs() < 2e-3,
                "replay mono mix {mono} must match mixbus::mix's channel, got {}",
                stereo[0]
            );
        }
    }

    #[test]
    fn mix_replay_mono_missing_reader_contributes_silence_not_panic() {
        let selection = ListenSelection::multi([(0, 1.0), (5, 1.0)]);
        let readers: Vec<Option<ReplayReader>> = vec![None];
        let mut i16_scratch = vec![0i16; 4];
        let mut out = vec![1.0f32; 4]; // pre-dirtied, must be zeroed
        mix_replay_mono(&selection, &readers, 0, &mut i16_scratch, &mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn mix_replay_mono_solo_matches_mixbus_soft_clip_above_the_knee() {
        use mictrace_engine::replay::ReplayWriter;

        let block_len = 4;
        let samples: [f32; 4] = [0.9; 4]; // above the soft-clip knee
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000).unwrap();
        writer.append(&samples);
        let readers = vec![Some(ReplayReader::open(&handle))];
        let selection = ListenSelection::Solo(0);
        let mut i16_scratch = vec![0i16; block_len];
        let mut out = vec![0.0f32; block_len];
        mix_replay_mono(&selection, &readers, 0, &mut i16_scratch, &mut out);
        let expected = mixbus::soft_clip(0.9);
        for &s in &out {
            assert!((s - expected).abs() < 2e-3, "got {s}, expected {expected}");
        }
    }
}

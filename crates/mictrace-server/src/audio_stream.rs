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
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::EngineTick;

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
}

//! Client-side jitter buffer (spec/03-network-protocol.md §3.4, TODO M4.6).
//! **Pure**: no tokio, no `opus`, no I/O — a plain sequence-keyed reorder
//! buffer so it's trivially unit-testable with synthetic seq/arrival
//! patterns (push order simulates network arrival order, independent of
//! wall-clock time). `net::client_session`'s datagram-receive loop pushes
//! decoded `DatagramHeader::seq` + Opus payload bytes in as they arrive;
//! a paced 20 ms consumer task pops from it and feeds `audio_codec::
//! AudioDecoder` (real Opus decode/PLC lives one layer up — this module
//! only ever hands back raw bytes or "nothing here, conceal").
//!
//! ## Depth: priming and playback
//! [`JitterBuffer`] starts "priming": pushed frames just accumulate (keyed
//! by `seq`, so out-of-order arrivals sort themselves out) until at least
//! `target_depth` distinct frames are buffered, then it starts "playing"
//! from the oldest buffered `seq`. [`JitterBuffer::pop_next`] never blocks
//! (spec/03 §3.4: "underrun → concealment, never blocking") — while priming
//! it reports [`PopResult::Empty`]; once playing, each call advances the
//! expected sequence by exactly one and returns [`PopResult::Frame`] (found
//! it), [`PopResult::Missing`] (a genuine mid-stream gap — later frames are
//! already buffered, this one just never showed up in time) or
//! [`PopResult::Empty`] (the buffer has completely drained — nothing
//! buffered at all, not even a later frame — which also re-arms priming so
//! the next real arrival re-buffers up to `target_depth` instead of
//! reporting an unbounded stream of misses one at a time). Both
//! `Missing`/`Empty` mean the same thing to a caller — run Opus PLC
//! (`AudioDecoder::decode(None)`) — the distinction is only diagnostic.
//!
//! ## Adaptive depth heuristic (spec/03 §3.4: "target 2 frames, growing to
//! 6 under measured jitter")
//! Every [`push`](JitterBuffer::push) tracks how far behind the newest
//! sequence number seen so far a just-arrived frame is (its **reorder
//! distance**). Once that distance exceeds the current `target_depth`, this
//! frame would have missed its play-out slot at the current depth — TODO
//! M4.6's "late-arrival tracking" — so `target_depth` grows by one (capped
//! at [`MAX_TARGET_DEPTH`]). Depth shrinks back down by one (floored at
//! [`MIN_TARGET_DEPTH`]) after [`SHRINK_AFTER_HEALTHY_POPS`] *consecutive*
//! successful (non-concealed) pops — a sustained quiet stretch, not a
//! single lucky frame — keeping latency as low as the network currently
//! allows rather than permanently parked at whatever the worst jitter
//! burst ever demanded.
//!
//! Stale/duplicate arrivals (spec/03 §3.2: "receivers drop stale packets
//! rather than reorder") are dropped in `push` — a duplicate `seq` already
//! buffered, or one older than the next slot about to play — both counted
//! as `late_drops`.

use std::collections::BTreeMap;

/// Initial/minimum play-out buffering depth, in frames (spec/03 §3.4:
/// "target 2 frames (40 ms)").
pub const MIN_TARGET_DEPTH: u32 = 2;
/// Ceiling the adaptive heuristic grows to under sustained jitter (spec/03
/// §3.4: "growing to 6").
pub const MAX_TARGET_DEPTH: u32 = 6;
/// How many consecutive healthy (non-concealed) pops earn back one frame of
/// depth — at the 20 ms pop cadence spec/03 assumes, this is ~1 s of clean
/// playback, long enough that a single lucky frame amid ongoing jitter
/// can't cause a shrink/regrow flap.
const SHRINK_AFTER_HEALTHY_POPS: u32 = 50;

/// The outcome of one [`JitterBuffer::pop_next`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopResult {
    /// Found the expected frame — its raw (still Opus-encoded) payload.
    Frame(Vec<u8>),
    /// A genuine gap: later frames are already buffered, but this
    /// particular sequence number never arrived in time. Run PLC.
    Missing,
    /// Total underrun: nothing at all is buffered (priming, or a fully
    /// drained/stalled stream). Run PLC; priming re-arms automatically.
    Empty,
}

/// Snapshot of this buffer's health — feeds `ClientSessionState`/UI stats
/// (TODO M4.10's "< 1 conceal/min" acceptance check, TODO M4.8's UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JitterStats {
    /// Total PLC invocations this buffer has caused (`Missing` + `Empty`
    /// pops) — spec/03 §3.4's concealment count.
    pub concealments: u64,
    /// Total stale/duplicate arrivals dropped in `push`.
    pub late_drops: u64,
    /// Current adaptive target depth, in frames.
    pub depth: u32,
}

/// `true` when `seq` is strictly older than `floor` in wrapping serial-
/// number terms (the same trick `mictrace_proto::DatagramHeader::is_stale`
/// uses, but strict: `seq == floor` is the next slot waiting to be filled,
/// not stale).
fn is_older_than(seq: u32, floor: u32) -> bool {
    seq != floor && (seq.wrapping_sub(floor) as i32) < 0
}

/// `true` when `seq` is strictly newer than `reference` (wrapping).
fn is_newer_than(seq: u32, reference: u32) -> bool {
    seq != reference && (seq.wrapping_sub(reference) as i32) > 0
}

pub struct JitterBuffer {
    frames: BTreeMap<u32, Vec<u8>>,
    target_depth: u32,
    playing: bool,
    /// Meaningful only while `playing`: the sequence number about to be
    /// popped next.
    next_seq: u32,
    /// The highest sequence number ever pushed — the reference point
    /// `push` measures reorder distance against.
    latest_seq_seen: Option<u32>,
    healthy_pop_streak: u32,
    stats: JitterStats,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self {
            frames: BTreeMap::new(),
            target_depth: MIN_TARGET_DEPTH,
            playing: false,
            next_seq: 0,
            latest_seq_seen: None,
            healthy_pop_streak: 0,
            stats: JitterStats {
                depth: MIN_TARGET_DEPTH,
                ..JitterStats::default()
            },
        }
    }

    pub fn stats(&self) -> JitterStats {
        JitterStats {
            depth: self.target_depth,
            ..self.stats
        }
    }

    /// Number of frames currently buffered (for tests/diagnostics — not
    /// itself part of `JitterStats`, which reports the *target*, not the
    /// instantaneous occupancy).
    pub fn buffered_len(&self) -> usize {
        self.frames.len()
    }

    fn grow(&mut self) {
        if self.target_depth < MAX_TARGET_DEPTH {
            self.target_depth += 1;
        }
        self.healthy_pop_streak = 0;
    }

    fn maybe_shrink(&mut self) {
        if self.healthy_pop_streak >= SHRINK_AFTER_HEALTHY_POPS
            && self.target_depth > MIN_TARGET_DEPTH
        {
            self.target_depth -= 1;
            self.healthy_pop_streak = 0;
        }
    }

    /// Buffers one arrived frame keyed by `seq`. Drops (counted as
    /// `late_drops`) a duplicate `seq` already buffered, or one that's
    /// stale relative to what's already been played out. Otherwise updates
    /// the reorder-distance jitter heuristic (this module's doc comment)
    /// and, once at least `target_depth` distinct frames are buffered,
    /// transitions from priming to playing.
    pub fn push(&mut self, seq: u32, payload: Vec<u8>) {
        if self.frames.contains_key(&seq) {
            self.stats.late_drops += 1;
            return;
        }
        if self.playing && is_older_than(seq, self.next_seq) {
            self.stats.late_drops += 1;
            return;
        }

        match self.latest_seq_seen {
            None => self.latest_seq_seen = Some(seq),
            Some(latest) if is_newer_than(seq, latest) => self.latest_seq_seen = Some(seq),
            Some(latest) => {
                // Arrived out of order relative to the newest frame seen
                // so far -- how far behind is the jitter heuristic's signal.
                let reorder_distance = latest.wrapping_sub(seq);
                if reorder_distance > self.target_depth {
                    self.grow();
                }
            }
        }

        self.frames.insert(seq, payload);

        if !self.playing && self.frames.len() as u32 >= self.target_depth {
            if let Some(&oldest) = self.frames.keys().next() {
                self.next_seq = oldest;
                self.playing = true;
            }
        }
    }

    /// Never blocks (spec/03 §3.4). See this module's doc comment for the
    /// full `Frame`/`Missing`/`Empty` contract.
    pub fn pop_next(&mut self) -> PopResult {
        if !self.playing {
            self.stats.concealments += 1;
            return PopResult::Empty;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if let Some(payload) = self.frames.remove(&seq) {
            self.healthy_pop_streak += 1;
            self.maybe_shrink();
            return PopResult::Frame(payload);
        }
        self.stats.concealments += 1;
        self.healthy_pop_streak = 0;
        if self.frames.is_empty() {
            // Fully drained -- stop "playing" so the next real arrival
            // re-primes up to `target_depth` rather than free-running one
            // concealment at a time forever.
            self.playing = false;
            PopResult::Empty
        } else {
            PopResult::Missing
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(tag: u8) -> Vec<u8> {
        vec![tag]
    }

    #[test]
    fn pop_before_any_push_is_empty_and_counts_a_concealment() {
        let mut jb = JitterBuffer::new();
        assert_eq!(jb.pop_next(), PopResult::Empty);
        assert_eq!(jb.stats().concealments, 1);
    }

    #[test]
    fn in_order_arrival_plays_out_in_order_once_primed() {
        let mut jb = JitterBuffer::new();
        assert_eq!(jb.stats().depth, MIN_TARGET_DEPTH);
        // Priming: nothing pops until MIN_TARGET_DEPTH frames are buffered.
        jb.push(0, frame(0));
        assert_eq!(jb.pop_next(), PopResult::Empty, "still priming");
        jb.push(1, frame(1));
        // Now primed (2 frames buffered, target depth 2).
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
        jb.push(2, frame(2));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(1)));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(2)));
        // The one concealment is the priming-phase `Empty` pop above --
        // legitimate (nothing was buffered yet at that point), not a real
        // gap; every pop from actual playback onward was a clean `Frame`.
        assert_eq!(jb.stats().concealments, 1);
        assert_eq!(jb.stats().late_drops, 0);
    }

    #[test]
    fn reorder_within_the_window_still_plays_out_in_sequence_order() {
        let mut jb = JitterBuffer::new();
        // Arrival order 1, 0 (reordered) -- still primes at 2 frames, and
        // playback must still start from the *oldest sequence*, 0, not
        // arrival order.
        jb.push(1, frame(1));
        jb.push(0, frame(0));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(1)));
        assert_eq!(jb.stats().concealments, 0);
    }

    #[test]
    fn a_gap_reports_missing_and_counts_a_concealment_without_stalling() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(2, frame(2)); // seq 1 never arrives -- primed at depth 2.
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
        assert_eq!(jb.pop_next(), PopResult::Missing, "seq 1 is a genuine gap");
        assert_eq!(jb.stats().concealments, 1);
        // Playback keeps moving forward past the gap instead of stalling.
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(2)));
    }

    #[test]
    fn a_fully_drained_buffer_reports_empty_and_reprimes() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, frame(1));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(1)));
        // Nothing left at all (not even a later frame) -- total underrun.
        assert_eq!(jb.pop_next(), PopResult::Empty);
        assert_eq!(
            jb.pop_next(),
            PopResult::Empty,
            "still empty, still priming"
        );

        // A fresh arrival re-primes rather than resuming mid-stall.
        jb.push(5, frame(5));
        assert_eq!(
            jb.pop_next(),
            PopResult::Empty,
            "only one frame buffered so far"
        );
        jb.push(6, frame(6));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(5)));
    }

    #[test]
    fn duplicate_push_is_dropped_and_counted() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(0, frame(99)); // duplicate seq -- must not overwrite
        jb.push(1, frame(1));
        assert_eq!(jb.stats().late_drops, 1);
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
    }

    #[test]
    fn stale_push_after_playback_has_moved_on_is_dropped_and_counted() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, frame(1));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
        // seq 0 already played out -- a late arrival for it now is stale.
        jb.push(0, frame(123));
        assert_eq!(jb.stats().late_drops, 1);
    }

    #[test]
    fn depth_grows_under_synthetic_jitter_and_caps_at_the_maximum() {
        let mut jb = JitterBuffer::new();
        assert_eq!(jb.stats().depth, MIN_TARGET_DEPTH);
        // Each round: push a new high-water mark, then push an arrival that
        // lands just beyond the *current* target depth behind it -- always
        // enough to signal "this would have missed its slot", driving
        // growth up to the cap regardless of exactly how many rounds that
        // takes. `high_water` jumps by 1000 between rounds so no two
        // rounds' sequence numbers ever collide.
        let mut high_water = 1000u32;
        for _ in 0..20 {
            jb.push(high_water, frame(0));
            let gap = jb.stats().depth + 1;
            jb.push(high_water - gap, frame(1));
            high_water += 1000;
            if jb.stats().depth == MAX_TARGET_DEPTH {
                break;
            }
        }
        assert_eq!(jb.stats().depth, MAX_TARGET_DEPTH);
    }

    #[test]
    fn depth_shrinks_back_after_a_sustained_healthy_stretch() {
        let mut jb = JitterBuffer::new();
        // Force one grow (reorder distance 3 > the initial depth of 2)
        // using small, near-contiguous sequence numbers so priming settles
        // on {0, 1, 3} -- seq 2 is a genuine (deliberate, one-time) gap,
        // not an artifact of a huge jump that would otherwise dominate the
        // rest of this test with concealments.
        jb.push(3, frame(9));
        jb.push(0, frame(0));
        jb.push(1, frame(1));
        assert!(jb.stats().depth > MIN_TARGET_DEPTH, "should have grown");
        let grown_depth = jb.stats().depth;

        // Feed a long, perfectly healthy in-order stream (one push staying
        // exactly one slot ahead of the next pop) and confirm depth
        // eventually shrinks back down, after absorbing the one genuine
        // gap at seq 2 along the way.
        let mut frames_played = 0u32;
        for next_push in (4u32..).take(2000) {
            jb.push(next_push, frame(2));
            if let PopResult::Frame(_) = jb.pop_next() {
                frames_played += 1;
            }
            if jb.stats().depth < grown_depth {
                break;
            }
        }
        assert!(
            frames_played > SHRINK_AFTER_HEALTHY_POPS,
            "got {frames_played}"
        );
        assert!(
            jb.stats().depth < grown_depth,
            "depth should shrink back down after a long healthy stretch, stayed at {}",
            jb.stats().depth
        );
        // Exactly one genuine gap (seq 2) should have been conceded along
        // the way -- not the dozens a bad "gap draining" implementation
        // would rack up.
        assert_eq!(jb.stats().concealments, 1);
    }

    #[test]
    fn sequence_wraparound_is_handled_in_arrival_and_playback_order() {
        let mut jb = JitterBuffer::new();
        let near_max = u32::MAX - 1;
        jb.push(near_max, frame(0));
        jb.push(near_max.wrapping_add(1), frame(1)); // == u32::MAX
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(0)));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(1)));
        // Next expected seq wraps around to 0 -- must not be misread as a
        // huge jump backward (stale) or forward (unbounded reorder
        // distance).
        jb.push(0, frame(2));
        jb.push(1, frame(3));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(2)));
        assert_eq!(jb.pop_next(), PopResult::Frame(frame(3)));
        assert_eq!(jb.stats().concealments, 0);
        assert_eq!(jb.stats().late_drops, 0);
    }
}

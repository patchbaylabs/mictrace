//! Bridges `engine_thread`'s waveform/timeline snapshot stores into the
//! network runtime for `Event::HistoryBackfill` — err,
//! `UniStreamHeader::HistoryBackfill` (spec/03 §3.2 "Replay bulk transfer +
//! history backfill", TODO M4.15) — sent once right after every
//! `Welcome`/`Event::ReplayConfig` so a client's cards/Timeline show the
//! full retained history immediately instead of starting flat.
//!
//! `net::connection::handle_connection_inner` needs a live
//! [`crate::engine_thread::LatestWaveforms`]/[`crate::engine_thread::
//! LatestTimeline`] pair to build that backfill from — but
//! `NetworkServer::spawn` itself is called *before* those handles exist
//! (`mictrace-desktop`'s `poll_audio_start` only has them once the engine
//! tick thread has started, and only threads them into the network runtime
//! afterward, via the separate `spawn_meter_timeline_broadcast` call — see
//! that method's own doc comment for why it's deliberately not folded into
//! `spawn`). [`HistorySources`] is this gap's bridge: a shared, `None`-
//! until-set cell threaded into every connection's `ConnectionContext`, set
//! exactly once by `spawn_meter_timeline_broadcast`. A connection that
//! somehow races ahead of that call (vanishingly unlikely — the desktop
//! caller makes both calls back to back, long before the QUIC endpoint's
//! accept loop could plausibly see its first real connection) just skips
//! the backfill for that one client, logged at debug — never a panic or a
//! blocked `Welcome`.

use std::sync::{Arc, Mutex};

use mictrace_proto::{
    quantize_waveform_sample, ChannelHistory, HistoryBackfillBody, TimelineHistoryPoint,
};

use crate::engine_thread::{LatestTimeline, LatestWaveforms};

/// Cheap to clone (`Arc` inside) — every clone shares the same underlying
/// cell, matching this codebase's other shared-handle types
/// (`snapshot::SharedSnapshot`, `registry::ClientRegistry`, ...).
#[derive(Clone, Default)]
pub struct HistorySources(Arc<Mutex<Option<(LatestWaveforms, LatestTimeline)>>>);

impl HistorySources {
    /// `NetworkServer::spawn_meter_timeline_broadcast`-internal: called
    /// exactly once per session, with the same `LatestWaveforms`/
    /// `LatestTimeline` handles the meters/timeline/waveform broadcast task
    /// itself reads (this module's own doc comment: "the same snapshot
    /// sources the broadcast arms use," spec/03 §3.2's own wording).
    pub(crate) fn set(&self, waveforms: LatestWaveforms, timeline: LatestTimeline) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some((waveforms, timeline));
    }

    /// `net::connection`-internal: `None` until `set` has landed (this
    /// module's own doc comment covers the — vanishingly unlikely —
    /// pre-`spawn_meter_timeline_broadcast` race).
    pub(crate) fn get(&self) -> Option<(LatestWaveforms, LatestTimeline)> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// `net::connection`-internal: builds this session's current
    /// `HistoryBackfillBody` snapshot (see [`build`]'s own doc comment), or
    /// `None` if [`set`](Self::set) hasn't landed yet (this struct's own
    /// doc comment's race). Called exactly once per connection, right after
    /// `Welcome`/`Event::ReplayConfig`.
    pub(crate) fn build_backfill(&self) -> Option<HistoryBackfillBody> {
        self.get()
            .map(|(waveforms, timeline)| build(&waveforms, &timeline))
    }
}

/// Builds one [`HistoryBackfillBody`] snapshot from `waveforms`/`timeline`:
/// every channel's currently retained quantized waveform columns and 1 Hz
/// timeline points, each with the absolute index its first entry starts at
/// (spec/03 §3.2, TODO M4.15) — the *whole* retained window per channel,
/// read from the same [`LatestWaveforms`]/[`LatestTimeline`] snapshot
/// sources `net::broadcast`'s own datagram arms poll (this module's own doc
/// comment), just the full window instead of one poll's worth of newly
/// completed columns/points. `waveforms.channel_count()` is authoritative
/// for both — `LatestWaveforms`/`LatestTimeline` are always constructed
/// with the same `channel_count` (`engine_thread::spawn`), so there's no
/// separate `LatestTimeline::channel_count` to disagree with it.
fn build(waveforms: &LatestWaveforms, timeline: &LatestTimeline) -> HistoryBackfillBody {
    let channel_count = waveforms.channel_count();
    let mut channels = Vec::with_capacity(channel_count);
    let mut waveform_scratch = Vec::new();
    let mut timeline_scratch = Vec::new();
    for ch in 0..channel_count {
        let channel_id = u16::try_from(ch).unwrap_or(u16::MAX);

        // `snapshot_channel` always returns a full-window-length buffer
        // (`LatestWaveforms::snapshot_channel`'s own doc comment), even for
        // a session younger than the window — the *front* of that buffer
        // is then a run of never-written placeholder slots, not real data
        // for some negative-clamped-to-zero absolute index. Sending that
        // placeholder run mismapped as if it started at absolute index 0
        // would (a) misrepresent silence-before-the-session-started as
        // real column 0..N data at the wrong indices, and worse (b) tell
        // the client its ring has "seen" all the way up to
        // `waveform_first_column + waveform_scratch.len()` columns
        // (`NetworkWaveforms::merge_backfill`'s `ring.end` update), corrupting
        // its notion of "now" by however much the window outsizes the
        // session's actual age. Slicing to only the trailing `real_len`
        // entries — the ones `snapshot_channel`'s own indexing
        // (`slot.columns[(slot.end + j) % len]`) actually populated from
        // real writes — and starting `waveform_first_column` there instead
        // fixes both: a young session sends only its `waveform_end` real
        // columns (starting at absolute index 0), a session at least as
        // old as the window sends the full window (unchanged from before).
        let waveform_end = waveforms.snapshot_channel(ch as u32, &mut waveform_scratch);
        let waveform_real_len = waveform_end.min(waveform_scratch.len() as u64);
        let waveform_first_column = waveform_end - waveform_real_len;
        let waveform_real =
            &waveform_scratch[waveform_scratch.len() - waveform_real_len as usize..];
        let mut waveform = Vec::with_capacity(waveform_real.len() * 2);
        for column in waveform_real {
            waveform.push(quantize_waveform_sample(column.min));
            waveform.push(quantize_waveform_sample(column.max));
        }

        // Same fix, one level up: `LatestTimeline::snapshot_channel` has
        // the identical full-window-with-a-placeholder-prefix shape.
        let timeline_end = timeline.snapshot_channel(ch as u32, &mut timeline_scratch);
        let timeline_real_len = timeline_end.min(timeline_scratch.len() as u64);
        let timeline_first_index = timeline_end - timeline_real_len;
        let timeline_real =
            &timeline_scratch[timeline_scratch.len() - timeline_real_len as usize..];
        let timeline_points: Vec<TimelineHistoryPoint> = timeline_real
            .iter()
            .map(|point| TimelineHistoryPoint {
                rms_db: point.rms_db,
                peak_db: point.peak_db,
                fd_score: point.fd_score,
            })
            .collect();

        channels.push(ChannelHistory::new(
            channel_id,
            waveform_first_column,
            waveform,
            timeline_first_index,
            timeline_points,
        ));
    }
    HistoryBackfillBody::new(channels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_as_none_before_set_is_ever_called() {
        let sources = HistorySources::default();
        assert!(sources.get().is_none());
    }

    #[test]
    fn set_is_visible_through_every_clone() {
        let sources = HistorySources::default();
        let clone = sources.clone();
        sources.set(LatestWaveforms::new(1, 1), LatestTimeline::new(1, 1));
        assert!(clone.get().is_some());
    }

    #[test]
    fn build_backfill_is_none_before_set_ever_lands() {
        let sources = HistorySources::default();
        assert!(sources.build_backfill().is_none());
    }

    /// `LatestWaveforms::append`/`LatestTimeline::append` are private to
    /// `engine_thread` (only the tick thread ever publishes into them) — a
    /// real populated-data check lives in `tests/network.rs`'s backfill
    /// loopback test instead, which drives an actual `engine_thread::spawn`.
    /// This test covers what's reachable from a fresh, never-published-to
    /// pair: one [`ChannelHistory`] per channel, with **empty** waveform/
    /// timeline data and both "first index" fields at 0 — `snapshot_channel`
    /// always returns a full-window-length buffer regardless of how much has
    /// actually been published (`LatestWaveforms`/`LatestTimeline`'s own doc
    /// comments), but [`build`] slices that down to only the *real* trailing
    /// portion (`waveform_end`/`timeline_end` real entries, this function's
    /// own doc comment) rather than sending the never-written placeholder
    /// prefix mismapped as if it were real column/point 0 data — with
    /// `waveform_end == timeline_end == 0` here, that real portion is empty.
    #[test]
    fn build_backfill_on_fresh_never_published_sources_has_one_empty_channel_history_per_channel() {
        let sources = HistorySources::default();
        sources.set(LatestWaveforms::new(3, 2), LatestTimeline::new(3, 2));
        let body = sources.build_backfill().expect("sources are set");
        assert_eq!(body.channels.len(), 3);
        for (idx, channel) in body.channels.iter().enumerate() {
            assert_eq!(channel.channel, idx as u16);
            assert_eq!(channel.waveform_first_column, 0);
            assert!(channel.waveform.is_empty());
            assert_eq!(channel.timeline_first_index, 0);
            assert!(channel.timeline.is_empty());
        }
    }
}

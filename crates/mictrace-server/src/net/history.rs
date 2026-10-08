//! Bridges `engine_thread`'s waveform/timeline snapshot stores into the
//! network runtime for `Event::HistoryBackfill` — err,
//! `UniStreamHeader::HistoryBackfill` (spec/03 §3.2 "Replay bulk transfer +
//! history backfill", TODO M4.15) — sent once right after every
//! `Welcome`/`Event::ReplayConfig` so a client's cards/Timeline show the
//! full retained history immediately instead of starting flat.
//!
//! `net::connection::handle_connection_inner` builds that backfill from the
//! attached session's [`LatestWaveforms`]/[`LatestTimeline`] pair (the same
//! handles the broadcast task polls, held by `net::session`'s attached-session
//! slot). Only a connection's first `Welcome` can be followed by a backfill,
//! and only when that `Welcome` reported audio running (spec/03 §3.2): while
//! detached there is no pair to build from, and a `Welcome` re-sent at attach
//! has no history to send.

use mictrace_proto::{
    quantize_waveform_sample, ChannelHistory, HistoryBackfillBody, TimelineHistoryPoint,
};

use crate::engine_thread::{LatestTimeline, LatestWaveforms};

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
pub(crate) fn build(waveforms: &LatestWaveforms, timeline: &LatestTimeline) -> HistoryBackfillBody {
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
        let body = build(&LatestWaveforms::new(3, 2), &LatestTimeline::new(3, 2));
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

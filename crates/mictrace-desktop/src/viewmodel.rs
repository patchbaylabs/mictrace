//! `ViewModel` layer (spec/05-desktop-ui.md §5.10): snapshots `mictrace-core`
//! project state + the engine's latest `MeterFrame`s at frame start, so
//! widgets render from that snapshot only and core locks are never held
//! across painting. Pure, egui-independent logic lives here so it's testable
//! without a UI context; `app.rs` only paints it.

use std::collections::HashMap;
use std::ops::Range;

use mictrace_core::project::ChannelEntry;
use mictrace_engine::decimate::WaveformColumn;
use mictrace_engine::meters::MeterFrame;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::REPLAY_SECONDS;
use mictrace_engine::transport::TransportState;
use mictrace_server::engine_thread::TransportSnapshot;

const FLOOR_DB: f32 = -120.0;

/// The scrub bar spans the whole replay retention window (spec/05 §5.4's
/// "scrub bar 5 min" is exactly spec/02 §2.3's rolling 300 s ring).
pub const SCRUB_BAR_SECONDS: u64 = REPLAY_SECONDS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenState {
    None,
    Soloed,
    Multi,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelCardVm {
    pub channel: u32,
    pub name: String,
    pub rms_db: f32,
    pub peak_db: f32,
    pub clip: bool,
    pub listen: ListenState,
}

/// Snapshots the channel grid: one card per configured channel, joined
/// against the latest meter frame for that channel (missing meters — e.g. an
/// unpatched channel — read as silence, never panic).
pub fn build_channel_cards(
    channels: &[ChannelEntry],
    meters: &[MeterFrame],
    selection: &ListenSelection,
) -> Vec<ChannelCardVm> {
    channels
        .iter()
        .map(|ch| {
            let meter = meters.iter().find(|m| m.channel == u32::from(ch.id));
            let listen = match selection {
                ListenSelection::Solo(c) if *c == u32::from(ch.id) => ListenState::Soloed,
                ListenSelection::Multi(trims) if trims.contains_key(&u32::from(ch.id)) => {
                    ListenState::Multi
                }
                _ => ListenState::None,
            };
            ChannelCardVm {
                channel: u32::from(ch.id),
                name: ch.name.clone(),
                rms_db: meter.map_or(FLOOR_DB, |m| m.rms_db),
                peak_db: meter.map_or(FLOOR_DB, |m| m.peak_db),
                clip: meter.is_some_and(|m| m.clip),
                listen,
            }
        })
        .collect()
}

/// Re-decimates the engine's signed min/max waveform columns to the card's
/// pixel width (spec/05 §5.2): unipolar `max(|min|, |max|)` per column — the
/// card's half-waveform rendering choice; the engine keeps the signed pair —
/// then the *max* over each pixel's bucket of columns, so a short transient
/// survives shrinking rather than being averaged flat. `out` is cleared and
/// refilled with exactly `width_px` amplitudes, oldest first (right edge =
/// now); reusing one buffer across cards keeps painting allocation-free per
/// frame once its capacity settles. When `width_px` exceeds the column count
/// each column just spans several pixels; empty input yields all zeros — the
/// spec's "flat when silent" baseline.
pub fn card_waveform_amplitudes(columns: &[WaveformColumn], width_px: usize, out: &mut Vec<f32>) {
    out.clear();
    if columns.is_empty() {
        out.resize(width_px, 0.0);
        return;
    }
    let n = columns.len();
    for px in 0..width_px {
        // Bucket [lo, hi): at least one column, never past the end.
        let lo = px * n / width_px;
        let hi = ((px + 1) * n / width_px).max(lo + 1).min(n);
        let mut amp = 0.0f32;
        for column in &columns[lo..hi] {
            amp = amp.max(column.min.abs().max(column.max.abs()));
        }
        out.push(amp);
    }
}

/// What the transport strip paints (spec/05 §5.4:
/// `[LIVE] [<<10 s] [play/pause] [cursor time] [scrub bar 5 min] [export]`).
/// Pure data derived from one `TransportSnapshot`, so the strip's readout,
/// amber state, and scrub-bar geometry are all testable without a UI.
#[derive(Debug, Clone, PartialEq)]
pub struct TransportStripVm {
    /// The strip is prominently amber while this is set (§5.4).
    pub in_replay: bool,
    /// Whether the replay cursor is advancing; always `false` while live.
    pub playing: bool,
    /// The strip's cursor time: "LIVE", or "-MM:SS.T" behind now (§5.4's
    /// `-02:31.4` readout).
    pub cursor_label: String,
    /// Cursor position across the scrub bar: 0 = the left edge (5 min ago),
    /// 1 = the right edge (now). Live pins to 1; cursors older than the
    /// window clamp to 0.
    pub cursor_fraction: f32,
    /// How much of the bar, right-aligned, holds recorded audio — a session
    /// younger than 5 min hasn't filled the window yet, and the bar shows
    /// the unrecorded left part dimmed.
    pub recorded_fraction: f32,
}

/// Samples spanned by the 5-min scrub bar (never 0, so fractions are safe).
fn scrub_window_samples(sample_rate: u32) -> u64 {
    (SCRUB_BAR_SECONDS * u64::from(sample_rate)).max(1)
}

/// Formats "how far behind now" for the strip: `-MM:SS.T` (§5.4).
fn behind_label(behind_samples: u64, sample_rate: u32) -> String {
    let behind_secs = behind_samples as f64 / f64::from(sample_rate.max(1));
    format!(
        "-{:02}:{:04.1}",
        (behind_secs / 60.0) as u64,
        behind_secs % 60.0
    )
}

/// Derives the transport strip's view model from the tick thread's latest
/// snapshot. All positions are absolute sample times on the engine-start
/// clock (spec/02 §2.3); the bar's right edge is always `live_edge` = now.
pub fn build_transport_strip(snapshot: TransportSnapshot, sample_rate: u32) -> TransportStripVm {
    let window = scrub_window_samples(sample_rate);
    let recorded_fraction = (snapshot.live_edge.min(window) as f64 / window as f64) as f32;
    match snapshot.state {
        TransportState::Live => TransportStripVm {
            in_replay: false,
            playing: false,
            cursor_label: "LIVE".to_string(),
            cursor_fraction: 1.0,
            recorded_fraction,
        },
        TransportState::Replay { cursor, playing } => {
            let behind = snapshot.live_edge.saturating_sub(cursor);
            TransportStripVm {
                in_replay: true,
                playing,
                cursor_label: behind_label(behind, sample_rate),
                cursor_fraction: (1.0 - behind as f64 / window as f64).max(0.0) as f32,
                recorded_fraction,
            }
        }
    }
}

/// Maps a click/drag at `fraction` (0 = left edge, 1 = right edge) of the
/// 5-min scrub bar to the absolute sample time to seek to. The inverse of
/// [`TransportStripVm::cursor_fraction`]; saturates at sample 0 for a young
/// session (the engine's `Seek` additionally clamps to the live edge, and a
/// seek older than the ring just plays silence until surviving audio —
/// spec/02 §2.3).
pub fn scrub_seek_sample(fraction: f32, live_edge: u64, sample_rate: u32) -> u64 {
    let window = scrub_window_samples(sample_rate);
    let behind = ((1.0 - f64::from(fraction.clamp(0.0, 1.0))) * window as f64).round() as u64;
    live_edge.saturating_sub(behind)
}

/// One strip [export] press, resolved to concrete work (spec/05 §5.4 +
/// spec/02 §2.3's `export_wav`): which channels, and which absolute sample
/// range. Channels sorted for deterministic output filenames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan {
    pub channels: Vec<u32>,
    pub range: Range<u64>,
}

/// Resolves the strip's [export] against the current state. Per §5.4 the
/// transport "applies to the current listen selection", so export does too;
/// with nothing selected it falls back to the keyboard-focused channel so
/// the button always has a sensible target. The range is the audio the
/// operator is anchored to: in replay, cursor → now (scrub back to just
/// before the crackle, hit export, get everything from there to now —
/// §2.3's "save this crackle for the shop"); live, the whole retained 5-min
/// window. Returns `None` when there is nothing to export (no target
/// channel, or an empty range such as replay paused exactly at the live
/// edge with nothing behind it). Each channel's range is later clamped to
/// what its ring still holds by the export worker.
pub fn export_plan(
    selection: &ListenSelection,
    focused_channel: Option<u32>,
    snapshot: TransportSnapshot,
    sample_rate: u32,
) -> Option<ExportPlan> {
    let mut channels: Vec<u32> = match selection {
        ListenSelection::Solo(channel) => vec![*channel],
        ListenSelection::Multi(trims) => trims.keys().copied().collect(),
        ListenSelection::None => vec![focused_channel?],
    };
    channels.sort_unstable();
    let range = match snapshot.state {
        TransportState::Replay { cursor, .. } => cursor..snapshot.live_edge,
        TransportState::Live => {
            snapshot
                .live_edge
                .saturating_sub(scrub_window_samples(sample_rate))..snapshot.live_edge
        }
    };
    if channels.is_empty() || range.start >= range.end {
        return None;
    }
    Some(ExportPlan { channels, range })
}

/// Applies a 🎧 click to the current selection (spec/05-desktop-ui.md §5.2):
/// plain click = exclusive solo (click the soloed channel again to release
/// it); ⌘-click = toggle that channel's membership in a multi-listen mix.
pub fn apply_card_click(
    current: &ListenSelection,
    channel: u32,
    multi_modifier: bool,
) -> ListenSelection {
    if multi_modifier {
        let mut trims: HashMap<u32, f32> = match current {
            ListenSelection::Multi(t) => t.clone(),
            ListenSelection::Solo(c) => HashMap::from([(*c, 1.0)]),
            ListenSelection::None => HashMap::new(),
        };
        if trims.remove(&channel).is_none() {
            trims.insert(channel, 1.0);
        }
        if trims.is_empty() {
            ListenSelection::None
        } else {
            ListenSelection::Multi(trims)
        }
    } else {
        match current {
            ListenSelection::Solo(c) if *c == channel => ListenSelection::None,
            _ => ListenSelection::solo(channel),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channels() -> Vec<ChannelEntry> {
        vec![
            ChannelEntry {
                id: 1,
                name: "Anna".into(),
            },
            ChannelEntry {
                id: 2,
                name: "Ben".into(),
            },
        ]
    }

    #[test]
    fn card_reads_silence_when_no_meter_frame_present() {
        let cards = build_channel_cards(&channels(), &[], &ListenSelection::None);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].rms_db, FLOOR_DB);
        assert_eq!(cards[0].listen, ListenState::None);
    }

    #[test]
    fn card_joins_matching_meter_frame() {
        let meters = vec![MeterFrame {
            channel: 2,
            rms_db: -18.2,
            peak_db: -6.1,
            clip: true,
        }];
        let cards = build_channel_cards(&channels(), &meters, &ListenSelection::None);
        assert_eq!(cards[1].rms_db, -18.2);
        assert_eq!(cards[1].peak_db, -6.1);
        assert!(cards[1].clip);
        // Unmatched channel 1 stays silent, not cross-contaminated.
        assert_eq!(cards[0].rms_db, FLOOR_DB);
    }

    #[test]
    fn card_listen_state_reflects_selection() {
        let cards = build_channel_cards(&channels(), &[], &ListenSelection::solo(2));
        assert_eq!(cards[0].listen, ListenState::None);
        assert_eq!(cards[1].listen, ListenState::Soloed);

        let multi = ListenSelection::multi([(1, 1.0)]);
        let cards = build_channel_cards(&channels(), &[], &multi);
        assert_eq!(cards[0].listen, ListenState::Multi);
        assert_eq!(cards[1].listen, ListenState::None);
    }

    #[test]
    fn plain_click_is_exclusive_solo_and_toggles_off() {
        let selection = apply_card_click(&ListenSelection::None, 5, false);
        assert_eq!(selection, ListenSelection::Solo(5));
        // Soloing a different channel replaces, not adds.
        let selection = apply_card_click(&selection, 7, false);
        assert_eq!(selection, ListenSelection::Solo(7));
        // Clicking the already-soloed channel again releases it.
        let selection = apply_card_click(&selection, 7, false);
        assert_eq!(selection, ListenSelection::None);
    }

    #[test]
    fn cmd_click_builds_and_toggles_multi_listen() {
        let selection = apply_card_click(&ListenSelection::None, 5, true);
        let ListenSelection::Multi(trims) = &selection else {
            panic!("expected Multi, got {selection:?}");
        };
        assert_eq!(trims.get(&5), Some(&1.0));

        let selection = apply_card_click(&selection, 7, true);
        let ListenSelection::Multi(trims) = &selection else {
            panic!("expected Multi, got {selection:?}");
        };
        assert_eq!(trims.len(), 2);

        // Toggling the last two members off returns to None.
        let selection = apply_card_click(&selection, 5, true);
        let selection = apply_card_click(&selection, 7, true);
        assert_eq!(selection, ListenSelection::None);
    }

    fn column(min: f32, max: f32) -> WaveformColumn {
        WaveformColumn { min, max }
    }

    #[test]
    fn waveform_amplitude_is_unipolar_max_of_abs_min_and_abs_max() {
        // A negative-dominated column must read at |min| (spec/05 §5.2:
        // unipolar max(|min|, |max|)), not at its smaller positive peak.
        let mut out = Vec::new();
        card_waveform_amplitudes(&[column(-0.8, 0.3)], 1, &mut out);
        assert_eq!(out, vec![0.8]);
        card_waveform_amplitudes(&[column(-0.2, 0.6)], 1, &mut out);
        assert_eq!(out, vec![0.6]);
    }

    #[test]
    fn waveform_redecimation_keeps_the_bucket_max_so_transients_survive() {
        // 6 columns → 3 px: each pixel takes the loudest of its two columns.
        let columns = [
            column(-0.1, 0.1),
            column(-0.9, 0.2), // spike lands in px 0
            column(0.0, 0.0),
            column(-0.05, 0.4),
            column(-0.3, 0.3),
            column(0.0, 0.05),
        ];
        let mut out = Vec::new();
        card_waveform_amplitudes(&columns, 3, &mut out);
        assert_eq!(out, vec![0.9, 0.4, 0.3]);
    }

    #[test]
    fn waveform_wider_than_columns_spans_each_column_over_pixels() {
        let columns = [column(-0.5, 0.1), column(0.0, 0.25)];
        let mut out = Vec::new();
        card_waveform_amplitudes(&columns, 4, &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.25, 0.25]);
    }

    #[test]
    fn waveform_silence_and_empty_input_read_flat() {
        let mut out = vec![9.9]; // stale contents must be cleared
        card_waveform_amplitudes(&[], 5, &mut out);
        assert_eq!(out, vec![0.0; 5]);

        let silent = [column(0.0, 0.0); 4];
        card_waveform_amplitudes(&silent, 2, &mut out);
        assert_eq!(out, vec![0.0; 2]);

        card_waveform_amplitudes(&silent, 0, &mut out);
        assert!(out.is_empty());
    }

    const RATE: u32 = 48_000;
    /// Samples in the 5-min scrub window at 48 kHz.
    const WINDOW: u64 = SCRUB_BAR_SECONDS * RATE as u64;

    fn snap(state: TransportState, live_edge: u64) -> TransportSnapshot {
        TransportSnapshot { state, live_edge }
    }

    #[test]
    fn strip_live_pins_cursor_to_now_and_reads_live() {
        let vm = build_transport_strip(snap(TransportState::Live, 2 * WINDOW), RATE);
        assert!(!vm.in_replay);
        assert!(!vm.playing);
        assert_eq!(vm.cursor_label, "LIVE");
        assert_eq!(vm.cursor_fraction, 1.0);
        assert_eq!(vm.recorded_fraction, 1.0);
    }

    #[test]
    fn strip_young_session_shows_partial_recorded_extent() {
        // 150 s recorded of the 300 s bar → the right half holds audio.
        let vm = build_transport_strip(snap(TransportState::Live, WINDOW / 2), RATE);
        assert!((vm.recorded_fraction - 0.5).abs() < 1e-6);
    }

    #[test]
    fn strip_replay_formats_the_spec_cursor_time() {
        // Spec/05 §5.4's example readout: 2 min 31.4 s behind now.
        let behind = (151.4 * f64::from(RATE)) as u64;
        let live_edge = 2 * WINDOW;
        let state = TransportState::Replay {
            cursor: live_edge - behind,
            playing: true,
        };
        let vm = build_transport_strip(snap(state, live_edge), RATE);
        assert!(vm.in_replay);
        assert!(vm.playing);
        assert_eq!(vm.cursor_label, "-02:31.4");
        // 151.4 s behind on a 300 s bar.
        let expected = 1.0 - 151.4 / 300.0;
        assert!((f64::from(vm.cursor_fraction) - expected).abs() < 1e-4);
    }

    #[test]
    fn strip_cursor_older_than_the_window_clamps_to_the_left_edge() {
        let state = TransportState::Replay {
            cursor: 0,
            playing: false,
        };
        let vm = build_transport_strip(snap(state, 3 * WINDOW), RATE);
        assert_eq!(vm.cursor_fraction, 0.0);
        assert!(!vm.playing);
    }

    #[test]
    fn scrub_seek_sample_inverts_the_bar_fractions() {
        let live_edge = 2 * WINDOW;
        assert_eq!(scrub_seek_sample(1.0, live_edge, RATE), live_edge);
        assert_eq!(scrub_seek_sample(0.0, live_edge, RATE), live_edge - WINDOW);
        assert_eq!(
            scrub_seek_sample(0.5, live_edge, RATE),
            live_edge - WINDOW / 2
        );
        // A session younger than the bar saturates at sample 0 instead of
        // wrapping; out-of-range fractions clamp.
        assert_eq!(scrub_seek_sample(0.0, WINDOW / 4, RATE), 0);
        assert_eq!(scrub_seek_sample(7.0, live_edge, RATE), live_edge);
        assert_eq!(scrub_seek_sample(-3.0, live_edge, RATE), live_edge - WINDOW);
    }

    #[test]
    fn export_plan_in_replay_covers_cursor_to_now_for_the_selection() {
        let live_edge = 2 * WINDOW;
        let state = TransportState::Replay {
            cursor: live_edge - 1_000,
            playing: true,
        };
        let plan = export_plan(
            &ListenSelection::solo(3),
            Some(9),
            snap(state, live_edge),
            RATE,
        )
        .unwrap_or_else(|| panic!("solo selection in replay must export"));
        assert_eq!(plan.channels, vec![3]);
        assert_eq!(plan.range, live_edge - 1_000..live_edge);
    }

    #[test]
    fn export_plan_live_covers_the_whole_window_and_sorts_multi_channels() {
        let live_edge = 2 * WINDOW;
        let multi = ListenSelection::multi([(7, 1.0), (2, 1.0)]);
        let plan = export_plan(&multi, None, snap(TransportState::Live, live_edge), RATE)
            .unwrap_or_else(|| panic!("multi selection live must export"));
        assert_eq!(plan.channels, vec![2, 7]);
        assert_eq!(plan.range, live_edge - WINDOW..live_edge);
    }

    #[test]
    fn export_plan_falls_back_to_the_focused_channel() {
        let live_edge = WINDOW / 2; // young session: range starts at 0
        let plan = export_plan(
            &ListenSelection::None,
            Some(5),
            snap(TransportState::Live, live_edge),
            RATE,
        )
        .unwrap_or_else(|| panic!("focused fallback must export"));
        assert_eq!(plan.channels, vec![5]);
        assert_eq!(plan.range, 0..live_edge);

        // No selection and no focus → nothing to target.
        assert_eq!(
            export_plan(
                &ListenSelection::None,
                None,
                snap(TransportState::Live, live_edge),
                RATE
            ),
            None
        );
    }

    #[test]
    fn export_plan_rejects_empty_ranges() {
        // Replay paused exactly at the live edge: nothing behind the cursor.
        let state = TransportState::Replay {
            cursor: WINDOW,
            playing: false,
        };
        assert_eq!(
            export_plan(&ListenSelection::solo(0), None, snap(state, WINDOW), RATE),
            None
        );
        // Live with nothing recorded yet.
        assert_eq!(
            export_plan(
                &ListenSelection::solo(0),
                None,
                snap(TransportState::Live, 0),
                RATE
            ),
            None
        );
    }

    #[test]
    fn cmd_click_on_existing_solo_starts_a_multi_with_both() {
        let solo = ListenSelection::solo(3);
        let selection = apply_card_click(&solo, 9, true);
        let ListenSelection::Multi(trims) = &selection else {
            panic!("expected Multi, got {selection:?}");
        };
        assert_eq!(trims.len(), 2);
        assert!(trims.contains_key(&3));
        assert!(trims.contains_key(&9));
    }
}

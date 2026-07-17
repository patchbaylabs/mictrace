//! `ViewModel` layer (spec/05-desktop-ui.md §5.10): snapshots `mictrace-core`
//! project state + the engine's latest `MeterFrame`s at frame start, so
//! widgets render from that snapshot only and core locks are never held
//! across painting. Pure, egui-independent logic lives here so it's testable
//! without a UI context; `app.rs` only paints it.

use std::collections::HashMap;

use mictrace_core::project::ChannelEntry;
use mictrace_engine::decimate::WaveformColumn;
use mictrace_engine::meters::MeterFrame;
use mictrace_engine::mixbus::ListenSelection;

const FLOOR_DB: f32 = -120.0;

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

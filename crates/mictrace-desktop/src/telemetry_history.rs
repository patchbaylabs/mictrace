//! In-app per-channel RF/quality history ring (spec/05-desktop-ui.md §5.3
//! lane 3: "RF A / RF B — two overlaid lines (dBm) + quality as a background
//! heat strip", TODO M5.4's desktop-UI half).
//!
//! There is no wire-level telemetry *history* the way there is for
//! waveform/timeline datagrams — `Event::Telemetry` (like `Event::Meters`)
//! only ever carries "latest reading, this poll tick" (spec/04 §4.5's poller
//! doc comment). So unlike the level/FD lanes (which replay the engine's own
//! retained decimator rings), the Timeline window's RF lane has to build its
//! own history client(desktop)-side — and it does so identically in both
//! server and client mode, fed once per frame from whichever telemetry
//! holder is active (server mode's `LatestTelemetry::snapshot`, client
//! mode's `NetworkTelemetry::snapshot` — both already resolve to the same
//! wire `TelemetryUpdate` shape), so the lane reads the same in both modes
//! per spec/05 §5.2's client-mode parity rule, extended here to telemetry.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// ~5 min at 2 Hz — matches `mictrace_server::net::telemetry_poller::
/// POLL_INTERVAL` (500 ms) so the ring neither drops samples the poller
/// actually produces nor wastes capacity oversampling a slower stream.
pub const TELEMETRY_HISTORY_LEN: usize = 600;

/// Throttle for [`TelemetryHistory::push_if_due`] — matches the poller's own
/// cadence (`mictrace_server::net::telemetry_poller::POLL_INTERVAL`); the UI
/// polls the active holder at ~15-30 Hz (`show_waveform_windows`'s repaint
/// cadence), far faster than telemetry itself updates, so pushing on every
/// frame would both waste ring capacity and make the x-axis nonlinear.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// One retained RF/quality reading, timestamped by wall clock at the moment
/// it was accumulated (not the poller's own sample time — this ring is a
/// UI-side accumulation, not a replay of a server-authoritative series, so
/// there is no shared sample clock to place it on). The Timeline window's
/// RF lane converts `at` to an x-position at paint time via
/// `Instant::now().saturating_duration_since(at)` against the window's
/// configured `window_secs`, the same "elapsed behind now" idea every other
/// lane's `marker_fraction`/`scrub_seek_sample` already use for the sample
/// clock.
///
/// `battery`/`carrier` are not painted by the RF lane (spec/05 §5.3 lane 3
/// is RF A/B + a quality heat strip) — they are retained for the second
/// consumer this ring grew: `*.mtfixture` export's `telemetry.json`, which
/// spec/08 §8.6 defines as "RF A/B, quality, battery, carrier over the same
/// window". Keeping one ring that holds the full `TelemetryUpdate` reading
/// beats accumulating a parallel export-only history off the same snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TelemetrySample {
    pub at: Instant,
    pub rf_a_dbm: Option<i16>,
    pub rf_b_dbm: Option<i16>,
    pub quality: Option<u8>,
    pub battery: Option<u8>,
    pub carrier: bool,
}

/// One channel's bounded RF/quality history ring — a plain `Vec` (this
/// module's own doc comment: not RT-adjacent, never on the audio callback),
/// evicted from the front once it exceeds [`TELEMETRY_HISTORY_LEN`].
#[derive(Debug, Clone, Default)]
pub struct TelemetryHistory {
    samples: Vec<TelemetrySample>,
    last_push: Option<Instant>,
}

impl TelemetryHistory {
    /// Appends a sample, but only if at least [`SAMPLE_INTERVAL`] has
    /// elapsed since the last one — see that constant's doc comment. A
    /// no-op (not even an eviction check) when called too soon.
    ///
    /// Takes the whole wire reading rather than the individual axes it
    /// retains: the ring now mirrors every field of `TelemetryUpdate` that
    /// isn't routing metadata, and threading five `Option` scalars through
    /// positionally is exactly the call site a later field addition
    /// silently transposes.
    pub fn push_if_due(&mut self, now: Instant, update: &mictrace_proto::TelemetryUpdate) {
        if let Some(last) = self.last_push {
            if now.saturating_duration_since(last) < SAMPLE_INTERVAL {
                return;
            }
        }
        self.last_push = Some(now);
        self.samples.push(TelemetrySample {
            at: now,
            rf_a_dbm: update.rf_a_dbm,
            rf_b_dbm: update.rf_b_dbm,
            quality: update.quality,
            battery: update.battery,
            carrier: update.carrier,
        });
        if self.samples.len() > TELEMETRY_HISTORY_LEN {
            let excess = self.samples.len() - TELEMETRY_HISTORY_LEN;
            self.samples.drain(0..excess);
        }
    }

    /// Oldest-first retained samples — empty for a channel that has never
    /// had a bound telemetry reading (spec/05 §5.2 "unbound... reads as
    /// silence"), never backfilled with a fake reading.
    pub fn samples(&self) -> &[TelemetrySample] {
        &self.samples
    }
}

/// Feeds `history` from one frame's telemetry snapshot (spec/05 §5.3's RF
/// lane) — called once per frame from `show_waveform_windows`/
/// `show_network_waveform_window` regardless of which channel's Timeline
/// window (if any) is currently open, so a channel's history keeps
/// accumulating in the background exactly the way the server-side replay
/// rings do, and a freshly-opened Timeline window doesn't start with an
/// empty lane it then has to fill from scratch. Only channels the snapshot
/// actually resolves a binding for (`TelemetryUpdate::channel: Some(_)`)
/// accumulate anything — an unbound or unconfigured channel's history simply
/// never grows, so its lane renders empty rather than backfilled with a fake
/// reading (spec/05 §5.2 "unbound... reads as silence").
pub fn update_telemetry_history(
    history: &mut HashMap<u32, TelemetryHistory>,
    telemetry: &[mictrace_proto::TelemetryUpdate],
    now: Instant,
) {
    for update in telemetry {
        let Some(channel) = update.channel else {
            continue;
        };
        history
            .entry(u32::from(channel))
            .or_default()
            .push_if_due(now, update);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(channel: Option<u16>, rf_a: Option<i16>) -> mictrace_proto::TelemetryUpdate {
        mictrace_proto::TelemetryUpdate::new(
            "mock:demo".into(),
            0,
            channel,
            Some(80),
            rf_a,
            Some(-48),
            Some(4),
            true,
        )
    }

    #[test]
    fn push_if_due_appends_the_first_sample_unconditionally() {
        let mut history = TelemetryHistory::default();
        let t0 = Instant::now();
        history.push_if_due(t0, &update(Some(4), Some(-45)));
        assert_eq!(history.samples().len(), 1);
        assert_eq!(history.samples()[0].rf_a_dbm, Some(-45));
    }

    /// The `battery`/`carrier` axes exist purely for `*.mtfixture` export
    /// (this ring's `TelemetrySample` doc comment) — nothing paints them,
    /// so only a test catches them being dropped on the way in.
    #[test]
    fn push_if_due_retains_every_axis_the_export_needs() {
        let mut history = TelemetryHistory::default();
        let t0 = Instant::now();
        history.push_if_due(t0, &update(Some(4), Some(-45)));
        let sample = history.samples()[0];
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert_eq!(sample.rf_b_dbm, Some(-48));
        assert_eq!(sample.quality, Some(4));
        assert_eq!(sample.battery, Some(80));
        assert!(sample.carrier);
    }

    #[test]
    fn push_if_due_throttles_samples_closer_than_the_sample_interval() {
        let mut history = TelemetryHistory::default();
        let t0 = Instant::now();
        history.push_if_due(t0, &update(Some(4), Some(-45)));
        history.push_if_due(t0 + Duration::from_millis(100), &update(Some(4), Some(-40)));
        assert_eq!(
            history.samples().len(),
            1,
            "a sample well inside the 500ms throttle window must not append"
        );
        history.push_if_due(t0 + Duration::from_millis(600), &update(Some(4), Some(-40)));
        assert_eq!(history.samples().len(), 2);
        assert_eq!(history.samples()[1].rf_a_dbm, Some(-40));
    }

    #[test]
    fn push_if_due_evicts_from_the_front_once_over_capacity() {
        let mut history = TelemetryHistory::default();
        let t0 = Instant::now();
        for i in 0..(TELEMETRY_HISTORY_LEN + 5) {
            history.push_if_due(
                t0 + Duration::from_millis(500 * i as u64),
                &update(Some(4), Some(i as i16)),
            );
        }
        assert_eq!(history.samples().len(), TELEMETRY_HISTORY_LEN);
        // The oldest 5 samples were evicted; the ring keeps the newest run.
        assert_eq!(history.samples()[0].rf_a_dbm, Some(5));
        assert_eq!(
            history.samples().last().unwrap().rf_a_dbm,
            Some((TELEMETRY_HISTORY_LEN + 4) as i16)
        );
    }

    #[test]
    fn update_telemetry_history_only_accumulates_bound_channels() {
        let mut history = HashMap::new();
        let t0 = Instant::now();
        let updates = vec![update(Some(4), Some(-45)), update(None, Some(-90))];
        update_telemetry_history(&mut history, &updates, t0);
        assert_eq!(history.len(), 1);
        assert!(history.contains_key(&4));
        assert_eq!(history[&4].samples().len(), 1);
    }

    #[test]
    fn update_telemetry_history_with_an_empty_snapshot_leaves_history_untouched() {
        let mut history = HashMap::new();
        history.insert(4u32, TelemetryHistory::default());
        update_telemetry_history(&mut history, &[], Instant::now());
        assert_eq!(history[&4].samples().len(), 0);
    }
}

//! Host-side store for FD event capture buffers (spec/08-fault-detection.md
//! §8.10 "FD event capture buffer", TODO M3.17). `mictrace_engine::fd_capture`
//! only defines the buffer itself and how it's filled — this module owns the
//! *lifecycle* around one per open FD alert: which alert it belongs to, when
//! a new one gets created, when to stop polling it, when to throw it away,
//! and the bound on how many exist at once. Lives here rather than
//! `mictrace-core` because it is driven straight from `mictrace-desktop`'s
//! alert-thread pass (`alert_host::evaluate_once`), which already has the replay reader for the
//! firing channel at hand (`ReplayStore::open_reader`, `app.rs`) — the same
//! seam `mictrace-core::alerts::AlertEngine` deliberately stays
//! UI/replay-blind of (see that module's own doc comment).
//!
//! Lifecycle (spec/08): **fire** — a rising-edge `AlertKind::Fd` event calls
//! [`FdCaptureStore::begin`] with that channel's replay reader (resolving
//! the reader, and skipping gracefully when the channel has none, is the
//! caller's job — see `alert_host::evaluate_once`). **poll** — every
//! alert-thread pass, [`FdCaptureStore::advance`] polls every capture
//! still actively recording and freezes any whose alert has cleared.
//! **freed** — explicitly via [`FdCaptureStore::remove`], wired to two panel
//! actions: the per-row Dismiss action on an `Active` row (spec/08 §8.5
//! already treats Dismiss as "false positive", the technician's own signal
//! that the capture isn't needed), and a dedicated "Discard capture" action
//! available on any row with an open capture — the only way to free one on a
//! `Cleared` row, since Dismiss isn't legal once an alert has cleared. A
//! capture that gets frozen (`AlertStatus::Cleared`, not removed) has its
//! paired [`ReplayReader`] dropped immediately in the same `advance` call, on
//! top of the underlying `FdCapture::freeze()`'s own reservation shrink —
//! it's never polled again either way, so there's no reason to hold either
//! past that point. Otherwise freed implicitly: this store lives inside
//! `AudioSession`, so it frees everything when a session ends, same as
//! `ReplayStore`/`AlertEngine`.

use mictrace_core::alerts::{AlertEngine, AlertStatus};
use mictrace_engine::fd_capture::FdCapture;
use mictrace_engine::replay::ReplayReader;

/// Memory bound (spec/08): at most this many concurrent captures, each up to
/// `FD_CAPTURE_MAX_SECS * sample_rate * 2 bytes` (~6 MB at 48 kHz) — a
/// channel stuck flapping an FD alert must not grow this store without
/// bound. Past the cap, [`FdCaptureStore::begin`] evicts the oldest *frozen*
/// capture (its alert already cleared, so the technician can no longer be
/// mid-inspection of it) before making room for a new one; if every open
/// capture is still actively polling (every alert still active), the new
/// one is refused instead and that channel simply goes without a capture
/// until something else frees up room.
pub const FD_CAPTURE_MAX_EVENTS: usize = 16;

/// One open capture, keyed by its `AlertEvent::id`, alongside the
/// [`ReplayReader`] `advance` polls it against — `None` once the capture is
/// frozen: a frozen capture is never polled again (`poll` is a permanent
/// no-op), so its paired reader (an `Arc` into the channel's live replay
/// ring) is dropped right away rather than held for the rest of the session.
/// Insertion order is kept (a plain `Vec` rather than a `HashMap`) so
/// eviction can walk "oldest first" — a `FD_CAPTURE_MAX_EVENTS`-sized linear
/// scan costs nothing.
#[derive(Default)]
pub struct FdCaptureStore {
    entries: Vec<(u64, Option<ReplayReader>, FdCapture)>,
}

impl FdCaptureStore {
    /// Starts a capture for FD alert `event_id`, back-filling its 5 s
    /// pre-roll from `reader` at `alert_at` (the event's own `AlertEvent::
    /// at`). No-op (with a `tracing::warn`) when the store is already at
    /// [`FD_CAPTURE_MAX_EVENTS`] and every existing capture is still
    /// actively polling (nothing safe to evict) — otherwise the oldest
    /// frozen capture is evicted first to make room.
    pub fn begin(&mut self, event_id: u64, reader: &ReplayReader, alert_at: u64) {
        if self.entries.iter().any(|(id, ..)| *id == event_id) {
            return; // defensive: a rising edge should only ever fire once
        }
        if self.entries.len() >= FD_CAPTURE_MAX_EVENTS {
            if let Some(pos) = self.entries.iter().position(|(_, _, c)| c.is_frozen()) {
                let (evicted_id, ..) = self.entries.remove(pos);
                tracing::warn!(
                    "FD capture store full ({FD_CAPTURE_MAX_EVENTS} open); evicted the oldest \
                     frozen capture (alert {evicted_id}) to make room for alert {event_id}"
                );
            } else {
                tracing::warn!(
                    "FD capture store full ({FD_CAPTURE_MAX_EVENTS} open) and every capture is \
                     still active; alert {event_id} gets no capture"
                );
                return;
            }
        }
        let capture = FdCapture::begin(reader, alert_at);
        self.entries.push((event_id, Some(reader.clone()), capture));
    }

    /// Called once per alert-thread pass: polls every capture whose
    /// alert hasn't cleared yet, and freezes any that just did. Freezing
    /// here (rather than only reacting to a Cleared transition the instant
    /// it happens) is deliberately level-triggered, not edge-triggered — it
    /// re-checks every open capture's current status against `alert_engine`
    /// on every call, so a capture can never end up polling forever just
    /// because one particular frame's edge was missed.
    pub fn advance(&mut self, alert_engine: &AlertEngine) {
        for (id, reader, capture) in &mut self.entries {
            match alert_engine.event(*id).map(|e| &e.status) {
                Some(AlertStatus::Cleared) => {
                    capture.freeze();
                    reader.take(); // never polled again -- drop the reader now.
                }
                Some(_) => {
                    if let Some(reader) = reader {
                        capture.poll(reader);
                    }
                }
                // The event has somehow vanished from history (shouldn't
                // happen -- ids are never reused) -- stop polling rather
                // than grow a capture nothing can ever look up again.
                None => {
                    capture.freeze();
                    reader.take();
                }
            }
        }
    }

    /// Frees the capture for `event_id`, if any — the alerts panel's
    /// Dismiss action (see this module's doc comment).
    pub fn remove(&mut self, event_id: u64) {
        self.entries.retain(|(id, ..)| *id != event_id);
    }

    pub fn get(&self, event_id: u64) -> Option<&FdCapture> {
        self.entries
            .iter()
            .find(|(id, ..)| *id == event_id)
            .map(|(_, _, capture)| capture)
    }

    /// `(event_id, duration_secs, is_truncated)` for every open capture —
    /// what the alerts panel needs to render "capture 12.3 s" / "capture
    /// 65 s ⏹ truncated" rows without depending on `mictrace_engine` itself.
    pub fn info(&self) -> impl Iterator<Item = (u64, f64, bool)> + '_ {
        self.entries
            .iter()
            .map(|(id, _, c)| (*id, c.duration_secs(), c.is_truncated()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mictrace_core::alerts::{AlertConfig, AlertKind, ChannelReading};
    use mictrace_engine::meters::MeterFrame;
    use mictrace_engine::replay::ReplayWriter;

    fn opened_reader(sample_rate: u32, capacity: u64, appended: u64) -> ReplayReader {
        let (mut writer, handle) =
            ReplayWriter::create_with_capacity(sample_rate, capacity).unwrap();
        let samples: Vec<f32> = (0..appended).map(|i| (i % 1000) as f32 / 32767.0).collect();
        writer.append(&samples);
        std::mem::forget(writer); // keep the ring's cursor without a live writer racing reads
        ReplayReader::open(&handle)
    }

    fn engine_with_one_fd_alert(sample_rate: u32) -> (AlertEngine, u64) {
        let mut engine = AlertEngine::new(sample_rate, AlertConfig::default());
        let reading = ChannelReading {
            channel: 1,
            group: None,
            at: 0,
            dt_s: 0.1,
            meter: Some(MeterFrame {
                channel: 1,
                rms_db: -20.0,
                peak_db: -20.0,
                clip: false,
            }),
            fd_score: Some(90.0), // default threshold is 60
            telemetry: None,
        };
        let fired = engine.evaluate(&reading);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Fd);
        (engine, fired[0].id)
    }

    #[test]
    fn begin_creates_a_capture_and_advance_polls_it_while_active() {
        // A live writer (not `opened_reader`'s forgotten one) so more audio
        // can land *after* `begin`, proving `advance` actually polls rather
        // than passing purely on `begin`'s own pre-roll backfill.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 480_000).unwrap();
        let pre: Vec<f32> = (0..1_000).map(|i| (i % 1000) as f32 / 32767.0).collect();
        writer.append(&pre);
        let reader = ReplayReader::open(&handle);
        let (engine, id) = engine_with_one_fd_alert(48_000);

        let mut store = FdCaptureStore::default();
        store.begin(id, &reader, 1_000);
        assert!(store.get(id).is_some());
        let (_, duration_at_begin, _) = store.info().next().unwrap();

        writer.append(
            &(1_000..49_000)
                .map(|i| (i % 1000) as f32 / 32767.0)
                .collect::<Vec<_>>(),
        );
        store.advance(&engine);
        let (_, duration, truncated) = store.info().next().unwrap();
        assert!(duration > 0.0);
        assert!(
            duration > duration_at_begin,
            "advance must actually poll and grow the capture, not just rely on begin's backfill"
        );
        assert!(!truncated);
    }

    #[test]
    fn advance_freezes_on_cleared_and_stops_growth() {
        // A live writer (not `opened_reader`'s forgotten one) so more audio
        // can be appended *after* the freeze, to actually prove growth stops
        // rather than just checking `is_frozen()`.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 480_000).unwrap();
        let pre: Vec<f32> = (0..1_000).map(|i| (i % 1000) as f32 / 32767.0).collect();
        writer.append(&pre);
        let reader = ReplayReader::open(&handle);
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let reading = ChannelReading {
            channel: 1,
            group: None,
            at: 0,
            dt_s: 0.1,
            meter: None,
            fd_score: Some(90.0),
            telemetry: None,
        };
        let id = engine.evaluate(&reading)[0].id;

        let mut store = FdCaptureStore::default();
        store.begin(id, &reader, 0);
        store.advance(&engine);
        assert!(!store.get(id).unwrap().is_frozen());

        // Clear the alert (score drops well past the clear margin, held).
        let mut clear = reading;
        clear.at = 48_000;
        clear.dt_s = 3.0;
        clear.fd_score = Some(1.0);
        engine.evaluate(&clear);
        assert_eq!(
            engine.event(id).unwrap().status,
            AlertStatus::Cleared,
            "test setup: the alert must actually clear"
        );

        store.advance(&engine);
        assert!(store.get(id).unwrap().is_frozen());
        let (_, duration_at_freeze, _) = store.info().next().unwrap();

        // More audio lands on the ring and another `advance` cycle runs --
        // a frozen capture must not grow.
        writer.append(
            &(1_000..49_000)
                .map(|i| (i % 1000) as f32 / 32767.0)
                .collect::<Vec<_>>(),
        );
        store.advance(&engine);
        let (_, duration_after, _) = store.info().next().unwrap();
        assert_eq!(
            duration_after, duration_at_freeze,
            "a frozen capture must never grow, even after more audio lands and another advance runs"
        );
    }

    #[test]
    fn remove_frees_the_capture() {
        let reader = opened_reader(48_000, 480_000, 100);
        let (_, id) = engine_with_one_fd_alert(48_000);
        let mut store = FdCaptureStore::default();
        store.begin(id, &reader, 0);
        assert!(store.get(id).is_some());
        store.remove(id);
        assert!(store.get(id).is_none());
    }

    #[test]
    fn begin_evicts_the_oldest_frozen_capture_when_full_else_refuses() {
        let reader = opened_reader(48_000, 480_000, 100);
        let mut store = FdCaptureStore::default();
        for id in 0..FD_CAPTURE_MAX_EVENTS as u64 {
            store.begin(id, &reader, 0);
        }
        assert_eq!(store.info().count(), FD_CAPTURE_MAX_EVENTS);

        // Every capture still "active" (nothing frozen) -- the store must
        // refuse a new one rather than evict something still being polled.
        store.begin(9_999, &reader, 0);
        assert!(store.get(9_999).is_none());
        assert_eq!(store.info().count(), FD_CAPTURE_MAX_EVENTS);

        // Freeze the very first one inserted; now there's an evictable
        // candidate and a new capture gets room.
        store
            .entries
            .iter_mut()
            .find(|(id, ..)| *id == 0)
            .unwrap()
            .2
            .freeze();
        store.begin(9_999, &reader, 0);
        assert!(store.get(0).is_none(), "the frozen capture must be evicted");
        assert!(store.get(9_999).is_some());
        assert_eq!(store.info().count(), FD_CAPTURE_MAX_EVENTS);
    }
}

//! Deterministic, clock-injected mock [`ReceiverSource`] for dev/demo mode
//! (spec/04-data-model.md §4.5, "scripted values for dev/demo mode") and for
//! M5.6's RF-correlation fusion tests, which need to script an exact "RF dip
//! at t=5s for 2s" window and assert on it precisely.
//!
//! No protocol provenance entry is required for this module — it invents its
//! own values rather than reproducing any receiver's wire behavior.
//!
//! Determinism comes from [`Clock`] injection: [`MockSource`] never reads
//! wall-clock time itself. Real app use goes through [`RealClock`] (backed by
//! [`std::time::Instant`]); tests drive [`TestClock`], which is manually
//! advanced and cheaply `Clone`-able so a test can hold one handle to advance
//! time and hand another to the source.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{ReceiverRef, ReceiverSource, SourceId, SourceInfo, SourceProtocol, TelemetrySample};

/// RF level reported while a receiver has no carrier at all — a dead
/// transmitter has no RF, so [`Effect::CarrierLoss`] clamps to this floor
/// rather than merely dipping.
const RF_FLOOR_DBM: i16 = -120;

/// A source of elapsed time for [`MockSource`], injected so tests can drive
/// scripted scenarios deterministically instead of racing the wall clock.
pub trait Clock: Send {
    /// Time elapsed since some fixed reference point. Only deltas and
    /// comparisons against [`ScriptEvent::start`]/`duration` matter — the
    /// absolute epoch is up to the implementation.
    fn elapsed(&self) -> Duration;
}

/// A [`Clock`] backed by [`std::time::Instant`], for real app use (dev/demo
/// mode). Elapsed time is measured from the moment this clock is created.
pub struct RealClock {
    start: Instant,
}

impl RealClock {
    /// Start a new real-time clock, ticking from now.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for RealClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for RealClock {
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

/// A manually-advanced [`Clock`] for tests. Cheaply `Clone`: every clone
/// shares the same underlying counter, so a test can keep one handle to call
/// [`TestClock::set`]/[`TestClock::advance`] while another handle (or several,
/// across multiple [`MockSource`]s) reads the same simulated time.
#[derive(Clone, Default)]
pub struct TestClock {
    nanos: Arc<AtomicU64>,
}

impl TestClock {
    /// A new test clock starting at elapsed = 0.
    pub fn new() -> Self {
        Self::default()
    }

    /// Jump directly to an absolute elapsed time.
    pub fn set(&self, elapsed: Duration) {
        self.nanos
            .store(elapsed.as_nanos() as u64, Ordering::SeqCst);
    }

    /// Advance elapsed time by `delta`.
    pub fn advance(&self, delta: Duration) {
        self.nanos
            .fetch_add(delta.as_nanos() as u64, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn elapsed(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::SeqCst))
    }
}

/// A scripted effect applied to a channel's baseline values while its
/// enclosing [`ScriptEvent`] is active.
///
/// Overlapping events all apply (see [`ScriptEvent`]). [`Effect::CarrierLoss`]
/// wins over any concurrent [`Effect::RfDip`]: a dead transmitter reads RF at
/// the floor regardless of what a dip in the same window would otherwise
/// compute, and it also forces `quality` to 0 and `carrier` to `false`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Reduce `rf_a_dbm`/`rf_b_dbm` (whichever are reported) by `delta_db`.
    RfDip { delta_db: i16 },
    /// Override `battery` to an exact percent.
    BatteryTo(u8),
    /// The transmitter drops out entirely: `carrier` false, `quality` 0,
    /// RF pinned to [`RF_FLOOR_DBM`].
    CarrierLoss,
    /// Override `quality` to an exact 0-5 value.
    QualityTo(u8),
    /// The receiver flags RF interference (`interference: Some(true)`);
    /// otherwise a mock channel reports `Some(false)`.
    Interference,
}

/// A single scripted effect window on one channel. Active while
/// `start <= elapsed < start + duration`; reverts to baseline (modulo any
/// other still-active event) the instant `elapsed` reaches `start + duration`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptEvent {
    pub start: Duration,
    pub duration: Duration,
    pub effect: Effect,
}

impl ScriptEvent {
    fn is_active_at(&self, elapsed: Duration) -> bool {
        elapsed >= self.start && elapsed < self.start + self.duration
    }
}

/// The scripted scenario for one rx channel: baseline values (as reported
/// when no event is active) plus a timeline of [`ScriptEvent`]s layered on
/// top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelScript {
    pub rx_channel: u16,
    pub battery: Option<u8>,
    pub rf_a_dbm: Option<i16>,
    pub rf_b_dbm: Option<i16>,
    pub quality: Option<u8>,
    pub carrier: bool,
    pub events: Vec<ScriptEvent>,
}

impl ChannelScript {
    /// A healthy baseline for `rx_channel`: strong RF on both antennas, full
    /// quality, carrier locked, no scripted events.
    pub fn healthy(rx_channel: u16) -> Self {
        Self {
            rx_channel,
            battery: Some(90),
            rf_a_dbm: Some(-45),
            rf_b_dbm: Some(-48),
            quality: Some(5),
            carrier: true,
            events: Vec::new(),
        }
    }

    /// Add a scripted event to this channel's timeline (builder-style).
    pub fn with_event(mut self, event: ScriptEvent) -> Self {
        self.events.push(event);
        self
    }

    /// Compute the sample this channel reports at `elapsed`, applying every
    /// currently-active event's effect on top of the baseline.
    fn sample_at(&self, source_id: &SourceId, elapsed: Duration) -> TelemetrySample {
        let mut battery = self.battery;
        let mut rf_a_dbm = self.rf_a_dbm;
        let mut rf_b_dbm = self.rf_b_dbm;
        let mut quality = self.quality;
        let mut carrier = self.carrier;
        let mut carrier_lost = false;
        let mut interference = false;

        for event in &self.events {
            if !event.is_active_at(elapsed) {
                continue;
            }
            match event.effect {
                Effect::RfDip { delta_db } => {
                    rf_a_dbm = rf_a_dbm.map(|v| v.saturating_sub(delta_db));
                    rf_b_dbm = rf_b_dbm.map(|v| v.saturating_sub(delta_db));
                }
                Effect::BatteryTo(value) => battery = Some(value),
                Effect::QualityTo(value) => quality = Some(value),
                Effect::CarrierLoss => carrier_lost = true,
                Effect::Interference => interference = true,
            }
        }

        // CarrierLoss is applied last, and unconditionally clamps RF/quality/
        // carrier, so it always wins regardless of event order in the script.
        if carrier_lost {
            carrier = false;
            quality = Some(0);
            rf_a_dbm = rf_a_dbm.map(|_| RF_FLOOR_DBM);
            rf_b_dbm = rf_b_dbm.map(|_| RF_FLOOR_DBM);
        }

        TelemetrySample {
            receiver: ReceiverRef {
                source_id: source_id.clone(),
                rx_channel: self.rx_channel,
            },
            battery,
            rf_a_dbm,
            rf_b_dbm,
            quality,
            // The scripted source models a receiver's *readings*, not its
            // hardware: there is no antenna to be diverse between, and
            // inventing an A/B flip would put a moving indicator on demo
            // cards that corresponds to nothing. `ChannelScript` can grow a
            // real antenna effect if a UI needs one to develop against.
            antennas: None,
            carrier,
            interference: Some(interference),
        }
    }
}

/// A scripted, deterministic [`ReceiverSource`] for dev/demo mode and for
/// fusion tests that need exact, reproducible telemetry windows.
pub struct MockSource {
    id: SourceId,
    label: String,
    scripts: Vec<ChannelScript>,
    clock: Box<dyn Clock>,
}

impl MockSource {
    /// Build a mock source from an explicit script per channel and an
    /// injected clock. `scripts` need not be sorted or contiguous by
    /// `rx_channel` — each [`ChannelScript`] carries its own channel index.
    pub fn new(
        id: SourceId,
        label: impl Into<String>,
        scripts: Vec<ChannelScript>,
        clock: impl Clock + 'static,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            scripts,
            clock: Box::new(clock),
        }
    }

    /// A ready-to-use demo scenario: `channel_count` healthy channels, with
    /// channel 0 taking a 40 dB RF dip from t=5s to t=7s and channel 1 (if
    /// any) flagging interference from t=10s to t=13s — enough for dev/demo
    /// mode (spec §4.5) and as a starting point for fusion tests to layer
    /// more events onto.
    pub fn demo(channel_count: u16, clock: impl Clock + 'static) -> Self {
        let mut scripts: Vec<ChannelScript> =
            (0..channel_count).map(ChannelScript::healthy).collect();

        if let Some(first) = scripts.first_mut() {
            first.events.push(ScriptEvent {
                start: Duration::from_secs(5),
                duration: Duration::from_secs(2),
                effect: Effect::RfDip { delta_db: 40 },
            });
        }
        if let Some(second) = scripts.get_mut(1) {
            second.events.push(ScriptEvent {
                start: Duration::from_secs(10),
                duration: Duration::from_secs(3),
                effect: Effect::Interference,
            });
        }

        Self::new(SourceId::new("mock:demo"), "Demo receiver", scripts, clock)
    }

    /// Replace the id this source stamps on its samples (builder-style).
    ///
    /// [`MockSource::demo`] hard-codes `mock:demo`, which happens to match
    /// what the desktop's source form mints — but "happens to match" is the
    /// same reasoning that let the Shure sources drift from their
    /// configured id (see [`crate::shure_slp::SlpConfig::source_id`]). This
    /// lets the poller impose the configured id on every kind uniformly
    /// rather than on two of three.
    pub fn with_source_id(mut self, id: impl Into<SourceId>) -> Self {
        self.id = id.into();
        self
    }
}

impl ReceiverSource for MockSource {
    fn poll(&mut self) -> Vec<TelemetrySample> {
        let elapsed = self.clock.elapsed();
        self.scripts
            .iter()
            .map(|script| script.sample_at(&self.id, elapsed))
            .collect()
    }

    fn describe(&self) -> SourceInfo {
        SourceInfo {
            id: self.id.clone(),
            label: self.label.clone(),
            protocol: SourceProtocol::Mock,
            channels: self.scripts.len() as u16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rf_dip_applies_only_within_its_window_and_reverts() {
        let clock = TestClock::new();
        let script = ChannelScript::healthy(0).with_event(ScriptEvent {
            start: Duration::from_secs(5),
            duration: Duration::from_secs(2),
            effect: Effect::RfDip { delta_db: 40 },
        });
        let mut source = MockSource::new(
            SourceId::new("mock:test"),
            "test",
            vec![script],
            clock.clone(),
        );

        // Before the window: baseline.
        clock.set(Duration::from_secs(4));
        let sample = source.poll().into_iter().next().unwrap();
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert_eq!(sample.rf_b_dbm, Some(-48));

        // Exactly at the start boundary: dipped.
        clock.set(Duration::from_secs(5));
        let sample = source.poll().into_iter().next().unwrap();
        assert_eq!(sample.rf_a_dbm, Some(-85));
        assert_eq!(sample.rf_b_dbm, Some(-88));

        // Mid-window: still dipped.
        clock.set(Duration::from_millis(6_500));
        let sample = source.poll().into_iter().next().unwrap();
        assert_eq!(sample.rf_a_dbm, Some(-85));
        assert_eq!(sample.rf_b_dbm, Some(-88));

        // Exactly at the end boundary (start + duration): reverted.
        clock.set(Duration::from_secs(7));
        let sample = source.poll().into_iter().next().unwrap();
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert_eq!(sample.rf_b_dbm, Some(-48));

        // Well after: still baseline.
        clock.set(Duration::from_secs(30));
        let sample = source.poll().into_iter().next().unwrap();
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert_eq!(sample.rf_b_dbm, Some(-48));
    }

    #[test]
    fn carrier_loss_forces_carrier_false_quality_zero_and_rf_floor() {
        let clock = TestClock::new();
        let script = ChannelScript::healthy(3).with_event(ScriptEvent {
            start: Duration::from_secs(1),
            duration: Duration::from_secs(1),
            effect: Effect::CarrierLoss,
        });
        let mut source = MockSource::new(
            SourceId::new("mock:test"),
            "test",
            vec![script],
            clock.clone(),
        );

        clock.set(Duration::from_millis(1_500));
        let sample = source.poll().into_iter().next().unwrap();
        assert!(!sample.carrier);
        assert_eq!(sample.quality, Some(0));
        assert_eq!(sample.rf_a_dbm, Some(RF_FLOOR_DBM));
        assert_eq!(sample.rf_b_dbm, Some(RF_FLOOR_DBM));

        // Reverts once the window closes.
        clock.set(Duration::from_secs(2));
        let sample = source.poll().into_iter().next().unwrap();
        assert!(sample.carrier);
        assert_eq!(sample.quality, Some(5));
    }

    #[test]
    fn carrier_loss_wins_over_concurrent_rf_dip_regardless_of_event_order() {
        let clock = TestClock::new();
        let script = ChannelScript::healthy(0)
            .with_event(ScriptEvent {
                start: Duration::from_secs(0),
                duration: Duration::from_secs(10),
                effect: Effect::RfDip { delta_db: 5 },
            })
            .with_event(ScriptEvent {
                start: Duration::from_secs(0),
                duration: Duration::from_secs(10),
                effect: Effect::CarrierLoss,
            });
        let mut source = MockSource::new(
            SourceId::new("mock:test"),
            "test",
            vec![script],
            clock.clone(),
        );

        clock.set(Duration::from_secs(1));
        let sample = source.poll().into_iter().next().unwrap();
        assert_eq!(sample.rf_a_dbm, Some(RF_FLOOR_DBM));
        assert_eq!(sample.rf_b_dbm, Some(RF_FLOOR_DBM));
    }

    #[test]
    fn interference_is_reported_only_within_its_window() {
        let clock = TestClock::new();
        let mut source = MockSource::demo(2, clock.clone());

        clock.set(Duration::from_secs(9));
        assert!(source.poll().iter().all(|s| s.interference == Some(false)));

        clock.set(Duration::from_secs(11));
        let samples = source.poll();
        assert_eq!(samples[0].interference, Some(false));
        assert_eq!(samples[1].interference, Some(true));

        clock.set(Duration::from_secs(13));
        assert_eq!(source.poll()[1].interference, Some(false));
    }

    #[test]
    fn repeated_polls_at_the_same_time_are_identical() {
        let clock = TestClock::new();
        let mut source = MockSource::demo(2, clock.clone());

        clock.set(Duration::from_millis(6_200));
        let first = source.poll();
        let second = source.poll();
        assert_eq!(first, second);
    }

    #[test]
    fn describe_reports_protocol_and_channel_count() {
        let clock = TestClock::new();
        let source = MockSource::demo(8, clock);
        let info = source.describe();
        assert_eq!(info.protocol, SourceProtocol::Mock);
        assert_eq!(info.channels, 8);
        assert_eq!(info.id, SourceId::new("mock:demo"));
    }

    #[test]
    fn poll_returns_one_sample_per_scripted_channel_with_correct_refs() {
        let clock = TestClock::new();
        let source_id = SourceId::new("mock:test");
        let scripts = vec![
            ChannelScript::healthy(0),
            ChannelScript::healthy(5),
            ChannelScript::healthy(2),
        ];
        let mut source = MockSource::new(source_id.clone(), "test", scripts, clock);

        let samples = source.poll();
        assert_eq!(samples.len(), 3);
        let channels: Vec<u16> = samples.iter().map(|s| s.receiver.rx_channel).collect();
        assert_eq!(channels, vec![0, 5, 2]);
        for sample in &samples {
            assert_eq!(sample.receiver.source_id, source_id);
        }
    }
}

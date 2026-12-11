//! Server-mode alert evaluation on its own thread (spec/01 §Process & thread
//! model: the alert engine belongs off the UI thread).
//!
//! It used to run once per UI frame from `MictraceApp::evaluate_alerts`, so
//! it ran only as often as the window repainted. macOS stops delivering
//! frames to a minimized or fully covered window, so a covered server window
//! stopped evaluating: no alerts fired, none were broadcast to clients, no
//! chime played, and a transient that came and went while it was covered was
//! never seen. This thread evaluates on a fixed cadence
//! ([`EVAL_INTERVAL`]) whatever the window is doing.
//!
//! Everything a pass reads is a shared handle (latest-value snapshots from
//! the engine tick, the settings mutexes, the client registry). The state a
//! pass writes ([`AlertState`]) sits behind one mutex that the UI thread
//! also locks, briefly, to draw the panel, ack/dismiss, export captures and
//! so on.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mictrace_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKind, AlertThresholds, ChannelReading,
};
use mictrace_core::groups::{self, Group, GroupId};
use mictrace_core::mic_inventory::{FingerprintAccumulator, FingerprintTick, MicAssetId};
use mictrace_core::patch::ChannelId;
use mictrace_core::project::ChannelEntry;
use mictrace_server::engine_thread::{LatestFd, LatestMeters, LatestTransport, PendingImpulse};
use mictrace_server::net::osc::{OscAlertSender, OutboundAlert};
use mictrace_server::net::registry::ClientRegistry;
use mictrace_server::net::telemetry_poller::LatestTelemetry;

use crate::alerts_panel::{self, AlertSoundSettings};
use crate::app::{telemetry_reading_for_channel, ReplayStore};
use crate::fd_capture_store::FdCaptureStore;

/// How often the thread evaluates. 50 Hz: comfortably faster than the
/// engine's ~30 Hz meter snapshots (spec/02 §2.4), which are what a pass
/// reads, and far below any trigger/clear hold.
pub const EVAL_INTERVAL: Duration = Duration::from_millis(20);

/// Longest single step a pass feeds the alert hysteresis, in seconds. The
/// thread keeps a steady cadence, but a pass can still be late (a long UI
/// lock, a suspended laptop); one late pass must not satisfy a several-
/// second clear hold on its own, firing and clearing a Peak back to back.
pub const MAX_ALERT_EVAL_DT_S: f32 = 0.25;

/// The state alert evaluation owns: the engine, the FD capture buffers its
/// rising edges open, and the mic fingerprints it accrues.
pub struct AlertState {
    pub engine: AlertEngine,
    pub fd_captures: FdCaptureStore,
    /// Per-(channel, mic asset) fingerprint accumulators (spec/04 §4.7,
    /// spec/08 §8.4, TODO M5.7), drained into the inventory on save.
    pub fingerprint_accs: HashMap<(ChannelId, MicAssetId), FingerprintAccumulator>,
    last_eval: Instant,
}

impl AlertState {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            engine: AlertEngine::new(sample_rate, AlertConfig::default()),
            fd_captures: FdCaptureStore::default(),
            fingerprint_accs: HashMap::new(),
            last_eval: Instant::now(),
        }
    }
}

/// [`AlertState`] shared between the evaluation thread and the UI thread.
#[derive(Clone)]
pub struct SharedAlertState(Arc<Mutex<AlertState>>);

impl SharedAlertState {
    pub fn new(state: AlertState) -> Self {
        Self(Arc::new(Mutex::new(state)))
    }

    /// Poison-tolerant, like every other mutex in this crate: a panic
    /// elsewhere mustn't take alerting down with it.
    pub fn lock(&self) -> MutexGuard<'_, AlertState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Where a pass sends what it raises: the network server's client registry
/// and its OSC bridge, when they exist. The network server starts and stops
/// independently of the audio session (Settings→Network's Apply, client
/// mode), so this is a slot the UI thread refills rather than a fixed
/// handle.
#[derive(Clone, Default)]
pub struct AlertOutputs(Arc<Mutex<Option<NetworkOutputs>>>);

#[derive(Clone)]
pub struct NetworkOutputs {
    pub registry: ClientRegistry,
    pub osc: Option<OscAlertSender>,
}

impl AlertOutputs {
    pub fn set(&self, outputs: Option<NetworkOutputs>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = outputs;
    }

    fn get(&self) -> Option<NetworkOutputs> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Everything a pass reads. All shared handles, cloned once when the session
/// starts.
#[derive(Clone)]
pub struct AlertInputs {
    pub meters: LatestMeters,
    pub fd: LatestFd,
    pub telemetry: LatestTelemetry,
    pub transport: LatestTransport,
    pub channels: Arc<Mutex<Vec<ChannelEntry>>>,
    pub groups: Arc<Mutex<Vec<Group>>>,
    pub thresholds: Arc<Mutex<AlertThresholds>>,
    pub group_overrides: Arc<Mutex<HashMap<GroupId, AlertThresholds>>>,
    pub settings: Arc<Mutex<AlertSoundSettings>>,
    pub replay: ReplayStore,
    pub impulse: PendingImpulse,
    pub sample_rate: u32,
    pub outputs: AlertOutputs,
}

/// One evaluation pass at `now` (spec/04 §4.3): fires and clears alerts,
/// broadcasts every transition to clients (spec/04 §4.6, TODO M4.5), taps
/// fired alerts out over OSC (spec/03 §3.8), opens and advances FD capture
/// buffers (spec/08 §8.10), accrues mic fingerprints (spec/04 §4.7), and
/// queues a chime for what fired. Ack/Dismiss transitions broadcast from
/// the UI's ack path instead, since they don't originate here.
///
/// Lock order: this thread never holds two locks at once. Every other
/// mutex a pass reads (channels, groups, settings) is read and released one
/// at a time in [`PassInputs::gather`] *before* the alert state is locked,
/// and everything it sends goes out after that's released. The UI thread
/// nests these freely (the alert lock inside the channels/groups guards for
/// snapshot save/recall; channels and groups in either order), so any
/// nesting here could deadlock against it.
pub fn evaluate_once(shared: &SharedAlertState, inputs: &AlertInputs, now: Instant) {
    let pass = PassInputs::gather(inputs);
    let out = evaluate_pass(&mut shared.lock(), &pass, &inputs.replay, now);
    out.send(inputs, &pass);
}

/// What one channel contributes to a pass, copied out of the shared
/// channel/group lists so no lock on them outlives [`PassInputs::gather`].
struct ChannelInput {
    id: ChannelId,
    group: Option<GroupId>,
    mic_link: Option<MicAssetId>,
}

/// Every mutex-guarded or snapshot input a pass needs, gathered up front.
struct PassInputs {
    thresholds: AlertThresholds,
    group_overrides: HashMap<GroupId, AlertThresholds>,
    settings: AlertSoundSettings,
    channels: Vec<ChannelInput>,
    meters: Vec<mictrace_engine::meters::MeterFrame>,
    fd_scores: Vec<mictrace_engine::fd::FdScore>,
    telemetry: Vec<mictrace_proto::TelemetryUpdate>,
    live_edge: u64,
    sample_rate: u32,
}

impl PassInputs {
    fn gather(inputs: &AlertInputs) -> Self {
        // One lock at a time: the UI takes channels and groups together in
        // both orders (groups first for snapshot save/recall and the groups
        // panel, channels first elsewhere), which is fine on one thread but
        // would deadlock against a second thread holding one while waiting
        // for the other. So the (small) group list is copied out first.
        let groups_now: Vec<Group> = inputs
            .groups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let channels = inputs
            .channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|ch| ChannelInput {
                id: ch.id,
                group: groups::group_for_channel(&groups_now, ch.id),
                mic_link: ch.mic_link,
            })
            .collect();
        Self {
            thresholds: *inputs.thresholds.lock().unwrap_or_else(|p| p.into_inner()),
            group_overrides: inputs
                .group_overrides
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            // "Alerts enabled" and auto-clear are per-location view
            // settings (spec/04 §4.3): every kind is evaluated and broadcast
            // regardless. The server's own settings only pick its chime and
            // gate its OSC tap.
            settings: *inputs.settings.lock().unwrap_or_else(|p| p.into_inner()),
            channels,
            meters: inputs.meters.snapshot(),
            fd_scores: inputs.fd.snapshot(),
            // Battery/LowRf (TODO M5.5): a channel with no bound receiver
            // finds no reading and never evaluates those kinds (spec/04 §4.5).
            telemetry: inputs.telemetry.snapshot(),
            live_edge: inputs.transport.snapshot().live_edge,
            sample_rate: inputs.sample_rate,
        }
    }
}

/// What a pass decided to send, held until the alert lock is released.
struct PassOutput {
    /// Every transition (fire, clear, cause revision) for clients.
    broadcasts: Vec<AlertEvent>,
    /// The rising edges, for the OSC tap and the chime.
    fired: Vec<AlertEvent>,
}

impl PassOutput {
    fn send(self, inputs: &AlertInputs, pass: &PassInputs) {
        if let Some(outputs) = inputs.outputs.get() {
            for event in &self.broadcasts {
                broadcast_alert(&outputs.registry, event);
            }
            // OSC outbound tap (spec/03 §3.8, TODO M5.15): every Active
            // transition, i.e. exactly `fired`. Gated on this server's own
            // "Alerts enabled": the bridge is an output configured here.
            if let Some(osc) = &outputs.osc {
                for event in self
                    .fired
                    .iter()
                    .filter(|e| pass.settings.enabled_for(e.kind))
                {
                    osc.send_alert(OutboundAlert {
                        kind: event.kind,
                        channel: event.channel,
                        at_secs: event.at as f32 / pass.sample_rate as f32,
                        id: event.id,
                    });
                }
            }
        }
        // `PendingImpulse` holds one in-flight signal, so when several kinds
        // fire in one pass only the last one's chime is heard; every alert
        // still lists and tints regardless.
        let sounds = alerts_panel::sounds_for_newly_fired(self.fired.iter(), pass.settings);
        if let Some(&(kind, level)) = sounds.last() {
            let samples = alerts_panel::chime_samples(kind, level, pass.sample_rate);
            if !samples.is_empty() {
                inputs.impulse.queue_chime(&samples);
            }
        }
    }
}

fn evaluate_pass(
    state: &mut AlertState,
    pass: &PassInputs,
    replay: &ReplayStore,
    now: Instant,
) -> PassOutput {
    // Re-synced every pass rather than only on change: the settings window
    // writes these mutexes and can't reach the engine directly. Global and
    // the group map only: `channel_overrides` stays engine-owned (threshold
    // suggestions and snapshot recall write it there).
    state.engine.config_mut().global = pass.thresholds;
    state
        .engine
        .config_mut()
        .group_overrides
        .clone_from(&pass.group_overrides);

    let dt_s = now
        .duration_since(state.last_eval)
        .as_secs_f32()
        .min(MAX_ALERT_EVAL_DT_S);
    state.last_eval = now;

    // `AlertEngine::evaluate` returns only rising edges; clears happen
    // inside it, so they're found by diffing the open set around the pass.
    let open_before: HashSet<u64> = state.engine.open_events().map(|e| e.id).collect();

    let mut fired: Vec<AlertEvent> = Vec::new();
    for ch in &pass.channels {
        let meter = pass
            .meters
            .iter()
            .find(|m| m.channel == u32::from(ch.id))
            .copied();
        let fd_score = pass
            .fd_scores
            .iter()
            .find(|s| s.channel == u32::from(ch.id))
            .map(|s| s.score);
        let telemetry = telemetry_reading_for_channel(&pass.telemetry, ch.id);
        fired.extend(state.engine.evaluate(&ChannelReading {
            channel: ch.id,
            group: ch.group,
            at: pass.live_edge,
            dt_s,
            meter,
            fd_score,
            telemetry,
        }));

        // Mic-asset fingerprints (spec/04 §4.7, spec/08 §8.4, TODO M5.7):
        // only mic-linked channels accrue, gated to qualified audio inside
        // `FingerprintAccumulator`. `hf_ratio`/`click_rate` stay `None` until
        // raw per-tick `FdFeatures` reach this loop (`FingerprintTick`'s own
        // doc comment).
        if let (Some(mic), Some(meter)) = (ch.mic_link, meter) {
            let noise_floor_gate_dbfs = state
                .engine
                .config()
                .thresholds_for(ch.id, None)
                .silence_dbfs;
            let carrier = telemetry.map(|t| t.carrier).unwrap_or(false);
            let active_fd_event = state
                .engine
                .open_events()
                .any(|e| e.channel == ch.id && e.kind == AlertKind::Fd);
            state
                .fingerprint_accs
                .entry((ch.id, mic))
                .or_insert_with(|| FingerprintAccumulator::new(noise_floor_gate_dbfs))
                .push(&FingerprintTick {
                    rms_dbfs: meter.rms_db,
                    carrier,
                    active_fd_event,
                    hf_ratio: None,
                    click_rate: None,
                    dt_s,
                });
        }
    }

    let open_after: HashSet<u64> = state.engine.open_events().map(|e| e.id).collect();
    let mut broadcasts = fired.clone();
    broadcasts.extend(
        open_before
            .difference(&open_after)
            .filter_map(|id| state.engine.event(*id).cloned()),
    );
    // RF-correlation fusion revisions (TODO M5.6, spec/08 §8.3): an Fd event
    // raised from backward lookback alone can upgrade to `RfLink` once a dip
    // lands in the forward half of its window; clients hear about it the
    // same way as a fire or a clear.
    broadcasts.extend(state.engine.drain_cause_revisions());

    // FD event capture buffers (spec/08 §8.10, TODO M3.17): a rising-edge Fd
    // alert starts one from its channel's replay ring (skipped, with a
    // warning, in low-memory mode); every open capture is then polled, or
    // frozen once its alert clears, every pass.
    for event in fired.iter().filter(|e| e.kind == AlertKind::Fd) {
        match replay.open_reader(u32::from(event.channel)) {
            Ok(reader) => state.fd_captures.begin(event.id, &reader, event.at),
            Err(err) => {
                tracing::warn!(
                    "no FD capture for alert {} on channel {}: {err}",
                    event.id,
                    event.channel
                );
            }
        }
    }
    state.fd_captures.advance(&state.engine);

    PassOutput { broadcasts, fired }
}

/// Broadcasts one alert's current state to every connected client as an
/// `AlertUpdated` delta.
pub fn broadcast_alert(registry: &ClientRegistry, event: &AlertEvent) {
    let payload = mictrace_proto::DeltaPayload::AlertUpdated(
        mictrace_core::wire::alert_event_to_proto(event),
    );
    match mictrace_proto::StateDelta::encode(&payload) {
        Ok(delta) => registry.broadcast_event(mictrace_proto::Event::Delta(delta)),
        Err(err) => tracing::warn!(error = %err, "failed to encode alert delta for broadcast"),
    }
}

/// The running evaluation thread. Dropping it stops and joins the thread,
/// so it lives exactly as long as the audio session that owns it.
pub struct AlertThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AlertThread {
    pub fn spawn(state: SharedAlertState, inputs: AlertInputs) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("mictrace-alerts".to_owned())
            .spawn(move || {
                let mut next = Instant::now();
                while !thread_stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    evaluate_once(&state, &inputs, now);
                    // Fixed cadence, but never a burst of catch-up passes
                    // after a stall: the dt cap already covers the gap.
                    next = (next + EVAL_INTERVAL).max(now);
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for AlertThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::alerts::AlertStatus;
    use mictrace_engine::meters::MeterFrame;

    const RATE: u32 = 48_000;

    fn inputs() -> AlertInputs {
        AlertInputs {
            meters: LatestMeters::default(),
            fd: LatestFd::default(),
            telemetry: LatestTelemetry::default(),
            transport: LatestTransport::default(),
            channels: Arc::new(Mutex::new(vec![ChannelEntry {
                id: 0,
                ..ChannelEntry::default()
            }])),
            groups: Arc::new(Mutex::new(Vec::new())),
            thresholds: Arc::new(Mutex::new(AlertThresholds::default())),
            group_overrides: Arc::new(Mutex::new(HashMap::new())),
            settings: Arc::new(Mutex::new(AlertSoundSettings::default())),
            replay: ReplayStore::empty(),
            impulse: PendingImpulse::default(),
            sample_rate: RATE,
            outputs: AlertOutputs::default(),
        }
    }

    fn hot(inputs: &AlertInputs) {
        inputs.meters.publish(&[MeterFrame {
            channel: 0,
            rms_db: -10.0,
            peak_db: 0.0,
            clip: false,
        }]);
    }

    fn quiet(inputs: &AlertInputs) {
        inputs.meters.publish(&[MeterFrame {
            channel: 0,
            rms_db: -30.0,
            peak_db: -20.0,
            clip: false,
        }]);
    }

    fn open_peaks(shared: &SharedAlertState) -> usize {
        shared
            .lock()
            .engine
            .open_events()
            .filter(|e| e.kind == AlertKind::Peak)
            .count()
    }

    #[test]
    fn the_thread_fires_with_no_ui_frames_at_all() {
        let inputs = inputs();
        let shared = SharedAlertState::new(AlertState::new(RATE));
        let _thread = AlertThread::spawn(shared.clone(), inputs.clone()).unwrap();
        hot(&inputs);
        let deadline = Instant::now() + Duration::from_secs(2);
        while open_peaks(&shared) == 0 && Instant::now() < deadline {
            std::thread::sleep(EVAL_INTERVAL);
        }
        assert_eq!(open_peaks(&shared), 1, "no Peak fired within 2 s");
    }

    #[test]
    fn a_kind_disabled_here_is_still_evaluated_for_clients() {
        let inputs = inputs();
        inputs
            .settings
            .lock()
            .unwrap()
            .set_enabled_for(AlertKind::Peak, false);
        let shared = SharedAlertState::new(AlertState::new(RATE));
        hot(&inputs);
        evaluate_once(&shared, &inputs, Instant::now());
        assert_eq!(open_peaks(&shared), 1);
    }

    #[test]
    fn one_late_pass_cannot_satisfy_the_peak_clear_hold() {
        let inputs = inputs();
        let shared = SharedAlertState::new(AlertState::new(RATE));
        let start = Instant::now();
        hot(&inputs);
        evaluate_once(&shared, &inputs, start);
        assert_eq!(open_peaks(&shared), 1);
        // Quiet, but the next pass arrives 10 s late (a stall). Uncapped,
        // that one pass would cover the 2 s clear hold and clear the Peak.
        quiet(&inputs);
        evaluate_once(&shared, &inputs, start + Duration::from_secs(10));
        assert_eq!(open_peaks(&shared), 1);
        assert!(shared
            .lock()
            .engine
            .all_events()
            .iter()
            .all(|e| e.status == AlertStatus::Active));
    }

    #[test]
    fn the_alert_lock_is_free_while_the_thread_waits_on_the_channel_list() {
        // The UI takes the alert lock while holding the channels/groups
        // guards (snapshot save/recall). If a pass held the alert lock while
        // waiting for channels, that would deadlock.
        let inputs = inputs();
        let shared = SharedAlertState::new(AlertState::new(RATE));
        let channels = Arc::clone(&inputs.channels);
        let held = channels.lock().unwrap();
        let _thread = AlertThread::spawn(shared.clone(), inputs).unwrap();
        std::thread::sleep(EVAL_INTERVAL * 5);
        assert!(
            shared.0.try_lock().is_ok(),
            "alert lock held while a pass waited on the channel list"
        );
        drop(held);
    }

    #[test]
    fn the_channel_list_is_free_while_the_thread_waits_on_groups() {
        // Snapshot save/recall and the groups panel take groups, then
        // channels; a pass holding channels while waiting on groups would
        // deadlock against them.
        let inputs = inputs();
        let shared = SharedAlertState::new(AlertState::new(RATE));
        let groups = Arc::clone(&inputs.groups);
        let channels = Arc::clone(&inputs.channels);
        let held = groups.lock().unwrap();
        let _thread = AlertThread::spawn(shared, inputs).unwrap();
        std::thread::sleep(EVAL_INTERVAL * 5);
        assert!(
            channels.try_lock().is_ok(),
            "channel list held while a pass waited on groups"
        );
        drop(held);
    }
}

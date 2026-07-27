//! Receiver-discovery scans for Settings→Telemetry (spec/04 §4.5.1,
//! spec/05 §5.9, TODO X.16).
//!
//! Thin server-side shell around `mictrace_telemetry::discovery`: owns the
//! background thread a scan runs on, exposes its progress as polled state,
//! and converts what it finds into the `TelemetrySourceConfig` shapes the
//! rest of the app already understands. Mirrors [`crate::device`]'s role —
//! a hardware-enumeration service the desktop settings screens consume
//! directly, not a network-protocol concern.
//!
//! Scanning is **server mode only** (spec/04 §4.5.1); nothing here is
//! reachable over the client protocol, so there are no new wire messages,
//! no new `Command`, and no `PROTO_VER` change.
//!
//! ## Why a plain thread and not the tokio runtime
//!
//! Every operation underneath is blocking std I/O with its own timeouts,
//! and a scan is a one-shot operator action rather than part of the audio
//! or network path. A `std::thread` keeps this usable in server mode
//! regardless of whether a `NetworkServer` (and therefore a runtime) has
//! been started at all — an operator can scan before ever going online.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use mictrace_core::telemetry_cfg::{ShureSlpFamily, TelemetrySourceConfig, TelemetrySourceKind};
use mictrace_telemetry::discovery::{
    self, announce::DeviceClass, confirm::ConfirmedDevice, sweep::SweepConfig,
};

/// How many confirm probes run at once.
///
/// Confirming is the slow phase — a connect plus a read timeout per device
/// — so doing it serially would make a 12-device rack take half a minute.
const CONFIRM_CONCURRENCY: usize = 8;

/// How a device was found. Surfaced so an operator can tell which results
/// came from the passive listen and which required the active sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryMethod {
    /// The device announced itself; nothing was sent to find it.
    Announced,
    /// Found by the opt-in subnet sweep.
    Swept,
}

/// What kind of device this is, and therefore what can be done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveredKind {
    /// A receiver — addable and bindable to logical channels.
    Receiver,
    /// A charger — addable for battery health (M5.7), but it has no RF
    /// channels, so the binding UI must not offer it.
    Charger,
}

/// One device a scan found, after it confirmed what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSource {
    /// Stable hardware identity — the basis for `source_id`, so a DHCP
    /// lease change doesn't orphan bindings (spec/04 §4.5.1).
    pub device_key: String,
    /// The device's own operator-facing name, e.g. `Y005-ULXD1-4`.
    pub name: String,
    pub model: String,
    pub firmware: String,
    pub addr: Ipv4Addr,
    pub port: u16,
    /// Channel count as the device itself reported it, never inferred from
    /// the announce.
    pub channels: u16,
    /// Per-channel names, indexed by `rx_channel - 1`. Drives the
    /// name-match assign mode (spec/05 §5.9).
    pub channel_names: Vec<String>,
    pub kind: DiscoveredKind,
    pub method: DiscoveryMethod,
}

impl DiscoveredSource {
    /// The `source_id` this device would be configured under.
    ///
    /// Built from [`device_key`](Self::device_key), *not* `host:port` —
    /// see spec/04 §4.5.1. Note this differs from the id
    /// `mictrace_telemetry::shure_slp` mints for a manually-configured
    /// source; existing sources keep whatever id they were created with
    /// and are never rewritten.
    pub fn source_id(&self) -> String {
        format!("shure-slp:{}", self.device_key)
    }

    /// This device as a persistable telemetry-source config.
    ///
    /// Only ULX-D is produced today: [`discovery::classify`] recognizes no
    /// other family, so there is no path here that could yield an `Ad` or
    /// `Slx` config. Adding one means capturing that family's `acn-fctn`
    /// first, not guessing at it.
    pub fn to_source_config(&self) -> TelemetrySourceConfig {
        TelemetrySourceConfig {
            source_id: self.source_id(),
            label: self.label(),
            kind: TelemetrySourceKind::ShureSlp {
                host: self.addr.to_string(),
                port: self.port,
                family: ShureSlpFamily::UlxQlx,
                channels: self.channels,
            },
        }
    }

    /// Display label: the device's own name when it has one, else the model
    /// and address, so a row is never blank.
    pub fn label(&self) -> String {
        if self.name.is_empty() {
            format!("{} @ {}", self.model, self.addr)
        } else {
            self.name.clone()
        }
    }
}

/// Which phase a running scan is in, for the progress readout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanPhase {
    /// Passively listening for announcements.
    Listening,
    /// Sweeping the subnet: `done` of `total` targets attempted.
    Sweeping { done: usize, total: usize },
    /// Asking each candidate what it is: `done` of `total`.
    Confirming { done: usize, total: usize },
}

/// Everything one completed scan produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub sources: Vec<DiscoveredSource>,
    /// Datagrams received on the announce group, including unparseable
    /// ones. Zero means we heard *nothing* — on macOS the usual cause is a
    /// missing Local Network permission, which otherwise looks exactly like
    /// an empty network (spec/05 §5.9).
    pub datagrams_seen: usize,
    /// Devices that announced but whose function we don't recognize.
    pub unrecognized: usize,
}

impl ScanReport {
    /// Whether the scan heard nothing at all, as opposed to hearing traffic
    /// but finding no receivers.
    pub fn heard_nothing(&self) -> bool {
        self.datagrams_seen == 0
    }
}

/// A scan's observable state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanState {
    Idle,
    Running { phase: ScanPhase, found: usize },
    Done(ScanReport),
    Failed(String),
}

/// How to scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOptions {
    /// This machine's address on the network to scan. Required rather than
    /// guessed — a show machine has several NICs and picking the wrong one
    /// finds nothing.
    pub interface: Ipv4Addr,
    pub listen_window: Duration,
    /// Whether to also sweep the subnet. **Off by default**: this is the
    /// only part of a scan that puts packets on the show network, and the
    /// UI must say so before enabling it (spec/05 §5.9).
    pub sweep_subnet: bool,
}

impl ScanOptions {
    /// Passive-only defaults for `interface`.
    pub fn new(interface: Ipv4Addr) -> Self {
        Self {
            interface,
            listen_window: discovery::default_listen_window(),
            sweep_subnet: false,
        }
    }
}

/// A running (or finished) scan. Dropping it cancels the scan.
pub struct ScanHandle {
    state: Arc<Mutex<ScanState>>,
    cancel: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ScanHandle {
    /// Starts a scan on a background thread and returns immediately.
    pub fn start(options: ScanOptions) -> Self {
        let state = Arc::new(Mutex::new(ScanState::Running {
            phase: ScanPhase::Listening,
            found: 0,
        }));
        let cancel = Arc::new(AtomicBool::new(false));

        let worker = {
            let state = Arc::clone(&state);
            let cancel = Arc::clone(&cancel);
            thread::Builder::new()
                .name("telemetry-scan".to_string())
                .spawn(move || {
                    let outcome = run_scan(&options, &cancel, &state);
                    set_state(&state, outcome);
                })
        };
        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::error!(%error, "discovery: failed to spawn scan thread");
                set_state(&state, ScanState::Failed(error.to_string()));
                None
            }
        };

        Self {
            state,
            cancel,
            worker,
        }
    }

    /// The scan's current state. Cheap enough to call every UI frame.
    pub fn state(&self) -> ScanState {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Asks the scan to stop. Returns without waiting; the thread notices at
    /// its next check.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether the scan has stopped producing changes.
    pub fn is_finished(&self) -> bool {
        matches!(self.state(), ScanState::Done(_) | ScanState::Failed(_))
    }
}

impl Drop for ScanHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn set_state(state: &Arc<Mutex<ScanState>>, next: ScanState) {
    *state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
}

fn run_scan(
    options: &ScanOptions,
    cancel: &AtomicBool,
    state: &Arc<Mutex<ScanState>>,
) -> ScanState {
    // Phase 1: passive listen. Always runs — it costs nothing and finds
    // everything on the local link.
    let listened = match discovery::listen(options.interface, options.listen_window, cancel) {
        Ok(outcome) => outcome,
        Err(error) => return ScanState::Failed(error.to_string()),
    };

    let mut candidates: Vec<Candidate> = listened
        .devices
        .iter()
        .map(|device| Candidate {
            addr: SocketAddrV4::new(
                device.addr,
                mictrace_telemetry::discovery::sweep::SHURE_SLP_PORT,
            ),
            device_key: Some(device.announce.device_key.clone()),
            kind: Some(kind_of(device.class)),
            method: DiscoveryMethod::Announced,
        })
        .collect();

    set_state(
        state,
        ScanState::Running {
            phase: ScanPhase::Listening,
            found: candidates.len(),
        },
    );

    // Phase 2: opt-in sweep, for gear the multicast couldn't reach.
    if options.sweep_subnet && !cancel.load(Ordering::Relaxed) {
        let config = SweepConfig::new(options.interface);
        let progress = Arc::new(AtomicUsize::new(0));
        let total = discovery::sweep::target_count(&config);
        {
            let state = Arc::clone(state);
            let progress = Arc::clone(&progress);
            let found = candidates.len();
            // Publish sweep progress from a watcher thread; the sweep
            // itself blocks until every target is attempted.
            thread::spawn(move || {
                while Arc::strong_count(&progress) > 1 {
                    let done = progress.load(Ordering::Relaxed);
                    if done >= total {
                        break;
                    }
                    set_state(
                        &state,
                        ScanState::Running {
                            phase: ScanPhase::Sweeping { done, total },
                            found,
                        },
                    );
                    thread::sleep(Duration::from_millis(150));
                }
            });
        }
        let (hits, _) = discovery::sweep::sweep_with_progress(&config, cancel, progress);
        for hit in hits.into_iter().filter(discovery::sweep::is_shure_port) {
            if candidates.iter().any(|c| c.addr.ip() == hit.ip()) {
                continue;
            }
            candidates.push(Candidate {
                addr: hit,
                device_key: None,
                // A sweep hit proves only that something answers on :2202;
                // the confirm probe decides what it actually is, so this is
                // the assumption `to_source` overrides once the device has
                // reported its model. `None` marks "nothing told us yet".
                kind: None,
                method: DiscoveryMethod::Swept,
            });
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return ScanState::Failed("scan cancelled".to_string());
    }

    // Phase 3: ask each candidate what it is. Authoritative for channel
    // count, model, firmware, and channel names.
    let total = candidates.len();
    let done = Arc::new(AtomicUsize::new(0));
    let sources = confirm_all(&candidates, cancel, state, &done, total);

    ScanState::Done(ScanReport {
        sources,
        datagrams_seen: listened.datagrams_seen,
        unrecognized: listened.unrecognized,
    })
}

/// A device worth probing, before we know what it is.
struct Candidate {
    addr: SocketAddrV4,
    device_key: Option<String>,
    /// What the announcement said this is, or `None` for a swept device
    /// that never announced. See [`to_source`] for how `None` is resolved.
    kind: Option<DiscoveredKind>,
    method: DiscoveryMethod,
}

fn kind_of(class: DeviceClass) -> DiscoveredKind {
    match class {
        DeviceClass::Receiver { .. } => DiscoveredKind::Receiver,
        DeviceClass::Charger => DiscoveredKind::Charger,
    }
}

fn confirm_all(
    candidates: &[Candidate],
    cancel: &AtomicBool,
    state: &Arc<Mutex<ScanState>>,
    done: &Arc<AtomicUsize>,
    total: usize,
) -> Vec<DiscoveredSource> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    let workers = CONFIRM_CONCURRENCY.min(candidates.len());
    let mut sources: Vec<DiscoveredSource> = Vec::new();

    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut found = Vec::new();
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(candidate) = candidates.get(index) else {
                            break;
                        };
                        let addr = SocketAddr::new(
                            IpAddr::V4(*candidate.addr.ip()),
                            candidate.addr.port(),
                        );
                        match discovery::confirm(addr) {
                            Ok(confirmed) => found.push(to_source(candidate, &confirmed)),
                            Err(error) => {
                                tracing::debug!(%addr, %error, "discovery: confirm failed");
                            }
                        }
                        let count = done.fetch_add(1, Ordering::Relaxed) + 1;
                        set_state(
                            state,
                            ScanState::Running {
                                phase: ScanPhase::Confirming { done: count, total },
                                found: count,
                            },
                        );
                    }
                    found
                })
            })
            .collect();
        for handle in handles {
            if let Ok(found) = handle.join() {
                sources.extend(found);
            }
        }
    });

    // Thread completion order isn't stable; sort so repeat scans of the same
    // rack present the same order.
    sources.sort_by(|a, b| a.addr.cmp(&b.addr).then_with(|| a.port.cmp(&b.port)));
    sources
}

fn to_source(candidate: &Candidate, confirmed: &ConfirmedDevice) -> DiscoveredSource {
    DiscoveredSource {
        // A swept device never announced, so it has no `cid` to key off.
        // Fall back to its address — less stable across a DHCP change, but
        // the alternative is no identity at all.
        device_key: candidate
            .device_key
            .clone()
            .unwrap_or_else(|| candidate.addr.ip().to_string()),
        name: confirmed.name.clone(),
        model: confirmed.model.clone(),
        firmware: confirmed.firmware.clone(),
        addr: *candidate.addr.ip(),
        port: candidate.addr.port(),
        channels: confirmed.channels,
        channel_names: confirmed.channel_names.clone(),
        kind: resolve_kind(candidate, confirmed),
        method: candidate.method,
    }
}

/// What kind of device this is, preferring the announcement and falling back
/// to the model the device reported for itself.
///
/// A swept device carries no `acn-fctn`, so without the model fallback every
/// sweep hit on :2202 was assumed to be a receiver — including an SBRC
/// charger, whose eight bays then appeared as bindable RF channels and could
/// claim the logical channels the real receivers should own. That is not
/// hypothetical on a rack where the announce multicast doesn't reach the
/// scanning machine (a blocked local-network permission, a switch not
/// forwarding the group): the sweep is exactly the path an operator turns to
/// in that case, so it is the path most likely to be misclassifying.
///
/// An unrecognized model keeps the receiver assumption rather than hiding
/// the device: the sweep exists to find gear we have no capture for, and a
/// family we can't name is far more likely to be a receiver than a charger.
fn resolve_kind(candidate: &Candidate, confirmed: &ConfirmedDevice) -> DiscoveredKind {
    if let Some(kind) = candidate.kind {
        return kind;
    }
    match discovery::classify_model(&confirmed.model) {
        Some(class) => kind_of(class),
        None => {
            tracing::debug!(
                model = %confirmed.model,
                addr = %candidate.addr,
                "discovery: swept device reports an unrecognized model; assuming receiver"
            );
            DiscoveredKind::Receiver
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, key: &str, channels: u16) -> DiscoveredSource {
        DiscoveredSource {
            device_key: key.to_string(),
            name: name.to_string(),
            model: "ULXD4Q".to_string(),
            firmware: "2.8.6.0".to_string(),
            addr: Ipv4Addr::new(10, 249, 2, 39),
            port: 2202,
            channels,
            channel_names: (1..=channels).map(|c| c.to_string()).collect(),
            kind: DiscoveredKind::Receiver,
            method: DiscoveryMethod::Announced,
        }
    }

    /// The identity rule from spec/04 §4.5.1: a source id survives an
    /// address change, so bindings in a saved show file don't orphan.
    #[test]
    fn source_id_is_hardware_derived_not_address_derived() {
        let mut device = source("Y005-ULXD1-4", "DDA1C0DD", 4);
        let before = device.source_id();
        device.addr = Ipv4Addr::new(192, 168, 7, 7);
        assert_eq!(device.source_id(), before, "id must not follow the address");
        assert_eq!(before, "shure-slp:DDA1C0DD");
    }

    #[test]
    fn to_source_config_carries_the_confirmed_channel_count() {
        let config = source("Y013-ULXD29-30", "DD46B4C3", 2).to_source_config();
        assert_eq!(config.source_id, "shure-slp:DD46B4C3");
        assert_eq!(config.label, "Y013-ULXD29-30");
        match config.kind {
            TelemetrySourceKind::ShureSlp {
                host,
                port,
                family,
                channels,
            } => {
                assert_eq!(host, "10.249.2.39");
                assert_eq!(port, 2202);
                assert_eq!(family, ShureSlpFamily::UlxQlx);
                assert_eq!(channels, 2);
            }
            other => panic!("expected a Shure SLP source, got {other:?}"),
        }
    }

    #[test]
    fn a_nameless_device_still_gets_a_usable_label() {
        let mut device = source("", "DDA1C0DD", 4);
        assert_eq!(device.label(), "ULXD4Q @ 10.249.2.39");
        device.name = "Y005".to_string();
        assert_eq!(device.label(), "Y005");
    }

    fn candidate(kind: Option<DiscoveredKind>, method: DiscoveryMethod) -> Candidate {
        Candidate {
            addr: SocketAddrV4::new(Ipv4Addr::new(10, 249, 2, 137), 2202),
            device_key: None,
            kind,
            method,
        }
    }

    fn confirmed(model: &str, channels: u16) -> ConfirmedDevice {
        ConfirmedDevice {
            model: model.to_string(),
            firmware: "1.1.6.0".to_string(),
            name: "SBRC 1".to_string(),
            channels,
            channel_names: vec![String::new(); usize::from(channels)],
        }
    }

    /// The regression this exists for: a swept charger has no announcement
    /// to classify it, and assuming "receiver" put its eight bays in the
    /// bindable list where they could claim real channels.
    #[test]
    fn a_swept_charger_is_not_mistaken_for_a_receiver() {
        let source = to_source(
            &candidate(None, DiscoveryMethod::Swept),
            &confirmed("SBRC", 8),
        );
        assert_eq!(source.kind, DiscoveredKind::Charger);
    }

    #[test]
    fn a_swept_receiver_is_still_a_receiver() {
        let source = to_source(
            &candidate(None, DiscoveryMethod::Swept),
            &confirmed("ULXD4Q", 4),
        );
        assert_eq!(source.kind, DiscoveredKind::Receiver);
    }

    /// The sweep's whole purpose is finding gear we have no capture for, so
    /// an unknown model must stay usable rather than being hidden.
    #[test]
    fn a_swept_device_with_an_uncaptured_model_stays_bindable() {
        let source = to_source(
            &candidate(None, DiscoveryMethod::Swept),
            &confirmed("AD4Q", 4),
        );
        assert_eq!(source.kind, DiscoveredKind::Receiver);
    }

    /// The announcement is the better signal and must win: `acn-fctn` is
    /// what the device says it *does*, and it's already been classified.
    #[test]
    fn an_announcement_outranks_the_model_fallback() {
        let source = to_source(
            &candidate(Some(DiscoveredKind::Charger), DiscoveryMethod::Announced),
            &confirmed("ULXD4Q", 4),
        );
        assert_eq!(source.kind, DiscoveredKind::Charger);
    }

    #[test]
    fn heard_nothing_distinguishes_silence_from_an_empty_network() {
        let silent = ScanReport::default();
        assert!(silent.heard_nothing(), "no datagrams at all");

        let noisy = ScanReport {
            datagrams_seen: 12,
            ..Default::default()
        };
        assert!(
            !noisy.heard_nothing(),
            "traffic but no receivers is a real, different answer"
        );
    }

    #[test]
    fn scan_options_default_to_passive_only() {
        let options = ScanOptions::new(Ipv4Addr::LOCALHOST);
        assert!(
            !options.sweep_subnet,
            "the sweep puts packets on the show network and must be opt-in"
        );
    }

    /// Cancelling before any work happens must not hang the caller.
    #[test]
    fn a_cancelled_scan_finishes_promptly() {
        let mut options = ScanOptions::new(Ipv4Addr::LOCALHOST);
        options.listen_window = Duration::from_secs(30);
        let handle = ScanHandle::start(options);
        handle.cancel();
        let started = std::time::Instant::now();
        drop(handle);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

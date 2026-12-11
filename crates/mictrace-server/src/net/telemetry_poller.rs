//! Telemetry polling — T3 task (spec/03-network-protocol.md §3.2, spec/04
//! §4.5, TODO M5.4): polls every configured
//! [`mictrace_telemetry::ReceiverSource`] on a fixed cadence, resolves each
//! sample against the live [`BindingTable`], and broadcasts the result as
//! `Event::Telemetry` to every connected client — the same spawn model
//! [`crate::net::NetworkServer::attach_session`] uses for
//! `net::broadcast::run`, just with its own cadence and its own source of
//! data.
//!
//! ## Threading
//! [`mictrace_telemetry::ReceiverSource::poll`] is a synchronous call that,
//! for the real Shure/Sennheiser sources, briefly locks an internal
//! `std::sync::Mutex` (`shure_slp`/`sennheiser_ssc`'s own doc comments:
//! "`poll()` only locks, snapshots, and converts — it never touches the
//! socket"). That lock is held only briefly, but calling it directly on this
//! task's own tokio worker thread would still be a blocking call inside
//! async code — tokio's own docs are explicit that even a short blocking
//! call on a worker thread can stall every other task scheduled on it, the
//! same "no blocking on a shared thread" rule this codebase's audio
//! callback follows for a harder real-time reason (`AGENTS.md`'s "the audio
//! callback is sacred"). This module picks the safer of the two options the
//! M5.4 design brief allows for exactly that reason: every poll tick runs
//! via [`tokio::task::spawn_blocking`], moving the lock onto tokio's
//! dedicated blocking thread pool rather than this task's own async worker,
//! instead of a permanently-owning std thread + `watch`/mpsc handoff (the
//! other allowed option) — `spawn_blocking` needs no extra long-lived
//! thread or its own shutdown handshake, and at a 500 ms cadence the
//! per-tick handoff cost is irrelevant.
//!
//! Config changes (`Command::UpsertTelemetrySource`/`RemoveTelemetrySource`/
//! `SetReceiverBinding`'s source-set-affecting siblings) arrive over a
//! [`tokio::sync::watch`] channel from wherever a command was actually
//! applied (`mictrace-desktop`'s `dispatch_command`, outside this crate —
//! see [`TelemetryPollerHandle::set_sources`]). On receipt, this task drops
//! the whole source set and rebuilds it from the new config — any in-flight
//! probe state (e.g. a Shure/Sennheiser connection mid-handshake) is lost
//! and reconnects from scratch, which is fine at this module's 500 ms poll
//! cadence.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mictrace_core::telemetry_cfg::{BindingTable, TelemetrySourceConfig, TelemetrySourceKind};
use mictrace_proto::{Event, TelemetryUpdate};
use mictrace_telemetry::mock::{MockSource, RealClock};
use mictrace_telemetry::sennheiser_ssc::{SennheiserSscSource, SscConfig};
use mictrace_telemetry::shure_slp::{ShureSlpSource, SlpConfig};
use mictrace_telemetry::{ReceiverSource, TelemetrySample};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::net::registry::ClientRegistry;

/// spec/04 §4.5: "1-4 Hz" telemetry polling — this module runs at the slow
/// end of that range. Note this is the *consumer* cadence: it snapshots
/// whatever state a source already holds. Since X.18 `SlpConfig`'s own
/// socket-level RF poll runs slower still (1000 ms), so an RF value can be
/// repeated across two consecutive ticks here.
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The live binding table, shared with whatever else resolves/edits it
/// (`Command::SetReceiverBinding`'s eventual apply site) — same
/// `Arc<Mutex<...>>`-shared-handle shape `engine_thread::SharedPatch` uses
/// for the analogous live-editable patch table.
pub type SharedBindingTable = Arc<StdMutex<BindingTable>>;

/// Latest-wins snapshot of the most recent poll tick's resolved
/// [`TelemetryUpdate`]s (same `Arc<Mutex<Vec<_>>>` shape as
/// `engine_thread::LatestMeters`) — what the server-mode desktop UI
/// snapshots for its own rendering (cards, timeline RF lanes, the binding
/// UI's live probe) without needing a live network connection to itself.
#[derive(Clone, Default)]
pub struct LatestTelemetry(Arc<StdMutex<Vec<TelemetryUpdate>>>);

impl LatestTelemetry {
    fn publish(&self, updates: &[TelemetryUpdate]) {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        slot.clear();
        slot.extend_from_slice(updates);
    }

    /// Snapshot for the UI's `ViewModel` layer: never blocks on core locks
    /// held across painting, same convention as `engine_thread::
    /// LatestMeters::snapshot`.
    pub fn snapshot(&self) -> Vec<TelemetryUpdate> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Handle for pushing a new source-config list into a running poller task
/// (this module's own doc comment covers the handoff/rebuild contract).
#[derive(Clone)]
pub struct TelemetryPollerHandle {
    config_tx: watch::Sender<Vec<TelemetrySourceConfig>>,
    /// `stop` flips this; the task exits at its next `select!` wake.
    stop_tx: watch::Sender<bool>,
}

impl TelemetryPollerHandle {
    /// Replaces the poller's whole source set. Best-effort: if the poller
    /// task has already exited (e.g. the session is shutting down), this is
    /// a silent no-op rather than an error — there's nothing left to notify.
    pub fn set_sources(&self, sources: Vec<TelemetrySourceConfig>) {
        let _ = self.config_tx.send(sources);
    }

    /// Asks the poller task to exit (TODO M4.19: receiver polling is
    /// session-scoped, so it must end at audio stop even though the server —
    /// and its runtime — outlives the session). Non-blocking; the task
    /// finishes any in-flight poll tick first, then returns and drops its
    /// sources. Idempotent, and a no-op if the task already exited. Callers
    /// stop the poller *before* detaching the audio session, so no
    /// `Event::Telemetry` is produced for a stopped session.
    pub fn stop(&self) {
        self.stop_tx.send_replace(true);
    }

    /// Whether the poller task has exited (it drops its end of the config
    /// channel on the way out). Mainly for tests.
    pub fn is_stopped(&self) -> bool {
        self.config_tx.is_closed()
    }
}

/// One real [`Box<dyn ReceiverSource>`] built from `config` (spec/04 §4.5's
/// mapping): `MockDemo` -> [`MockSource::demo`], `ShureSlp`/`SennheiserSsc`
/// -> their real network sources. Network sources spawn their own
/// background connection thread inside `::new` and return immediately
/// (never blocking this call) — see `ShureSlpSource`/`SennheiserSscSource`'s
/// own doc comments.
///
/// ## The configured `source_id` is imposed on every kind
///
/// Each source type can mint an id for itself from its host/port, and each
/// one used to. That silently broke every binding made against a
/// *discovered* source: `DiscoveredSource::source_id` is hardware-derived
/// (`shure-slp:DDA1C0DD`) precisely so a DHCP lease change can't orphan a
/// show file's bindings (spec/04 §4.5.1), but the source it built stamped
/// samples `shure-slp:10.249.2.39:2202`. [`resolve_sample`] then looked the
/// sample's id up in the binding table, matched nothing, and published
/// `channel: None` — a healthy, connected, actively-polling receiver whose
/// telemetry reached no card. Manually-added sources were unaffected only
/// because the desktop form derives its id from host/port too, so the two
/// agreed by coincidence rather than by construction.
///
/// So the config's id wins here for all three kinds, including the mock —
/// "these two happen to agree today" is exactly the reasoning that failed.
fn build_source(config: &TelemetrySourceConfig) -> Box<dyn ReceiverSource> {
    match &config.kind {
        TelemetrySourceKind::MockDemo { channels } => Box::new(
            MockSource::demo(*channels, RealClock::new()).with_source_id(config.source_id.clone()),
        ),
        TelemetrySourceKind::ShureSlp {
            host,
            port,
            family,
            channels,
        } => Box::new(ShureSlpSource::new(slp_config_for(
            &config.source_id,
            host,
            *port,
            *family,
            *channels,
        ))),
        TelemetrySourceKind::SennheiserSsc {
            host,
            port,
            family,
            channels,
        } => Box::new(SennheiserSscSource::new(ssc_config_for(
            &config.source_id,
            host,
            *port,
            *family,
            *channels,
        ))),
    }
}

/// The [`SlpConfig`] `build_source`'s Shure arm hands to
/// [`ShureSlpSource::new`].
///
/// Pure, and separate from `build_source`, so the `source_id` passthrough is
/// asserted without constructing a source — `ShureSlpSource::new` spawns a
/// real connection thread, which is why this module's tests don't build one
/// (see the note in the test module).
fn slp_config_for(
    source_id: &str,
    host: &str,
    port: u16,
    family: mictrace_core::telemetry_cfg::ShureSlpFamily,
    channels: u16,
) -> SlpConfig {
    use mictrace_core::telemetry_cfg::ShureSlpFamily as CoreFamily;
    use mictrace_telemetry::shure_slp::SlpFamily;
    let family = match family {
        CoreFamily::UlxQlx => SlpFamily::UlxQlx,
        CoreFamily::Ad => SlpFamily::Ad,
        CoreFamily::Slx => SlpFamily::Slx,
    };
    SlpConfig::new(host, family, channels)
        .with_port(port)
        .with_source_id(source_id)
}

/// The [`SscConfig`] `build_source`'s Sennheiser arm hands to
/// [`SennheiserSscSource::new`]. Same pure-for-testability split as
/// [`slp_config_for`].
fn ssc_config_for(
    source_id: &str,
    host: &str,
    port: u16,
    family: mictrace_core::telemetry_cfg::SennheiserSscFamily,
    channels: u16,
) -> SscConfig {
    use mictrace_core::telemetry_cfg::SennheiserSscFamily as CoreFamily;
    use mictrace_telemetry::sennheiser_ssc::SscFamily;
    let family = match family {
        CoreFamily::EwDx => SscFamily::EwDx,
        CoreFamily::Digital6000 => SscFamily::Digital6000,
    };
    SscConfig::new(host, family, channels)
        .with_port(port)
        .with_source_id(source_id)
}

fn build_sources(configs: &[TelemetrySourceConfig]) -> Vec<Box<dyn ReceiverSource>> {
    configs.iter().map(build_source).collect()
}

/// Resolves one [`TelemetrySample`] against `bindings`, producing the wire
/// [`TelemetryUpdate`] the binding UI's live probe and the card/timeline RF
/// lanes consume — `channel: None` for a still-unbound receiver channel
/// (spec/04 §4.5, [`TelemetryUpdate::channel`]'s own doc comment).
fn resolve_sample(sample: &TelemetrySample, bindings: &BindingTable) -> TelemetryUpdate {
    let channel = bindings.channel_for(
        sample.receiver.source_id.as_str(),
        sample.receiver.rx_channel,
    );
    TelemetryUpdate::new(
        sample.receiver.source_id.to_string(),
        sample.receiver.rx_channel,
        channel,
        sample.battery,
        sample.rf_a_dbm,
        sample.rf_b_dbm,
        sample.quality,
        sample.carrier,
    )
    .with_antennas(
        sample
            .antennas
            .map(|a| mictrace_proto::Antennas { a: a.a, b: a.b }),
    )
    .with_interference(sample.interference)
}

/// Spawns the T3 telemetry-polling task on `runtime` (this module's own doc
/// comment) and returns a handle for pushing config changes (and stopping the
/// task, [`TelemetryPollerHandle::stop`]) plus the
/// [`LatestTelemetry`] holder. `bindings` is the same shared, lock-briefly
/// handle other command handling resolves channel bindings through
/// (`SharedBindingTable`'s own doc comment); `registry` is broadcast to
/// exactly like `net::broadcast::run`'s datagram sends
/// (`ClientRegistry::broadcast_event`'s "a slow client only hurts itself"
/// convention).
pub fn spawn(
    runtime: &tokio::runtime::Runtime,
    initial_sources: Vec<TelemetrySourceConfig>,
    bindings: SharedBindingTable,
    registry: ClientRegistry,
) -> (TelemetryPollerHandle, LatestTelemetry) {
    let (config_tx, mut config_rx) = watch::channel(initial_sources.clone());
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let latest = LatestTelemetry::default();
    let latest_for_task = latest.clone();

    runtime.spawn(async move {
        let sources: Arc<StdMutex<Vec<Box<dyn ReceiverSource>>>> =
            Arc::new(StdMutex::new(build_sources(&initial_sources)));

        let mut poll_tick = tokio::time::interval(POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

        // Tracks whether the previous tick's broadcast carried any updates,
        // so the transition to "nothing" is broadcast exactly once (clearing
        // every client's last readings) without spamming empty events at
        // 2 Hz while idle.
        let mut last_tick_had_updates = false;

        loop {
            tokio::select! {
                Ok(()) = stop_rx.changed() => {
                    tracing::debug!("telemetry poller: stopped");
                    break;
                }
                _ = poll_tick.tick() => {
                    let sources_for_blocking = sources.clone();
                    let samples = match tokio::task::spawn_blocking(move || {
                        let mut guard = sources_for_blocking
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        guard
                            .iter_mut()
                            .flat_map(|source| source.poll())
                            .collect::<Vec<TelemetrySample>>()
                    })
                    .await
                    {
                        Ok(samples) => samples,
                        Err(error) => {
                            // A panic inside a source's poll() would recur
                            // every tick -- surface it loudly instead of
                            // silently freezing all telemetry.
                            tracing::error!(
                                %error,
                                "telemetry poller: poll tick panicked/aborted; skipping tick"
                            );
                            continue;
                        }
                    };

                    let updates: Vec<TelemetryUpdate> = {
                        let table = bindings.lock().unwrap_or_else(|p| p.into_inner());
                        samples.iter().map(|s| resolve_sample(s, &table)).collect()
                    };
                    // Publish even when empty: a removed source or a
                    // receiver gone offline must CLEAR the last readings,
                    // not leave them frozen on cards/lanes looking live.
                    latest_for_task.publish(&updates);
                    let has_updates = !updates.is_empty();
                    if !registry.is_empty() && (has_updates || last_tick_had_updates) {
                        registry.broadcast_event(Event::Telemetry(updates));
                    }
                    last_tick_had_updates = has_updates;
                }
                Ok(()) = config_rx.changed() => {
                    let new_config = config_rx.borrow_and_update().clone();
                    let rebuilt = build_sources(&new_config);
                    let count = rebuilt.len();
                    let old = {
                        let mut guard = sources.lock().unwrap_or_else(|p| p.into_inner());
                        std::mem::replace(&mut *guard, rebuilt)
                    };
                    // Dropping a network source joins its connection thread,
                    // which can sit in a no-timeout TCP connect (or a
                    // reconnect backoff sleep) for tens of seconds. Never
                    // block this async worker on that -- and never hold the
                    // sources lock across it, or poll ticks would wedge too.
                    tokio::task::spawn_blocking(move || drop(old));
                    tracing::info!(count, "telemetry poller: source set rebuilt from new config");
                }
            }
        }

        // Stopped (`TelemetryPollerHandle::stop`). Same reasoning as the
        // rebuild arm: dropping network sources can block for a long time,
        // so hand them to the blocking pool instead of this async worker.
        let old = std::mem::take(&mut *sources.lock().unwrap_or_else(|p| p.into_inner()));
        tokio::task::spawn_blocking(move || drop(old));
    });

    (TelemetryPollerHandle { config_tx, stop_tx }, latest)
}

/// The dedicated runtime owned by a poller from [`spawn_standalone`] —
/// keep it alive as long as the session; letting it drop stops the poll
/// task.
pub struct StandalonePollerRuntime {
    runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for StandalonePollerRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // `shutdown_background`, not a plain drop: dropping a runtime
            // blocks the calling thread until its blocking pool drains, and
            // this poller parks source drops there precisely because they
            // can sit in a no-timeout TCP connect join for tens of seconds
            // (`spawn`'s own "never block this async worker" comment). A
            // session ending on the UI thread must never inherit that wait.
            runtime.shutdown_background();
        }
    }
}

/// [`spawn`] for a session with no [`crate::net::NetworkServer`] to ride —
/// QUIC bind failed, `--no-network`, or no server identity. Receiver
/// telemetry is the server talking to *receivers* over its own TCP/UDP
/// (spec/04 §4.5); whether remote clients can connect has nothing to do
/// with it, so losing the poller with the QUIC server was a bug, not a
/// dependency.
///
/// The poller runs on its own single-worker runtime (returned — dropping
/// it stops the task) against an empty [`ClientRegistry`]: broadcasts are
/// already guarded by `registry.is_empty()`, and with no server no client
/// can ever register, so the only consumer left is [`LatestTelemetry`] —
/// exactly what the local desktop UI reads.
pub fn spawn_standalone(
    initial_sources: Vec<TelemetrySourceConfig>,
    bindings: SharedBindingTable,
) -> std::io::Result<(
    TelemetryPollerHandle,
    LatestTelemetry,
    StandalonePollerRuntime,
)> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("mictrace-telemetry")
        .enable_all()
        .build()?;
    let (handle, latest) = spawn(
        &runtime,
        initial_sources,
        bindings,
        ClientRegistry::default(),
    );
    Ok((
        handle,
        latest,
        StandalonePollerRuntime {
            runtime: Some(runtime),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_telemetry::ReceiverRef;

    fn sample(source_id: &str, rx_channel: u16) -> TelemetrySample {
        TelemetrySample {
            receiver: ReceiverRef {
                source_id: source_id.into(),
                rx_channel,
            },
            battery: Some(80),
            rf_a_dbm: Some(-45),
            rf_b_dbm: Some(-48),
            quality: Some(5),
            antennas: Some(mictrace_telemetry::Antennas::new(true, false)),
            carrier: true,
            interference: Some(false),
        }
    }

    #[test]
    fn resolve_sample_reports_the_bound_channel() {
        let mut bindings = BindingTable::new();
        bindings.set(4, "mock:demo", 0);
        let update = resolve_sample(&sample("mock:demo", 0), &bindings);
        assert_eq!(update.channel, Some(4));
        assert_eq!(update.source_id, "mock:demo");
        assert_eq!(update.rx_channel, 0);
        assert_eq!(update.battery, Some(80));
        assert_eq!(update.rf_a_dbm, Some(-45));
        assert_eq!(update.rf_b_dbm, Some(-48));
        assert_eq!(update.quality, Some(5));
        assert!(update.carrier);
        assert_eq!(update.interference, Some(false));
    }

    #[test]
    fn resolve_sample_reports_none_for_an_unbound_receiver_channel() {
        let bindings = BindingTable::new();
        let update = resolve_sample(&sample("mock:demo", 3), &bindings);
        assert_eq!(update.channel, None);
        // Still reports every telemetry field regardless of binding state
        // -- the live probe needs to show an unbound receiver's readings
        // too (this module's own doc comment).
        assert_eq!(update.battery, Some(80));
    }

    #[test]
    fn resolve_sample_only_matches_the_exact_source_and_rx_channel() {
        let mut bindings = BindingTable::new();
        bindings.set(1, "mock:demo", 0);
        // Same source, different rx_channel -- not the bound one.
        assert_eq!(
            resolve_sample(&sample("mock:demo", 1), &bindings).channel,
            None
        );
        // Same rx_channel, different source -- not the bound one either.
        assert_eq!(
            resolve_sample(&sample("shure-slp:x:2202", 0), &bindings).channel,
            None
        );
    }

    #[test]
    fn build_source_mock_demo_produces_a_source_with_the_configured_channel_count() {
        let config = TelemetrySourceConfig {
            source_id: "mock:demo".into(),
            label: "Demo receiver".into(),
            kind: TelemetrySourceKind::MockDemo { channels: 6 },
        };
        let source = build_source(&config);
        assert_eq!(source.describe().channels, 6);
        assert_eq!(source.describe().id.as_str(), "mock:demo");
    }

    #[test]
    fn build_sources_maps_one_source_per_config_entry() {
        let configs = vec![
            TelemetrySourceConfig {
                source_id: "mock:demo".into(),
                label: "Demo receiver".into(),
                kind: TelemetrySourceKind::MockDemo { channels: 2 },
            },
            TelemetrySourceConfig {
                source_id: "mock:demo2".into(),
                label: "Demo receiver 2".into(),
                kind: TelemetrySourceKind::MockDemo { channels: 3 },
            },
        ];
        let sources = build_sources(&configs);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].describe().channels, 2);
        assert_eq!(sources[1].describe().channels, 3);
    }

    /// The regression this module's `build_source` doc comment describes: a
    /// discovered receiver's `source_id` is hardware-derived, so the source
    /// must stamp *that* on its samples rather than deriving one from
    /// host/port. When it didn't, `resolve_sample` matched nothing and every
    /// scan-created source published `channel: None` from a healthy
    /// receiver. Uses the real discovery-minted id shape (`shure-slp:` +
    /// `DiscoveredSource::device_key`), not a host/port one, so the two
    /// can't silently agree the way they did for manually-added sources.
    #[test]
    fn a_shure_source_carries_the_configured_id_not_one_derived_from_its_address() {
        use mictrace_core::telemetry_cfg::ShureSlpFamily;
        let slp = slp_config_for(
            "shure-slp:DDA1C0DD",
            "10.249.2.39",
            2202,
            ShureSlpFamily::UlxQlx,
            4,
        );
        assert_eq!(
            slp.source_id.as_ref().map(|id| id.as_str()),
            Some("shure-slp:DDA1C0DD"),
            "the hardware-derived id must survive into the source"
        );
        assert_ne!(
            slp.source_id.as_ref().map(|id| id.as_str()),
            Some("shure-slp:10.249.2.39:2202"),
            "deriving from host/port is the bug this guards"
        );
        // The connection details still come from the config.
        assert_eq!(slp.host, "10.249.2.39");
        assert_eq!(slp.port, 2202);
        assert_eq!(slp.channels, 4);
    }

    #[test]
    fn a_sennheiser_source_carries_the_configured_id_too() {
        use mictrace_core::telemetry_cfg::SennheiserSscFamily;
        let ssc = ssc_config_for(
            "sennheiser-ssc:AABBCCDD",
            "10.0.0.9",
            45,
            SennheiserSscFamily::EwDx,
            2,
        );
        assert_eq!(
            ssc.source_id.as_ref().map(|id| id.as_str()),
            Some("sennheiser-ssc:AABBCCDD")
        );
        assert_eq!(ssc.host, "10.0.0.9");
        assert_eq!(ssc.channels, 2);
    }

    /// The mock arm gets the same treatment, so the invariant is "every
    /// source stamps its configured id" rather than "two of three do".
    #[test]
    fn a_mock_source_carries_the_configured_id_even_when_it_is_not_the_default() {
        let config = TelemetrySourceConfig {
            source_id: "mock:rehearsal".into(),
            label: "Demo receiver".into(),
            kind: TelemetrySourceKind::MockDemo { channels: 2 },
        };
        let mut source = build_source(&config);
        assert_eq!(source.describe().id.as_str(), "mock:rehearsal");
        assert!(
            source
                .poll()
                .iter()
                .all(|s| s.receiver.source_id.as_str() == "mock:rehearsal"),
            "describe() and the samples must agree, or bindings resolve against the wrong one"
        );
    }

    /// End-to-end at the layer that actually broke: a binding written
    /// against a discovery-minted id resolves the sample a source built from
    /// that same config produces.
    #[test]
    fn a_binding_made_against_a_discovered_source_id_resolves_its_samples() {
        let config = TelemetrySourceConfig {
            source_id: "mock:DDA1C0DD".into(),
            label: "Y005-ULXD1-4".into(),
            kind: TelemetrySourceKind::MockDemo { channels: 4 },
        };
        let mut bindings = BindingTable::new();
        bindings.set(7, config.source_id.clone(), 0);

        let mut source = build_source(&config);
        let samples = source.poll();
        let resolved: Vec<_> = samples
            .iter()
            .map(|s| resolve_sample(s, &bindings))
            .collect();

        assert_eq!(
            resolved.iter().filter(|u| u.channel == Some(7)).count(),
            1,
            "the bound receiver channel must resolve to its logical channel"
        );
    }

    // `ShureSlp`/`SennheiserSsc` are deliberately not constructed in tests:
    // `ShureSlpSource::new`/`SennheiserSscSource::new` spawn a real
    // background connection thread each (this module's own doc comment on
    // `build_source`) that would try (and harmlessly fail) to reach a real
    // network host during `cargo test` -- the mapping from
    // `TelemetrySourceKind`/`ShureSlpFamily`/`SennheiserSscFamily` to their
    // `mictrace_telemetry` counterparts is exercised via the `MockDemo` arm
    // above and via `mictrace_core::wire`'s own `shure_slp_family_to_proto`/
    // `sennheiser_ssc_family_to_proto` round-trip tests instead, matching
    // this crate's existing style for untestable-without-hardware I/O
    // shells (`shure_slp`/`sennheiser_ssc`'s own "pure protocol logic only"
    // test-module doc comments).

    // --- TODO M5.6 gate test: mictrace_telemetry::mock end-to-end fusion ---
    //
    // spec/08 §8.3: "Testable end-to-end with the mock telemetry source:
    // script an RF dip against a fixture dropout and assert the
    // classification." `mictrace_core::alerts`'s own unit tests cover the
    // fusion rule against hand-built `TelemetryReading`s (preferred there, a
    // pure core test); these two exercise the actual scripted
    // `mictrace_telemetry::mock` machinery end-to-end instead, which is why
    // they live here rather than in `mictrace-core`: `mictrace-core` must
    // never depend on `mictrace-telemetry` (`AGENTS.md`'s dependency
    // direction -- `telemetry ← server`, not `core`), and `mictrace-server`
    // (this crate) is the first one up the graph that legitimately depends
    // on both, via this very module's own `resolve_sample`.
    use mictrace_core::alerts::{
        AlertConfig, AlertEngine, AlertKind, ChannelReading, LikelyCause, TelemetryReading,
    };
    use mictrace_telemetry::mock::{ChannelScript, Effect, MockSource, ScriptEvent, TestClock};
    use mictrace_telemetry::SourceId;
    use std::time::Duration;

    /// Polls `source` at `elapsed`, resolves the one scripted channel's
    /// sample against `bindings`, and converts it into the
    /// `mictrace_core::alerts::TelemetryReading` shape `app.rs`'s
    /// `telemetry_reading_for_channel` feeds `AlertEngine::evaluate` from in
    /// the real app.
    fn telemetry_reading_at(
        source: &mut MockSource,
        bindings: &BindingTable,
        elapsed: Duration,
        clock: &TestClock,
    ) -> TelemetryReading {
        clock.set(elapsed);
        let sample = source
            .poll()
            .into_iter()
            .next()
            .expect("one scripted channel");
        let update = resolve_sample(&sample, bindings);
        TelemetryReading {
            battery: update.battery,
            rf_a_dbm: update.rf_a_dbm,
            rf_b_dbm: update.rf_b_dbm,
            carrier: update.carrier,
            quality: update.quality,
            interference: update.interference,
        }
    }

    /// A single-channel `AlertEngine` scenario, `at` seconds into the show
    /// (48 kHz), with an FD score that crosses the default 60 threshold —
    /// standing in for "a fixture dropout" (spec's own phrase): the FD event
    /// itself is driven directly, same as the real app's `evaluate_alerts`
    /// (the Tier-1 detector producing the score is out of scope for this
    /// fusion test, which is only about what happens once an FD event and a
    /// telemetry reading meet).
    fn fd_event_likely_cause(telemetry: TelemetryReading, at_secs: u64) -> LikelyCause {
        const SAMPLE_RATE: u32 = 48_000;
        let mut engine = AlertEngine::new(SAMPLE_RATE, AlertConfig::default());
        let reading = ChannelReading {
            channel: 0,
            group: None,
            at: at_secs * u64::from(SAMPLE_RATE),
            dt_s: 0.1,
            meter: None,
            fd_score: Some(75.0),
            telemetry: Some(telemetry),
        };
        // A dipped-enough RF reading can also cross `LowRf`'s own threshold
        // in the same tick (expected, unrelated to fusion) -- find the `Fd`
        // event specifically rather than assuming it's the only one fired.
        let fired = engine.evaluate(&reading);
        fired
            .iter()
            .find(|e| e.kind == AlertKind::Fd)
            .expect("Fd alert must fire")
            .likely_cause
    }

    #[test]
    fn fusion_end_to_end_scripted_mock_rf_dip_classifies_rflink() {
        let clock = TestClock::new();
        let script = ChannelScript::healthy(0).with_event(ScriptEvent {
            start: Duration::from_secs(5),
            duration: Duration::from_secs(2),
            effect: Effect::RfDip { delta_db: 50 },
        });
        let mut source = MockSource::new(
            SourceId::new("mock:fusion"),
            "fusion test",
            vec![script],
            clock.clone(),
        );
        let mut bindings = BindingTable::new();
        bindings.set(0, "mock:fusion", 0);

        // t=6s is squarely inside the scripted dip's 5s..7s window -- a
        // coincident dip and dropout.
        let telemetry =
            telemetry_reading_at(&mut source, &bindings, Duration::from_secs(6), &clock);
        assert_eq!(fd_event_likely_cause(telemetry, 6), LikelyCause::RfLink);
    }

    #[test]
    fn scripted_mock_interference_raises_an_interference_alert() {
        let clock = TestClock::new();
        let script = ChannelScript::healthy(0).with_event(ScriptEvent {
            start: Duration::from_secs(5),
            duration: Duration::from_secs(2),
            effect: Effect::Interference,
        });
        let mut source = MockSource::new(
            SourceId::new("mock:interference"),
            "interference test",
            vec![script],
            clock.clone(),
        );
        let mut bindings = BindingTable::new();
        bindings.set(0, "mock:interference", 0);

        let telemetry =
            telemetry_reading_at(&mut source, &bindings, Duration::from_secs(6), &clock);
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&ChannelReading {
            channel: 0,
            group: None,
            at: 6 * 48_000,
            dt_s: 0.5,
            meter: None,
            fd_score: None,
            telemetry: Some(telemetry),
        });
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Interference);
    }

    #[test]
    fn fusion_end_to_end_scripted_mock_healthy_rf_classifies_hardware() {
        let clock = TestClock::new();
        let script = ChannelScript::healthy(0); // no scripted events -- RF solid throughout.
        let mut source = MockSource::new(
            SourceId::new("mock:fusion"),
            "fusion test",
            vec![script],
            clock.clone(),
        );
        let mut bindings = BindingTable::new();
        bindings.set(0, "mock:fusion", 0);

        // "fixture dropout": an FD event fires with the same healthy
        // telemetry throughout -- no RF correlation, so it's a hardware
        // fault.
        let telemetry =
            telemetry_reading_at(&mut source, &bindings, Duration::from_secs(6), &clock);
        assert_eq!(fd_event_likely_cause(telemetry, 6), LikelyCause::Hardware);
    }

    /// The bug this guards against: the poller only existed inside
    /// `NetworkServer::spawn`'s `Ok` arm, so a failed QUIC bind (or
    /// `--no-network`) silently killed receiver telemetry — which never
    /// depended on client networking at all.
    #[test]
    fn spawn_standalone_polls_without_any_network_server() {
        let bindings: SharedBindingTable = Arc::new(StdMutex::new(BindingTable::new()));
        let config = TelemetrySourceConfig {
            source_id: "mock:demo".into(),
            label: "Demo receiver".into(),
            kind: TelemetrySourceKind::MockDemo { channels: 2 },
        };
        let (_handle, latest, _runtime) =
            spawn_standalone(vec![config], bindings).expect("standalone runtime builds");

        // First tick lands within one POLL_INTERVAL; give it a generous
        // multiple before declaring the poller dead.
        let deadline = std::time::Instant::now() + POLL_INTERVAL * 10;
        loop {
            let snapshot = latest.snapshot();
            if !snapshot.is_empty() {
                assert_eq!(snapshot[0].source_id, "mock:demo");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "standalone poller never published a tick"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn stop_ends_the_poller_task_and_is_idempotent() {
        let bindings: SharedBindingTable = Arc::new(StdMutex::new(BindingTable::new()));
        let config = TelemetrySourceConfig {
            source_id: "mock:demo".into(),
            label: "Demo receiver".into(),
            kind: TelemetrySourceKind::MockDemo { channels: 2 },
        };
        let (handle, _latest, _runtime) =
            spawn_standalone(vec![config], bindings).expect("standalone runtime builds");
        assert!(!handle.is_stopped(), "running until stop() is called");

        handle.stop();
        handle.stop();
        let deadline = std::time::Instant::now() + POLL_INTERVAL * 10;
        while !handle.is_stopped() {
            assert!(
                std::time::Instant::now() < deadline,
                "poller task never exited after stop()"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

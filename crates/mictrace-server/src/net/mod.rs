//! QUIC server (spec/03-network-protocol.md): control streams + unreliable
//! datagrams, one UDP port (default [`DEFAULT_PORT`]), TLS 1.3 self-signed +
//! TOFU. Runs entirely on its own dedicated tokio runtime — spec/01-
//! architecture.md's [T3] ("tokio runtime: QUIC server, telemetry pollers,
//! alert engine, mDNS announce"); the audio callback ([RT]) and engine tick
//! ([T1]) threads never touch anything in this module, directly or
//! indirectly.
//!
//! ## Layout
//! - [`identity`] — the persisted self-signed TLS identity
//!   ([`ServerIdentity`]) and its SPKI fingerprint.
//! - [`tls_identity`] — the load/generate/persist mechanism
//!   `identity::ServerIdentity` and `client::ClientIdentity` both wrap
//!   (crate-private; not part of this module's public surface).
//! - [`peer_cert`] — parses an arbitrary DER certificate (a connecting
//!   peer's, not this process's own) into its SHA-256 SPKI fingerprint.
//! - [`pairing`] — the durable paired-clients store
//!   ([`pairing::PairedClientsStore`]) and the ephemeral pending-pairing
//!   table ([`pairing::PendingPairings`]) — spec/03 §3.1/§3.6, TODO M4.3.
//! - [`client`] / [`tofu`] — client-side connection helper and TOFU
//!   server-pinning store (TODO M4.3); low-level building blocks
//!   `client_session` (and this crate's own loopback tests) build on.
//! - [`client_session`] — [`client_session::ClientSession`] (TODO M4.4):
//!   the client-side connect→pair→`Welcome` state machine
//!   `mictrace-desktop`'s Connect window drives.
//! - [`mdns`] — [`mdns::MdnsAnnounce`] (TODO M4.4): server-side
//!   `_mictrace._udp.local.` mDNS announce, plus the TXT-record build/parse
//!   helpers the Connect window's browse UI shares.
//! - [`registry`] — connected-client bookkeeping ([`ClientRegistry`]),
//!   readable from outside the runtime, plus the datagram send path.
//! - [`connection`] — per-connection task: handshake, pairing gate,
//!   `Ping`/`Pong`, command dispatch stub.
//! - [`session`] — the attachable audio session (TODO M4.19): the server
//!   outlives audio sessions, and `attach_session`/`detach_session` swap the
//!   session-bound state (clock, taps, encoders, broadcast task) in and out
//!   while clients stay connected.
//! - [`permissions`] — the pure `Command` -> required-`DeniedPermission`
//!   mapping + allow/deny decision (spec/03 §3.6, TODO M4.9) — the
//!   enforcement *decision*; the enforcement *point* is
//!   `mictrace-desktop`'s `dispatch_command` chokepoint, outside this
//!   crate.
//! - [`telemetry_poller`] — [`telemetry_poller::spawn`] (TODO M5.4): the T3
//!   task that polls every configured `mictrace_telemetry::ReceiverSource`,
//!   resolves samples against the live receiver-binding table, and
//!   broadcasts `Event::Telemetry`.
//! - [`telemetry_commands`] — pure apply logic (TODO M5.4) for
//!   `Command::SetReceiverBinding`/`UpsertTelemetrySource`/
//!   `RemoveTelemetrySource`, the *apply* step of `dispatch_command`'s
//!   validate -> apply -> broadcast pipeline for these three commands —
//!   same "pure, reusable, unit-testable" shape [`permissions`]'s own doc
//!   comment establishes for the *validate* step.
//!
//! ## M4.4 scope
//! - The server registers an mDNS announce (spec/03 §3.1) when
//!   [`NetworkServer::spawn`] runs, re-registers it when the audio session
//!   attaches/detaches (TODO M4.19) and unregisters it in
//!   [`NetworkServer::shutdown`] — see `mdns`'s module doc comment. A
//!   registration failure is logged and surfaced via
//!   [`NetworkServer::mdns_status`], never fatal to the session (same
//!   convention as a QUIC bind failure, TODO M4.2).
//! - [`client_session::ClientSession`] proves the client side of the
//!   handshake/pairing dance end to end and gives an operator a real
//!   "Connect" flow, but everything past `Welcome` is still just logged —
//!   state-sync/meters/audio consumption is M4.5/M4.8's job.
//!
//! ## M4.3 scope
//! - Pairing gates every connection between the `proto_ver` check and
//!   `Welcome`: an unrecognized client TLS-certificate fingerprint is
//!   prompted with a six-digit code (`Event::PairRequired` /
//!   `Command::Pair`) instead of being let straight through — see
//!   `connection::handle_connection`'s doc comment and `pairing`'s module
//!   doc comment for the full flow.
//! - Permissions (`listen`/`mark`/`edit`, spec/03 §3.6) are stored and
//!   editable (Settings→Network) and, since TODO M4.9, enforced: the pure
//!   decision (`permissions::required_permission`/`permissions::check`)
//!   lives here, but the enforcement *point* is `mictrace-desktop`'s
//!   `dispatch_command` chokepoint (outside this crate) — this crate's own
//!   `Command` handling still just decodes, logs, and hands every non-`Ping`
//!   command to the inbox for that chokepoint to both permission-check and
//!   apply.
//! - Revocation takes effect at a revoked client's *next* connect attempt;
//!   an already-open connection is also proactively closed when the
//!   revoke happens while a session is running
//!   (`registry::ClientRegistry::close_by_fingerprint`) but is not,
//!   itself, guaranteed atomic with the store edit (a connection that
//!   finishes its own handshake in the same instant could theoretically
//!   slip through) — acceptable v1 behavior for a LAN tool with at most 4
//!   clients, doc-noted rather than engineered around.
//! - Every other [`mictrace_proto::Command`] still just decodes and logs
//!   (M4.5/M4.9's job to dispatch), matching M4.2's original scope cut.
//! - `Welcome`'s `sample_rate`/`clock` and `Pong`'s `server_clock` come from
//!   the attached session's [`ClockSource`] (`SessionInputs::clock`) —
//!   `engine_thread::EngineClock` in production since TODO M4.7 landed (see
//!   that trait's doc comment) — and are 0 while no session is attached
//!   (TODO M4.19).

pub mod audio_encode;
pub mod broadcast;
pub mod client;
pub mod client_audio;
pub mod client_session;
pub mod clock_sync;
pub mod connection;
pub mod error;
pub mod group_commands;
pub(crate) mod history;
pub mod identity;
pub mod inbox;
pub mod interfaces;
pub mod jitter;
pub mod mdns;
pub mod mic_check_commands;
pub mod osc;
pub mod pairing;
pub(crate) mod peer_cert;
pub mod permissions;
pub(crate) mod persist;
pub mod registry;
pub mod session;
pub mod snapshot;
pub mod telemetry_commands;
pub mod telemetry_poller;
pub(crate) mod tls_identity;
pub mod tofu;
pub(crate) mod uni_stream;
pub mod waker;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::Range;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mictrace_proto::{ChannelId, StateSnapshot};

pub use error::NetworkError;
pub use identity::{IdentityError, ServerIdentity};
pub use inbox::CommandInbox;
pub use pairing::PairedClientsStore;
pub use registry::{ClientId, ClientInfo, ClientRegistry};
pub use session::SessionInputs;
pub use snapshot::SharedSnapshot;
pub use waker::Waker;

use crate::audio_stream::ClientAudioTaps;
use crate::net::session::SessionHub;

/// spec/03-network-protocol.md's default QUIC port.
pub const DEFAULT_PORT: u16 = 48620;

/// How long [`NetworkServer::shutdown`] waits for in-flight sends to flush
/// and connections to close cleanly before tearing the runtime down
/// anyway — generous relative to a LAN round trip, small enough that a
/// session Stop never visibly hangs the UI thread.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct NetworkConfig {
    /// UDP port to bind. `0` asks the OS to pick an ephemeral free port —
    /// what the loopback integration tests use so parallel test runs never
    /// collide on a fixed port.
    pub port: u16,
    /// Opus encoder bitrate for every connected client's audio stream
    /// (spec/03 §3.4: "64 kbps default (adjustable 32-128 in settings)"),
    /// TODO M4.6. Range-clamped at encoder-creation time regardless
    /// (`audio_codec::clamp_bitrate_bps`), so this field never needs its
    /// own validation. A live Settings-UI knob to edit this per session is
    /// a deferred scope cut (TODO M4.6) — this default is enough for v1.
    pub bitrate_bps: u32,
    /// Which interface addresses to bind (Settings→Network's "Listen on",
    /// spec/05 §5.9). Empty = bind every interface (`Ipv4Addr::UNSPECIFIED`,
    /// today's only behavior); non-empty = bind exactly these addresses,
    /// one `quinn::Endpoint` per address, all requesting `port` — see
    /// [`NetworkServer::spawn`]'s doc comment for the all-or-nothing bind
    /// contract when one of several addresses fails. Real Settings→Network
    /// usage always pairs a non-empty `listen_addrs` with an explicit
    /// non-zero `port` (the operator picks *which* interfaces, not an
    /// ephemeral one) — `port: 0` (OS-assigned) is only ever combined with
    /// multiple `listen_addrs` in this crate's own tests, where each
    /// address then gets its own independently OS-assigned port rather
    /// than a shared one.
    pub listen_addrs: Vec<IpAddr>,
    /// The OSC bridge (spec/03 §3.8, TODO M5.15) — `None` (the default)
    /// disables it entirely; `Some` binds it inside [`NetworkServer::spawn`]
    /// itself (see `osc`'s module doc comment for why it isn't a separate
    /// `spawn_osc_bridge` call like the telemetry poller/meter broadcast).
    pub osc: Option<osc::OscConfig>,
    /// Called from the network runtime when the UI thread has something to
    /// service: a command landed in the inbox, a pending pairing was added
    /// or removed, a client registered or unregistered (TODO M4.20). The
    /// default is a no-op. See [`waker`].
    pub waker: Waker,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            bitrate_bps: crate::audio_codec::DEFAULT_BITRATE_BPS,
            listen_addrs: Vec::new(),
            osc: None,
            waker: Waker::default(),
        }
    }
}

/// Supplies the server's sample clock (spec/03 §3.5: "samples since engine
/// start," the universal timestamp every meter/alert/timeline/replay
/// timestamp is relative to) for `Welcome`'s `clock` field and `Pong`'s
/// `server_clock`.
///
/// A trait object rather than a concrete handle into `engine_thread`:
/// `mictrace-server::net` has no business knowing the tick thread's
/// internals, and the real wiring (an atomic sample counter the tick
/// thread advances every tick) is specifically M4.7's job ("Clock sync:
/// Ping/Pong EWMA offset" needs a real, monotonically-advancing source to
/// offset a client's clock against — a placeholder wired in early would
/// just be silently wrong once client-side EWMA math is built on top of
/// it). Until then, callers pass whatever's reasonable —
/// [`PlaceholderClock`] for "nothing real to report," or a plain closure.
pub trait ClockSource: Send + Sync {
    fn now(&self) -> u64;
}

impl<F: Fn() -> u64 + Send + Sync> ClockSource for F {
    fn now(&self) -> u64 {
        self()
    }
}

/// TODO M4.7's real wiring: the engine tick thread's own sample clock
/// (`engine_thread::EngineClock`, spec/03 §3.5) *is* the server's sample
/// clock. `mictrace-desktop`'s `poll_audio_start` passes
/// `engine_thread::spawn`'s returned `EngineClock` straight into
/// `NetworkServer::attach_session` as this `ClockSource` — no adapter struct
/// needed beyond this one blanket impl.
impl ClockSource for crate::engine_thread::EngineClock {
    fn now(&self) -> u64 {
        self.samples()
    }
}

/// A fixed test/dev [`ClockSource`]: milliseconds elapsed since this was
/// constructed. Not a real sample clock (no sample-rate awareness, not tied
/// to any engine tick thread) — production wiring uses `engine_thread::
/// EngineClock` (see the impl just above) since TODO M4.7 landed; this type
/// remains for this crate's own loopback tests and any caller that doesn't
/// have a live engine session to hand (e.g. a connection-handling test that
/// only cares about the handshake, not clock values).
pub struct PlaceholderClock {
    started: std::time::Instant,
}

impl Default for PlaceholderClock {
    fn default() -> Self {
        Self {
            started: std::time::Instant::now(),
        }
    }
}

impl ClockSource for PlaceholderClock {
    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

/// A running QUIC server. Owns its dedicated tokio runtime end to end, so
/// `mictrace-desktop`'s plain (non-async) UI thread can hold it as an
/// opaque handle exactly like `AudioSession` holds `CaptureHost`/
/// `EngineThreadHandle` — spawn it, call [`shutdown`](Self::shutdown) when
/// done, never touch tokio directly. The server outlives audio sessions
/// (TODO M4.19): each session is [`attach_session`](Self::attach_session)ed
/// and [`detach_session`](Self::detach_session)ed while clients stay
/// connected.
pub struct NetworkServer {
    runtime: tokio::runtime::Runtime,
    /// One bound endpoint per address in `NetworkConfig::listen_addrs`
    /// (or a single `Ipv4Addr::UNSPECIFIED` entry when that list is empty)
    /// — see [`spawn`](Self::spawn)'s doc comment for the all-or-nothing
    /// bind contract across this list.
    endpoints: Vec<quinn::Endpoint>,
    registry: ClientRegistry,
    pending_pairings: pairing::PendingPairings,
    /// Decoded `Command`s from every connected client, waiting for
    /// `mictrace-desktop`'s UI thread to drain and dispatch (spec/04 §4.6,
    /// TODO M4.5) — see [`inbox::CommandInbox`]'s module doc comment.
    command_inbox: CommandInbox,
    /// The latest full state the UI thread has published, read by a
    /// connection task at its first `Welcome` and by the periodic
    /// state-hash broadcast (TODO M4.5) — see [`snapshot::SharedSnapshot`]'s
    /// module doc comment.
    latest_snapshot: SharedSnapshot,
    /// Every address actually bound, in the same order as `endpoints` —
    /// see [`local_addr`](Self::local_addr)/[`local_addrs`](Self::local_addrs).
    local_addrs: Vec<SocketAddr>,
    /// `None` when registration failed at spawn time — see `mdns_error`
    /// for why, surfaced together as [`mdns::MdnsStatus`] via
    /// [`mdns_status`](Self::mdns_status).
    mdns: Option<mdns::MdnsAnnounce>,
    mdns_error: Option<String>,
    /// The `chn` TXT value (spec/03 §3.1): the configured channel-card
    /// count. Set at spawn, by `attach_session`, and by
    /// [`set_announced_channel_count`](Self::set_announced_channel_count).
    announced_channel_count: AtomicU16,
    /// The attachable audio session and the client/tap/encoder bookkeeping
    /// shared with every connection task (`net::session`).
    hub: Arc<SessionHub>,
    /// `None` when the bridge is disabled (`NetworkConfig::osc` was `None`)
    /// or its bind failed — see [`osc_bridge`](Self::osc_bridge)/
    /// [`osc_status`](Self::osc_status).
    osc_bridge: Option<osc::OscBridge>,
    osc_bind_error: Option<String>,
}

impl NetworkServer {
    /// Binds a QUIC endpoint on `config.port` for every address in
    /// `config.listen_addrs` (or a single `Ipv4Addr::UNSPECIFIED` — every
    /// interface — bind when that list is empty, the historical default)
    /// and starts accepting connections on each in the background. Never
    /// panics on a bind failure (port in use, permission denied on a low
    /// port, an interface that's since gone away, etc.) — always returns
    /// `Err` instead, after logging (TODO.md M4.2: "Bind failure = a
    /// surfaced error, never a panic"). Binding is all-or-nothing: if any
    /// address in a multi-address `listen_addrs` fails, every endpoint
    /// already bound for this call is closed before returning `Err`, so a
    /// caller never ends up silently listening on fewer interfaces than it
    /// asked for.
    ///
    /// `paired` is a clone of the caller's long-lived
    /// [`PairedClientsStore`] handle (loaded once at app startup, like
    /// `identity` — see that store's doc comment for why it outlives any one
    /// session) that every connection task on this server consults for the
    /// M4.3 pairing gate.
    ///
    /// `server_name`/`channel_count` (TODO M4.4) feed the mDNS `name`/`chn`
    /// TXT records (spec/03 §3.1); `channel_count` is only the initial value
    /// (see [`set_announced_channel_count`](Self::set_announced_channel_count)
    /// and `mdns`'s "Live TXT updates"). `server_name` is presently always
    /// the machine hostname (`mdns::local_display_name`) — there's no
    /// show/project-name concept yet for a real caller to pass instead, see
    /// that function's doc comment.
    ///
    /// The server starts with **no audio session** (TODO M4.19): clients can
    /// connect and pair right away and are told `audio_running: false`
    /// (spec/03 §3.3) until [`attach_session`](Self::attach_session).
    pub fn spawn(
        config: NetworkConfig,
        identity: &ServerIdentity,
        server_name: &str,
        channel_count: u16,
        paired: PairedClientsStore,
    ) -> Result<Self, NetworkError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mictrace-net")
            .enable_all()
            .build()
            .map_err(NetworkError::Runtime)?;

        let server_config = identity.quinn_server_config()?;
        let bind_addrs: Vec<SocketAddr> = if config.listen_addrs.is_empty() {
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                config.port,
            )]
        } else {
            config
                .listen_addrs
                .iter()
                .map(|ip| SocketAddr::new(*ip, config.port))
                .collect()
        };

        // `Endpoint::server` isn't `async`, but it registers a
        // `tokio::net::UdpSocket` with *some* tokio reactor internally as
        // part of construction — it has to run inside this runtime's
        // context (`enter()`), not merely be called before handing a
        // future to it, or it panics reaching for a runtime that isn't
        // there yet.
        let mut endpoints = Vec::with_capacity(bind_addrs.len());
        let mut local_addrs = Vec::with_capacity(bind_addrs.len());
        let bind_result = {
            let _guard = runtime.enter();
            (|| {
                for &bind_addr in &bind_addrs {
                    let endpoint = quinn::Endpoint::server(server_config.clone(), bind_addr)
                        .map_err(|source| {
                            tracing::error!(%bind_addr, error = %source, "failed to bind QUIC endpoint");
                            NetworkError::Bind {
                                addr: bind_addr,
                                source,
                            }
                        })?;
                    let local_addr =
                        endpoint.local_addr().map_err(|source| NetworkError::Bind {
                            addr: bind_addr,
                            source,
                        })?;
                    endpoints.push(endpoint);
                    local_addrs.push(local_addr);
                }
                Ok(())
            })()
        };
        if let Err(err) = bind_result {
            // All-or-nothing: tear down whatever already bound in this call
            // before surfacing the error, so a caller never ends up
            // silently listening on a subset of what it asked for.
            for endpoint in &endpoints {
                endpoint.close(
                    connection::close_code::SERVER_SHUTDOWN.into(),
                    b"partial bind failure",
                );
            }
            return Err(err);
        }

        let registry = ClientRegistry::with_waker(config.waker.clone());
        let pending_pairings = pairing::PendingPairings::with_waker(config.waker.clone());
        let command_inbox = CommandInbox::with_waker(config.waker.clone());
        let latest_snapshot = SharedSnapshot::default();
        let hub = Arc::new(SessionHub::new(
            runtime.handle().clone(),
            registry.clone(),
            latest_snapshot.clone(),
            config.bitrate_bps,
        ));
        let ctx = Arc::new(connection::ConnectionContext {
            hub: hub.clone(),
            paired,
            pending: pending_pairings.clone(),
            inbox: command_inbox.clone(),
            latest_snapshot: latest_snapshot.clone(),
        });

        for endpoint in &endpoints {
            runtime.spawn(accept_loop(endpoint.clone(), ctx.clone()));
        }

        tracing::info!(?local_addrs, "QUIC server listening");

        // Best-effort OSC bridge bind (spec/03 §3.8, TODO M5.15) — resolved
        // *before* the mDNS announce just below, since a successful bind's
        // port needs to land in the conditional `osc` TXT key; see `osc`'s
        // module doc comment for why binding happens here rather than a
        // separate `spawn_osc_bridge` call. Never blocks or tears down the
        // QUIC endpoints already listening above (same "surfaced but
        // nonfatal" convention as a QUIC bind failure, TODO M4.2, and mDNS
        // registration failure just below).
        let (osc_bridge, osc_bind_error) = match &config.osc {
            Some(osc_cfg) => {
                let bind_ip = bind_addrs[0].ip();
                match osc::OscBridge::bind(&runtime, bind_ip, osc_cfg.clone()) {
                    Ok(bridge) => (Some(bridge), None),
                    Err(err) => {
                        tracing::warn!(error = %err, "OSC bridge bind failed; continuing without it");
                        (None, Some(err.to_string()))
                    }
                }
            }
            None => (None, None),
        };

        // Best-effort mDNS announce (spec/03 §3.1, TODO M4.4) — a failure
        // here (no multicast on this network, a sandboxed environment)
        // never blocks or tears down the QUIC server that's already
        // listening above; see `mdns`'s module doc comment. Announcing
        // `local_addrs[0]`'s port is correct for real usage (a non-zero
        // `config.port` is identical across every bound endpoint — see
        // `NetworkConfig::listen_addrs`'s doc comment); only a `port: 0`
        // multi-address bind (test-only) could see per-endpoint ports
        // diverge, in which case this announces just one of them.
        let (mdns, mdns_error) = match mdns::MdnsAnnounce::start(
            server_name,
            local_addrs[0].port(),
            channel_count,
            &identity.fingerprint_hex(),
            osc_bridge.as_ref().map(osc::OscBridge::port),
            // No audio session until `attach_session`.
            false,
        ) {
            Ok(announce) => (Some(announce), None),
            Err(err) => {
                tracing::warn!(error = %err, "mDNS announce failed; server still reachable via manual host:port entry");
                (None, Some(err.to_string()))
            }
        };

        Ok(Self {
            runtime,
            endpoints,
            registry,
            pending_pairings,
            command_inbox,
            latest_snapshot,
            local_addrs,
            mdns,
            mdns_error,
            announced_channel_count: AtomicU16::new(channel_count),
            hub,
            osc_bridge,
            osc_bind_error,
        })
    }

    /// Attaches an audio session while clients stay connected (TODO M4.19,
    /// spec/03 §3.3 "Audio state rides `Welcome`"). Starts the
    /// meters/timeline/waveform broadcast task (spec/03 §3.2, TODO M4.7 +
    /// M4.12) on this server's runtime, creates a tap and Opus encoder task
    /// for every already-connected client, then enqueues
    /// `Welcome { audio_running: true, real sample_rate, real clock }` and
    /// `ReplayConfig { real window }` on every client's outbound queue
    /// before returning. A client whose queue cannot take them is closed
    /// with `close_code::RESYNC` and reconnects.
    ///
    /// `snapshot` must be the caller's *freshly built* state: it is published
    /// into the [`latest_snapshot`](Self::latest_snapshot) mailbox and is what
    /// the re-sent `Welcome` carries, so call this from the same thread that
    /// broadcasts `StateDelta`s (the UI thread) and its position relative to
    /// those deltas is correct. Non-blocking beyond brief locks. The
    /// session's sample clock and column indices restart; datagram `seq`
    /// continues (spec/03 §3.2). Attaching while a session is attached
    /// replaces it (detach, then attach).
    pub fn attach_session(&self, inputs: SessionInputs, snapshot: StateSnapshot) {
        // `inputs.channel_count` is the session's channel count; the mDNS
        // `chn` stays the configured card count (spec/03 §3.1) and is only
        // changed by `set_announced_channel_count`.
        self.hub.attach(inputs, snapshot);
        self.reannounce(true);
    }

    /// Detaches the audio session while clients stay connected (TODO M4.19):
    /// stops the broadcast and every encoder task and waits until they have
    /// actually stopped (bounded: `net::session`'s `DETACH_GRACE`, at most
    /// twice that if tasks must be aborted — normally under a millisecond),
    /// removes the taps, cancels in-flight replay streams, then enqueues
    /// `Welcome { audio_running: false, 0, 0 }` and `ReplayConfig { 0 }` on
    /// every client's outbound queue (same ordering contract and `snapshot`
    /// semantics as [`attach_session`](Self::attach_session)). No datagram is
    /// sent after that `Welcome` is enqueued. A no-op when nothing is
    /// attached. The telemetry poller is not touched here: its owner calls
    /// [`telemetry_poller::TelemetryPollerHandle::stop`] first.
    pub fn detach_session(&self, snapshot: StateSnapshot) {
        self.hub.detach(snapshot);
        self.reannounce(false);
    }

    /// Updates the mDNS `chn` TXT value (spec/03 §3.1: the configured
    /// channel-card count) and re-announces. Called by the desktop app when
    /// the card count changes.
    pub fn set_announced_channel_count(&self, channel_count: u16) {
        self.announced_channel_count
            .store(channel_count, Ordering::Relaxed);
        self.reannounce(self.hub.is_attached());
    }

    /// The `chn` value last announced (the configured card count).
    pub fn announced_channel_count(&self) -> u16 {
        self.announced_channel_count.load(Ordering::Relaxed)
    }

    /// Re-registers the mDNS announce with the current `chn`/`osc`/`audio`
    /// values. Failure is logged and never fatal.
    fn reannounce(&self, audio_running: bool) {
        let Some(announce) = &self.mdns else {
            return;
        };
        if let Err(err) = announce.reannounce(
            self.announced_channel_count.load(Ordering::Relaxed),
            self.osc_bridge.as_ref().map(osc::OscBridge::port),
            audio_running,
        ) {
            tracing::warn!(error = %err, "mDNS re-announce failed; discovery keeps the previous record");
        }
    }

    /// Starts the telemetry-polling task (spec/04 §4.5, TODO M5.4) on this
    /// server's own runtime. Session-scoped, but owned by the caller rather
    /// than the attached session: the returned handle's
    /// [`stop`](telemetry_poller::TelemetryPollerHandle::stop) ends the task
    /// (the caller stops it before [`detach_session`](Self::detach_session)).
    /// `mictrace-desktop`'s `poll_audio_start` calls this once per session,
    /// passing the project's persisted `telemetry_sources`/`bindings`
    /// (wrapped in the shared handle [`telemetry_poller::SharedBindingTable`]
    /// command-apply also mutates). Returns a handle for pushing config
    /// changes into the running task plus the
    /// [`telemetry_poller::LatestTelemetry`] holder the server-mode desktop
    /// UI snapshots for its own rendering.
    pub fn spawn_telemetry_poller(
        &self,
        initial_sources: Vec<mictrace_core::telemetry_cfg::TelemetrySourceConfig>,
        bindings: telemetry_poller::SharedBindingTable,
    ) -> (
        telemetry_poller::TelemetryPollerHandle,
        telemetry_poller::LatestTelemetry,
    ) {
        telemetry_poller::spawn(
            &self.runtime,
            initial_sources,
            bindings,
            self.registry.clone(),
        )
    }

    /// Spawns a T3 task (this server's own runtime, never the tick thread —
    /// `net::uni_stream::send_replay_audio`'s doc comment) that streams
    /// `channel`'s replay ring over `range` to `client_id` as a lossless
    /// `ReplayAudio` uni stream, in reply to `Command::RequestReplay`
    /// (spec/03 §3.2 "Replay bulk transfer + history backfill", TODO
    /// M4.15). Clamping to `ReplayReader::valid_range` and every read
    /// happen inside the spawned task, not here, so this call itself never
    /// blocks its caller (`mictrace-desktop`'s `dispatch_command`, on the
    /// UI thread).
    ///
    /// One in-flight `ReplayAudio` stream per channel per client: a newer
    /// request for the same channel cooperatively cancels this client's
    /// previous still-running stream for that channel
    /// (`ClientRegistry::supersede_replay_task`) — spec/03's "a newer
    /// request for the same channel supersedes." A `channel` index with no
    /// replay reader (out of range, or that channel's ring failed to
    /// create at session start — `SessionInputs::replay_readers`), an
    /// already-disconnected `client_id`, or no attached session at all is a
    /// logged no-op: there's nothing to stream, or nobody left to stream it
    /// to. Detaching the session cancels in-flight streams.
    pub fn request_replay(&self, client_id: ClientId, channel: ChannelId, range: Range<u64>) {
        self.hub.request_replay(client_id, channel, range);
    }

    /// Spawns a T3 task that sends `client_id` the encoded headshot `bytes`
    /// for `photo_id` as an `ActorPhoto` uni stream, in reply to
    /// `Command::RequestActorPhoto` (spec/03 §3.2 "Actor photo transfer").
    /// Producing `bytes` (read + downscale + encode) is the caller's job —
    /// this crate carries no image codec. An already-disconnected
    /// `client_id` is a logged no-op.
    pub fn send_actor_photo(&self, client_id: ClientId, photo_id: u64, bytes: Arc<Vec<u8>>) {
        let Some(connection) = self.registry.connection_of(client_id) else {
            tracing::debug!(
                client_id,
                photo_id,
                "RequestActorPhoto for an already-disconnected client; skipping"
            );
            return;
        };
        self.runtime.spawn(async move {
            uni_stream::send_actor_photo(&connection, photo_id, &bytes).await;
        });
    }

    /// This session's mDNS announce status (TODO M4.4) — what
    /// `mictrace-desktop`'s Diagnostics window (spec/05 §5.1) shows.
    pub fn mdns_status(&self) -> mdns::MdnsStatus {
        match &self.mdns {
            Some(announce) => announce.status(),
            None => mdns::MdnsStatus::Failed(
                self.mdns_error
                    .clone()
                    .unwrap_or_else(|| "unknown mDNS error".to_string()),
            ),
        }
    }

    /// The first bound address — in particular the actual OS-assigned port
    /// when `config.port` was `0`. Every address in [`local_addrs`]
    /// (Self::local_addrs) shares this same port, so this is a safe
    /// stand-in wherever a caller only ever cared about one address (the
    /// single-interface default case, still the common one).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addrs[0]
    }

    /// Every address this server actually bound — one per
    /// `NetworkConfig::listen_addrs` entry (or the single default entry
    /// when that was empty). Settings→Network/Diagnostics can show the
    /// full list; most callers just want [`local_addr`](Self::local_addr).
    pub fn local_addrs(&self) -> &[SocketAddr] {
        &self.local_addrs
    }

    /// This session's OSC bridge status (spec/03 §3.8, TODO M5.15) — what
    /// `mictrace-desktop`'s Diagnostics window shows, mirroring
    /// [`mdns_status`](Self::mdns_status)'s three-state shape.
    pub fn osc_status(&self) -> osc::OscBridgeStatus {
        match &self.osc_bridge {
            Some(bridge) => osc::OscBridgeStatus::Bound {
                port: bridge.port(),
            },
            None => match &self.osc_bind_error {
                Some(err) => osc::OscBridgeStatus::Failed(err.clone()),
                None => osc::OscBridgeStatus::Disabled,
            },
        }
    }

    /// The running OSC bridge, if the bridge was configured and its bind
    /// succeeded — `mictrace-desktop`'s per-frame `drain_inbound_osc_events`
    /// and the desktop's alert thread (via `OscBridge::alert_sender`) both
    /// read this.
    pub fn osc_bridge(&self) -> Option<&osc::OscBridge> {
        self.osc_bridge.as_ref()
    }

    /// A cloneable handle to the connected-client table (join/leave
    /// bookkeeping, datagram send path) — safe to read from outside the
    /// runtime, e.g. `mictrace-desktop`'s Diagnostics window.
    pub fn registry(&self) -> ClientRegistry {
        self.registry.clone()
    }

    /// A cloneable handle to the attached session's per-client audio taps
    /// (spec/01 §threads, TODO M4.6) — `None` while no session is attached
    /// (TODO M4.19: there are no taps then). `mictrace-desktop`'s
    /// `dispatch_listen` (spec/03's `Command::Listen`) calls `set_listen` on
    /// this; one source of truth, since the engine tick thread reads a
    /// client's selection from its tap.
    pub fn audio_taps(&self) -> Option<ClientAudioTaps> {
        self.hub.audio_taps()
    }

    /// How many connected clients currently have an Opus encoder task:
    /// one each while a session is attached, zero while detached.
    /// Diagnostics/test surface, like `ClientAudioTaps::len`.
    pub fn audio_encoder_count(&self) -> usize {
        self.hub.encoder_count()
    }

    /// How often a connection's first `Welcome` was found stale at
    /// registration (audio started/stopped in between) and a correcting
    /// `Welcome` was enqueued — `net::session`'s race handling. Test surface.
    pub fn late_welcome_count(&self) -> u64 {
        self.hub.late_welcome_count()
    }

    /// Whether an audio session is attached.
    pub fn is_audio_attached(&self) -> bool {
        self.hub.is_attached()
    }

    /// A cloneable handle to this session's in-progress pairing requests
    /// (spec/03 §3.1, TODO M4.3) — Settings→Network's "Pending pairing
    /// requests" list reads this every frame the window is open, same
    /// read-outside-the-runtime convention as [`registry`](Self::registry).
    pub fn pending_pairings(&self) -> pairing::PendingPairings {
        self.pending_pairings.clone()
    }

    /// A cloneable handle to this session's inbound command queue (spec/04
    /// §4.6, TODO M4.5) — `mictrace-desktop`'s `MictraceApp` drains this
    /// every frame and dispatches each command through the identical
    /// command path its own local UI uses.
    pub fn command_inbox(&self) -> CommandInbox {
        self.command_inbox.clone()
    }

    /// A cloneable handle to this session's latest-published-snapshot
    /// mailbox (TODO M4.5) — `mictrace-desktop` republishes into this every
    /// frame; a connection task reads it at `Welcome` time and the periodic
    /// state-hash broadcast reads it on its own cadence.
    pub fn latest_snapshot(&self) -> SharedSnapshot {
        self.latest_snapshot.clone()
    }

    /// Closes every bound endpoint (every connected client sees a clean
    /// `ApplicationClosed`/`ConnectionError`, matching spec/03 §3.7's
    /// "server restart: clients rediscover via mDNS, re-handshake"
    /// expectation rather than a bare timeout), waits briefly for that to
    /// land, then tears the runtime down. Blocking — called from the UI
    /// thread when the server is torn down, same convention as
    /// `capture::stop_all_on_this_thread`. The single `SHUTDOWN_GRACE`
    /// budget covers *all* endpoints together, not one grace period per
    /// endpoint — a multi-interface session shuts down no slower than a
    /// single-interface one.
    pub fn shutdown(self) {
        // Unregister the mDNS announce first (TODO M4.4) — best-effort/
        // non-blocking (`MdnsAnnounce::stop`'s doc comment), so a client
        // still mid-browse stops seeing this server as soon as possible,
        // before the (bounded, up-to-`SHUTDOWN_GRACE`) QUIC teardown below.
        if let Some(mdns) = self.mdns {
            mdns.stop();
        }
        for endpoint in &self.endpoints {
            endpoint.close(
                connection::close_code::SERVER_SHUTDOWN.into(),
                b"server shutting down",
            );
        }
        let endpoints = self.endpoints.clone();
        self.runtime.block_on(async move {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, async move {
                for endpoint in endpoints {
                    endpoint.wait_idle().await;
                }
            })
            .await;
        });
        self.runtime.shutdown_timeout(SHUTDOWN_GRACE);
    }
}

async fn accept_loop(endpoint: quinn::Endpoint, ctx: Arc<connection::ConnectionContext>) {
    while let Some(incoming) = endpoint.accept().await {
        tokio::spawn(connection::handle_connection(incoming, ctx.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_the_spec_port() {
        assert_eq!(NetworkConfig::default().port, DEFAULT_PORT);
        assert_eq!(DEFAULT_PORT, 48620);
    }

    #[test]
    fn default_config_uses_the_spec_default_bitrate() {
        assert_eq!(
            NetworkConfig::default().bitrate_bps,
            crate::audio_codec::DEFAULT_BITRATE_BPS
        );
        assert_eq!(crate::audio_codec::DEFAULT_BITRATE_BPS, 64_000);
    }

    #[test]
    fn placeholder_clock_advances() {
        let clock = PlaceholderClock::default();
        let first = clock.now();
        std::thread::sleep(Duration::from_millis(5));
        let second = clock.now();
        assert!(second >= first);
    }

    #[test]
    fn a_closure_implements_clock_source() {
        let source: Arc<dyn ClockSource> = Arc::new(|| 42u64);
        assert_eq!(source.now(), 42);
    }
}

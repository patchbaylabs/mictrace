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
//!   server-pinning store (TODO M4.3); consumed today only by this crate's
//!   own loopback tests, see `client`'s module doc comment.
//! - [`registry`] — connected-client bookkeeping ([`ClientRegistry`]),
//!   readable from outside the runtime, plus the datagram send path.
//! - [`connection`] — per-connection task: handshake, pairing gate,
//!   `Ping`/`Pong`, command dispatch stub.
//!
//! ## M4.3 scope
//! - Pairing gates every connection between the `proto_ver` check and
//!   `Welcome`: an unrecognized client TLS-certificate fingerprint is
//!   prompted with a six-digit code (`Event::PairRequired` /
//!   `Command::Pair`) instead of being let straight through — see
//!   `connection::handle_connection`'s doc comment and `pairing`'s module
//!   doc comment for the full flow.
//! - Permissions (`listen`/`mark`/`edit`, spec/03 §3.6) are stored and
//!   editable (Settings→Network) but not yet **enforced** against incoming
//!   commands — that's M4.9's job (TODO.md); nothing in `net` gates a
//!   `Command` on them yet beyond the pairing gate itself.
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
//! - `Welcome`'s `sample_rate`/`clock` and `Pong`'s `server_clock` still
//!   come from a caller-supplied [`ClockSource`] rather than the real
//!   engine tick clock — M4.7's job, see that trait's doc comment.

pub mod client;
pub mod connection;
pub mod error;
pub mod identity;
pub mod pairing;
pub(crate) mod peer_cert;
pub(crate) mod persist;
pub mod registry;
pub(crate) mod tls_identity;
pub mod tofu;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub use error::NetworkError;
pub use identity::{IdentityError, ServerIdentity};
pub use pairing::PairedClientsStore;
pub use registry::{ClientId, ClientInfo, ClientRegistry};

/// spec/03-network-protocol.md's default QUIC port.
pub const DEFAULT_PORT: u16 = 48620;

/// How long [`NetworkServer::shutdown`] waits for in-flight sends to flush
/// and connections to close cleanly before tearing the runtime down
/// anyway — generous relative to a LAN round trip, small enough that a
/// session Stop never visibly hangs the UI thread.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub struct NetworkConfig {
    /// UDP port to bind. `0` asks the OS to pick an ephemeral free port —
    /// what the loopback integration tests use so parallel test runs never
    /// collide on a fixed port.
    pub port: u16,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self { port: DEFAULT_PORT }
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

/// M4.2's placeholder [`ClockSource`]: milliseconds elapsed since this was
/// constructed. Explicitly *not* a real sample clock (no sample-rate
/// awareness, not tied to the engine tick thread at all) — every use of
/// this gets replaced with the real tick-thread sample count at M4.7.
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
/// `EngineThreadHandle` — spawn it when a session starts, call
/// [`shutdown`](Self::shutdown) when the session stops, never touch tokio
/// directly.
pub struct NetworkServer {
    runtime: tokio::runtime::Runtime,
    endpoint: quinn::Endpoint,
    registry: ClientRegistry,
    pending_pairings: pairing::PendingPairings,
    local_addr: SocketAddr,
}

impl NetworkServer {
    /// Binds the QUIC endpoint on `config.port` and starts accepting
    /// connections in the background. Never panics on a bind failure
    /// (port in use, permission denied on a low port, etc.) — always
    /// returns `Err` instead, after logging (TODO.md M4.2: "Bind failure =
    /// a surfaced error, never a panic").
    ///
    /// `sample_rate`/`clock` feed every connection's `Welcome`/`Pong` (see
    /// [`ClockSource`]'s doc comment). `paired` is a clone of the
    /// caller's long-lived [`PairedClientsStore`] handle (loaded once at
    /// app startup, like `identity` — see that store's doc comment for
    /// why it outlives any one session) that every connection task on this
    /// server consults for the M4.3 pairing gate.
    pub fn spawn(
        config: NetworkConfig,
        identity: &ServerIdentity,
        sample_rate: u32,
        clock: Arc<dyn ClockSource>,
        paired: PairedClientsStore,
    ) -> Result<Self, NetworkError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mictrace-net")
            .enable_all()
            .build()
            .map_err(NetworkError::Runtime)?;

        let server_config = identity.quinn_server_config()?;
        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port);

        // `Endpoint::server` isn't `async`, but it registers a
        // `tokio::net::UdpSocket` with *some* tokio reactor internally as
        // part of construction — it has to run inside this runtime's
        // context (`enter()`), not merely be called before handing a
        // future to it, or it panics reaching for a runtime that isn't
        // there yet.
        let endpoint = {
            let _guard = runtime.enter();
            quinn::Endpoint::server(server_config, bind_addr).map_err(|source| {
                tracing::error!(%bind_addr, error = %source, "failed to bind QUIC endpoint");
                NetworkError::Bind {
                    addr: bind_addr,
                    source,
                }
            })?
        };
        let local_addr = endpoint.local_addr().map_err(|source| NetworkError::Bind {
            addr: bind_addr,
            source,
        })?;

        let registry = ClientRegistry::default();
        let pending_pairings = pairing::PendingPairings::default();
        let ctx = Arc::new(connection::ConnectionContext {
            sample_rate,
            clock,
            paired,
            pending: pending_pairings.clone(),
        });

        runtime.spawn(accept_loop(endpoint.clone(), registry.clone(), ctx));

        tracing::info!(%local_addr, "QUIC server listening");
        Ok(Self {
            runtime,
            endpoint,
            registry,
            pending_pairings,
            local_addr,
        })
    }

    /// The bound address — in particular the actual OS-assigned port when
    /// `config.port` was `0`.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// A cloneable handle to the connected-client table (join/leave
    /// bookkeeping, datagram send path) — safe to read from outside the
    /// runtime, e.g. `mictrace-desktop`'s Diagnostics window.
    pub fn registry(&self) -> ClientRegistry {
        self.registry.clone()
    }

    /// A cloneable handle to this session's in-progress pairing requests
    /// (spec/03 §3.1, TODO M4.3) — Settings→Network's "Pending pairing
    /// requests" list reads this every frame the window is open, same
    /// read-outside-the-runtime convention as [`registry`](Self::registry).
    pub fn pending_pairings(&self) -> pairing::PendingPairings {
        self.pending_pairings.clone()
    }

    /// Closes the endpoint (every connected client sees a clean
    /// `ApplicationClosed`/`ConnectionError`, matching spec/03 §3.7's
    /// "server restart: clients rediscover via mDNS, re-handshake"
    /// expectation rather than a bare timeout), waits briefly for that to
    /// land, then tears the runtime down. Blocking — called from the UI
    /// thread at session end, same convention as
    /// `capture::stop_all_on_this_thread`.
    pub fn shutdown(self) {
        self.endpoint.close(
            connection::close_code::SERVER_SHUTDOWN.into(),
            b"server shutting down",
        );
        let endpoint = self.endpoint.clone();
        self.runtime.block_on(async move {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, endpoint.wait_idle()).await;
        });
        self.runtime.shutdown_timeout(SHUTDOWN_GRACE);
    }
}

async fn accept_loop(
    endpoint: quinn::Endpoint,
    registry: ClientRegistry,
    ctx: Arc<connection::ConnectionContext>,
) {
    while let Some(incoming) = endpoint.accept().await {
        let registry = registry.clone();
        let ctx = ctx.clone();
        tokio::spawn(connection::handle_connection(incoming, registry, ctx));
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

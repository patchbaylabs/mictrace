//! Client-side session state machine (spec/03 §3.1, TODO M4.4 — "this is
//! deliberately M4.8's foundation"): connects to a server over `net::
//! client`'s mutual-TLS + `net::tofu`'s pin-or-first-use machinery, drives
//! the control stream's `Hello`/pairing dance (spec/03 §3.1's pairing
//! exchange, mirroring `net::connection`'s server-side gate), and exposes a
//! UI-pollable state snapshot ([`ClientSession::state`]) — the same
//! `Arc<Mutex<...>>`-snapshot, own-tokio-runtime-as-an-opaque-handle shape
//! `net::NetworkServer` and `net::registry::ClientRegistry` already use, so
//! `mictrace-desktop`'s plain (non-async) UI thread can hold and poll it
//! without ever touching tokio directly.
//!
//! ## Scope cut (TODO M4.4)
//! Every `Event` after `Welcome`/`PairRequired` is logged and dropped —
//! state-sync/meters/audio consumption is M4.5/M4.8's job. This module only
//! proves the connect→pair→`Welcome` path end to end and gives the
//! Connect window (`mictrace-desktop::connect_window`) something real to
//! drive.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mictrace_proto::{encode_frame, ClientKind, Command, DeltaPayload, Event, FrameDecoder};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::net::client::{self, ClientIdentity};
use crate::net::client_audio::{self, AudioOut, AudioStats};
use crate::net::jitter::JitterStats;
use crate::net::tofu::{TofuStore, TofuVerifier};

/// This client's local mirror of the server's state (spec/03's `Welcome` +
/// `StateDelta` stream, TODO M4.5) — seeded from `Welcome`'s snapshot, then
/// kept up to date by applying every subsequent `Event::Delta`, in the same
/// canonical (id-sorted) order `mictrace_core::wire::build_state_snapshot`
/// produces server-side, so [`state_hash`](mictrace_core::wire::state_hash)
/// computed over this mirror agrees with the server's own periodic
/// `DeltaPayload::StateHash` broadcast when nothing has actually diverged.
///
/// `mictrace-desktop`'s network-fed client views (M4.8) read this via
/// [`ClientSession::mirror`]; nothing here renders anything itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientMirror {
    pub snapshot: mictrace_proto::StateSnapshot,
    /// Set once a `DeltaPayload::StateHash` broadcast doesn't match this
    /// mirror's own computed hash (this module's `apply_delta`) — the v1
    /// remedy is a full reconnect (M4.8's job); this flag is just the
    /// signal something a technician should see happened.
    pub desynced: bool,
}

impl ClientMirror {
    fn seed(snapshot: mictrace_proto::StateSnapshot) -> Self {
        Self {
            snapshot,
            desynced: false,
        }
    }

    /// Applies one decoded `StateDelta` payload, keeping every list
    /// canonically (id-)sorted exactly like the server-side snapshot
    /// builder — see this struct's doc comment for why that matters for
    /// `DeltaPayload::StateHash` comparisons. `DeltaPayload::Unknown` (a
    /// delta kind this build doesn't recognize) and
    /// `DeltaPayload::MicCheckReset` (mic-check tracking isn't wired into
    /// `ChannelSnapshot` yet, M5.10) are no-ops.
    fn apply_delta(&mut self, payload: DeltaPayload) {
        match payload {
            DeltaPayload::ChannelUpdated(channel) => {
                match self
                    .snapshot
                    .channels
                    .iter_mut()
                    .find(|c| c.id == channel.id)
                {
                    Some(existing) => *existing = channel,
                    None => self.snapshot.channels.push(channel),
                }
                self.snapshot.channels.sort_by_key(|c| c.id);
            }
            DeltaPayload::PatchChanged(mut entries) => {
                entries.sort_by_key(|e| e.device_input);
                self.snapshot.patch = entries;
            }
            DeltaPayload::AlertUpdated(alert) => {
                // `StateSnapshot::alerts` only ever holds not-yet-`Cleared`
                // alerts (matching the server's own snapshot builder) --
                // a `Cleared` update means "remove it," not "upsert it."
                self.snapshot.alerts.retain(|a| a.id != alert.id);
                if !matches!(alert.status, mictrace_proto::AlertStatus::Cleared) {
                    self.snapshot.alerts.push(alert);
                    self.snapshot.alerts.sort_by_key(|a| a.id);
                }
            }
            DeltaPayload::MarkedEventAdded(event) => {
                if !self.snapshot.marked_events.iter().any(|e| e.id == event.id) {
                    self.snapshot.marked_events.push(event);
                    self.snapshot.marked_events.sort_by_key(|e| e.id);
                }
            }
            DeltaPayload::MicCheckReset(_) => {}
            DeltaPayload::StateHash(server_hash) => {
                let mine = mictrace_core::wire::state_hash(&self.snapshot);
                if mine != server_hash {
                    tracing::warn!(
                        mine,
                        server_hash,
                        "state-hash mismatch: this client's mirror has desynced from the server"
                    );
                    self.desynced = true;
                }
            }
            // `DeltaPayload::Unknown` (a delta kind this build doesn't
            // recognize) and any future non-exhaustive addition this build
            // predates (the wildcard `#[non_exhaustive]` forces) are both
            // no-ops for the same reason: nothing here can apply a delta it
            // can't interpret.
            _ => {}
        }
    }
}

/// Generous bound on the graceful-shutdown wait when a `ClientSession`
/// drops — same rationale/duration as `net::NetworkServer::SHUTDOWN_GRACE`.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Read buffer size for draining the control stream — same size as
/// `net::connection::READ_BUF_SIZE`, for the same reason (generous relative
/// to any one `Event`, small relative to per-connection memory).
const READ_BUF_SIZE: usize = 8 * 1024;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ClientSessionError {
    #[error("failed to start the client network runtime: {0}")]
    Runtime(std::io::Error),
}

/// A UI-facing snapshot of where this connection attempt is
/// (`ClientSession::state`). Mirrors spec/03 §3.1's pairing flow: sending
/// `Hello` leads to `Connecting`, then either straight to `Connected`
/// (already-paired fingerprint, silent reconnect) or through
/// `PairingRequired` first; `Failed`/`Closed` are reachable from anywhere
/// the connection ends.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientSessionState {
    Connecting,
    /// Unpaired: waiting for the operator to read the six-digit code off
    /// the server's screen and submit it via
    /// [`ClientSession::submit_pairing_code`]. A wrong code leaves this
    /// state unchanged — spec/03 §3.1's "server allows 3 attempts then
    /// closes with code 3" — surfaced separately as `Failed` only once
    /// that actually happens.
    PairingRequired,
    Connected {
        /// The label the caller connected with (an mDNS-discovered
        /// server's `name` TXT value, or `None` for a manual `host:port`
        /// entry) — `Event::Welcome` itself carries no server-name field
        /// (spec/03 §3.3), so this is not the server's own opinion of its
        /// name, just what the operator was shown when they chose to
        /// connect.
        server_name: Option<String>,
        sample_rate: u32,
        clock: u64,
    },
    /// Connection ended in a way the operator should see a reason for —
    /// includes decoded QUIC application close codes
    /// (`net::connection::close_code`, spec/03 §3.3's "QUIC application
    /// close codes" list) via [`describe_close_code`].
    Failed {
        reason: String,
    },
    /// Ended cleanly — the operator disconnected (dropping the
    /// `ClientSession`, see its `Drop` impl) or the server closed with
    /// `SERVER_SHUTDOWN` (close code 0).
    Closed,
}

/// Decides pinned-vs-trust-on-first-use for a connection attempt (spec/03
/// §3.1's TOFU promise) — the one place that policy is decided, shared by
/// mDNS-discovered rows (`advertised_fingerprint_hex = Some(the mDNS `cert`
/// TXT value)`) and manual `host:port` entry (`None` — spec/03 §3.1's
/// manual-entry fallback has no advertised cert to check against, so it
/// always falls through to first-use).
///
/// A cert fingerprint the store doesn't yet know about (an mDNS row for a
/// server this client has never paired with) also falls through to
/// trust-on-first-use rather than failing outright — the TXT `cert` value
/// is only a *hint* this check can use to skip an unnecessary pairing
/// prompt on an already-known server, never itself a substitute for real
/// TLS verification (the verifier still checks the certificate actually
/// presented during the handshake either way, pinned or not).
pub fn resolve_verifier(
    advertised_fingerprint_hex: Option<&str>,
    store: &TofuStore,
) -> TofuVerifier {
    match advertised_fingerprint_hex {
        Some(fingerprint) if store.get(fingerprint).is_some() => {
            TofuVerifier::pinned(fingerprint.to_string())
        }
        _ => TofuVerifier::trust_on_first_use(),
    }
}

/// Maps a QUIC application close code (spec/03 §3.3's list; `net::
/// connection::close_code`, not reused directly since that module is
/// server-only) to an operator-facing reason. `None` for codes this
/// codebase doesn't define (a future server version, or 0/
/// `SERVER_SHUTDOWN`, which isn't a *failure* — see [`handle_closed`]).
fn describe_close_code(code: u64) -> Option<&'static str> {
    match code {
        1 => Some("the server requires a newer client version than this build"),
        2 => Some("protocol violation"),
        3 => Some("pairing failed (wrong code entered too many times, timed out, or canceled by the server operator)"),
        4 => Some("this client was revoked by the server operator"),
        _ => None,
    }
}

/// Turns a `quinn::ConnectionError` (however the connection ended) into the
/// `ClientSessionState` the operator should see.
fn handle_closed(reason: quinn::ConnectionError) -> ClientSessionState {
    match reason {
        quinn::ConnectionError::ApplicationClosed(close) => {
            let code = close.error_code.into_inner();
            match describe_close_code(code) {
                Some(msg) => ClientSessionState::Failed {
                    reason: msg.to_string(),
                },
                None if code == 0 => ClientSessionState::Closed,
                None => ClientSessionState::Failed {
                    reason: format!("connection closed (code {code})"),
                },
            }
        }
        other => ClientSessionState::Failed {
            reason: format!("connection lost: {other}"),
        },
    }
}

fn set_state(state: &Arc<Mutex<ClientSessionState>>, new: ClientSessionState) {
    *state.lock().unwrap_or_else(|p| p.into_inner()) = new;
}

/// A running (or in-progress) client connection. Owns its dedicated tokio
/// runtime end to end, so `mictrace-desktop`'s plain (non-async) UI thread
/// can hold it as an opaque handle exactly like `net::NetworkServer` —
/// spawn one per connection attempt, poll [`state`](Self::state) every UI
/// frame, drop it to disconnect. **One at a time**: `mictrace-desktop`'s
/// Connect window replaces its `Option<ClientSession>` on every new connect
/// click, which drops (and gracefully tears down) whatever was there before
/// — spec/05 §5.1's "opening a new connection drops the old."
pub struct ClientSession {
    runtime: Option<tokio::runtime::Runtime>,
    state: Arc<Mutex<ClientSessionState>>,
    /// This connection's local mirror of server state (TODO M4.5) — `None`
    /// until `Welcome` actually lands (there's nothing to mirror before
    /// that); see [`ClientMirror`]'s doc comment.
    mirror: Arc<Mutex<Option<ClientMirror>>>,
    pair_tx: mpsc::UnboundedSender<String>,
    cancel_tx: Option<oneshot::Sender<()>>,
    /// Decoded PCM output (TODO M4.6) — allocated up front in
    /// [`connect`](Self::connect), same as `state`/`mirror`; it just stays
    /// empty until the receive/jitter/decode pipeline
    /// (`net::client_audio::run`) actually starts, which `run` only does
    /// once the connection reaches `Connected`. See `AudioOut`'s own doc
    /// comment for why nothing plays these samples yet (TODO M4.8).
    audio_out: AudioOut,
    /// Jitter-buffer health for the same pipeline (TODO M4.6/M4.10's "< 1
    /// conceal/min" acceptance check, TODO M4.8's UI) — reads as
    /// `JitterStats::default()` until the pipeline actually starts.
    audio_stats: AudioStats,
}

impl ClientSession {
    /// Connects to `addr` in the background: sends `Hello{proto_ver, name:
    /// display_name, kind: Desktop}` over `identity`'s mutual-TLS
    /// connection (pinned or first-use per `verifier` — see
    /// [`resolve_verifier`]) and drives the pairing dance if the server
    /// asks for one. Returns immediately with a `Connecting` snapshot
    /// already published; poll [`state`](Self::state) every UI frame the
    /// way `NetworkServer`'s registry is polled.
    ///
    /// `proto_ver` is almost always [`mictrace_proto::PROTO_VER`] — exposed
    /// as a parameter (rather than hardcoded) purely so this crate's own
    /// loopback tests can exercise the server's version-refusal path
    /// without a second code path pretending to be an old client.
    ///
    /// `tofu_store` is `None` for a caller that doesn't want first-use
    /// pairings persisted (tests exercising the pairing dance without
    /// caring about the store); real callers always pass one — a
    /// successful *first* pairing (`Welcome` after `PairRequired`) persists
    /// the observed server fingerprint via `TofuStore::remember`, honoring
    /// `TofuVerifier::trust_on_first_use`'s documented persist-only-after-
    /// pairing contract.
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        addr: SocketAddr,
        identity: ClientIdentity,
        verifier: Arc<TofuVerifier>,
        tofu_store: Option<TofuStore>,
        display_name: String,
        target_label: Option<String>,
        proto_ver: u16,
    ) -> Result<Self, ClientSessionError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("mictrace-client")
            .enable_all()
            .build()
            .map_err(ClientSessionError::Runtime)?;

        let state = Arc::new(Mutex::new(ClientSessionState::Connecting));
        let mirror = Arc::new(Mutex::new(None));
        let (audio_out, audio_stats) = client_audio::new_handles();
        let (pair_tx, pair_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();

        let state_for_task = state.clone();
        let mirror_for_task = mirror.clone();
        let audio_out_for_task = audio_out.clone();
        let audio_stats_for_task = audio_stats.clone();
        runtime.spawn(run(
            addr,
            identity,
            verifier,
            tofu_store,
            display_name,
            target_label,
            proto_ver,
            state_for_task,
            mirror_for_task,
            audio_out_for_task,
            audio_stats_for_task,
            pair_rx,
            cancel_rx,
        ));

        Ok(Self {
            runtime: Some(runtime),
            state,
            mirror,
            pair_tx,
            cancel_tx: Some(cancel_tx),
            audio_out,
            audio_stats,
        })
    }

    /// A point-in-time snapshot — cheap to call every UI frame, never holds
    /// a lock across a paint (same convention as `ClientRegistry::snapshot`).
    pub fn state(&self) -> ClientSessionState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// This connection's local mirror of server state (TODO M4.5) — `None`
    /// until `Welcome` has actually landed. Cheap to call every UI frame,
    /// same convention as [`state`](Self::state).
    pub fn mirror(&self) -> Option<ClientMirror> {
        self.mirror
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// This connection's decoded PCM output (TODO M4.6) — cheap to clone,
    /// reads as silence (nothing popped) before the pipeline starts or once
    /// the connection ends. `mictrace-desktop`'s M4.8 client-mode wiring is
    /// the eventual consumer; nothing plays these samples yet.
    pub fn audio_out(&self) -> AudioOut {
        self.audio_out.clone()
    }

    /// This connection's jitter-buffer health (TODO M4.6/M4.10's "< 1
    /// conceal/min" acceptance check, TODO M4.8's UI) — reads as
    /// `JitterStats::default()` before the pipeline starts.
    pub fn audio_stats(&self) -> JitterStats {
        self.audio_stats.snapshot()
    }

    /// Submits an operator-typed pairing code (spec/03 §3.1). A no-op if
    /// the background task has already ended (the receiving half is gone,
    /// e.g. the connection failed between the last poll and this call) —
    /// harmless, the state snapshot already reflects that.
    pub fn submit_pairing_code(&self, code: String) {
        let _ = self.pair_tx.send(code);
    }
}

impl Drop for ClientSession {
    /// Disconnecting is just dropping the `ClientSession` (this struct's
    /// own doc comment) — signal the background task to close the
    /// connection gracefully, then wait briefly for the runtime to wind
    /// down. Bounded by `SHUTDOWN_GRACE`, same convention as
    /// `NetworkServer::shutdown`.
    fn drop(&mut self) {
        if let Some(cancel_tx) = self.cancel_tx.take() {
            let _ = cancel_tx.send(());
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(SHUTDOWN_GRACE);
        }
    }
}

/// The outcome of [`establish`]'s wait for the post-`Hello` reply(s) —
/// private to this module, cleaner match target than threading a
/// `Result<(u32, u64, bool), ...>` through several call sites.
enum EstablishOutcome {
    Connected {
        sample_rate: u32,
        clock: u64,
        /// `Welcome`'s full snapshot (TODO M4.5) — seeds `run`'s
        /// [`ClientMirror`].
        snapshot: mictrace_proto::StateSnapshot,
        /// Whether this connection went through `PairingRequired` before
        /// reaching `Welcome` — gates whether `run` persists the observed
        /// fingerprint (this module's doc comment, `resolve_verifier`'s
        /// doc comment).
        first_pairing: bool,
    },
    Closed,
    Failed(String),
}

fn outcome_from_close(reason: quinn::ConnectionError) -> EstablishOutcome {
    match handle_closed(reason) {
        ClientSessionState::Closed => EstablishOutcome::Closed,
        ClientSessionState::Failed { reason } => EstablishOutcome::Failed(reason),
        // `handle_closed` only ever returns `Closed` or `Failed`.
        _ => EstablishOutcome::Failed("unexpected connection-close mapping".to_string()),
    }
}

/// `tokio::select!` between reading the control stream and
/// `connection.closed()` is a genuine race once the peer actually closes
/// the connection: `recv.read()` can surface a generic `ReadError`
/// ("connection lost") *before* the `closed()` future happens to get
/// polled, which would otherwise lose the real, human-readable close-code
/// reason (spec/03 §3.3) to a useless "connection lost" string. Once a read
/// fails, `quinn::Connection::close_reason()` is a synchronous, already-
/// resolved read of the terminal state if the connection has in fact
/// closed by then — preferred over the raw read error whenever it's
/// available.
fn state_for_read_error(
    connection: &quinn::Connection,
    err: ControlStreamError,
) -> ClientSessionState {
    match connection.close_reason() {
        Some(reason) => handle_closed(reason),
        None => ClientSessionState::Failed {
            reason: err.to_string(),
        },
    }
}

fn establish_outcome_for_read_error(
    connection: &quinn::Connection,
    err: ControlStreamError,
) -> EstablishOutcome {
    match state_for_read_error(connection, err) {
        ClientSessionState::Closed => EstablishOutcome::Closed,
        ClientSessionState::Failed { reason } => EstablishOutcome::Failed(reason),
        _ => unreachable!("state_for_read_error only ever returns Closed or Failed"),
    }
}

/// Waits for `Welcome`, handling an intervening `PairRequired` (spec/03
/// §3.1) by publishing `ClientSessionState::PairingRequired` and relaying
/// whatever code the operator submits via `pair_rx` as `Command::Pair`.
/// `pair_rx` is only polled once a `PairRequired` has actually been seen,
/// so a stray early submit (before the server even asks) can't be
/// misread as a reply to something that hasn't happened yet.
#[allow(clippy::too_many_arguments)]
async fn establish(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
    connection: &quinn::Connection,
    pair_rx: &mut mpsc::UnboundedReceiver<String>,
    cancel_rx: &mut oneshot::Receiver<()>,
    state: &Arc<Mutex<ClientSessionState>>,
) -> EstablishOutcome {
    let mut pairing = false;
    loop {
        tokio::select! {
            frame = read_event(recv, decoder) => {
                match frame {
                    Ok(Some(Event::Welcome { snapshot, sample_rate, clock })) => {
                        return EstablishOutcome::Connected { sample_rate, clock, snapshot, first_pairing: pairing };
                    }
                    Ok(Some(Event::PairRequired)) => {
                        pairing = true;
                        set_state(state, ClientSessionState::PairingRequired);
                    }
                    Ok(Some(other)) => {
                        // Forward-compat: an event we don't expect before
                        // Welcome. Log and keep waiting rather than treating
                        // it as fatal.
                        tracing::debug!(event = ?other, "unexpected event before Welcome; ignoring");
                    }
                    Ok(None) => {
                        return EstablishOutcome::Failed(
                            "server closed the control stream before completing the handshake".to_string(),
                        );
                    }
                    Err(err) => return establish_outcome_for_read_error(connection, err),
                }
            }
            reason = connection.closed() => return outcome_from_close(reason),
            code = pair_rx.recv(), if pairing => {
                match code {
                    Some(code) => {
                        if let Err(err) = send_command(send, &Command::Pair { code }).await {
                            return EstablishOutcome::Failed(format!("failed to send pairing code: {err}"));
                        }
                    }
                    None => return EstablishOutcome::Closed,
                }
            }
            _ = &mut *cancel_rx => {
                connection.close(0u32.into(), b"client disconnect");
                return EstablishOutcome::Closed;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    addr: SocketAddr,
    identity: ClientIdentity,
    verifier: Arc<TofuVerifier>,
    tofu_store: Option<TofuStore>,
    display_name: String,
    target_label: Option<String>,
    proto_ver: u16,
    state: Arc<Mutex<ClientSessionState>>,
    mirror: Arc<Mutex<Option<ClientMirror>>>,
    audio_out: AudioOut,
    audio_stats: AudioStats,
    mut pair_rx: mpsc::UnboundedReceiver<String>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let (endpoint, connection) =
        match client::connect_with_verifier(addr, &identity, verifier.clone()).await {
            Ok(pair) => pair,
            Err(err) => {
                set_state(
                    &state,
                    ClientSessionState::Failed {
                        reason: err.to_string(),
                    },
                );
                return;
            }
        };

    let (mut send, mut recv) = match connection.open_bi().await {
        Ok(pair) => pair,
        Err(err) => {
            set_state(
                &state,
                ClientSessionState::Failed {
                    reason: format!("failed to open control stream: {err}"),
                },
            );
            endpoint.close(0u32.into(), b"control stream open failed");
            return;
        }
    };
    let mut decoder = FrameDecoder::new();

    if let Err(err) = send_command(
        &mut send,
        &Command::Hello {
            proto_ver,
            name: display_name,
            kind: ClientKind::Desktop,
        },
    )
    .await
    {
        set_state(
            &state,
            ClientSessionState::Failed {
                reason: format!("failed to send Hello: {err}"),
            },
        );
        return;
    }

    let outcome = establish(
        &mut send,
        &mut recv,
        &mut decoder,
        &connection,
        &mut pair_rx,
        &mut cancel_rx,
        &state,
    )
    .await;

    let (sample_rate, clock) = match outcome {
        EstablishOutcome::Connected {
            sample_rate,
            clock,
            snapshot,
            first_pairing,
        } => {
            if first_pairing {
                if let (Some(store), Some(fingerprint)) =
                    (&tofu_store, verifier.observed_fingerprint_hex())
                {
                    let label = target_label.clone().unwrap_or_else(|| addr.to_string());
                    store.remember(fingerprint, label);
                }
            }
            // Seed the mirror from `Welcome`'s snapshot (TODO M4.5) --
            // canonically ordered already (the server only ever publishes
            // via `mictrace_core::wire::build_state_snapshot`), so no
            // re-sort is needed here.
            *mirror.lock().unwrap_or_else(|p| p.into_inner()) = Some(ClientMirror::seed(snapshot));
            (sample_rate, clock)
        }
        EstablishOutcome::Closed => {
            set_state(&state, ClientSessionState::Closed);
            return;
        }
        EstablishOutcome::Failed(reason) => {
            set_state(&state, ClientSessionState::Failed { reason });
            return;
        }
    };

    set_state(
        &state,
        ClientSessionState::Connected {
            server_name: target_label,
            sample_rate,
            clock,
        },
    );

    // Audio receive/jitter/decode pipeline (spec/03 §3.4, TODO M4.6): its
    // own task, on this same connection, from `Connected` onward -- it
    // reads QUIC *datagrams* (a separate channel from the *bidi stream*
    // this function's own loop below reads `Event`s off), so it can't
    // share this loop's `tokio::select!` without starving one side or the
    // other. Ends on its own once `connection.closed()` resolves, the same
    // event this function's own loop below also selects on.
    tokio::spawn(client_audio::run(
        connection.clone(),
        audio_out,
        audio_stats,
    ));

    // Post-handshake: `Event::Delta` gets applied to the mirror (TODO
    // M4.5); everything else (meters/timeline datagrams, `Alert`, `Ltc`,
    // `Pong`) is still just logged — that consumption is M4.6/M4.7/M4.8's
    // job — until the connection ends or the operator disconnects.
    loop {
        tokio::select! {
            frame = read_event(&mut recv, &mut decoder) => {
                match frame {
                    Ok(Some(Event::Delta(delta))) => {
                        match delta.decode() {
                            Ok(payload) => {
                                if let Some(mirror) = mirror.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                                    mirror.apply_delta(payload);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "malformed StateDelta payload; ignoring");
                            }
                        }
                    }
                    Ok(Some(event)) => {
                        tracing::debug!(?event, "received event (consumption not yet wired, TODO M4.6/M4.7/M4.8)");
                    }
                    Ok(None) => {
                        set_state(&state, ClientSessionState::Closed);
                        return;
                    }
                    Err(err) => {
                        set_state(&state, state_for_read_error(&connection, err));
                        return;
                    }
                }
            }
            reason = connection.closed() => {
                set_state(&state, handle_closed(reason));
                return;
            }
            _ = &mut cancel_rx => {
                connection.close(0u32.into(), b"client disconnect");
                set_state(&state, ClientSessionState::Closed);
                return;
            }
        }
    }
}

/// Internal-only, never surfaced past `run`/`establish` as anything but a
/// `String` reason folded into `ClientSessionState::Failed` — same "never
/// escapes this module as a real error type" shape as `net::connection`'s
/// `ConnectionTaskError`.
#[derive(Debug, Error)]
enum ControlStreamError {
    #[error("control-stream write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("control-stream read error: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("control-stream frame error: {0}")]
    Frame(#[from] mictrace_proto::ProtoError),
}

async fn send_command(
    send: &mut quinn::SendStream,
    command: &Command,
) -> Result<(), ControlStreamError> {
    let payload = command.encode().map_err(ControlStreamError::Frame)?;
    let framed = encode_frame(&payload).map_err(ControlStreamError::Frame)?;
    send.write_all(&framed).await?;
    Ok(())
}

/// Pulls bytes off `recv` until the `FrameDecoder` yields a complete
/// `Event`, `Ok(None)` at a clean stream end, or an error — the client-side
/// mirror of `net::connection::read_frame`.
async fn read_event(
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
) -> Result<Option<Event>, ControlStreamError> {
    loop {
        if let Some(frame) = decoder.next_frame().map_err(ControlStreamError::Frame)? {
            return Ok(Some(
                Event::decode(&frame).map_err(ControlStreamError::Frame)?,
            ));
        }
        let mut buf = [0u8; READ_BUF_SIZE];
        match recv.read(&mut buf).await? {
            Some(n) => decoder.push(&buf[..n]),
            None => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_close_code_covers_every_defined_code() {
        assert_eq!(
            describe_close_code(1),
            Some("the server requires a newer client version than this build")
        );
        assert!(describe_close_code(2)
            .unwrap()
            .contains("protocol violation"));
        assert!(describe_close_code(3).unwrap().contains("pairing failed"));
        assert!(describe_close_code(4).unwrap().contains("revoked"));
    }

    #[test]
    fn describe_close_code_is_none_for_shutdown_and_unknown_codes() {
        assert_eq!(describe_close_code(0), None);
        assert_eq!(describe_close_code(99), None);
    }

    #[test]
    fn resolve_verifier_pins_when_the_advertised_fingerprint_is_already_known() {
        let store = TofuStore::load_or_default_at(None);
        store.remember("abc123".into(), "FOH Server".into());
        let verifier = resolve_verifier(Some("abc123"), &store);
        assert!(verifier.is_pinned());
    }

    #[test]
    fn resolve_verifier_falls_back_to_first_use_for_an_unknown_advertised_fingerprint() {
        let store = TofuStore::load_or_default_at(None);
        let verifier = resolve_verifier(Some("never-seen"), &store);
        assert!(!verifier.is_pinned());
    }

    #[test]
    fn resolve_verifier_is_always_first_use_for_manual_entry() {
        let store = TofuStore::load_or_default_at(None);
        store.remember("abc123".into(), "FOH Server".into());
        // No advertised fingerprint (manual `host:port` entry, spec/03
        // §3.1) — must never consult the store, even though it happens to
        // already know a fingerprint.
        let verifier = resolve_verifier(None, &store);
        assert!(!verifier.is_pinned());
    }
}

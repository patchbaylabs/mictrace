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

use mictrace_proto::{encode_frame, ClientKind, Command, Event, FrameDecoder};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::net::client::{self, ClientIdentity};
use crate::net::tofu::{TofuStore, TofuVerifier};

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
    pair_tx: mpsc::UnboundedSender<String>,
    cancel_tx: Option<oneshot::Sender<()>>,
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
        let (pair_tx, pair_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();

        let state_for_task = state.clone();
        runtime.spawn(run(
            addr,
            identity,
            verifier,
            tofu_store,
            display_name,
            target_label,
            proto_ver,
            state_for_task,
            pair_rx,
            cancel_rx,
        ));

        Ok(Self {
            runtime: Some(runtime),
            state,
            pair_tx,
            cancel_tx: Some(cancel_tx),
        })
    }

    /// A point-in-time snapshot — cheap to call every UI frame, never holds
    /// a lock across a paint (same convention as `ClientRegistry::snapshot`).
    pub fn state(&self) -> ClientSessionState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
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
                    Ok(Some(Event::Welcome { sample_rate, clock, .. })) => {
                        return EstablishOutcome::Connected { sample_rate, clock, first_pairing: pairing };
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

    // Post-handshake: log and ignore every further `Event` (this module's
    // doc comment — state-sync/meters/audio consumption is M4.5/M4.8's
    // job) until the connection ends or the operator disconnects.
    loop {
        tokio::select! {
            frame = read_event(&mut recv, &mut decoder) => {
                match frame {
                    Ok(Some(event)) => {
                        tracing::debug!(?event, "received event (dispatch not yet wired, TODO M4.5/M4.8)");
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

//! Per-connection handling (spec/03-network-protocol.md §3.2 "Control:
//! bidi stream 0", §3.3's handshake, §3.7's failure behavior, §3.1's
//! pairing gate). Runs entirely on `net`'s dedicated tokio runtime
//! (spec/01-architecture.md's [T3]) — one task per connected client.
//!
//! Every failure in here is scoped to the one connection that produced it:
//! a malformed frame, a version mismatch, a dropped stream, all just end
//! this task and clean up the registry entry. Nothing here can propagate an
//! error anywhere that would affect another client or the server as a
//! whole — that's the point of [`ConnectionTaskError`] being private to
//! this module and only ever logged, never returned past `handle_connection`
//! to its caller as anything but a log line.

use std::sync::Arc;
use std::time::Duration;

use mictrace_proto::{encode_frame, ClientKind, Command, Event, FrameDecoder};
use rustls::pki_types::CertificateDer;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::net::history;
use crate::net::inbox::CommandInbox;
use crate::net::pairing::{PairedClientsStore, PendingPairings};
use crate::net::peer_cert::spki_fingerprint_hex;
use crate::net::registry::ClientId;
use crate::net::session::SessionHub;
use crate::net::snapshot::SharedSnapshot;
use crate::net::uni_stream;

/// QUIC application-level close codes this server sends back to a refused
/// client (spec/03 §3.3's versioning paragraph, §3.7's failure behavior),
/// plus the one it closes the whole endpoint with at shutdown
/// (`net::NetworkServer::shutdown`). Not meaningful to anything but this
/// codebase — no registry/IANA scheme to match, just distinct small
/// integers so a packet capture can tell them apart. `pub` (not
/// `pub(crate)`): `REVOKED` is also `mictrace-desktop`'s Settings→Network
/// Revoke button's close code
/// (`ClientRegistry::close_by_fingerprint`'s caller).
pub mod close_code {
    pub const SERVER_SHUTDOWN: u32 = 0;
    pub const VERSION_TOO_OLD: u32 = 1;
    pub const PROTOCOL_VIOLATION: u32 = 2;
    /// Wrong pairing code three times, the pairing wait timed out, or the
    /// operator canceled the pending request from Settings→Network
    /// (spec/03 §3.1, TODO M4.3).
    pub const PAIRING_FAILED: u32 = 3;
    /// The operator revoked this client from Settings→Network while it was
    /// still connected (`registry::ClientRegistry::close_by_fingerprint`).
    pub const REVOKED: u32 = 4;
    /// The server could not enqueue an audio-state `Welcome`/`ReplayConfig`
    /// for this client (its bounded outbound queue was full, spec/03 §3.3
    /// "Audio state rides `Welcome`"). Retryable: the client reconnects and
    /// gets a fresh handshake that matches the server's real audio state.
    pub const RESYNC: u32 = 5;
}

/// Read buffer size for draining a client's control stream into the
/// `FrameDecoder`. Generous relative to a single `Command` (none of which
/// carry bulk data — that's `RequestReplay`'s dedicated uni stream, spec/03
/// §3.2) without being large enough to matter for per-connection memory at
/// up to 4 clients.
const READ_BUF_SIZE: usize = 8 * 1024;

/// How long a connection may sit parked waiting for the operator to read a
/// six-digit code and the far end's operator to type it in (spec/03 §3.1,
/// TODO M4.3's "generous timeout") — long enough that a tech walking across
/// a venue to read a projector/monitor the code is on isn't a real
/// constraint, short enough that a connection that's never going to pair
/// doesn't park a slot indefinitely.
const PAIRING_TIMEOUT: Duration = Duration::from_secs(60);

/// Three wrong codes and the connection is refused (spec/03 §3.1's implied
/// "generous timeout," not "unlimited guesses") — a six-digit code has a
/// million possible values, so this is about giving a fumbling human a
/// couple of retries, not meaningfully resisting a brute-force attempt (an
/// attacker on the LAN already has to win the race against the timeout
/// too).
const MAX_PAIR_ATTEMPTS: u8 = 3;

/// Per-server state every connection task shares. Anything bound to an
/// audio session (sample rate, sample clock, taps, replay, history) lives in
/// `hub` (`net::session`), because the server outlives audio sessions;
/// `Welcome`/`Pong` read it from there. `paired`/`pending` back the M4.3
/// pairing gate below.
pub(crate) struct ConnectionContext {
    pub hub: Arc<SessionHub>,
    pub paired: PairedClientsStore,
    pub pending: PendingPairings,
    /// Where every decoded post-handshake `Command` (barring `Ping`) lands
    /// for `mictrace-desktop`'s UI thread to dispatch (spec/04 §4.6, TODO
    /// M4.5) — see [`CommandInbox`]'s module doc comment.
    pub inbox: CommandInbox,
    /// The latest full state the UI thread has published — a connection's
    /// first `Welcome` carries it (TODO M4.5).
    pub latest_snapshot: SharedSnapshot,
}

/// Internal-only: never escapes this module as a real error value (see the
/// module doc comment) — every variant is logged via `tracing::warn` at its
/// call site and treated as "this one connection is done."
#[derive(Debug, Error)]
enum ConnectionTaskError {
    #[error("connection failed before completing its handshake: {0}")]
    Connect(#[from] quinn::ConnectionError),
    #[error("control-stream read error: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("control-stream write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("control-stream frame error: {0}")]
    Frame(#[from] mictrace_proto::ProtoError),
}

/// The outcome of a connection's pairing wait (this module's `pair_gate`
/// helper) — private to this module, just a cleaner match target than
/// threading a `bool`/`Option` combination back through several call sites.
enum PairingOutcome {
    /// Correct code typed within the attempt/timeout budget.
    Success,
    /// `MAX_PAIR_ATTEMPTS` wrong codes in a row.
    WrongCodeExhausted,
    /// Nothing resolved the pairing within `PAIRING_TIMEOUT`.
    TimedOut,
    /// The operator hit Cancel on Settings→Network's pending-request row.
    Canceled,
    /// The peer closed the control stream itself before pairing resolved.
    PeerClosed,
}

/// Handles one client end to end: accepts the connection, reads its control
/// stream's first frame as the handshake, gates on pairing (spec/03 §3.1),
/// then (if accepted) loops replying to `Ping`/logging every other
/// `Command` until the connection ends.
pub(crate) async fn handle_connection(incoming: quinn::Incoming, ctx: Arc<ConnectionContext>) {
    let remote_addr = incoming.remote_address();
    if let Err(err) = handle_connection_inner(incoming, ctx).await {
        tracing::warn!(%remote_addr, error = %err, "client connection ended with an error");
    }
}

async fn handle_connection_inner(
    incoming: quinn::Incoming,
    ctx: Arc<ConnectionContext>,
) -> Result<(), ConnectionTaskError> {
    let connection = incoming.await?;
    let remote_addr = connection.remote_address();
    let (mut send, mut recv) = connection.accept_bi().await?;
    let mut decoder = FrameDecoder::new();

    let Some(frame) = read_frame(&mut recv, &mut decoder).await? else {
        tracing::debug!(%remote_addr, "control stream closed before a handshake arrived");
        return Ok(());
    };

    let command = match Command::decode(&frame) {
        Ok(command) => command,
        Err(err) => {
            tracing::warn!(%remote_addr, error = %err, "first control-stream message didn't decode; refusing");
            connection.close(
                close_code::PROTOCOL_VIOLATION.into(),
                b"malformed first message, expected Hello",
            );
            return Ok(());
        }
    };

    let (proto_ver, name, kind) = match command {
        Command::Hello {
            proto_ver,
            name,
            kind,
        } => (proto_ver, name, kind),
        other => {
            tracing::warn!(%remote_addr, command = ?other, "first control-stream message wasn't Hello; refusing");
            connection.close(
                close_code::PROTOCOL_VIOLATION.into(),
                b"first control-stream message must be Hello",
            );
            return Ok(());
        }
    };

    if proto_ver < mictrace_proto::PROTO_VER {
        tracing::warn!(
            %remote_addr,
            client_proto_ver = proto_ver,
            server_min_proto_ver = mictrace_proto::PROTO_VER,
            "client proto_ver too old; refusing"
        );
        let reason = format!(
            "server requires proto_ver >= {}, client offered {proto_ver}",
            mictrace_proto::PROTO_VER
        );
        connection.close(close_code::VERSION_TOO_OLD.into(), reason.as_bytes());
        return Ok(());
    }

    // --- M4.3 pairing gate (spec/03 §3.1) ---
    // The client cert's SPKI fingerprint (`net::identity::ServerIdentity::
    // quinn_server_config`'s doc comment covers why the TLS layer accepts
    // any cert and trust is decided here instead) is this codebase's
    // stable, unspoofable per-client identifier — `Hello`'s `name` is
    // trivially spoofable, so pairing/permissions are never keyed on it.
    let Some(peer_certs) = connection
        .peer_identity()
        .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
    else {
        tracing::warn!(%remote_addr, "connection completed with no client certificate; refusing");
        connection.close(
            close_code::PROTOCOL_VIOLATION.into(),
            b"missing client certificate",
        );
        return Ok(());
    };
    let Some(cert) = peer_certs.first() else {
        tracing::warn!(%remote_addr, "client presented an empty certificate chain; refusing");
        connection.close(
            close_code::PROTOCOL_VIOLATION.into(),
            b"empty client certificate chain",
        );
        return Ok(());
    };
    let fingerprint_hex = match spki_fingerprint_hex(cert) {
        Ok(hex) => hex,
        Err(err) => {
            tracing::warn!(%remote_addr, error = %err, "failed to parse client certificate; refusing");
            connection.close(
                close_code::PROTOCOL_VIOLATION.into(),
                b"unparseable client certificate",
            );
            return Ok(());
        }
    };

    if ctx.paired.is_paired(&fingerprint_hex) {
        // Silent reconnect (spec/03 §3.1) — refresh the stored name/kind
        // (an operator's permission edits are untouched, see
        // `PairedClientsStore::touch`'s doc comment) and fall straight
        // through to `Welcome` below.
        ctx.paired.touch(&fingerprint_hex, name.clone(), kind);
        tracing::debug!(%remote_addr, client = %name, "known client reconnected; silent pairing");
    } else {
        let outcome = pair_gate(
            &mut send,
            &mut recv,
            &mut decoder,
            &ctx,
            &name,
            kind,
            remote_addr,
        )
        .await?;
        match outcome {
            PairingOutcome::Success => {
                ctx.paired.pair(fingerprint_hex.clone(), name.clone(), kind);
                tracing::info!(%remote_addr, client = %name, "client paired");
            }
            PairingOutcome::PeerClosed => {
                tracing::debug!(%remote_addr, "control stream closed during pairing");
                return Ok(());
            }
            PairingOutcome::WrongCodeExhausted
            | PairingOutcome::TimedOut
            | PairingOutcome::Canceled => {
                let reason: &[u8] = match outcome {
                    PairingOutcome::WrongCodeExhausted => b"wrong pairing code too many times",
                    PairingOutcome::TimedOut => b"pairing timed out",
                    PairingOutcome::Canceled => b"pairing canceled by operator",
                    PairingOutcome::Success | PairingOutcome::PeerClosed => unreachable!(),
                };
                tracing::info!(%remote_addr, client = %name, reason = %String::from_utf8_lossy(reason), "pairing failed; refusing");
                connection.close(close_code::PAIRING_FAILED.into(), reason);
                return Ok(());
            }
        }
    }

    // The first `Welcome` (and `ReplayConfig`) is built from the session
    // state read atomically here, written straight to the stream, and only
    // then is the client registered. `hub.register` compares the view's
    // generation with the current one: if audio started or stopped in
    // between, it enqueues a correcting `Welcome` (`net::session`'s module
    // doc comment).
    let view = ctx.hub.welcome_view();
    let welcome = Event::Welcome {
        // The latest snapshot the UI thread published (TODO M4.5);
        // `StateSnapshot::default()` only until its first publish.
        snapshot: ctx.latest_snapshot.get(),
        sample_rate: view.sample_rate,
        clock: view.clock,
        audio_running: view.audio_running(),
    };
    send_frame(&mut send, &welcome).await?;

    // spec/03 §3.2 "Per-client replay transport" (TODO M4.14): sent right
    // after every `Welcome`, so the client can size its history rings/scrub
    // geometry to this session's actual replay window (0 while audio is
    // stopped).
    send_frame(
        &mut send,
        &Event::ReplayConfig {
            window_secs: view.replay_window_secs,
        },
    )
    .await?;

    // spec/03 §3.2 "Replay bulk transfer + history backfill" (TODO M4.15):
    // built only after a connection's *first* `Welcome`, and only if that
    // `Welcome` reported audio running (nothing to send while stopped; a
    // `Welcome` re-sent at attach follows a session with no history yet).
    // Sent from its own spawned task after registration so a large backfill
    // (spec/03: ~4.6 MB at the 128-channel ceiling) never delays
    // `control_loop`.
    let backfill = view
        .history
        .as_ref()
        .map(|(waveforms, timeline)| history::build(waveforms, timeline));

    let registration = ctx.hub.register(
        name.clone(),
        kind,
        remote_addr,
        fingerprint_hex,
        connection.clone(),
        view.generation,
    );
    let id = registration.id;
    tracing::info!(client = %name, %remote_addr, ?kind, "client connected");

    if let (Some(body), true) = (backfill, registration.first_welcome_current) {
        let backfill_connection = connection.clone();
        let window_secs = view.replay_window_secs;
        tokio::spawn(async move {
            uni_stream::send_history_backfill(&backfill_connection, window_secs, &body).await;
        });
    }

    let result = control_loop(
        &mut send,
        &mut recv,
        &mut decoder,
        &connection,
        id,
        &name,
        &ctx,
        registration.outbound_rx,
    )
    .await;

    ctx.hub.unregister(id);
    tracing::info!(client = %name, %remote_addr, "client disconnected");

    result
}

/// Runs the pairing dialog for an unrecognized client (spec/03 §3.1): sends
/// `Event::PairRequired`, then waits up to `PAIRING_TIMEOUT` for either the
/// right `Command::Pair { code }` (up to `MAX_PAIR_ATTEMPTS` wrong guesses
/// tolerated along the way), an operator-side cancel from Settings→Network,
/// or the peer giving up and closing the stream itself. Registers/
/// unregisters the pending entry in `ctx.pending` around the wait so
/// Settings→Network can render it live — removed on *every* exit path,
/// matching `PendingPairings::remove`'s doc comment.
#[allow(clippy::too_many_arguments)]
async fn pair_gate(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
    ctx: &ConnectionContext,
    name: &str,
    kind: ClientKind,
    remote_addr: std::net::SocketAddr,
) -> Result<PairingOutcome, ConnectionTaskError> {
    let code = generate_pairing_code();
    let (pending_id, mut cancel_rx) =
        ctx.pending
            .insert(name.to_string(), kind, remote_addr, code.clone());
    tracing::info!(%remote_addr, client = %name, code = %code, "new client requires pairing");

    send_frame(send, &Event::PairRequired).await?;

    let wait = async {
        let mut attempts: u8 = 0;
        loop {
            tokio::select! {
                frame = read_frame(recv, decoder) => {
                    let Some(bytes) = frame? else {
                        return Ok(PairingOutcome::PeerClosed);
                    };
                    match Command::decode(&bytes) {
                        Ok(Command::Pair { code: typed }) => {
                            if typed == code {
                                return Ok(PairingOutcome::Success);
                            }
                            attempts += 1;
                            tracing::info!(%remote_addr, client = %name, attempts, "wrong pairing code");
                            if attempts >= MAX_PAIR_ATTEMPTS {
                                return Ok(PairingOutcome::WrongCodeExhausted);
                            }
                        }
                        Ok(other) => {
                            tracing::debug!(%remote_addr, client = %name, command = ?other, "ignoring non-Pair command while pairing");
                        }
                        Err(err) => return Err(ConnectionTaskError::from(err)),
                    }
                }
                _ = &mut cancel_rx => {
                    return Ok(PairingOutcome::Canceled);
                }
            }
        }
    };

    let outcome = match tokio::time::timeout(PAIRING_TIMEOUT, wait).await {
        Ok(result) => result,
        Err(_elapsed) => Ok(PairingOutcome::TimedOut),
    };
    ctx.pending.remove(pending_id);
    outcome
}

/// Zero-padded six digits (spec/03 §3.1: "first connection shows a
/// six-digit code on the server"). `rand::random_range` rather than a
/// hand-rolled `% 1_000_000` — sidesteps the classic modulo-bias footgun,
/// immaterial at this range but this is the one obviously-correct way to
/// write it anyway.
fn generate_pairing_code() -> String {
    format!("{:06}", rand::random_range(0..1_000_000u32))
}

/// Runs after a successful handshake: replies to `Ping` directly (clock
/// sync — `ctx.hub.server_clock()`: the attached session's clock, 0 while
/// detached), hands
/// every other
/// decoded `Command` to `ctx.inbox` for the UI thread to dispatch (spec/04
/// §4.6 — permission checks against `client_id` (TODO M4.9) happen at that
/// dispatch, not here, see `MictraceApp::dispatch_command`'s `CommandOrigin`
/// doc comment for the exact insertion point), and drains `outbound_rx`
/// (this client's bounded
/// event queue, fed by `ClientRegistry::send_event`/`broadcast_event`) into
/// the control stream — until the connection closes or the stream produces
/// an unrecoverable error.
#[allow(clippy::too_many_arguments)]
async fn control_loop(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
    connection: &quinn::Connection,
    client_id: ClientId,
    client_name: &str,
    ctx: &ConnectionContext,
    mut outbound_rx: mpsc::Receiver<Event>,
) -> Result<(), ConnectionTaskError> {
    // Guards the `outbound_rx.recv()` arm below: once the sending half is
    // gone, `recv()` resolves to `None` *immediately* on every poll rather
    // than pending, which would otherwise turn that `select!` arm into a
    // busy-loop. Shouldn't happen in practice (the sender only lives in
    // this connection's own registry `Entry`, which nothing removes before
    // this task itself returns) but this keeps that theoretical case cheap
    // rather than pegging a tokio worker.
    let mut outbound_closed = false;
    loop {
        tokio::select! {
            frame = read_frame(recv, decoder) => {
                let Some(bytes) = frame? else {
                    tracing::debug!(client = %client_name, "control stream closed by peer");
                    return Ok(());
                };
                match Command::decode(&bytes) {
                    Ok(Command::Ping { t }) => {
                        let pong = Event::Pong {
                            t,
                            server_clock: ctx.hub.server_clock(),
                        };
                        send_frame(send, &pong).await?;
                    }
                    Ok(other) => {
                        // The network runtime never mutates application
                        // state itself (spec/04 §4.6) -- just hand this off
                        // to the UI thread's dispatcher.
                        ctx.inbox.push(client_id, other);
                    }
                    Err(err) => {
                        tracing::warn!(client = %client_name, error = %err, "malformed control-stream frame; dropping connection");
                        return Ok(());
                    }
                }
            }
            event = outbound_rx.recv(), if !outbound_closed => {
                match event {
                    Some(event) => send_frame(send, &event).await?,
                    None => {
                        tracing::debug!(client = %client_name, "outbound event sender dropped unexpectedly");
                        outbound_closed = true;
                    }
                }
            }
            reason = connection.closed() => {
                tracing::debug!(client = %client_name, %reason, "connection closed");
                return Ok(());
            }
        }
    }
}

/// Pulls bytes off `recv` until the `FrameDecoder` yields a complete frame,
/// `Ok(None)` at a clean stream end, or an error. Tolerant of the frame
/// arriving split across arbitrarily many reads (`FrameDecoder`'s own
/// contract) — a QUIC stream, like TCP, gives no delivery-boundary
/// guarantee matching application message boundaries.
async fn read_frame(
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
) -> Result<Option<Vec<u8>>, ConnectionTaskError> {
    loop {
        if let Some(frame) = decoder.next_frame()? {
            return Ok(Some(frame));
        }
        let mut buf = [0u8; READ_BUF_SIZE];
        match recv.read(&mut buf).await? {
            Some(n) => decoder.push(&buf[..n]),
            None => return Ok(None),
        }
    }
}

async fn send_frame(
    send: &mut quinn::SendStream,
    event: &Event,
) -> Result<(), ConnectionTaskError> {
    let payload = event.encode()?;
    let framed = encode_frame(&payload)?;
    send.write_all(&framed).await?;
    Ok(())
}

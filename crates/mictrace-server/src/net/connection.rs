//! Per-connection handling (spec/03-network-protocol.md §3.2 "Control:
//! bidi stream 0", §3.3's handshake, §3.7's failure behavior). Runs
//! entirely on `net`'s dedicated tokio runtime (spec/01-architecture.md's
//! [T3]) — one task per connected client.
//!
//! Every failure in here is scoped to the one connection that produced it:
//! a malformed frame, a version mismatch, a dropped stream, all just end
//! this task and clean up the registry entry. Nothing here can propagate an
//! error anywhere that would affect another client or the server as a
//! whole — that's the point of [`ConnectionTaskError`] being private to
//! this module and only ever logged, never returned past `handle_connection`
//! to its caller as anything but a log line.

use std::sync::Arc;

use mictrace_proto::{encode_frame, Command, Event, FrameDecoder, StateSnapshot};
use thiserror::Error;

use crate::net::registry::ClientRegistry;
use crate::net::ClockSource;

/// QUIC application-level close codes this server sends back to a refused
/// client (spec/03 §3.3's versioning paragraph, §3.7's failure behavior),
/// plus the one it closes the whole endpoint with at shutdown
/// (`net::NetworkServer::shutdown`). Not meaningful to anything but this
/// codebase — no registry/IANA scheme to match, just distinct small
/// integers so a packet capture can tell them apart.
pub(crate) mod close_code {
    pub const SERVER_SHUTDOWN: u32 = 0;
    pub const VERSION_TOO_OLD: u32 = 1;
    pub const PROTOCOL_VIOLATION: u32 = 2;
}

/// Read buffer size for draining a client's control stream into the
/// `FrameDecoder`. Generous relative to a single `Command` (none of which
/// carry bulk data — that's `RequestReplay`'s dedicated uni stream, spec/03
/// §3.2) without being large enough to matter for per-connection memory at
/// up to 4 clients.
const READ_BUF_SIZE: usize = 8 * 1024;

/// What `Welcome`/`Pong`'s clock/sample-rate fields come from for this
/// connection's lifetime. A trait object (`ClockSource`) rather than a
/// concrete tick-thread handle: see `net`'s module doc for why this module
/// deliberately doesn't depend on `engine_thread`.
pub(crate) struct ConnectionContext {
    pub sample_rate: u32,
    pub clock: Arc<dyn ClockSource>,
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

/// Handles one client end to end: accepts the connection, reads its control
/// stream's first frame as the handshake, then (if accepted) loops replying
/// to `Ping`/logging every other `Command` until the connection ends.
///
/// **M4.3 pairing insertion point**: the six-digit-code pairing gate and
/// client TOFU check belong right after the `proto_ver` check below and
/// before `Welcome` is sent — an unpaired/unrecognized client should be
/// parked or refused there instead of falling through to acceptance. M4.2
/// deliberately accepts every version-valid `Hello` unconditionally; look
/// for the doc comment marking that exact spot inline below.
pub(crate) async fn handle_connection(
    incoming: quinn::Incoming,
    registry: ClientRegistry,
    ctx: Arc<ConnectionContext>,
) {
    let remote_addr = incoming.remote_address();
    if let Err(err) = handle_connection_inner(incoming, registry, ctx).await {
        tracing::warn!(%remote_addr, error = %err, "client connection ended with an error");
    }
}

async fn handle_connection_inner(
    incoming: quinn::Incoming,
    registry: ClientRegistry,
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

    // --- M4.3 pairing insertion point ---
    // Every version-valid `Hello` is accepted unconditionally in M4.2. Once
    // M4.3 lands, this is where it belongs: check the client's cert
    // fingerprint against the server's paired-clients store; if unpaired,
    // display the six-digit code and either wait here for the operator to
    // confirm it (parking this task) or refuse the connection outright if
    // pairing mode isn't active. Only a paired (or freshly-paired) client
    // should ever reach the `Welcome` below.

    let welcome = Event::Welcome {
        // M4.5's job to populate for real (spec/03 §3.3: "full StateSnapshot
        // on join"). `StateSnapshot::default()` is empty-but-valid — every
        // field is a `Vec`, so a client that renders "0 channels, 0 alerts"
        // right after connecting is showing the truth, not a broken state.
        snapshot: StateSnapshot::default(),
        sample_rate: ctx.sample_rate,
        clock: ctx.clock.now(),
    };
    send_frame(&mut send, &welcome).await?;

    let id = registry.insert(name.clone(), kind, remote_addr, connection.clone());
    tracing::info!(client = %name, %remote_addr, ?kind, "client connected");

    let result = control_loop(&mut send, &mut recv, &mut decoder, &connection, &name, &ctx).await;

    registry.remove(id);
    tracing::info!(client = %name, %remote_addr, "client disconnected");

    result
}

/// Runs after a successful handshake: replies to `Ping`, logs (but doesn't
/// yet dispatch — M4.5/M4.9's job) every other `Command`, until the
/// connection closes or the stream produces an unrecoverable error.
async fn control_loop(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
    connection: &quinn::Connection,
    client_name: &str,
    ctx: &ConnectionContext,
) -> Result<(), ConnectionTaskError> {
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
                            server_clock: ctx.clock.now(),
                        };
                        send_frame(send, &pong).await?;
                    }
                    Ok(other) => {
                        // Dispatch (state mutation -> StateDelta broadcast,
                        // permission checks) lands M4.5/M4.9. For now every
                        // other Command decodes correctly and is logged,
                        // matching the "leave the match arm structure
                        // ready" scope cut.
                        tracing::debug!(client = %client_name, command = ?other, "received command (dispatch not yet wired)");
                    }
                    Err(err) => {
                        tracing::warn!(client = %client_name, error = %err, "malformed control-stream frame; dropping connection");
                        return Ok(());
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

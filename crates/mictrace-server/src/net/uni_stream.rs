//! Uni-stream senders (spec/03-network-protocol.md §3.2 "Replay bulk
//! transfer + history backfill", TODO M4.15 — the first uni streams in the
//! protocol). Both kinds open a fresh QUIC uni stream on the target
//! client's connection, write a length-prefixed [`UniStreamHeader`]
//! (`mictrace_proto::encode_uni_stream_header`), then the raw payload it
//! describes, and finish the stream — see `mictrace_proto::framing`'s
//! module doc comment for the exact wire shape.
//!
//! - [`send_replay_audio`]: reply to `Command::RequestReplay`, spawned by
//!   `net::NetworkServer::request_replay` on this server's own T3 runtime
//!   (never the tick thread) — the range clamp against `ReplayReader::
//!   valid_range` and every `read_at` call happen right here.
//! - [`send_history_backfill`]: server-initiated, once, right after
//!   `Welcome`/`Event::ReplayConfig` of a connection that connected while
//!   audio was running — `net::connection::handle_connection_inner` spawns
//!   this from `history::build`'s snapshot.
//!
//! - [`send_actor_photo`]: reply to `Command::RequestActorPhoto`, spawned by
//!   `net::NetworkServer::send_actor_photo` with already-encoded bytes.
//!
//! Every failure in here (stream open, header/body encode, a write) is
//! logged and just ends the send — same "scoped to this one attempt, never
//! propagated" discipline `net::connection`/`net::audio_encode` already
//! use elsewhere in this crate: a failed replay export or backfill has no
//! recovery path but "ask again" (a fresh `Command::RequestReplay`, or the
//! client's own next reconnect for backfill), never a reason to tear down
//! the whole connection.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use mictrace_engine::replay::ReplayReader;
use mictrace_proto::{encode_uni_stream_header, ChannelId, HistoryBackfillBody, UniStreamHeader};

/// Chunk size (in samples) for streaming `ReplayAudio`'s raw i16 LE
/// payload — generous relative to a single QUIC send without holding an
/// entire worst-case 300 s export (~28.8 MB) in memory as one `Vec` at
/// once.
const REPLAY_CHUNK_SAMPLES: usize = 16 * 1024;

/// Safety margin (in samples) added past `ReplayReader::valid_range().start`
/// before the clamp is written into the `ReplayAudio` header — ~250 ms at
/// 48 kHz. `valid_range()` is a snapshot; the live writer keeps appending
/// (every engine tick) between that snapshot and this task's first
/// `read_at` call (an `await`-separated `open_uni`/header-write sits in
/// between), so clamping to exactly `valid.start` puts the very first read
/// on the ring's continuously-aging edge — `read_at` discards (returns 0,
/// its own doc comment's "torn-read discard") the instant the writer has
/// advanced past it, producing a header that promises samples and a 0-byte
/// payload despite the ring genuinely holding close to the full window.
/// Padding the clamp forward by a few engine ticks' worth of samples keeps
/// the first read comfortably inside the ring's currently-valid window
/// even after the writer advances a bit further while this task was
/// scheduled/awaiting.
const START_SAFETY_MARGIN_FRACTION: u32 = 4; // 1/4 second

/// Stream-level QUIC application error code this server resets a
/// `ReplayAudio` uni stream with when a newer `Command::RequestReplay` for
/// the same channel supersedes it mid-flight (spec/03 §3.2, TODO M4.15) —
/// a distinct small integer in the *stream* error-code space (`SendStream::
/// reset`'s `VarInt`), unrelated to `net::connection::close_code`'s
/// *connection*-level codes. The client's `handle_uni_stream` only cares
/// that the read ended in `Err` (a reset, not a clean `FIN`) — it never
/// inspects this value — so one constant covers every supersede.
const REPLAY_SUPERSEDED_STREAM_CODE: u32 = 1;

/// Opens a fresh uni stream on `connection`, clamps `requested` to
/// `reader.valid_range()` (spec/03 §3.2: "the server clamps the requested
/// range... the header's `start`/`samples` reflect the clamped truth, not
/// an echo of what was asked for"), writes the `ReplayAudio` header
/// followed by the clamped range's raw i16 LE mono samples (read via
/// `reader.read_at`, chunked so no single allocation holds the whole
/// export), and finishes the stream. A `requested` range that clamps to
/// empty (entirely outside what the ring still holds) still sends a
/// header — `samples: 0` is the clamped truth in that case, same as any
/// other clamp — and finishes the stream immediately after: the client's
/// pending-request table needs *something* to resolve on, or its export
/// UI sticks at "Requesting export…" forever (`write_replay_export_wav`'s
/// empty-samples arm exists specifically to turn this into a clean
/// user-visible failure).
///
/// `cancel` is checked before opening the stream, before the header write,
/// and once per chunk in the copy loop — set by `ClientRegistry::
/// supersede_replay_task` the moment a newer request for this same channel
/// lands (spec/03's "a newer request... supersedes"). Once observed, this
/// task resets the stream (`SendStream::reset`) rather than finishing it:
/// dropping the `SendStream` unreset would `finish()` on `Drop` (quinn
/// 0.11's `SendStream::Drop` impl), which the client can't distinguish
/// from a genuinely complete, short reply — a reset is the only signal
/// that tells `handle_uni_stream` to discard rather than store what
/// arrived.
pub(crate) async fn send_replay_audio(
    connection: quinn::Connection,
    channel: ChannelId,
    requested: Range<u64>,
    reader: &ReplayReader,
    cancel: Arc<AtomicBool>,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let valid = reader.valid_range();
    let margin = (reader.sample_rate() as u64 / START_SAFETY_MARGIN_FRACTION as u64).max(1);
    let safe_start = valid.start.saturating_add(margin).min(valid.end);
    let start = requested.start.max(safe_start);
    let end = requested.end.min(valid.end);
    let (start, samples) = if start >= end {
        tracing::debug!(
            channel,
            requested_start = requested.start,
            requested_end = requested.end,
            valid_start = valid.start,
            valid_end = valid.end,
            "RequestReplay range clamps to empty; sending a zero-sample header"
        );
        (requested.start.max(valid.start).min(valid.end), 0u64)
    } else {
        (start, end - start)
    };
    let header = UniStreamHeader::ReplayAudio {
        channel,
        start,
        samples,
        sample_rate: reader.sample_rate(),
    };

    let mut send = match connection.open_uni().await {
        Ok(send) => send,
        Err(err) => {
            tracing::debug!(channel, error = %err, "failed to open ReplayAudio uni stream");
            return;
        }
    };
    if cancel.load(Ordering::Relaxed) {
        let _ = send.reset(REPLAY_SUPERSEDED_STREAM_CODE.into());
        return;
    }
    let framed_header = match encode_uni_stream_header(&header) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(channel, error = %err, "failed to encode ReplayAudio header");
            return;
        }
    };
    if let Err(err) = send.write_all(&framed_header).await {
        tracing::debug!(channel, error = %err, "failed to write ReplayAudio header");
        return;
    }

    if samples == 0 {
        let _ = send.finish();
        return;
    }

    let mut cursor = start;
    let mut scratch = vec![0i16; REPLAY_CHUNK_SAMPLES];
    let mut bytes = Vec::with_capacity(REPLAY_CHUNK_SAMPLES * 2);
    while cursor < end {
        if cancel.load(Ordering::Relaxed) {
            tracing::debug!(channel, cursor, "ReplayAudio stream superseded; resetting");
            let _ = send.reset(REPLAY_SUPERSEDED_STREAM_CODE.into());
            return;
        }
        let take = ((end - cursor).min(REPLAY_CHUNK_SAMPLES as u64)) as usize;
        let out = &mut scratch[..take];
        let n = reader.read_at(cursor, out);
        if n == 0 {
            // Aged out of the ring mid-export (a live writer overwrote it
            // between the clamp above and this read) -- `read_at`'s own
            // doc comment: this is a torn-read discard, not a genuine
            // request for zero samples. Ending the stream early here still
            // leaves the client with a header promising `samples` but a
            // shorter payload than that; TODO M4.15's scope stops at
            // best-effort (a client re-request gets a fresh, re-clamped
            // header) rather than re-deriving and re-sending a corrected
            // header after the fact. Finished cleanly (not reset) --
            // `handle_uni_stream`'s shorter-than-promised handling treats
            // this the same as before, unchanged.
            tracing::debug!(
                channel,
                cursor,
                "replay range aged out of the ring mid-export; ending stream early"
            );
            break;
        }
        bytes.clear();
        for sample in &out[..n] {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        if let Err(err) = send.write_all(&bytes).await {
            tracing::debug!(channel, error = %err, "failed to write ReplayAudio chunk");
            return;
        }
        cursor += n as u64;
    }
    let _ = send.finish();
}

/// Opens a fresh uni stream on `connection` and writes the `HistoryBackfill`
/// header + `body`'s postcard-encoded bytes as the raw payload — sent once,
/// server-initiated, right after `Welcome`/`Event::ReplayConfig` (spec/03
/// §3.2). Same best-effort logging discipline as
/// [`send_replay_audio`](send_replay_audio) — a failure here just means one
/// client's cards/Timeline start flat and fill over real time instead of
/// immediately, never a dropped connection.
pub(crate) async fn send_history_backfill(
    connection: &quinn::Connection,
    window_secs: u32,
    body: &HistoryBackfillBody,
) {
    let header = UniStreamHeader::HistoryBackfill { window_secs };
    let framed_header = match encode_uni_stream_header(&header) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(error = %err, "failed to encode HistoryBackfill header");
            return;
        }
    };
    let payload = match body.encode() {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(error = %err, "failed to encode HistoryBackfillBody");
            return;
        }
    };

    let mut send = match connection.open_uni().await {
        Ok(send) => send,
        Err(err) => {
            tracing::debug!(error = %err, "failed to open HistoryBackfill uni stream");
            return;
        }
    };
    if let Err(err) = send.write_all(&framed_header).await {
        tracing::debug!(error = %err, "failed to write HistoryBackfill header");
        return;
    }
    if let Err(err) = send.write_all(&payload).await {
        tracing::debug!(error = %err, "failed to write HistoryBackfillBody");
        return;
    }
    let _ = send.finish();
}

/// Opens a fresh uni stream on `connection` and writes the `ActorPhoto`
/// header + the already-downscaled, already-encoded image `bytes` as its raw
/// payload, in reply to `Command::RequestActorPhoto` (spec/03 §3.2 "Actor
/// photo transfer"). Same best-effort discipline as the senders above: a
/// failure leaves that client's card on its initials placeholder, never a
/// dropped connection.
pub(crate) async fn send_actor_photo(connection: &quinn::Connection, photo_id: u64, bytes: &[u8]) {
    let header = UniStreamHeader::ActorPhoto {
        photo_id,
        len: bytes.len() as u64,
    };
    let framed_header = match encode_uni_stream_header(&header) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(photo_id, error = %err, "failed to encode ActorPhoto header");
            return;
        }
    };
    let mut send = match connection.open_uni().await {
        Ok(send) => send,
        Err(err) => {
            tracing::debug!(photo_id, error = %err, "failed to open ActorPhoto uni stream");
            return;
        }
    };
    if let Err(err) = send.write_all(&framed_header).await {
        tracing::debug!(photo_id, error = %err, "failed to write ActorPhoto header");
        return;
    }
    if let Err(err) = send.write_all(bytes).await {
        tracing::debug!(photo_id, error = %err, "failed to write ActorPhoto payload");
        return;
    }
    let _ = send.finish();
}

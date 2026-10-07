//! Control-stream framing + datagram headers (spec/03-network-protocol.md §3.2).
//!
//! Control-stream messages (`Command`/`Event`) are postcard-encoded and
//! **length-prefixed**: a 4-byte little-endian `u32` byte count immediately
//! followed by that many postcard-encoded bytes. [`FrameDecoder`]
//! accumulates bytes read off the QUIC bidi stream in whatever chunk sizes
//! they happen to arrive in (never guaranteed to land on a frame boundary)
//! and yields complete frames as they become available.
//!
//! Datagrams (meters/timeline/audio, §3.2's table) are unreliable and
//! unordered by nature, so each one is self-contained: a [`DatagramHeader`]
//! (`u32` sequence + `u64` sample-clock timestamp) directly followed by the
//! payload — no length prefix needed, since a QUIC datagram already arrives
//! as one discrete packet with its own length.

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;
use crate::types::ChannelId;

/// Ceiling on a single control-stream frame's payload size. Generous
/// headroom over a worst-case `Welcome{StateSnapshot}` at 128 channels with
/// open alerts and marked events (each carrying an embedded 1 Hz feature
/// series, spec/04 §4.8) while still rejecting a corrupt or hostile length
/// prefix long before it could trigger a multi-gigabyte allocation attempt.
pub const MAX_FRAME_LEN: u32 = 16 * 1024 * 1024;

const LEN_PREFIX_BYTES: usize = 4;

/// Prepends `payload`'s length as a 4-byte little-endian `u32`. Inverse of
/// [`FrameDecoder::next_frame`]. Errors if `payload` is larger than
/// [`MAX_FRAME_LEN`] (or, on a 32-bit-`usize` target, larger than `u32`
/// itself can express) rather than silently truncating the length prefix.
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    let mut out = Vec::with_capacity(LEN_PREFIX_BYTES + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Accumulates control-stream bytes and extracts complete length-prefixed
/// frames, tolerating arbitrary chunk boundaries: a frame split across two
/// (or more) [`push`](Self::push) calls decodes correctly once all its
/// bytes have arrived, and any bytes trailing a decoded frame stay buffered
/// for the next [`next_frame`](Self::next_frame) call rather than being
/// discarded.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends freshly-received bytes (e.g. one `AsyncRead::read` call's
    /// worth) to the internal buffer.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Pops and returns the oldest complete frame's payload, if the buffer
    /// currently holds one.
    ///
    /// `Ok(None)` means "not enough bytes yet, keep reading" — not an
    /// error. `Err` only for a length prefix that exceeds [`MAX_FRAME_LEN`],
    /// which is unrecoverable (the stream can't be resynchronized without
    /// knowing the frame's true length) — callers should drop the
    /// connection on this error rather than call `next_frame` again.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, ProtoError> {
        if self.buf.len() < LEN_PREFIX_BYTES {
            return Ok(None);
        }
        let len = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        if len > MAX_FRAME_LEN {
            return Err(ProtoError::FrameTooLarge {
                len,
                max: MAX_FRAME_LEN,
            });
        }
        let total = LEN_PREFIX_BYTES + len as usize;
        if self.buf.len() < total {
            return Ok(None);
        }
        let payload = self.buf[LEN_PREFIX_BYTES..total].to_vec();
        self.buf.drain(0..total);
        Ok(Some(payload))
    }

    /// Drains and returns every byte currently buffered but not yet
    /// consumed by [`next_frame`](Self::next_frame) — bytes that happened
    /// to arrive in the same read (or a subsequent one) as a frame this
    /// decoder already yielded, but aren't themselves another
    /// length-prefixed frame.
    ///
    /// The uni-stream receive path (spec/03 §3.2 "Replay bulk transfer +
    /// history backfill", TODO M4.15) uses this exactly once per stream:
    /// [`UniStreamHeader`] rides the same 4-byte-length-prefix framing as a
    /// control-stream frame, but everything *after* it on the stream is a
    /// raw, un-prefixed payload that runs to the stream's own EOF (spec/03
    /// §3.2's "then raw payload"). Once `next_frame` yields the header
    /// frame, whatever bytes this decoder had already buffered past it are
    /// the *start* of that raw payload — a caller that just discarded them
    /// and started a fresh read loop would silently truncate the front of
    /// every uni-stream payload by however many bytes happened to land in
    /// the same read as the header's tail.
    pub fn take_remaining(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

/// Discriminates which logical datagram stream a [`DatagramHeader`] belongs
/// to (spec/03 §3.2's table: meters/timeline/audio all ride unreliable
/// datagrams over the *same* QUIC connection, so a receiver needs to know
/// which is which before it can even decode the payload). Added to
/// `DatagramHeader` at TODO M4.6 — an in-place amendment of the still-
/// unreleased v1 wire format, the same rationale spec/03's "Wire details"
/// block already documents for M4.3's `Command::Pair`/`Event::PairRequired`
/// additions: v1 has never shipped, so this isn't a compatible-evolution
/// event, `PROTO_VER` stays 1.
///
/// Each kind gets its **own** per-client sequence-number space (spec/03
/// §3.2: "per-stream sequence") — audio, meters, and timeline advance at
/// unrelated rates (20 ms / ~33 ms / 1 s respectively), so a receiver must
/// key its "last seen sequence" bookkeeping (`DatagramHeader::is_stale`) by
/// `kind`, never compare sequence numbers across kinds.
pub mod datagram_kind {
    /// Opus-encoded audio frames (spec/03 §3.4). Wired up at TODO M4.6.
    pub const AUDIO: u8 = 1;
    /// `MeterBatch` @ 30 Hz (spec/03 §3.2). Reserved — wired up at TODO M4.7.
    pub const METERS: u8 = 2;
    /// `TimelineBatch` @ 1 Hz (spec/03 §3.2). Reserved — wired up at TODO M4.7.
    pub const TIMELINE: u8 = 3;
    /// `WaveformBatch` @ ~60 col/s, quantized min/max columns for every
    /// channel (spec/03 §3.2 "Waveform streaming"). Added at TODO M4.12 —
    /// same in-place-v1-amendment rationale as this module's own doc
    /// comment already gives for `kind` itself: v1 has never shipped, so
    /// this isn't a compatible-evolution event, `PROTO_VER` stays 1.
    pub const WAVEFORM: u8 = 4;
}

/// Every datagram (meters/timeline/audio, spec/03 §3.2) is prefixed with
/// this header: which stream it belongs to ([`datagram_kind`]), a sequence
/// number scoped to that stream on that connection, and the server
/// sample-clock timestamp it corresponds to (spec/03 §3.5's universal
/// timestamp).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatagramHeader {
    pub kind: u8,
    pub seq: u32,
    pub clock: u64,
}

impl DatagramHeader {
    pub fn new(kind: u8, seq: u32, clock: u64) -> Self {
        Self { kind, seq, clock }
    }

    /// spec/03 §3.2: "receivers drop stale packets rather than reorder."
    /// `true` when `self` is not newer than `last_seen` — it arrived out of
    /// order (or is a duplicate) after a fresher datagram was already
    /// processed. Comparison wraps (serial-number arithmetic, the same
    /// trick TCP sequence numbers use) so `u32` rollover after ~4 billion
    /// datagrams isn't misread as "very old". Purely a `seq` comparison —
    /// callers track `last_seen` per [`datagram_kind`] (see this struct's
    /// own doc comment) and must not call this across two datagrams of
    /// different `kind`. The full jitter-buffer policy (reorder tolerance
    /// window, PLC-driven concealment counting) is `net::jitter::
    /// JitterBuffer` (TODO M4.6), which builds on this primitive.
    pub fn is_stale(&self, last_seen: u32) -> bool {
        (self.seq.wrapping_sub(last_seen) as i32) <= 0
    }
}

/// Encodes `header` followed directly by `payload` — the result is one
/// QUIC datagram's entire contents.
pub fn encode_datagram(header: DatagramHeader, payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    let mut out = postcard::to_allocvec(&header)?;
    out.extend_from_slice(payload);
    Ok(out)
}

/// Splits a received datagram into its header and the remaining payload
/// bytes (borrowed from `bytes`, no copy).
pub fn decode_datagram(bytes: &[u8]) -> Result<(DatagramHeader, &[u8]), ProtoError> {
    let (header, rest) = postcard::take_from_bytes::<DatagramHeader>(bytes)?;
    Ok((header, rest))
}

/// Every server→client uni stream (spec/03 §3.2 "Replay bulk transfer +
/// history backfill", TODO M4.15 — the first uni streams in the protocol)
/// starts with one of these, framed exactly like a control-stream message
/// ([`encode_uni_stream_header`]/[`encode_frame`]: a 4-byte LE `u32` length
/// prefix + postcard bytes), immediately followed by a raw payload this
/// header describes — *not* itself length-prefixed, since a uni stream's
/// own EOF is the payload's natural end.
///
/// - [`ReplayAudio`](Self::ReplayAudio): reply to
///   `Command::RequestReplay`. Payload is `samples` raw **i16 LE mono**
///   samples — the replay ring's native format, lossless for export
///   (unlike the Opus listen path). The server clamps the requested range
///   to `ReplayReader::valid_range` before streaming, so `start`/`samples`
///   here are the *clamped* truth, not an echo of what was asked for.
/// - [`HistoryBackfill`](Self::HistoryBackfill): server-initiated, once,
///   right after `Welcome`/`Event::ReplayConfig` — payload is a postcard
///   [`crate::HistoryBackfillBody`]: every channel's retained quantized
///   waveform columns and 1 Hz timeline points, absolute indices, so a
///   late-joining client's cards/Timeline show full retained history
///   immediately instead of starting flat (retiring TODO M4.12's
///   "starts flat" note).
/// - [`ActorPhoto`](Self::ActorPhoto): reply to
///   `Command::RequestActorPhoto`. Payload is `len` bytes of an encoded
///   image (JPEG or PNG, sniffed by the receiver — the server downscales
///   to card size before sending, so this is never the operator's
///   original upload). `photo_id` echoes the request so the receiver
///   files the bytes under the id its snapshot named.
///
/// `#[non_exhaustive]`: an unrecognized kind is drained and dropped
/// client-side (forward-compat, the same philosophy `StateDelta::Unknown`
/// already established for control-stream deltas), never a hard error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum UniStreamHeader {
    ReplayAudio {
        channel: ChannelId,
        start: u64,
        samples: u64,
        sample_rate: u32,
    },
    HistoryBackfill {
        window_secs: u32,
    },
    ActorPhoto {
        photo_id: u64,
        len: u64,
    },
}

impl UniStreamHeader {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Frames a [`UniStreamHeader`] exactly the way [`FrameDecoder`] expects to
/// read it back off a uni stream (this module's own doc comment): postcard-
/// encode, then [`encode_frame`]'s 4-byte length prefix. The raw payload
/// the header describes is appended by the caller directly afterward — not
/// this function's concern, since it isn't itself length-prefixed.
pub fn encode_uni_stream_header(header: &UniStreamHeader) -> Result<Vec<u8>, ProtoError> {
    encode_frame(&header.encode()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trips_through_encode_and_decode() {
        let payload = b"hello mictrace".to_vec();
        let framed = encode_frame(&payload).expect("encode");
        let mut decoder = FrameDecoder::new();
        decoder.push(&framed);
        let decoded = decoder.next_frame().expect("decode").expect("one frame");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn next_frame_returns_none_until_all_bytes_arrive() {
        let payload = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let framed = encode_frame(&payload).expect("encode");

        let mut decoder = FrameDecoder::new();
        // Feed one byte at a time up to (but not including) the last byte.
        for byte in &framed[..framed.len() - 1] {
            decoder.push(&[*byte]);
            assert_eq!(
                decoder.next_frame().expect("no error on partial buffer"),
                None,
                "must not report a frame before all bytes have arrived"
            );
        }
        // The final byte completes the frame.
        decoder.push(&framed[framed.len() - 1..]);
        let decoded = decoder.next_frame().expect("decode").expect("one frame");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn frame_split_exactly_across_two_chunks_decodes_correctly() {
        let payload = b"a message split mid-frame across two network reads".to_vec();
        let framed = encode_frame(&payload).expect("encode");
        let mid = framed.len() / 2;

        let mut decoder = FrameDecoder::new();
        decoder.push(&framed[..mid]);
        assert_eq!(decoder.next_frame().expect("no error"), None);
        decoder.push(&framed[mid..]);
        let decoded = decoder.next_frame().expect("decode").expect("one frame");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn trailing_bytes_after_a_frame_are_preserved_for_the_next_call() {
        let first = encode_frame(b"first").expect("encode");
        let second = encode_frame(b"second").expect("encode");

        let mut combined = first.clone();
        combined.extend_from_slice(&second);
        // Also append a partial third frame's worth of leftover bytes.
        combined.extend_from_slice(&[9, 9, 9]);

        let mut decoder = FrameDecoder::new();
        decoder.push(&combined);
        assert_eq!(
            decoder.next_frame().expect("decode first").as_deref(),
            Some(&b"first"[..])
        );
        assert_eq!(
            decoder.next_frame().expect("decode second").as_deref(),
            Some(&b"second"[..])
        );
        // Not enough bytes for a third frame -- must not error or fabricate one.
        assert_eq!(decoder.next_frame().expect("no error on leftover"), None);
    }

    #[test]
    fn oversized_length_prefix_is_rejected_without_waiting_for_the_payload() {
        let mut decoder = FrameDecoder::new();
        let mut bogus = (MAX_FRAME_LEN + 1).to_le_bytes().to_vec();
        // Only the 4-byte length prefix has arrived -- no payload bytes at
        // all yet -- but the guard must fire immediately rather than
        // waiting to buffer a huge/unbounded amount of "payload".
        bogus.truncate(4);
        decoder.push(&bogus);
        let err = decoder
            .next_frame()
            .expect_err("must reject oversized length");
        match err {
            ProtoError::FrameTooLarge { len, max } => {
                assert_eq!(len, MAX_FRAME_LEN + 1);
                assert_eq!(max, MAX_FRAME_LEN);
            }
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn encode_frame_rejects_a_payload_over_the_cap() {
        // Don't actually allocate 16 MiB+1 -- encode_frame only inspects
        // `payload.len()`, so a zero-filled Vec of that length is enough
        // and still exercises the real code path (not a mocked length).
        let payload = vec![0u8; (MAX_FRAME_LEN as usize) + 1];
        let err = encode_frame(&payload).expect_err("must reject oversized payload");
        assert!(matches!(err, ProtoError::FrameTooLarge { .. }));
    }

    #[test]
    fn datagram_header_round_trips_with_payload() {
        let header = DatagramHeader::new(datagram_kind::AUDIO, 42, 1_234_567_890);
        let payload = b"opus frame bytes go here";
        let datagram = encode_datagram(header, payload).expect("encode");
        let (decoded_header, decoded_payload) = decode_datagram(&datagram).expect("decode");
        assert_eq!(decoded_header, header);
        assert_eq!(decoded_header.kind, datagram_kind::AUDIO);
        assert_eq!(decoded_payload, payload);
    }

    #[test]
    fn datagram_kind_constants_are_distinct_and_stable() {
        // Locked in (spec/03 §3.2, TODO M4.6): a change here is a wire
        // break for the same reason `tests/wire_compat.rs`'s golden bytes
        // are frozen -- an already-deployed server/client pair would
        // suddenly disagree on what a datagram's payload even is.
        assert_eq!(datagram_kind::AUDIO, 1);
        assert_eq!(datagram_kind::METERS, 2);
        assert_eq!(datagram_kind::TIMELINE, 3);
        assert_eq!(datagram_kind::WAVEFORM, 4);
    }

    #[test]
    fn is_stale_rejects_duplicates_and_out_of_order_packets() {
        let last_seen = 100u32;
        assert!(
            DatagramHeader::new(datagram_kind::AUDIO, 100, 0).is_stale(last_seen),
            "duplicate"
        );
        assert!(
            DatagramHeader::new(datagram_kind::AUDIO, 50, 0).is_stale(last_seen),
            "old/out of order"
        );
        assert!(
            !DatagramHeader::new(datagram_kind::AUDIO, 101, 0).is_stale(last_seen),
            "fresh"
        );
        assert!(
            !DatagramHeader::new(datagram_kind::AUDIO, 200, 0).is_stale(last_seen),
            "well ahead"
        );
    }

    #[test]
    fn take_remaining_returns_bytes_buffered_past_a_yielded_frame() {
        let framed = encode_frame(b"header").expect("encode");
        let mut decoder = FrameDecoder::new();
        let mut combined = framed;
        combined.extend_from_slice(b"raw payload tail");
        decoder.push(&combined);
        assert_eq!(
            decoder.next_frame().expect("decode").as_deref(),
            Some(&b"header"[..])
        );
        assert_eq!(decoder.take_remaining(), b"raw payload tail".to_vec());
        // Draining leaves the decoder's buffer empty, not still holding a
        // stale copy.
        assert_eq!(decoder.take_remaining(), Vec::<u8>::new());
    }

    #[test]
    fn take_remaining_is_empty_when_nothing_is_buffered() {
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.take_remaining(), Vec::<u8>::new());
    }

    #[test]
    fn uni_stream_header_replay_audio_round_trips() {
        let header = UniStreamHeader::ReplayAudio {
            channel: 9,
            start: 48_000,
            samples: 960,
            sample_rate: 48_000,
        };
        let bytes = header.encode().expect("encode");
        assert_eq!(UniStreamHeader::decode(&bytes).expect("decode"), header);
    }

    #[test]
    fn uni_stream_header_history_backfill_round_trips() {
        let header = UniStreamHeader::HistoryBackfill { window_secs: 300 };
        let bytes = header.encode().expect("encode");
        assert_eq!(UniStreamHeader::decode(&bytes).expect("decode"), header);
    }

    #[test]
    fn encode_uni_stream_header_is_length_prefixed_and_decodes_back_through_frame_decoder() {
        let header = UniStreamHeader::ReplayAudio {
            channel: 3,
            start: 0,
            samples: 2,
            sample_rate: 48_000,
        };
        let mut framed = encode_uni_stream_header(&header).expect("encode");
        // Simulate a raw (un-prefixed) payload immediately following the
        // header on the wire, exactly as a real uni stream carries it.
        let payload = [1i16, -1i16];
        for sample in payload {
            framed.extend_from_slice(&sample.to_le_bytes());
        }

        let mut decoder = FrameDecoder::new();
        decoder.push(&framed);
        let decoded_header_bytes = decoder
            .next_frame()
            .expect("decode header frame")
            .expect("one frame");
        assert_eq!(
            UniStreamHeader::decode(&decoded_header_bytes).unwrap(),
            header
        );
        let remaining = decoder.take_remaining();
        assert_eq!(remaining.len(), 4);
        assert_eq!(i16::from_le_bytes([remaining[0], remaining[1]]), 1);
        assert_eq!(i16::from_le_bytes([remaining[2], remaining[3]]), -1);
    }

    #[test]
    fn is_stale_tolerates_u32_sequence_wraparound() {
        // last_seen is near the u32 ceiling; the next sequence number wraps
        // to a small value but is still logically "newer".
        let last_seen = u32::MAX - 1;
        let wrapped_next = last_seen.wrapping_add(2); // == 0
        assert!(
            !DatagramHeader::new(datagram_kind::AUDIO, wrapped_next, 0).is_stale(last_seen),
            "a wrapped-but-newer sequence must not read as stale"
        );
    }
}

//! Decode/framing errors (spec/03-network-protocol.md §3.2). Every fallible
//! function in this crate returns [`ProtoError`] rather than panicking —
//! this is a leaf crate other projects may embed, and a malformed packet
//! from the network is an expected, not exceptional, condition.

use thiserror::Error;

/// Anything that can go wrong turning bytes into (or out of) a [`crate::Command`],
/// [`crate::Event`], or a framing/datagram header.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProtoError {
    /// postcard encode/decode failure: malformed bytes, a truncated buffer,
    /// an out-of-range enum discriminant, etc.
    #[error("postcard codec error: {0}")]
    Codec(#[from] postcard::Error),

    /// A length-prefixed control-stream frame declared a length exceeding
    /// [`crate::framing::MAX_FRAME_LEN`]. Unrecoverable for that stream: a
    /// corrupt or hostile length prefix can't be resynchronized after the
    /// fact, so callers should drop the connection rather than keep reading.
    #[error("frame length {len} exceeds the {max}-byte cap")]
    FrameTooLarge { len: u32, max: u32 },
}

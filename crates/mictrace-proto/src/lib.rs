//! Wire protocol: `Command`/`Event` enums, postcard codecs, versioning
//! (spec/03-network-protocol.md). Dependency-light and reusable
//! (AGENTS.md's dependency direction: `proto ← core`, never the reverse) —
//! only `serde` + `postcard` + `thiserror`. No I/O happens here (that's
//! `mictrace-server`/`-desktop`'s QUIC connection code, M4.2+), so this
//! crate has no `tracing` dependency either — a pure codec crate has
//! nothing to log.
//!
//! ## Layout
//! - [`error`] — [`ProtoError`], the one error type every fallible function
//!   here returns.
//! - [`framing`] — control-stream length-prefixing
//!   ([`framing::FrameDecoder`]) and the datagram header (spec/03 §3.2).
//! - [`types`] — shared wire types mirroring `mictrace-engine`/
//!   `mictrace-core` domain types. That mirroring (rather than importing
//!   those crates' real types) is deliberate: this crate is a leaf and must
//!   never depend on either — see [`types`]'s module doc for what each type
//!   mirrors and any deliberate v1 scope cuts.
//! - [`delta`] — [`delta::StateDelta`]'s tagged-envelope forward-compat
//!   pattern for `Event::Delta` (spec/03 §3.3).
//! - [`command`] / [`event`] — the [`Command`] and [`Event`] enums
//!   themselves (spec/03 §3.3).
//!
//! ## Versioning
//! [`PROTO_VER`] is exchanged in [`Command::Hello`]; a server refuses
//! clients advertising an older version than its minimum and advertises its
//! own version in mDNS so a client can warn before connecting (spec/03
//! §3.3's versioning paragraph). Bumping it is a breaking wire change —
//! TODO.md's Cross-cutting X.5 requires updating spec/03 in the same PR.
//! Besides the version handshake, every public enum here is
//! `#[non_exhaustive]` so a receiver that predates a new variant fails to
//! *match* it (a compile-time forcing function on the receiving codebase to
//! add a fallback arm) rather than failing to *decode* it — [`delta`]'s
//! tagged-envelope pattern is what additionally makes `StateDelta`
//! specifically tolerant of a wire-unknown variant at runtime, not just at
//! the type level.

pub mod command;
pub mod delta;
pub mod error;
pub mod event;
pub mod framing;
pub mod types;

pub use command::{AckVerdict, Command};
pub use delta::{DeltaPayload, MicCheckResetScope, StateDelta};
pub use error::ProtoError;
pub use event::Event;
pub use framing::{
    datagram_kind, decode_datagram, encode_datagram, encode_frame, encode_uni_stream_header,
    DatagramHeader, FrameDecoder, UniStreamHeader, MAX_FRAME_LEN,
};
pub use types::*;

/// Current wire protocol version (spec/03 §3.3). Carried in
/// [`Command::Hello`]; bump it whenever a wire-incompatible change lands,
/// updating spec/03 in the same PR (TODO.md's Cross-cutting X.5).
/// ## Version history
/// - **1** — initial landing (M4).
/// - **2** — [`TelemetryUpdate::antennas`] (TODO X.47). Postcard is not
///   self-describing, so the added field shifts every subsequent element of
///   [`Event::Telemetry`]'s `Vec`: a v1 peer decodes element 0 and then
///   misparses the rest. Not forward-compatible, hence the bump.
/// - **3** — [`ActorProfileEntry::photo_id`] (client headshot transfer) and
///   [`ChannelSnapshot::spare`]. Same postcard story as v2: both add a field
///   to a struct that rides inside `StateSnapshot`/`ChannelUpdated`, shifting
///   everything after it.
/// - **4** — [`Event::Welcome::audio_running`] (TODO M4.17): the server is up
///   whether or not audio is. Same postcard story as v2 and v3: the added
///   trailing byte changes `Welcome`'s encoding, so a v3 peer cannot decode
///   it.
/// - **5** — [`TelemetryUpdate::interference`] and
///   [`AlertKind::Interference`]: receiver-reported RF interference raised
///   as an alert. Same postcard story as v2: the trailing field shifts every
///   later element of [`Event::Telemetry`]'s `Vec`, and a v4 peer has no
///   variant for the new kind's discriminant.
pub const PROTO_VER: u16 = 5;

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-proto");
    }

    /// Pins the current version so a wire-shape change can't land without
    /// someone deliberately editing this number — and reading the bump
    /// checklist in `PROTO_VER`'s own doc comment on the way past.
    #[test]
    fn proto_ver_is_pinned() {
        assert_eq!(PROTO_VER, 5, "bumped for telemetry interference alerts");
    }
}

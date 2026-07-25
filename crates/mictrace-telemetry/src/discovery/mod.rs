//! Receiver discovery (spec/04 §4.5.1, TODO X.14–X.15).
//!
//! Finds wireless receivers on the network so an operator doesn't have to
//! type IP addresses, channel counts, and protocol families by hand into
//! Settings→Telemetry. Discovery produces the same
//! `TelemetrySourceConfig` shapes a manually-added source produces — it
//! introduces no new persisted entity and no new wire message.
//!
//! ## Layout
//! - [`announce`] — pure, I/O-free parsing of the device-announce datagram,
//!   plus [`announce::classify`], the one place that decides whether a
//!   device on the announce group is something mictrace should offer.
//! - [`listen`] — the passive listener: joins the announce group and
//!   collects what arrives. Sends nothing.
//!
//! ## Read-only by construction
//!
//! Nothing in this module writes a device setting. The passive path only
//! receives; the confirm probe (TODO X.15) issues `GET` and never `SET`.
//! That matters because mictrace is routinely pointed at house or rental
//! gear an operator doesn't own — a scan must be safe to run on someone
//! else's rack, mid-show.
//!
//! Note that this is *not* true of the telemetry sources themselves:
//! `shure_slp::ShureSlpSource` writes `SET 0 METER_RATE` on connect to
//! enable push metering. That's a deliberate, separate decision (see TODO
//! X.18) and is why the confirm probe has its own no-`SET` regression test
//! rather than trusting proximity to this comment.

pub mod announce;
pub mod confirm;
pub mod listen;
pub mod sweep;

pub use announce::{classify, parse_announce, Announce, DeviceClass};
pub use confirm::{confirm, ConfirmError, ConfirmedDevice};
pub use listen::{default_listen_window, listen, AnnouncedDevice, ListenOutcome};
pub use sweep::{sweep, SweepConfig};

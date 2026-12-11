//! Wireless receiver integrations behind the `ReceiverSource` trait
//! (spec/04-data-model.md §4.5). Shure SLP + Sennheiser SSC land starting
//! M5.1.
//!
//! ## Layout
//! - This module — the wire-independent shapes every source produces:
//!   [`SourceId`], [`ReceiverRef`], [`TelemetrySample`], [`SourceInfo`],
//!   [`SourceProtocol`], and the [`ReceiverSource`] trait itself.
//! - [`mock`] — a deterministic, clock-injected scripted source for
//!   dev/demo mode and for M5.6's RF-correlation fusion tests.
//! - [`shure_slp`] (M5.2) — a real Shure SLP integration (TCP :2202,
//!   `< GET/REP >` polling).
//! - [`sennheiser_ssc`] (M5.3) — a real Sennheiser SSC integration (JSON
//!   over UDP :45, EW-DX + Digital 6000). See `PROVENANCE.md` in this
//!   crate's root for the protocol-provenance requirement every non-mock
//!   integration must satisfy before it merges. The mock source needs no
//!   provenance entry — it invents its own values.
//!
//! Std-only for now: no `serde` (persisting a `ReceiverRef` binding is the
//! binding table's job in `mictrace-core`, M5.4) and no async runtime —
//! `ReceiverSource::poll` is called synchronously from the server's T3
//! polling thread.

pub mod discovery;
pub mod mock;
pub mod sennheiser_ssc;
pub mod shure_slp;

use std::fmt;

/// Stable, human-readable identifier for a telemetry source, e.g.
/// `"mock:demo"` or (M5.2+) `"shure-slp:10.0.0.5:2202"`.
///
/// Must stay stable across restarts: the binding UI (M5.4) persists
/// [`ReceiverRef`] (which embeds this) in the project file, so a source
/// that regenerates its id on every launch would silently orphan every
/// existing binding.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(String);

impl SourceId {
    /// Build a `SourceId` from any string-like value.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SourceId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for SourceId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// A single wireless receiver channel, addressed by which source it came
/// from and its channel index on that source. The binding UI (M5.4) maps
/// `ReceiverRef -> ChannelId` (spec/04 §4.5).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReceiverRef {
    pub source_id: SourceId,
    pub rx_channel: u16,
}

/// Which diversity antennas a receiver currently has selected for one
/// channel — the A/B pair a ULX-D bounces a transmitter between.
///
/// Distinct from [`TelemetrySample::rf_a_dbm`]/`rf_b_dbm`, which are signal
/// *strengths*: a receiver reports a level for an antenna whether or not it
/// is the one currently being listened to.
///
/// Only A and B are carried. Axient Digital's quadversity mode reports four
/// antennas, and C/D are dropped here rather than half-represented — no
/// quadversity rig has been captured, and the card has two indicators. This
/// does not affect carrier detection, which reads the receiver's raw status
/// string and so still sees a C/D-only lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Antennas {
    pub a: bool,
    pub b: bool,
}

impl Antennas {
    /// Neither antenna selected — what a receiver reports for a channel with
    /// no transmitter on it (`XX`).
    pub const NONE: Self = Self { a: false, b: false };

    pub fn new(a: bool, b: bool) -> Self {
        Self { a, b }
    }

    /// Whether either antenna is selected.
    pub fn any(self) -> bool {
        self.a || self.b
    }
}

/// One telemetry reading for a single receiver channel, as produced by
/// [`ReceiverSource::poll`]. Fields are `Option` because not every
/// protocol/receiver reports every field (spec/04 §4.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetrySample {
    pub receiver: ReceiverRef,
    /// Battery level, percent (0-100), normalized across protocols.
    pub battery: Option<u8>,
    /// RF antenna A signal strength, dBm.
    pub rf_a_dbm: Option<i16>,
    /// RF antenna B signal strength, dBm.
    pub rf_b_dbm: Option<i16>,
    /// Audio/RF quality, normalized to 0-5 across protocols.
    pub quality: Option<u8>,
    /// Which diversity antennas are currently selected, for receivers that
    /// report it (Shure ULX-D/QLX-D and Axient Digital do; SLX-D and
    /// Sennheiser SSC do not). `None` means "not reported", which is not the
    /// same as [`Antennas::NONE`] ("reported, and neither is active").
    pub antennas: Option<Antennas>,
    /// Whether the receiver currently has carrier lock on a transmitter.
    pub carrier: bool,
    /// The receiver's own interference flag: Shure `RF_INT_DET`
    /// (ULX-D/QLX-D) or `INTERFERENCE_STATUS` (Axient Digital). `None` means
    /// "not reported" (Sennheiser SSC, or no report yet), not "clear".
    pub interference: Option<bool>,
}

/// The wire protocol a [`ReceiverSource`] speaks. `ShureSlp` and
/// `SennheiserSsc` exist now (ahead of their M5.2/M5.3 implementations) so
/// this enum doesn't churn when those land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceProtocol {
    Mock,
    ShureSlp,
    SennheiserSsc,
}

/// Static description of a [`ReceiverSource`], returned by
/// [`ReceiverSource::describe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    pub id: SourceId,
    pub label: String,
    pub protocol: SourceProtocol,
    /// Number of receiver channels this source exposes. `rx_channel`
    /// numbering is source-defined — the mock uses `0..channels`, while
    /// wire protocols keep their native numbering (Shure SLP is 1-based,
    /// matching the receiver's front panel). Consumers must treat
    /// [`ReceiverRef`] as opaque rather than assuming a base index.
    pub channels: u16,
}

/// A pollable wireless-receiver telemetry source.
///
/// `poll` is called by the server's T3 telemetry-polling thread at 1-4 Hz
/// (spec/04 §4.5); each call returns the current sample for every channel
/// the source knows about. Implementations must be cheap and non-blocking
/// enough to run on that cadence — network sources own their own
/// connection/timeout handling internally rather than blocking T3
/// indefinitely.
pub trait ReceiverSource: Send {
    /// Poll all channels once, returning their current samples.
    fn poll(&mut self) -> Vec<TelemetrySample>;

    /// Static info about this source (id, label, protocol, channel count).
    fn describe(&self) -> SourceInfo;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_id_displays_as_its_string() {
        let id = SourceId::new("mock:demo");
        assert_eq!(id.as_str(), "mock:demo");
        assert_eq!(id.to_string(), "mock:demo");
    }

    #[test]
    fn source_id_equality_is_value_based() {
        assert_eq!(SourceId::from("a"), SourceId::from("a".to_string()));
        assert_ne!(SourceId::from("a"), SourceId::from("b"));
    }
}

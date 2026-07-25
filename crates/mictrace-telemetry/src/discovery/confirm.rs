//! Read-only confirm probe (spec/04 §4.5.1, TODO X.15).
//!
//! An announcement (or a sweep hit) tells us a device is *there*; it
//! doesn't tell us what it is. This module asks the device itself, over its
//! own protocol, and takes the answer as authoritative for model,
//! firmware, name, and — critically — channel count.
//!
//! ## Never writes
//!
//! The probe sends exactly one message, `< GET 0 ALL >`, which is a query.
//! It must never send `SET`. This is not a stylistic preference: mictrace
//! is routinely pointed at house or rental racks an operator doesn't own,
//! and a scan has to be safe to run mid-show on someone else's gear.
//!
//! The neighbouring [`crate::shure_slp::ShureSlpSource`] *does* write
//! (`SET 0 METER_RATE`, to turn on push metering — see TODO X.18), so the
//! two paths are easy to conflate during a later edit. That's why
//! [`probe_bytes_sent`] exists and is asserted on in this module's tests
//! rather than the no-write property being left to a comment.
//!
//! ## Channel count comes from here, not from the announce
//!
//! `acn-fctn` is a family hint ([`super::announce::DeviceClass`]), and
//! mapping it to a channel count is an inference from the two device
//! functions we happened to capture. The receiver's own reply enumerates
//! its channels, so that is what binding uses.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::shure_slp::{parse_message, Framer, SlpFamily, SlpUpdate};

/// How long to wait for the TCP connection itself.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long to keep reading the reply before giving up on more arriving.
pub const READ_TIMEOUT: Duration = Duration::from_millis(2000);

/// Overall ceiling for one device's probe, so a device that dribbles bytes
/// forever can't stall a whole scan.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// The one message the probe sends. A `GET` query — see this module's
/// "Never writes" note.
const PROBE_MESSAGE: &str = "< GET 0 ALL >";

/// What a device reported about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmedDevice {
    /// `MODEL`, e.g. `ULXD4Q`.
    pub model: String,
    /// `FW_VER`, e.g. `2.8.6.0`.
    pub firmware: String,
    /// `NA_DEVICE_NAME` if set, else `DEVICE_ID` — the operator-facing name,
    /// which on a real rig is the house label ("Y005-ULXD1-4") and far more
    /// useful in a picker than the model.
    pub name: String,
    /// How many channels the device actually reported, from the highest
    /// channel index in its own reply.
    pub channels: u16,
    /// Per-channel `CHAN_NAME`, indexed by `rx_channel - 1` (the wire
    /// protocol is 1-based, matching the receiver's front panel and
    /// `shure_slp`'s existing convention). Empty strings for channels that
    /// reported no name.
    pub channel_names: Vec<String>,
}

impl ConfirmedDevice {
    /// This channel's reported name, or `None` if it has none.
    /// `rx_channel` is 1-based.
    pub fn channel_name(&self, rx_channel: u16) -> Option<&str> {
        let name = self
            .channel_names
            .get(usize::from(rx_channel.checked_sub(1)?))?;
        (!name.is_empty()).then_some(name.as_str())
    }
}

/// Why a probe didn't produce a [`ConfirmedDevice`].
#[derive(Debug, thiserror::Error)]
pub enum ConfirmError {
    #[error("could not reach {addr}: {source}")]
    Connect {
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("{addr} accepted the connection but sent no usable reply")]
    NoReply { addr: SocketAddr },
    #[error("probing {addr} failed: {source}")]
    Io {
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },
}

/// Exactly what [`confirm`] writes to a device, as bytes.
///
/// Exposed so the no-write property is testable rather than asserted in
/// prose — see this module's doc comment.
pub fn probe_bytes_sent() -> &'static [u8] {
    PROBE_MESSAGE.as_bytes()
}

/// Connects to `addr`, issues one `GET 0 ALL`, and folds the reply.
///
/// Reads until the device goes quiet for [`READ_TIMEOUT`] or
/// [`PROBE_DEADLINE`] elapses — the reply arrives as a burst of a few
/// kilobytes with no terminator message, so "quiet for a moment" is the
/// only end-of-reply signal the protocol offers.
pub fn confirm(addr: SocketAddr) -> Result<ConfirmedDevice, ConfirmError> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|source| ConfirmError::Connect { addr, source })?;
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .and_then(|()| stream.write_all(probe_bytes_sent()))
        .and_then(|()| stream.flush())
        .map_err(|source| ConfirmError::Io { addr, source })?;

    let deadline = Instant::now() + PROBE_DEADLINE;
    let mut framer = Framer::new();
    let mut messages = Vec::new();
    let mut buf = [0u8; 4096];

    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            // Clean close, or a read timeout: the device has said its piece.
            Ok(0) => break,
            Ok(n) => messages.extend(framer.feed(&buf[..n])),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(source) => return Err(ConfirmError::Io { addr, source }),
        }
    }

    let device = fold_reply(&messages);
    if device.model.is_empty() && device.channels == 0 {
        return Err(ConfirmError::NoReply { addr });
    }
    Ok(device)
}

/// Folds framed reply messages into a [`ConfirmedDevice`]. Pure — the
/// half of the probe that's testable against the committed captures.
pub fn fold_reply(messages: &[String]) -> ConfirmedDevice {
    let mut device = ConfirmedDevice::default();
    let mut device_id = String::new();
    let mut named: Vec<(u16, String)> = Vec::new();

    for message in messages {
        // The family only affects `SAMPLE` parsing, and the probe never
        // enables push metering, so no `SAMPLE` line can result from it.
        // Any that arrive (another tool has metering on) are ignored below.
        match parse_message(message, SlpFamily::UlxQlx) {
            Some(SlpUpdate::Receiver { key, value }) => match key.as_str() {
                "MODEL" => device.model = value,
                "FW_VER" => device.firmware = value,
                "DEVICE_ID" => device_id = value,
                "NA_DEVICE_NAME" => device.name = value,
                _ => {}
            },
            Some(SlpUpdate::Channel {
                channel,
                key,
                value,
            }) => {
                device.channels = device.channels.max(channel);
                if key == "CHAN_NAME" {
                    named.push((channel, value));
                }
            }
            Some(SlpUpdate::Sample(_)) | None => {}
        }
    }

    if device.name.is_empty() {
        device.name = device_id;
    }
    device.channel_names = vec![String::new(); usize::from(device.channels)];
    for (channel, name) in named {
        if let Some(slot) = device
            .channel_names
            .get_mut(usize::from(channel.saturating_sub(1)))
        {
            *slot = name;
        }
    }
    device
}

// ---------------------------------------------------------------------------
// Tests — driven by verbatim `GET 0 ALL` replies committed under
// `fixtures/confirm/` (see that directory's README for provenance and
// per-file roles). The socket path is exercised by
// `examples/discovery_scan.rs` against real hardware.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const ULXD4Q: &str = include_str!("../../fixtures/confirm/y005_ulxd4q.txt");
    const ULXD4Q_H50: &str = include_str!("../../fixtures/confirm/y011_ulxd4q_h50.txt");
    const ULXD4D: &str = include_str!("../../fixtures/confirm/y013_ulxd4d.txt");
    const SBRC_MIXED: &str = include_str!("../../fixtures/confirm/sbrc2_mixed.txt");
    const SBRC_EMPTY: &str = include_str!("../../fixtures/confirm/sbrc1_all_bays_empty.txt");

    /// Runs a captured reply through the same framer the live path uses,
    /// so the tests exercise framing and folding together.
    fn fold(reply: &str) -> ConfirmedDevice {
        let mut framer = Framer::new();
        let messages = framer.feed(reply.as_bytes());
        fold_reply(&messages)
    }

    #[test]
    fn confirms_a_four_channel_receiver_with_its_house_name() {
        let device = fold(ULXD4Q);
        assert_eq!(device.model, "ULXD4Q");
        assert_eq!(device.firmware, "2.8.6.0");
        assert_eq!(device.name, "Y005-ULXD1-4");
        assert_eq!(device.channels, 4);
        assert_eq!(device.channel_name(1), Some("1"));
        assert_eq!(device.channel_name(4), Some("4"));
    }

    /// The whole point of confirming: a 2-channel receiver must report 2,
    /// not the 4 its sibling model reports.
    #[test]
    fn confirms_a_two_channel_receiver() {
        let device = fold(ULXD4D);
        assert_eq!(device.model, "ULXD4D");
        assert_eq!(device.channels, 2);
        assert_eq!(device.channel_name(1), Some("29"));
        assert_eq!(device.channel_name(2), Some("30"));
        assert_eq!(device.channel_name(3), None, "no third channel exists");
    }

    /// Guards against over-fitting the parser to one firmware/band.
    #[test]
    fn a_different_band_and_firmware_parses_identically() {
        let device = fold(ULXD4Q_H50);
        assert_eq!(device.model, "ULXD4Q");
        assert_eq!(device.firmware, "2.8.7.0");
        assert_eq!(device.channels, 4);
        assert_eq!(device.channel_name(1), Some("25"));
    }

    /// Chargers answer the same protocol and must not look like a broken
    /// receiver — they report bays as channels and carry no `CHAN_NAME`.
    #[test]
    fn a_charger_confirms_without_channel_names() {
        for reply in [SBRC_MIXED, SBRC_EMPTY] {
            let device = fold(reply);
            assert_eq!(device.model, "SBRC");
            assert_eq!(device.channels, 8, "eight bays");
            assert!(
                (1..=8).all(|bay| device.channel_name(bay).is_none()),
                "a charger reports no channel names"
            );
        }
    }

    #[test]
    fn falls_back_to_device_id_when_no_house_name_is_set() {
        let device = fold("< REP MODEL {SBRC} >< REP DEVICE_ID {SBRC 1} >< REP 1 BATT_CHARGE 50 >");
        assert_eq!(device.name, "SBRC 1");
    }

    #[test]
    fn an_empty_or_unparseable_reply_yields_nothing() {
        assert_eq!(fold(""), ConfirmedDevice::default());
        assert_eq!(fold("garbage with no framing"), ConfirmedDevice::default());
    }

    /// The regression guard this module exists to make testable: the probe
    /// writes one `GET` and nothing else. See the module doc comment.
    #[test]
    fn the_probe_never_writes_to_the_device() {
        let sent = std::str::from_utf8(probe_bytes_sent()).expect("ascii");
        assert!(
            !sent.contains("SET"),
            "the confirm probe must never send SET — it runs against gear we don't own"
        );
        assert_eq!(sent, "< GET 0 ALL >");
    }
}

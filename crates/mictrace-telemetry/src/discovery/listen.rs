//! Passive announce listener (spec/04 §4.5.1, TODO X.14) — the I/O half of
//! discovery, kept thin so [`super::announce`]'s parsing stays testable
//! without a socket (the same split `shure_slp.rs` uses).
//!
//! **Sends nothing.** Devices announce unprompted, so finding them needs
//! only a listener; no probe or crafted packet is involved and no device
//! setting is written. The opt-in active sweep (TODO X.15) is the separate,
//! explicitly-gated path that does put packets on the wire.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

use super::announce::{
    classify, parse_announce, Announce, DeviceClass, ANNOUNCE_GROUP, ANNOUNCE_INTERVAL,
    ANNOUNCE_PORT,
};

/// How long to block in `recv_from` before re-checking the deadline and the
/// cancel flag. Small enough that a cancelled scan stops promptly.
const POLL_TIMEOUT: Duration = Duration::from_millis(250);

/// Largest announce datagram we'll accept. Observed payloads are ~320 bytes;
/// this is slack, not a tuned value.
const MAX_DATAGRAM: usize = 2048;

/// A device seen announcing itself, with its function already classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncedDevice {
    pub announce: Announce,
    pub class: DeviceClass,
    /// Where to reach the device: its self-reported address if it gave one,
    /// otherwise the datagram's sender address.
    pub addr: Ipv4Addr,
}

/// What one listen window produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListenOutcome {
    /// Recognized devices, deduplicated by
    /// [`Announce::device_key`](super::announce::Announce::device_key).
    pub devices: Vec<AnnouncedDevice>,
    /// Every datagram received on the group, including ones that failed to
    /// parse or classify.
    ///
    /// This is what lets the UI tell "scanned, found nothing" apart from
    /// "heard nothing at all" (spec/05 §5.9) — the latter is the signature
    /// of a missing OS local-network permission, which otherwise looks
    /// identical to an empty network and has burned us before.
    pub datagrams_seen: usize,
    /// Datagrams that parsed as announcements but whose `acn-fctn` we don't
    /// recognize. Expected to be non-zero on a mixed network (a console, a
    /// vendor we don't support yet) — reported so it can be surfaced as
    /// "3 unrecognized devices" rather than silently dropped.
    pub unrecognized: usize,
}

/// Why a listen attempt couldn't start.
///
/// These exist because the raw `io::Error` for the two common cases is
/// actively unhelpful in a booth: joining the group on an interface address
/// that isn't currently assigned — the operator picked the wrong NIC, or
/// the cable is unplugged and DHCP dropped the lease — surfaces as
/// "Can't assign requested address", which tells a sound tech nothing.
#[derive(Debug, thiserror::Error)]
pub enum ListenError {
    /// No interface on this machine currently holds `interface`.
    #[error(
        "no network interface currently has address {interface} — pick the interface \
         facing the receivers, and check its cable is connected"
    )]
    InterfaceUnavailable { interface: Ipv4Addr },
    /// Another process holds the port in a way that can't be shared.
    #[error(
        "UDP port {port} is held by another process that isn't sharing it — close \
         other wireless-monitoring tools and try again"
    )]
    PortUnavailable { port: u16 },
    #[error("listening for device announcements failed: {0}")]
    Io(#[from] io::Error),
}

/// How long to listen. One announce interval would suffice for a healthy
/// device; the default takes two so a single dropped multicast packet
/// doesn't hide a receiver that's actually there.
pub fn default_listen_window() -> Duration {
    ANNOUNCE_INTERVAL * 2
}

/// Listens for announcements on `interface` for `window`, returning what it
/// heard.
///
/// `cancel` is polled between reads so the UI can stop a scan early. An
/// empty result is not an error: a network with no Shure gear on it is a
/// perfectly valid answer, which is why the "did we hear *anything*"
/// signal rides in [`ListenOutcome::datagrams_seen`] rather than an `Err`.
pub fn listen(
    interface: Ipv4Addr,
    window: Duration,
    cancel: &AtomicBool,
) -> Result<ListenOutcome, ListenError> {
    let socket = bind_multicast(interface)?;
    let deadline = Instant::now() + window;
    let mut outcome = ListenOutcome::default();
    let mut buf = [0u8; MAX_DATAGRAM];
    // Deduped separately from `devices` because these never become one:
    // every device announces several times inside the window, so counting
    // datagrams here would report a single console as half a dozen.
    let mut unrecognized_keys: Vec<String> = Vec::new();

    while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
        let (len, from) = match socket.recv_from(&mut buf) {
            Ok(v) => v,
            // Read timeouts are the normal quiet case, not a failure.
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(ListenError::Io(e)),
        };
        outcome.datagrams_seen += 1;

        let Some(announce) = parse_announce(&buf[..len]) else {
            tracing::trace!(%from, len, "discovery: datagram is not an announce");
            continue;
        };
        let Some(class) = classify(&announce.fctn) else {
            tracing::debug!(
                %from,
                fctn = %announce.fctn,
                uacn = %announce.uacn,
                "discovery: ignoring unrecognized device function"
            );
            if !unrecognized_keys.contains(&announce.device_key) {
                unrecognized_keys.push(announce.device_key.clone());
                outcome.unrecognized += 1;
            }
            continue;
        };

        // Devices re-announce every ~4 s and our window spans two intervals,
        // so duplicates are the norm rather than the exception.
        if outcome
            .devices
            .iter()
            .any(|d| d.announce.device_key == announce.device_key)
        {
            continue;
        }

        let addr = announce.addr.unwrap_or_else(|| {
            tracing::debug!(%from, "discovery: announce carried no address, using sender");
            *from_ipv4(&from)
        });
        tracing::info!(%addr, fctn = %announce.fctn, uacn = %announce.uacn, "discovery: found device");
        outcome.devices.push(AnnouncedDevice {
            announce,
            class,
            addr,
        });
    }

    // Arrival order is whatever the network happened to deliver first, which
    // makes a rack shuffle between scans. Address order is what an operator
    // expects a rack list to be in.
    outcome.devices.sort_by_key(|d| d.addr);
    Ok(outcome)
}

/// Binds `:8427` with address/port reuse and joins the announce group on
/// `interface`.
///
/// The reuse flags are load-bearing, not boilerplate: without them the bind
/// fails outright when anything else on the machine already holds the port
/// — Wireless Workbench, a vendor utility, or a second mictrace instance —
/// which in a booth is a normal state, not an edge case.
fn bind_multicast(interface: Ipv4Addr) -> Result<UdpSocket, ListenError> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, ANNOUNCE_PORT).into())
        .map_err(|error| match error.kind() {
            io::ErrorKind::AddrInUse => ListenError::PortUnavailable {
                port: ANNOUNCE_PORT,
            },
            _ => ListenError::Io(error),
        })?;
    socket
        .join_multicast_v4(&ANNOUNCE_GROUP, &interface)
        .map_err(|error| {
            if is_interface_unavailable(&error) {
                ListenError::InterfaceUnavailable { interface }
            } else {
                ListenError::Io(error)
            }
        })?;
    socket.set_read_timeout(Some(POLL_TIMEOUT))?;
    Ok(socket.into())
}

/// Whether a failed group join means "no interface holds that address".
///
/// Observed for real by unplugging the rig mid-development, which is exactly
/// how an operator hits it — but the kernels disagree on how to say it.
/// macOS and Windows return `EADDRNOTAVAIL`, which `std` classifies as
/// [`io::ErrorKind::AddrNotAvailable`]. Linux returns `ENODEV`, which `std`
/// leaves `Uncategorized`, so matching on `ErrorKind` alone degrades to a
/// bare "No such device" on the platform most likely to be running headless
/// in a rack.
fn is_interface_unavailable(error: &io::Error) -> bool {
    // `ENODEV`, hardcoded rather than pulled from `libc`: this crate is a
    // dependency-light leaf (see AGENTS.md) and the value is 19 on every Unix
    // we build for.
    #[cfg(unix)]
    let no_such_device = error.raw_os_error() == Some(19);
    #[cfg(not(unix))]
    let no_such_device = false;

    error.kind() == io::ErrorKind::AddrNotAvailable || no_such_device
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn from_ipv4(addr: &std::net::SocketAddr) -> &Ipv4Addr {
    match addr {
        std::net::SocketAddr::V4(v4) => v4.ip(),
        // The socket is bound IPv4-only, so this is unreachable in practice.
        std::net::SocketAddr::V6(_) => &Ipv4Addr::UNSPECIFIED,
    }
}

// ---------------------------------------------------------------------------
// Tests — the socket path needs a real multicast-capable network and is
// exercised by `examples/discovery_scan.rs` against hardware; what's
// unit-testable here is the window default and the outcome shape.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_window_spans_more_than_one_announce_interval() {
        assert!(
            default_listen_window() > ANNOUNCE_INTERVAL,
            "a window of one interval drops a device on a single lost packet"
        );
    }

    /// `unrecognized` counts *devices*, not datagrams. Every device
    /// announces several times inside one listen window, so counting
    /// datagrams reported a single Yamaha console as "6 other devices" on
    /// the real rig — the count is shown to operators, so it has to mean
    /// what it says.
    #[test]
    fn unrecognized_counts_distinct_devices_not_repeat_announcements() {
        let foreign = include_bytes!("../../fixtures/discovery/foreign_yamaha_console.bin");
        let announce = super::super::announce::parse_announce(foreign).expect("fixture parses");
        assert!(
            classify(&announce.fctn).is_none(),
            "fixture must be an unrecognized device for this test to mean anything"
        );

        // Mirrors the dedup the listen loop performs, on the same input it
        // would see from three consecutive announcements of one device.
        let mut keys: Vec<String> = Vec::new();
        let mut unrecognized = 0usize;
        for _ in 0..3 {
            if !keys.contains(&announce.device_key) {
                keys.push(announce.device_key.clone());
                unrecognized += 1;
            }
        }
        assert_eq!(unrecognized, 1, "one device, however often it announces");
    }

    #[test]
    fn an_empty_outcome_reports_nothing_seen() {
        let outcome = ListenOutcome::default();
        assert!(outcome.devices.is_empty());
        assert_eq!(outcome.datagrams_seen, 0);
        assert_eq!(outcome.unrecognized, 0);
    }

    /// A cancelled scan must return promptly rather than burning its window.
    /// Uses the loopback interface: the bind and group join are real, but no
    /// traffic is expected, so this exercises the cancel path only.
    #[test]
    fn a_cancelled_scan_returns_before_its_window_elapses() {
        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        let result = listen(Ipv4Addr::LOCALHOST, Duration::from_secs(30), &cancel);
        // Binding may legitimately fail in a sandboxed CI environment; the
        // assertion that matters is that we didn't wait out the window.
        if result.is_ok() {
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    /// Each kernel reports "no interface holds that address" its own way, and
    /// the booth-friendly message has to survive all of them. This is the
    /// socket-free half of the check below, so a regression names the mapping
    /// rather than blaming the network.
    #[test]
    fn every_platforms_no_such_interface_errno_maps_to_the_actionable_error() {
        // macOS/Windows: EADDRNOTAVAIL, which `std` categorizes for us.
        assert!(is_interface_unavailable(&io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "can't assign requested address"
        )));
        // Linux: ENODEV, which `std` leaves Uncategorized.
        #[cfg(unix)]
        assert!(is_interface_unavailable(&io::Error::from_raw_os_error(19)));
        // Anything else is a genuine I/O failure and must stay one.
        assert!(!is_interface_unavailable(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    /// An address no interface holds must produce the actionable error, not
    /// a bare "Can't assign requested address" (macOS) or "No such device"
    /// (Linux). `203.0.113.0/24` is TEST-NET-3 (RFC 5737) and is never
    /// assigned to a real interface.
    #[test]
    fn an_unassigned_interface_address_names_the_problem() {
        let unassigned = Ipv4Addr::new(203, 0, 113, 1);
        match listen(unassigned, Duration::from_secs(1), &AtomicBool::new(false)) {
            Err(ListenError::InterfaceUnavailable { interface }) => {
                assert_eq!(interface, unassigned);
            }
            other => panic!("expected InterfaceUnavailable, got {other:?}"),
        }
    }
}

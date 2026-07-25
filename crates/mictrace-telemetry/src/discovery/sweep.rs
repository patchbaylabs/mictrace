//! Active subnet sweep (spec/04 §4.5.1, TODO X.15) — the opt-in half of
//! discovery.
//!
//! Passive listening finds everything on the local link, but not gear the
//! announce multicast can't reach: a receiver on another VLAN, or behind a
//! switch not forwarding the group. This sweeps the selected interface's
//! /24 for open control ports instead.
//!
//! ## Off by default, and it must stay that way
//!
//! Unlike [`super::listen`], this puts packets on the show network — up to
//! 254 hosts × one connection attempt per port. That is a deliberate,
//! operator-visible choice (spec/05 §5.9 requires the UI to say so before
//! running it), not something to enable silently because it finds more.
//! Some production gear is genuinely twitchy about scan traffic.
//!
//! Reaching a host here proves only that *something* is listening on that
//! port. It is not evidence of a receiver — [`super::confirm`] decides
//! that by asking the device.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Shure SLP control port.
pub const SHURE_SLP_PORT: u16 = 2202;

/// Sennheiser SSC port.
pub const SENNHEISER_SSC_PORT: u16 = 45;

/// Ports probed when the caller doesn't name any.
pub const DEFAULT_PORTS: [u16; 2] = [SHURE_SLP_PORT, SENNHEISER_SSC_PORT];

/// How many connection attempts run at once. Deliberately modest: the point
/// is to finish in a few seconds without looking like a port scanner to
/// whatever else is on the network.
pub const DEFAULT_CONCURRENCY: usize = 32;

/// Per-host connect timeout. Anything on a healthy LAN answers far inside
/// this; the budget exists so silent hosts don't dominate the sweep.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(400);

/// How to sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepConfig {
    /// Any address within the /24 to sweep — typically the scanning
    /// machine's own address on that network.
    pub within_subnet: Ipv4Addr,
    pub ports: Vec<u16>,
    pub concurrency: usize,
    pub connect_timeout: Duration,
}

impl SweepConfig {
    /// A sweep of the /24 containing `within_subnet`, with default ports,
    /// concurrency, and timeout.
    pub fn new(within_subnet: Ipv4Addr) -> Self {
        Self {
            within_subnet,
            ports: DEFAULT_PORTS.to_vec(),
            concurrency: DEFAULT_CONCURRENCY,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

/// Every `host:port` in the /24 that accepted a TCP connection.
///
/// Ordered by address then port so a scan's results are stable across runs
/// — thread completion order is not.
pub fn sweep(config: &SweepConfig, cancel: &AtomicBool) -> Vec<SocketAddrV4> {
    sweep_inner(config, cancel, &AtomicUsize::new(0))
}

/// Same as [`sweep`], but reports progress as targets are consumed.
///
/// The counter is shared with the workers, so a UI can render "142 / 508"
/// without waiting for the sweep to finish. Returns the hits and the total
/// the counter is climbing towards.
pub fn sweep_with_progress(
    config: &SweepConfig,
    cancel: &AtomicBool,
    progress: Arc<AtomicUsize>,
) -> (Vec<SocketAddrV4>, usize) {
    let total = targets_for(config).len();
    progress.store(0, Ordering::Relaxed);
    let hits = sweep_inner(config, cancel, &progress);
    (hits, total)
}

fn sweep_inner(
    config: &SweepConfig,
    cancel: &AtomicBool,
    progress: &AtomicUsize,
) -> Vec<SocketAddrV4> {
    let targets = targets_for(config);
    if targets.is_empty() {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    let timeout = config.connect_timeout;
    let workers = config.concurrency.clamp(1, targets.len());
    let mut hits: Vec<SocketAddrV4> = Vec::new();

    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut found = Vec::new();
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(target) = targets.get(index) else {
                            break;
                        };
                        if TcpStream::connect_timeout(&SocketAddr::V4(*target), timeout).is_ok() {
                            tracing::debug!(%target, "discovery: sweep hit");
                            found.push(*target);
                        }
                        progress.fetch_add(1, Ordering::Relaxed);
                    }
                    found
                })
            })
            .collect();
        for handle in handles {
            if let Ok(found) = handle.join() {
                hits.extend(found);
            }
        }
    });

    hits.sort_by_key(|a| (*a.ip(), a.port()));
    hits
}

/// Every address:port the sweep will attempt.
///
/// Skips `.0` and `.255` (network and broadcast) and the scanning machine's
/// own address — connecting to ourselves would report a hit for whatever
/// local service happens to be listening, which is never a receiver.
fn targets_for(config: &SweepConfig) -> Vec<SocketAddrV4> {
    let octets = config.within_subnet.octets();
    let mut targets = Vec::new();
    for host in 1..=254u8 {
        let addr = Ipv4Addr::new(octets[0], octets[1], octets[2], host);
        if addr == config.within_subnet {
            continue;
        }
        for &port in &config.ports {
            targets.push(SocketAddrV4::new(addr, port));
        }
    }
    targets
}

/// How many `address:port` attempts a sweep with this config will make.
///
/// Exposed so a progress readout can show a denominator without
/// re-deriving (and drifting from) [`targets_for`]'s own rules about which
/// addresses are skipped.
pub fn target_count(config: &SweepConfig) -> usize {
    targets_for(config).len()
}

/// Whether `addr` is the Shure control port, i.e. worth a confirm probe.
pub fn is_shure_port(addr: &SocketAddrV4) -> bool {
    addr.port() == SHURE_SLP_PORT
}

/// Converts a sweep hit into the [`SocketAddr`] [`super::confirm::confirm`]
/// takes.
pub fn to_socket_addr(addr: &SocketAddrV4) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(*addr.ip()), addr.port())
}

// ---------------------------------------------------------------------------
// Tests — target enumeration is pure and fully testable; the connect path
// needs a real network and is exercised by `examples/discovery_scan.rs`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_the_whole_slash_24_minus_self() {
        let config = SweepConfig::new(Ipv4Addr::new(10, 249, 2, 162));
        let targets = targets_for(&config);
        // 254 hosts, minus ourselves, times two ports.
        assert_eq!(targets.len(), 253 * 2);
        assert!(targets.iter().all(|t| t.ip().octets()[3] != 0));
        assert!(targets.iter().all(|t| t.ip().octets()[3] != 255));
    }

    #[test]
    fn never_probes_the_scanning_machine_itself() {
        let me = Ipv4Addr::new(10, 249, 2, 162);
        let targets = targets_for(&SweepConfig::new(me));
        assert!(
            targets.iter().all(|t| *t.ip() != me),
            "a hit on ourselves is never a receiver"
        );
    }

    #[test]
    fn probes_both_protocol_ports_by_default() {
        let targets = targets_for(&SweepConfig::new(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(targets.iter().any(|t| t.port() == SHURE_SLP_PORT));
        assert!(targets.iter().any(|t| t.port() == SENNHEISER_SSC_PORT));
    }

    #[test]
    fn honours_an_explicit_port_list() {
        let mut config = SweepConfig::new(Ipv4Addr::new(192, 168, 1, 1));
        config.ports = vec![SHURE_SLP_PORT];
        let targets = targets_for(&config);
        assert_eq!(targets.len(), 253);
        assert!(targets.iter().all(is_shure_port));
    }

    /// A cancelled sweep must not work through the whole /24.
    #[test]
    fn a_cancelled_sweep_returns_immediately() {
        let mut config = SweepConfig::new(Ipv4Addr::new(203, 0, 113, 1));
        config.connect_timeout = Duration::from_millis(50);
        let hits = sweep(&config, &AtomicBool::new(true));
        assert!(hits.is_empty());
    }

    #[test]
    fn an_empty_port_list_sweeps_nothing() {
        let mut config = SweepConfig::new(Ipv4Addr::new(192, 168, 1, 1));
        config.ports = Vec::new();
        assert!(targets_for(&config).is_empty());
        assert!(sweep(&config, &AtomicBool::new(false)).is_empty());
    }
}

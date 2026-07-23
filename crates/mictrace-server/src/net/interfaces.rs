//! Network interface enumeration for Settings→Network's "Listen on" picker
//! (spec/05-desktop-ui.md §5.9) — lets an operator restrict
//! [`NetworkServer::spawn`](super::NetworkServer::spawn) to a subset of the
//! machine's interfaces instead of the default "every interface"
//! (`Ipv4Addr::UNSPECIFIED`) bind. Mirrors `crate::device::enumerate_devices`'s
//! shape: a plain listing function, no live-updating/watch machinery.

use std::net::IpAddr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceInfo {
    pub name: String,
    pub addr: IpAddr,
    pub is_loopback: bool,
}

/// Enumerates every address on every network interface this host reports.
/// One entry per (interface, address) pair — a NIC with both an IPv4 and
/// IPv6 address yields two entries, same as how the OS itself reports them
/// and how `NetworkConfig::listen_addrs` binds them (one `quinn::Endpoint`
/// per address). Loopback entries are included, not filtered — same-machine
/// clients are a legitimate case to keep listening on. An enumeration
/// failure (rare OS API error) returns an empty `Vec` rather than an `Err`,
/// so a transient hiccup here never blanks the rest of Settings→Network.
pub fn enumerate_interfaces() -> Vec<InterfaceInfo> {
    if_addrs::get_if_addrs()
        .map(|ifaces| {
            ifaces
                .into_iter()
                .map(|iface| InterfaceInfo {
                    addr: iface.ip(),
                    is_loopback: iface.is_loopback(),
                    name: iface.name,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_does_not_panic() {
        // CI runners' interface sets vary (containers may report only
        // loopback, or nothing) — this must still return cleanly either way.
        let _ = enumerate_interfaces();
    }
}

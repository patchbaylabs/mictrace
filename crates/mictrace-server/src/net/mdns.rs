//! mDNS/DNS-SD announce + shared discovery TXT parsing (spec/03-network-
//! protocol.md §3.1: "Server announces `_mictrace._udp.local` via mDNS with
//! TXT records: `ver`, `name` (show name), `chn` (configured channel-card
//! count), `cert` (SPKI fingerprint), `audio` (`1` while audio runs, `0`
//! otherwise) and, while the OSC bridge is on, `osc`." TODO M4.4/M4.17).
//! Two halves:
//!
//! - [`MdnsAnnounce`]: the server side — registered when `net::NetworkServer`
//!   spawns, unregistered when [`stop`](MdnsAnnounce::stop) runs (called
//!   from `NetworkServer::shutdown`).
//! - [`build_txt_properties`]/[`parse_txt`]/[`is_version_mismatch`]: pure,
//!   side-effect-free helpers both this module's own unit tests and
//!   `mictrace-desktop`'s Connect window (TODO M4.4's browse UI) share for
//!   building/reading a service's TXT record, tolerant of a missing or
//!   garbled field — a hostile or simply out-of-date peer on the LAN must
//!   never be able to crash discovery.
//!
//! Uses the `mdns-sd` crate (spec/01-architecture.md's named discovery
//! choice): it runs its own small background thread (a tiny mDNS daemon)
//! and talks to callers over a plain channel — no dependency on tokio at
//! all, so [`MdnsAnnounce`] is a plain handle held *alongside*
//! `NetworkServer`'s tokio runtime (spec/01 [T3]'s "tokio runtime: QUIC
//! server, telemetry pollers, alert engine, mDNS announce" line is about
//! what runs *concurrently* with the QUIC server, not that mDNS itself must
//! live inside that runtime), not spawned onto it.
//!
//! ## Live TXT updates (TODO M4.19)
//! TXT values that change while the server runs — `audio` when a session is
//! attached/detached, `chn` when the configured card count changes, `osc` —
//! are re-announced with [`MdnsAnnounce::reannounce`], which re-`register`s
//! the same instance with the new record (mdns-sd's documented way to update
//! a service). `net::NetworkServer::attach_session`/`detach_session` call it
//! when `audio` flips, and `NetworkServer::set_announced_channel_count` for a
//! card-count change (the desktop wires that in M4.20). A re-registration
//! failure is logged and never fatal, like every other mDNS failure here.

use std::collections::HashMap;

use mdns_sd::{ServiceDaemon, ServiceInfo, TxtProperties};
use thiserror::Error;

/// spec/03 §3.1's service type.
pub const SERVICE_TYPE: &str = "_mictrace._udp.local.";

const TXT_VER: &str = "ver";
const TXT_NAME: &str = "name";
const TXT_CHN: &str = "chn";
const TXT_CERT: &str = "cert";
/// spec/03 §3.1: `1` while the server's audio session is running, `0`
/// otherwise.
const TXT_AUDIO: &str = "audio";
/// spec/03 §3.8: "present only while the OSC bridge is enabled — `osc` (its
/// UDP port)."
const TXT_OSC: &str = "osc";

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MdnsAnnounceError {
    #[error("failed to start the mDNS daemon: {0}")]
    Daemon(String),
    #[error("failed to build the mDNS service record: {0}")]
    ServiceInfo(String),
    #[error("failed to register the mDNS service: {0}")]
    Register(String),
}

/// What `mictrace-desktop`'s Diagnostics window (spec/05 §5.1) shows for
/// this session's announce attempt — success means clients discovering by
/// mDNS will actually see this server, failure means only manual
/// `host:port` entry (spec/03 §3.1) will reach it. Never fatal to the
/// audio session either way — same "surfaced but nonfatal" convention as a
/// QUIC bind failure (TODO M4.2).
#[derive(Debug, Clone, PartialEq)]
pub enum MdnsStatus {
    Announced { name: String, port: u16 },
    Failed(String),
}

/// Builds the TXT record map spec/03 §3.1 lists — a pure function so its
/// exact key/value shape is unit-testable without a real mDNS daemon.
/// `osc_port` is `Some` only while the OSC bridge (spec/03 §3.8, TODO M5.15)
/// is enabled and bound — `None` omits the `osc` key entirely, rather than
/// announcing a disabled/unbound bridge. `channel_count` is the number of
/// configured channel cards (the count the `StateSnapshot` carries), and
/// `audio_running` becomes the `audio` key (`"1"`/`"0"`).
pub fn build_txt_properties(
    name: &str,
    channel_count: u16,
    cert_fingerprint_hex: &str,
    osc_port: Option<u16>,
    audio_running: bool,
) -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert(TXT_VER.to_string(), mictrace_proto::PROTO_VER.to_string());
    props.insert(TXT_NAME.to_string(), name.to_string());
    props.insert(TXT_CHN.to_string(), channel_count.to_string());
    props.insert(TXT_CERT.to_string(), cert_fingerprint_hex.to_string());
    props.insert(
        TXT_AUDIO.to_string(),
        if audio_running { "1" } else { "0" }.to_string(),
    );
    if let Some(port) = osc_port {
        props.insert(TXT_OSC.to_string(), port.to_string());
    }
    props
}

/// A discovered service's TXT record, decoded into typed fields — every
/// field individually optional so a missing or non-numeric value (a
/// hand-rolled or future-version peer) degrades to "unknown," never a
/// parse failure that would drop the whole discovered row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiscoveredTxt {
    pub proto_ver: Option<u16>,
    pub name: Option<String>,
    pub channel_count: Option<u16>,
    pub cert_fingerprint_hex: Option<String>,
    /// Present only when the announcing server has its OSC bridge enabled
    /// (spec/03 §3.8, TODO M5.15) — see [`build_txt_properties`]'s `osc_port`.
    pub osc_port: Option<u16>,
    /// `Some(true)`/`Some(false)` for `audio=1`/`audio=0`; `None` when the
    /// key is absent (an older announce) or unrecognized — unknown is never
    /// read as "stopped".
    pub audio_running: Option<bool>,
}

/// Parses a discovered service's TXT record — the reading side of
/// [`build_txt_properties`]. Never panics on missing/garbage input (this
/// module's doc comment).
pub fn parse_txt(props: &TxtProperties) -> DiscoveredTxt {
    DiscoveredTxt {
        proto_ver: props
            .get_property_val_str(TXT_VER)
            .and_then(|v| v.parse().ok()),
        name: props.get_property_val_str(TXT_NAME).map(str::to_string),
        channel_count: props
            .get_property_val_str(TXT_CHN)
            .and_then(|v| v.parse().ok()),
        cert_fingerprint_hex: props.get_property_val_str(TXT_CERT).map(str::to_string),
        osc_port: props
            .get_property_val_str(TXT_OSC)
            .and_then(|v| v.parse().ok()),
        audio_running: match props.get_property_val_str(TXT_AUDIO) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        },
    }
}

/// spec/03 §3.3's "mDNS `ver` lets the client warn before connecting" —
/// `true` only when a `ver` value was actually present and differs from
/// this build's `PROTO_VER`. A *missing* `ver` (an old or garbled announce)
/// is a softer "unknown" case the UI can render differently, deliberately
/// not folded into this predicate.
pub fn is_version_mismatch(discovered_ver: Option<u16>) -> bool {
    discovered_ver.is_some_and(|v| v != mictrace_proto::PROTO_VER)
}

/// Machine hostname, used both as the server's mDNS instance name (spec/03
/// §3.1's `name` TXT value, when no show/project-name concept exists yet —
/// see TODO M4.4's scope note in `TODO.md`) and the client's own
/// `Hello.name` (spec/03 §3.3; "client display name: machine hostname" per
/// TODO M4.4). `sysinfo` is already a `mictrace-server` dependency
/// (`memory.rs`), so this adds no new one.
pub fn local_display_name() -> String {
    sysinfo::System::host_name().unwrap_or_else(|| "mictrace".to_string())
}

/// A valid DNS host-label built from `name` — mdns-sd's `ServiceInfo::new`
/// requires a syntactically valid `<label>.local.` hostname for the
/// service's address record, but `name` (this codebase's TXT `name` value,
/// see [`local_display_name`]) may contain characters DNS labels don't
/// allow. Pure and total: any input, including empty or all-punctuation,
/// produces a valid non-empty label.
fn sanitize_host_label(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "mictrace-server".to_string()
    } else {
        trimmed.to_string()
    }
}

/// A running mDNS announce (spec/03 §3.1) — registered by
/// [`start`](Self::start), unregistered by [`stop`](Self::stop) (called
/// from `net::NetworkServer::shutdown`, mirroring the QUIC endpoint's own
/// graceful-close-then-teardown shape).
pub struct MdnsAnnounce {
    daemon: ServiceDaemon,
    fullname: String,
    name: String,
    port: u16,
    /// Kept so [`reannounce`](Self::reannounce) can rebuild the record; the
    /// fields that never change for one announce.
    cert_fingerprint_hex: String,
}

/// Builds the registrable service record — shared by [`MdnsAnnounce::start`]
/// and [`MdnsAnnounce::reannounce`] so both produce the identical instance
/// name/host and differ only in their TXT values.
fn build_service_info(
    name: &str,
    port: u16,
    txt: HashMap<String, String>,
) -> Result<ServiceInfo, MdnsAnnounceError> {
    let host_name = format!("{}.local.", sanitize_host_label(name));
    Ok(
        ServiceInfo::new(SERVICE_TYPE, name, &host_name, "", port, txt)
            .map_err(|err| MdnsAnnounceError::ServiceInfo(err.to_string()))?
            .enable_addr_auto(),
    )
}

impl MdnsAnnounce {
    /// Registers `_mictrace._udp.local.` with the TXT records spec/03 §3.1
    /// lists. Never panics — every failure mode (daemon startup, service
    /// record construction, registration itself) is an `Err`, logged and
    /// surfaced by the caller (`net::NetworkServer::spawn`) as a nonfatal
    /// [`MdnsStatus::Failed`], same convention as a QUIC bind failure (TODO
    /// M4.2).
    pub fn start(
        name: &str,
        port: u16,
        channel_count: u16,
        cert_fingerprint_hex: &str,
        osc_port: Option<u16>,
        audio_running: bool,
    ) -> Result<Self, MdnsAnnounceError> {
        let daemon =
            ServiceDaemon::new().map_err(|err| MdnsAnnounceError::Daemon(err.to_string()))?;
        let props = build_txt_properties(
            name,
            channel_count,
            cert_fingerprint_hex,
            osc_port,
            audio_running,
        );
        let service_info = build_service_info(name, port, props)?;
        let fullname = service_info.get_fullname().to_string();
        daemon
            .register(service_info)
            .map_err(|err| MdnsAnnounceError::Register(err.to_string()))?;
        tracing::info!(%name, port, %fullname, "mDNS announce registered");
        Ok(Self {
            daemon,
            fullname,
            name: name.to_string(),
            port,
            cert_fingerprint_hex: cert_fingerprint_hex.to_string(),
        })
    }

    /// Re-registers this announce with fresh TXT values (module doc comment's
    /// "Live TXT updates"). Non-blocking (a command to the daemon thread).
    /// The caller logs an `Err` and carries on — the announce keeps
    /// advertising its previous record.
    pub fn reannounce(
        &self,
        channel_count: u16,
        osc_port: Option<u16>,
        audio_running: bool,
    ) -> Result<(), MdnsAnnounceError> {
        let props = build_txt_properties(
            &self.name,
            channel_count,
            &self.cert_fingerprint_hex,
            osc_port,
            audio_running,
        );
        let service_info = build_service_info(&self.name, self.port, props)?;
        self.daemon
            .register(service_info)
            .map_err(|err| MdnsAnnounceError::Register(err.to_string()))?;
        tracing::debug!(
            channel_count,
            ?osc_port,
            audio_running,
            "mDNS announce updated"
        );
        Ok(())
    }

    pub fn status(&self) -> MdnsStatus {
        MdnsStatus::Announced {
            name: self.name.clone(),
            port: self.port,
        }
    }

    /// Unregisters and shuts the daemon down. Best-effort/logged, never
    /// panics, and never waits on the confirmation channels either command
    /// returns — a technician tearing down a session must never be blocked
    /// by mDNS cleanup (this module's "nonfatal" convention, same as
    /// everywhere else in `net`).
    pub fn stop(self) {
        if let Err(err) = self.daemon.unregister(&self.fullname) {
            tracing::debug!(error = %err, "mDNS unregister failed (daemon likely already gone)");
        }
        if let Err(err) = self.daemon.shutdown() {
            tracing::debug!(error = %err, "mDNS daemon shutdown failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_txt_properties_carries_every_spec_03_field() {
        let props = build_txt_properties("FOH Server", 32, "abc123", None, true);
        assert_eq!(
            props.get(TXT_VER),
            Some(&mictrace_proto::PROTO_VER.to_string())
        );
        assert_eq!(props.get(TXT_NAME), Some(&"FOH Server".to_string()));
        assert_eq!(props.get(TXT_CHN), Some(&"32".to_string()));
        assert_eq!(props.get(TXT_CERT), Some(&"abc123".to_string()));
        assert_eq!(props.get(TXT_OSC), None);
        assert_eq!(props.get(TXT_AUDIO), Some(&"1".to_string()));
    }

    #[test]
    fn build_txt_properties_audio_is_zero_when_audio_is_stopped() {
        let props = build_txt_properties("FOH Server", 32, "abc123", None, false);
        assert_eq!(props.get(TXT_AUDIO), Some(&"0".to_string()));
    }

    #[test]
    fn build_txt_properties_includes_osc_port_only_when_the_bridge_is_enabled() {
        let props = build_txt_properties("FOH Server", 32, "abc123", Some(48621), true);
        assert_eq!(props.get(TXT_OSC), Some(&"48621".to_string()));
    }

    fn txt_properties_from(pairs: &[(&str, &str)]) -> TxtProperties {
        // `ServiceInfo` is the only public way `mdns-sd` exposes to build a
        // `TxtProperties` from key/value pairs — round-tripping through a
        // throwaway service record is the simplest way to get one for
        // `parse_txt`'s tests without depending on the crate's private
        // encode/decode internals.
        let props: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let info = ServiceInfo::new(SERVICE_TYPE, "test", "test.local.", "", 1234, props)
            .expect("build throwaway service info");
        info.get_properties().clone()
    }

    #[test]
    fn parse_txt_round_trips_a_well_formed_record() {
        let txt = txt_properties_from(&[
            ("ver", "1"),
            ("name", "FOH Server"),
            ("chn", "32"),
            ("cert", "abc123"),
        ]);
        let parsed = parse_txt(&txt);
        assert_eq!(parsed.proto_ver, Some(1));
        assert_eq!(parsed.name, Some("FOH Server".to_string()));
        assert_eq!(parsed.channel_count, Some(32));
        assert_eq!(parsed.cert_fingerprint_hex, Some("abc123".to_string()));
        assert_eq!(parsed.osc_port, None);
    }

    #[test]
    fn parse_txt_reads_the_osc_port_when_present() {
        let txt = txt_properties_from(&[("name", "FOH Server"), ("osc", "48621")]);
        assert_eq!(parse_txt(&txt).osc_port, Some(48621));
    }

    #[test]
    fn parse_txt_reads_the_audio_flag() {
        let on = txt_properties_from(&[("audio", "1")]);
        assert_eq!(parse_txt(&on).audio_running, Some(true));
        let off = txt_properties_from(&[("audio", "0")]);
        assert_eq!(parse_txt(&off).audio_running, Some(false));
    }

    #[test]
    fn parse_txt_treats_a_garbage_or_absent_audio_flag_as_unknown() {
        let garbage = txt_properties_from(&[("audio", "yes")]);
        assert_eq!(parse_txt(&garbage).audio_running, None);
        // An older (pre-v4) announce has no `audio` key at all.
        let older = txt_properties_from(&[("ver", "3"), ("name", "Old Server")]);
        assert_eq!(parse_txt(&older).audio_running, None);
    }

    #[test]
    fn parse_txt_tolerates_missing_fields() {
        let txt = txt_properties_from(&[("name", "Bare Server")]);
        let parsed = parse_txt(&txt);
        assert_eq!(parsed.proto_ver, None);
        assert_eq!(parsed.name, Some("Bare Server".to_string()));
        assert_eq!(parsed.channel_count, None);
        assert_eq!(parsed.cert_fingerprint_hex, None);
        assert_eq!(parsed.osc_port, None);
    }

    #[test]
    fn parse_txt_tolerates_garbage_numeric_fields() {
        let txt = txt_properties_from(&[("ver", "not-a-number"), ("chn", "-5")]);
        let parsed = parse_txt(&txt);
        assert_eq!(parsed.proto_ver, None);
        assert_eq!(parsed.channel_count, None);
    }

    #[test]
    fn parse_txt_on_an_entirely_empty_record_is_all_none() {
        let txt = txt_properties_from(&[]);
        assert_eq!(parse_txt(&txt), DiscoveredTxt::default());
    }

    #[test]
    fn version_mismatch_is_true_only_for_a_present_and_different_version() {
        assert!(!is_version_mismatch(None));
        assert!(!is_version_mismatch(Some(mictrace_proto::PROTO_VER)));
        assert!(is_version_mismatch(Some(mictrace_proto::PROTO_VER + 1)));
        assert!(is_version_mismatch(Some(0)));
    }

    #[test]
    fn sanitize_host_label_keeps_alphanumerics_and_hyphens() {
        assert_eq!(sanitize_host_label("foh-server-1"), "foh-server-1");
    }

    #[test]
    fn sanitize_host_label_replaces_disallowed_characters() {
        assert_eq!(
            sanitize_host_label("Anna's MacBook Pro"),
            "Anna-s-MacBook-Pro"
        );
    }

    #[test]
    fn sanitize_host_label_never_produces_an_empty_or_hyphen_only_label() {
        assert_eq!(sanitize_host_label(""), "mictrace-server");
        assert_eq!(sanitize_host_label("!!!"), "mictrace-server");
        assert_eq!(sanitize_host_label("---"), "mictrace-server");
    }

    #[test]
    fn local_display_name_is_never_empty() {
        assert!(!local_display_name().is_empty());
    }

    #[test]
    fn mdns_announce_status_reports_the_registered_name_and_port() {
        // Doesn't require a real daemon: `status()` is a pure read of the
        // fields `start()` stored, exercised directly here to avoid every
        // test in this module depending on real multicast (this crate's
        // "no correctness test depends on real multicast" convention,
        // TODO.md M4.4 — the real register/browse path is covered by the
        // `#[ignore]`d loopback test in `tests/mdns.rs`).
        let announce = MdnsAnnounce {
            daemon: ServiceDaemon::new().expect("start a real daemon thread for this unit test"),
            fullname: "Test._mictrace._udp.local.".to_string(),
            name: "Test".to_string(),
            port: 48620,
            cert_fingerprint_hex: "ab".to_string(),
        };
        assert_eq!(
            announce.status(),
            MdnsStatus::Announced {
                name: "Test".to_string(),
                port: 48620,
            }
        );
        announce.stop();
    }

    #[test]
    fn service_info_txt_flips_audio_and_carries_updated_chn_and_osc() {
        let record = |chn, osc, audio| {
            let txt = build_txt_properties("Test", chn, "ab", osc, audio);
            let info = build_service_info("Test", 48620, txt).expect("builds");
            let props = info.get_properties();
            let get = |key: &str| props.get_property_val_str(key).map(str::to_string);
            (get("audio"), get("chn"), get("osc"), get("cert"))
        };
        assert_eq!(
            record(16, None, true),
            (Some("1".into()), Some("16".into()), None, Some("ab".into()))
        );
        assert_eq!(
            record(24, Some(9000), false),
            (
                Some("0".into()),
                Some("24".into()),
                Some("9000".into()),
                Some("ab".into())
            )
        );
    }
}

//! Real mDNS register→browse loopback (TODO M4.4, spec/03 §3.1). `#[ignore]`d
//! by default: this is the one test in this crate that depends on real
//! multicast actually working on the machine it runs on, which CI
//! containers frequently block or sandbox away entirely (this crate's
//! `mdns.rs` unit tests and `tests/network.rs`'s loopback QUIC tests are
//! deliberately built to never depend on it — see `mdns.rs`'s module doc
//! comment). Run manually with `cargo test -p mictrace-server --test mdns --
//! --ignored` on a machine where mDNS/Bonjour is known to work.

use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use mictrace_server::net::mdns::{self, MdnsAnnounce};

#[test]
#[ignore = "depends on real multicast working on this machine — manual verification only, see module doc comment"]
fn announced_service_is_discoverable_with_the_right_txt_records() {
    let announce = MdnsAnnounce::start(
        "Integration Test Server",
        48_621,
        16,
        "deadbeef",
        None,
        true,
    )
    .expect("register a real mDNS announce");

    let browser = ServiceDaemon::new().expect("start a real mDNS browse daemon");
    let receiver = browser
        .browse(mdns::SERVICE_TYPE)
        .expect("start browsing for the mictrace service type");

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut resolved = None;
    while std::time::Instant::now() < deadline {
        if let Ok(ServiceEvent::ServiceResolved(service)) =
            receiver.recv_timeout(Duration::from_millis(500))
        {
            if service.get_properties().get_property_val_str("name")
                == Some("Integration Test Server")
            {
                resolved = Some(service);
                break;
            }
        }
    }

    let service = resolved.expect("the announced service must be discoverable within 10s");
    let txt = mdns::parse_txt(service.get_properties());
    assert_eq!(txt.name.as_deref(), Some("Integration Test Server"));
    assert_eq!(txt.channel_count, Some(16));
    assert_eq!(txt.cert_fingerprint_hex.as_deref(), Some("deadbeef"));
    assert_eq!(txt.audio_running, Some(true));
    assert_eq!(txt.proto_ver, Some(mictrace_proto::PROTO_VER));
    assert_eq!(service.get_port(), 48_621);

    let _ = browser.stop_browse(mdns::SERVICE_TYPE);
    let _ = browser.shutdown();
    announce.stop();
}

//! Manual passive discovery scan against a real network (TODO X.14).
//!
//! Joins the Shure announce multicast group on the given interface address
//! and prints every device that announces itself during the listen window.
//! **Sends nothing** — devices announce unprompted, so this is a pure
//! listener and is safe to run against house or rental gear.
//!
//! The interface address is required rather than guessed: a show machine
//! typically has several NICs (production LAN, Dante, Wi-Fi) and joining
//! the group on the wrong one silently hears nothing.
//!
//! With `--confirm`, each discovered device is then asked what it is over
//! its own protocol (one `< GET 0 ALL >`, still read-only — no `SET`), which
//! is what establishes real channel count and per-channel names.
//!
//! Usage:
//!   cargo run -p mictrace-telemetry --example discovery_scan -- <iface-ip> [seconds] [--confirm]
//!
//! On macOS the terminal running this needs Local Network permission,
//! otherwise it reports zero datagrams seen rather than an error.

use std::env;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use mictrace_telemetry::discovery::{self, sweep::SHURE_SLP_PORT, DeviceClass};

fn main() -> ExitCode {
    let argv: Vec<String> = env::args().skip(1).collect();
    let do_confirm = argv.iter().any(|a| a == "--confirm");
    let mut args = argv.iter().filter(|a| !a.starts_with("--")).cloned();
    let Some(iface) = args.next() else {
        eprintln!(
            "usage: discovery_scan <iface-ip> [seconds]\n\
             \n\
             <iface-ip> is this machine's address on the network to scan,\n\
             e.g. 10.249.2.162 — see `ifconfig` / `ip addr`."
        );
        return ExitCode::FAILURE;
    };
    let iface: Ipv4Addr = match iface.parse() {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!("not an IPv4 address: {iface} ({error})");
            return ExitCode::FAILURE;
        }
    };
    let window = args
        .next()
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(discovery::default_listen_window);

    println!(
        "listening on {iface} for {:.1}s (passive — nothing is sent)\n",
        window.as_secs_f32()
    );

    let outcome = match discovery::listen(iface, window, &AtomicBool::new(false)) {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("listen failed: {error}");
            return ExitCode::FAILURE;
        }
    };

    for device in &outcome.devices {
        let class = match device.class {
            DeviceClass::Receiver { nominal_channels } => {
                format!("receiver, {nominal_channels}ch nominal")
            }
            DeviceClass::Charger => "charger (not bindable)".to_string(),
        };
        println!(
            "{:<16} {:<10} {:<24} {:<8} {}",
            device.addr.to_string(),
            device.announce.device_key,
            device.announce.uacn,
            device.announce.fctn,
            class,
        );
    }

    println!(
        "\n{} device(s), {} unrecognized, {} datagram(s) seen",
        outcome.devices.len(),
        outcome.unrecognized,
        outcome.datagrams_seen,
    );

    if do_confirm {
        println!("\nconfirming over TCP :{SHURE_SLP_PORT} (GET only, nothing is written)\n");
        for device in &outcome.devices {
            let addr = SocketAddr::new(IpAddr::V4(device.addr), SHURE_SLP_PORT);
            match discovery::confirm(addr) {
                Ok(confirmed) => {
                    let names: Vec<String> = (1..=confirmed.channels)
                        .map(|ch| confirmed.channel_name(ch).unwrap_or("-").to_string())
                        .collect();
                    println!(
                        "{:<16} {:<8} fw {:<8} {:>2}ch  {:<16} names=[{}]",
                        device.addr.to_string(),
                        confirmed.model,
                        confirmed.firmware,
                        confirmed.channels,
                        confirmed.name,
                        names.join(","),
                    );
                }
                Err(error) => println!("{:<16} confirm failed: {error}", device.addr.to_string()),
            }
        }
    }
    if outcome.datagrams_seen == 0 {
        println!(
            "\nNo datagrams at all. Either nothing announces on this network, or\n\
             this process can't receive multicast on {iface} — on macOS check the\n\
             terminal app's Local Network permission."
        );
    }
    ExitCode::SUCCESS
}

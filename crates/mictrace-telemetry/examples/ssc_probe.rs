//! Manual probe against a real Sennheiser SSC receiver (EW-DX / Digital 6000).
//!
//! For the ⛔ HUMAN hardware-validation half of M5.3: sends the combined,
//! read-only SSC query datagram (all leaves as `null` — a pure getter, no
//! side effects on the receiver) and prints every raw reply datagram
//! received for ~10 seconds, then exits.
//!
//! Usage:
//!   cargo run -p mictrace-telemetry --example ssc_probe -- <host> [port] [--channels N] [--family ewdx|d6000]
//!
//! Defaults: port 45, 2 channels, family ewdx.

use std::env;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use mictrace_telemetry::sennheiser_ssc::{build_query, SscFamily};

const DEFAULT_PORT: u16 = 45;
const PROBE_DURATION: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_millis(200);

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: ssc_probe <host> [port] [--channels N] [--family ewdx|d6000]");
        std::process::exit(1);
    }

    let host = args[0].clone();
    let mut port = DEFAULT_PORT;
    let mut channels: u16 = 2;
    let mut family = SscFamily::EwDx;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--channels" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("--channels requires a numeric value");
                    std::process::exit(1);
                };
                let Ok(n) = raw.parse::<u16>() else {
                    eprintln!("--channels value must be a number, got {raw:?}");
                    std::process::exit(1);
                };
                channels = n;
            }
            "--family" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("--family requires a value (ewdx|d6000)");
                    std::process::exit(1);
                };
                family = match raw.as_str() {
                    "ewdx" => SscFamily::EwDx,
                    "d6000" => SscFamily::Digital6000,
                    other => {
                        eprintln!("unrecognized --family value: {other} (expected ewdx|d6000)");
                        std::process::exit(1);
                    }
                };
            }
            other => match other.parse::<u16>() {
                Ok(p) => port = p,
                Err(_) => {
                    eprintln!("unrecognized argument: {other}");
                    std::process::exit(1);
                }
            },
        }
        i += 1;
    }

    let addr = format!("{host}:{port}");
    println!("connecting (UDP) to {addr}...");
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("bind failed: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = socket.connect(&addr) {
        eprintln!("connect failed: {e}");
        std::process::exit(1);
    }
    if let Err(e) = socket.set_read_timeout(Some(READ_TIMEOUT)) {
        eprintln!("set_read_timeout failed: {e}");
        std::process::exit(1);
    }

    let query = build_query(channels, family);
    println!("> {query}");
    if let Err(e) = socket.send(query.as_bytes()) {
        eprintln!("send failed: {e}");
        std::process::exit(1);
    }

    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + PROBE_DURATION;
    let mut last_resend = Instant::now();
    while Instant::now() < deadline {
        // Re-send every ~1s in case the first query is dropped or the
        // receiver only replies to the most recent request.
        if last_resend.elapsed() >= Duration::from_secs(1) {
            let _ = socket.send(query.as_bytes());
            last_resend = Instant::now();
        }
        match socket.recv(&mut buf) {
            Ok(n) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                println!("{text}");
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => {
                eprintln!("recv error: {e}");
                break;
            }
        }
    }
    println!("done.");
}

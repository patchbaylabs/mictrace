//! Manual probe against a real Shure SLP receiver (ULX-D/QLX-D/AD/SLX-D).
//!
//! For the ⛔ HUMAN hardware-validation half of M5.2: connects to `<host>
//! [port]`, sends `< GET 0 ALL >`, and prints every framed message received
//! for ~10 seconds, then exits.
//!
//! **Read-only, with no way to opt out.** mictrace never writes a property to
//! a receiver on any code path (spec/04 §4.5.1, TODO X.18), and that has to
//! include the diagnostic tools — this example is pointed at house and rental
//! racks precisely when someone is unsure what the gear is doing.
//!
//! This previously had a `--meter <ms>` flag that sent
//! `< SET 0 METER_RATE <ms> >` to turn on push metering. It was removed with
//! X.18: `--rf` now polls `< GET 0 RX_RF_LVL >` and `< GET 0 RF_ANTENNA >`
//! instead, which yields the same RF data without changing device state that
//! other control systems on the network may depend on.
//!
//! `--source` instead drives the real [`ShureSlpSource`] and prints the
//! `TelemetrySample`s it produces, which is what actually reaches the alert
//! engine — use it to validate the whole fold, not just the wire.
//!
//! Usage:
//!   cargo run -p mictrace-telemetry --example slp_probe -- <host> [port] [--rf|--source]

use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use mictrace_telemetry::shure_slp::{Framer, ShureSlpSource, SlpConfig, SlpFamily};
use mictrace_telemetry::ReceiverSource;

const DEFAULT_PORT: u16 = 2202;
const PROBE_DURATION: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_millis(200);
const RF_POLL_INTERVAL: Duration = Duration::from_secs(1);

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: slp_probe <host> [port] [--rf]");
        std::process::exit(1);
    }

    let host = args[0].clone();
    let mut port = DEFAULT_PORT;
    let mut poll_rf = false;
    let mut use_source = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rf" => poll_rf = true,
            "--source" => use_source = true,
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

    if use_source {
        run_source(&host, port);
        return;
    }

    let addr = format!("{host}:{port}");
    println!("connecting to {addr}...");
    let mut stream = match TcpStream::connect(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("connect failed: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = stream.set_read_timeout(Some(READ_TIMEOUT)) {
        eprintln!("set_read_timeout failed: {e}");
        std::process::exit(1);
    }

    send(&mut stream, "GET 0 ALL");

    let mut framer = Framer::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + PROBE_DURATION;
    let mut last_rf_poll = Instant::now();
    while Instant::now() < deadline {
        // The read-only replacement for the old `--meter` flag: ask for the
        // metered properties instead of asking the device to push them.
        if poll_rf && last_rf_poll.elapsed() >= RF_POLL_INTERVAL {
            send(&mut stream, "GET 0 RX_RF_LVL");
            send(&mut stream, "GET 0 RF_ANTENNA");
            last_rf_poll = Instant::now();
        }
        match stream.read(&mut buf) {
            Ok(0) => {
                println!("connection closed by peer");
                break;
            }
            Ok(n) => {
                for msg in framer.feed(&buf[..n]) {
                    println!("{msg}");
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => {
                eprintln!("read error: {e}");
                break;
            }
        }
    }
    println!("done.");
}

fn send(stream: &mut TcpStream, body: &str) {
    let framed = format!("< {body} >");
    println!("> {framed}");
    if let Err(e) = stream.write_all(framed.as_bytes()) {
        eprintln!("write failed: {e}");
        return;
    }
    if let Err(e) = stream.flush() {
        eprintln!("flush failed: {e}");
    }
}

/// Drives the real `ShureSlpSource` and prints the samples it yields — the
/// end-to-end path an operator's alerts actually depend on.
fn run_source(host: &str, port: u16) {
    let mut source =
        ShureSlpSource::new(SlpConfig::new(host.to_string(), SlpFamily::UlxQlx, 4).with_port(port));
    println!(
        "polling ShureSlpSource for {}s...\n",
        PROBE_DURATION.as_secs()
    );
    let deadline = Instant::now() + PROBE_DURATION;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1000));
        let samples = source.poll();
        if samples.is_empty() {
            println!("(no samples — not connected yet)");
            continue;
        }
        for s in samples {
            println!(
                "ch {:>2}  rf_a {:>6}  rf_b {:>6}  quality {:>4}  carrier {:<5}  batt {:>4}",
                s.receiver.rx_channel,
                s.rf_a_dbm.map_or("-".into(), |v| format!("{v} dBm")),
                s.rf_b_dbm.map_or("-".into(), |v| format!("{v} dBm")),
                s.quality.map_or("-".into(), |v| v.to_string()),
                s.carrier,
                s.battery.map_or("-".into(), |v| format!("{v}%")),
            );
        }
        println!();
    }
}

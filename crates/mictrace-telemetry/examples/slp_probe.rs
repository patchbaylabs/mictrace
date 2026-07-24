//! Manual probe against a real Shure SLP receiver (ULX-D/QLX-D/AD/SLX-D).
//!
//! For the ⛔ HUMAN hardware-validation half of M5.2: connects to `<host>
//! [port]`, sends `< GET 0 ALL >`, and prints every framed message received
//! for ~10 seconds, then exits. Read-only by default — it only sends
//! `< SET 0 METER_RATE <ms> >` (to turn on continuous `SAMPLE` push
//! metering) when given an explicit `--meter <ms>` flag.
//!
//! Usage:
//!   cargo run -p mictrace-telemetry --example slp_probe -- <host> [port] [--meter <ms>]

use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use mictrace_telemetry::shure_slp::Framer;

const DEFAULT_PORT: u16 = 2202;
const PROBE_DURATION: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_millis(200);

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: slp_probe <host> [port] [--meter <ms>]");
        std::process::exit(1);
    }

    let host = args[0].clone();
    let mut port = DEFAULT_PORT;
    let mut meter_ms: Option<u32> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--meter" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("--meter requires a numeric ms value");
                    std::process::exit(1);
                };
                let Ok(ms) = raw.parse::<u32>() else {
                    eprintln!("--meter value must be a number, got {raw:?}");
                    std::process::exit(1);
                };
                meter_ms = Some(ms);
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
    if let Some(ms) = meter_ms {
        send(&mut stream, &format!("SET 0 METER_RATE {ms}"));
    }

    let mut framer = Framer::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + PROBE_DURATION;
    while Instant::now() < deadline {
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

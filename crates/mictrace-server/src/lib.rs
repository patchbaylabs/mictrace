//! Capture (cpal), engine host, QUIC server, telemetry pollers
//! (spec/01-architecture.md). Full capture/QUIC land starting M1/M4.

pub mod audio_codec;
pub mod audio_stream;
pub mod capture;
pub mod client_output;
pub mod device;
pub mod engine_thread;
pub mod latency;
pub mod memory;
pub mod net;
pub mod telemetry_discovery;

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-server");
    }
}

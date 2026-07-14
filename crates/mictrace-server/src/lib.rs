//! Capture (cpal), engine host, QUIC server, telemetry pollers
//! (spec/01-architecture.md). Full capture/QUIC land starting M1/M4.

pub mod device;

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

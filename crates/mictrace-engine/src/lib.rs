//! DSP + buffers. No I/O, no UI, no network (see spec/01-architecture.md).
//! Replay (§2.3) is RAM-resident, so the crate needs no `unsafe` for it.
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![forbid(unsafe_code)]

pub mod calibrate;
pub mod decimate;
pub mod fixture;
pub mod fixture_gate;
pub mod fixture_gen;
pub mod meters;
pub mod mixbus;
pub mod replay;
pub mod ring;
pub mod scp;
pub mod tick;
pub mod transport;

/// Remaining DSP modules (ltc) land in M3.
pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-engine");
    }
}

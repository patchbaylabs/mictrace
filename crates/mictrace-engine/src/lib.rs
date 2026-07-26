//! DSP + buffers. No I/O, no UI, no network (see spec/01-architecture.md).
//! Replay (§2.3) is RAM-resident, so the crate needs no `unsafe` for it.
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![forbid(unsafe_code)]

pub mod calibrate;
pub mod decimate;
pub mod fd;
pub mod fd_capture;
pub mod fixture;
pub mod fixture_gate;
pub mod fixture_gen;
pub mod ltc;
pub mod meters;
pub mod mine;
pub mod mixbus;
pub mod replay;
pub mod resample;
pub mod ring;
pub mod tick;
pub mod transport;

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

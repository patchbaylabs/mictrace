//! DSP + buffers. No UI, no network; the only I/O is replay's mmap-backed
//! ring files (see spec/01-architecture.md).
#![deny(clippy::unwrap_used, clippy::expect_used)]
// `deny` rather than `forbid` since M2.1: replay's mmap construction needs
// `unsafe`, isolated per M0.3 behind the single narrowly-scoped
// `#[allow(unsafe_code)]` on `replay::map`. Everything else stays safe.
#![deny(unsafe_code)]

pub mod meters;
pub mod mixbus;
pub mod replay;
pub mod ring;
pub mod tick;
pub mod transport;

/// Remaining DSP modules (scp, ltc, decimate) land starting M2/M3.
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

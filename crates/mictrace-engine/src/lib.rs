//! DSP + buffers. No I/O, no UI, no network (see spec/01-architecture.md).
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![forbid(unsafe_code)]

/// Placeholder identifying the engine crate; real DSP modules (ring, meters,
/// mixbus, scp, ltc, decimate, replay) land starting M1.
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

//! Wireless receiver integrations behind the `ReceiverSource` trait
//! (spec/04-data-model.md §4.5). Shure SLP + Sennheiser SSC land starting M5.1.

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-telemetry");
    }
}

//! UniFFI bindings for iOS: wraps mictrace-core + client net (spec/06-ios-remote.md).
//! `RemoteSession` lands at M6.1.

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-ffi");
    }

    #[test]
    fn depends_on_core() {
        assert_eq!(mictrace_core::crate_name(), "mictrace-core");
    }
}

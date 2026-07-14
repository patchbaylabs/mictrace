//! Wire protocol: message enums, postcard codecs, versioning (spec/03-network-protocol.md).
//! `Command`/`Event` enums and `proto_ver` land starting M4.1.

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-proto");
    }
}

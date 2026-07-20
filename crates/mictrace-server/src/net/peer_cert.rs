//! Shared "get the SHA-256 SPKI fingerprint out of an arbitrary
//! DER-encoded X.509 certificate" helper. Two callers need this:
//! `connection.rs`'s pairing gate (fingerprinting a *connecting client's*
//! presented cert against `pairing::PairedClientsStore`) and
//! `tofu::TofuVerifier` (fingerprinting a *server's* presented cert against
//! a pinned/first-use expectation). `identity::TlsIdentity` deliberately
//! does **not** use this: it computes its own fingerprint directly off the
//! `rcgen::KeyPair` it minted the cert from (cheaper, no parsing needed) —
//! this module is specifically for a certificate this process didn't
//! generate itself.
//!
//! Parsing (rather than hashing the whole certificate DER) matters because
//! both this server's and clients' certs are freshly self-signed on every
//! process start (`identity.rs`'s doc comment) — only the SubjectPublicKeyInfo
//! is stable across restarts, the surrounding certificate's serial
//! number/validity window is not. Pinning the whole cert DER would break
//! every pin on the very next restart, defeating the point of persisting a
//! keypair at all.

use rustls::pki_types::CertificateDer;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// A certificate that couldn't be parsed as X.509 DER — from a peer that's
/// either buggy or actively hostile, never something this codebase itself
/// produces (its own certs always parse, since it always builds them via
/// `rcgen`). Carries a `Debug`-formatted inner reason (`x509_parser`'s
/// `nom::Err<X509Error>` doesn't reliably implement `Display`) rather than
/// wrapping it directly, keeping this crate's error surface independent of
/// `x509_parser`'s.
#[derive(Debug, Error)]
#[error("failed to parse X.509 certificate: {0}")]
pub struct PeerCertError(String);

/// Lowercase-hex SHA-256 SPKI fingerprint of `cert` — the same fingerprint
/// shape `identity::TlsIdentity::fingerprint_hex` produces for a locally
/// minted identity, computed here from the raw ASN.1 DER of a certificate
/// received over the wire instead.
pub(crate) fn spki_fingerprint_hex(cert: &CertificateDer<'_>) -> Result<String, PeerCertError> {
    let (_, parsed) = x509_parser::parse_x509_certificate(cert.as_ref())
        .map_err(|err| PeerCertError(format!("{err:?}")))?;
    let digest = Sha256::digest(parsed.public_key().raw);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair};

    fn self_signed_cert(key_pair: &KeyPair) -> CertificateDer<'static> {
        let params = CertificateParams::new(vec!["localhost".to_string()]).expect("params");
        let cert = params.self_signed(key_pair).expect("self-sign");
        cert.der().clone()
    }

    #[test]
    fn fingerprint_matches_the_keypairs_own_spki_hash() {
        use rcgen::PublicKeyData;
        let key_pair = KeyPair::generate().expect("generate");
        let cert = self_signed_cert(&key_pair);

        let expected: [u8; 32] = Sha256::digest(key_pair.subject_public_key_info()).into();
        let expected_hex: String = expected.iter().map(|b| format!("{b:02x}")).collect();

        assert_eq!(spki_fingerprint_hex(&cert).expect("parse"), expected_hex);
    }

    #[test]
    fn different_keypairs_produce_different_fingerprints() {
        let a = KeyPair::generate().expect("generate a");
        let b = KeyPair::generate().expect("generate b");
        let cert_a = self_signed_cert(&a);
        let cert_b = self_signed_cert(&b);
        assert_ne!(
            spki_fingerprint_hex(&cert_a).expect("parse a"),
            spki_fingerprint_hex(&cert_b).expect("parse b"),
        );
    }

    #[test]
    fn garbage_bytes_are_a_parse_error_not_a_panic() {
        let garbage = CertificateDer::from(vec![0u8, 1, 2, 3, 4]);
        assert!(spki_fingerprint_hex(&garbage).is_err());
    }
}

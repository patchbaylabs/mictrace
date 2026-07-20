//! Server TLS identity (spec/03-network-protocol.md §3.1 "Discovery &
//! pairing", the "Wire details (v1)" block's TLS mention): a self-signed
//! certificate whose **keypair** is generated once and persisted to disk so
//! the certificate's SPKI fingerprint stays stable across restarts. M4.3's
//! client TOFU store and M4.4's mDNS `cert` TXT record both pin against
//! that fingerprint — if it changed on every restart, every paired client
//! would have to re-pair before every show.
//!
//! Only the *keypair* is persisted, not a serialized certificate: a fresh
//! self-signed certificate (fresh serial number/validity window) is minted
//! from the persisted key at every startup instead. That's fine because the
//! "SPKI fingerprint" is a hash of the DER-encoded SubjectPublicKeyInfo —
//! the public key alone, not the surrounding certificate — so it's
//! identical across restarts as long as the key is, matching the
//! `rustls-platform-verifier`/HPKP convention of pinning the key rather
//! than the whole cert.
//!
//! Persistence location follows spec/01-architecture.md §Configuration &
//! persistence's existing convention for machine-local app settings: the
//! platform config dir via the `directories` crate (e.g. `~/Library/
//! Application Support/org.mictrace.mictrace` on macOS, `~/.config/
//! mictrace` on Linux, `%APPDATA%\mictrace\mictrace\config` on Windows) —
//! this network module is the first thing in the codebase to actually use
//! that convention, since nothing else persists machine-local settings yet.
//!
//! The load/generate/persist mechanism itself lives in
//! [`crate::net::tls_identity`], shared with [`crate::net::client::ClientIdentity`]
//! (M4.3 added the client side of the identical mechanism — mutual TLS,
//! see [`quinn_server_config`](ServerIdentity::quinn_server_config)'s doc
//! comment for why the server now requires a client cert). [`IdentityError`]
//! is likewise shared by both — its variants talk about "the identity" or
//! "the key," not "the server," since M4.3.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use directories::ProjectDirs;
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use thiserror::Error;

use crate::net::tls_identity::TlsIdentity;

const QUALIFIER: &str = "org";
const ORGANIZATION: &str = "mictrace";
const APPLICATION: &str = "mictrace";
const KEY_FILE_NAME: &str = "server_identity.pem";

/// Anything that can go wrong establishing a TLS identity (server or
/// client — see this module's doc comment). Every variant is something a
/// technician launching the app for the first time on a fresh machine (or a
/// locked-down one) could plausibly hit, so each carries the path/reason
/// rather than just "identity failed."
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IdentityError {
    #[error("could not resolve a platform config directory to persist the TLS identity in")]
    NoConfigDir,
    #[error("failed to create config directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to read persisted identity key at {path}: {source}")]
    ReadKey {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to write identity key at {path}: {source}")]
    WriteKey {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("persisted identity key at {path} is corrupt: {source}")]
    CorruptKey { path: PathBuf, source: rcgen::Error },
    #[error("failed to generate a new identity keypair: {0}")]
    Generate(rcgen::Error),
    #[error("failed to self-sign the identity certificate: {0}")]
    SelfSign(rcgen::Error),
    #[error("failed to build the QUIC/TLS config: {0}")]
    TlsConfig(String),
}

/// The server's stable TLS identity: a self-signed cert usable directly by
/// `quinn`, plus the SPKI fingerprint M4.3 (client TOFU) and M4.4 (mDNS
/// `cert` TXT record) pin against.
#[derive(Debug)]
pub struct ServerIdentity(TlsIdentity);

impl ServerIdentity {
    /// Loads the persisted keypair from the platform config dir (this
    /// module's doc comment), generating and persisting a new one on first
    /// run.
    pub fn load_or_generate() -> Result<Self, IdentityError> {
        Self::load_or_generate_at(&default_key_path()?)
    }

    /// Same load-or-generate-and-persist behavior as
    /// [`load_or_generate`](Self::load_or_generate), but at a caller-chosen
    /// path instead of the platform config dir — lets tests exercise the
    /// real persistence-across-restarts behavior without touching the
    /// developer machine's actual config directory.
    ///
    /// A corrupt persisted file is a hard error, not silently overwritten
    /// with a freshly generated key: silently minting a new key would
    /// silently invalidate every paired client's TOFU pin with no visible
    /// signal as to why.
    pub fn load_or_generate_at(path: &Path) -> Result<Self, IdentityError> {
        Ok(Self(TlsIdentity::load_or_generate_at(path)?))
    }

    /// Builds an identity from an already-in-memory keypair without
    /// touching disk at all — what [`load_or_generate_at`](Self::load_or_generate_at)
    /// delegates to once it has a key, and the direct entry point for tests
    /// that want a throwaway identity with no filesystem involvement.
    pub fn from_key_pair(key_pair: rcgen::KeyPair) -> Result<Self, IdentityError> {
        Ok(Self(TlsIdentity::from_key_pair(key_pair)?))
    }

    /// Lowercase-hex SHA-256 SPKI fingerprint (spec/03 §3.1's mDNS `cert`
    /// TXT record, M4.3's TOFU pin).
    pub fn fingerprint_hex(&self) -> String {
        self.0.fingerprint_hex()
    }

    /// Raw SHA-256 SPKI fingerprint bytes.
    pub fn fingerprint_bytes(&self) -> [u8; 32] {
        self.0.spki_fingerprint
    }

    /// Builds the `quinn::ServerConfig` this identity backs: TLS 1.3,
    /// self-signed, and — since M4.3 — **requires** a client certificate
    /// (mutual TLS) but accepts *any* client cert at the TLS layer
    /// ([`AcceptAnyClientCert`], the same "dangerous verifier" shape as the
    /// client-side test helper that trusts any server cert). That's
    /// deliberate, not a gap: the client certificate's purpose here is
    /// giving each client a stable, unspoofable identifier (its SPKI
    /// fingerprint) to pair/revoke against — spec/03's `Hello{proto_ver,
    /// name, kind}` carries no such identifier, and a name string is
    /// trivially spoofable. *Trust* is decided one layer up, at the
    /// application layer, by `net::connection::handle_connection` checking
    /// the now-authenticated fingerprint against the paired-clients store
    /// (`net::pairing::PairedClientsStore`) — see that module's doc
    /// comment for the pairing gate itself. A QUIC handshake always
    /// completes first; only then does the server decide whether to
    /// `Welcome`, prompt for a pairing code, or refuse.
    pub fn quinn_server_config(&self) -> Result<quinn::ServerConfig, IdentityError> {
        // rustls auto-selects the process-default `CryptoProvider` when
        // exactly one crypto backend feature is compiled in (this crate
        // only ever enables "ring", never "aws-lc-rs") — this explicit
        // install is a defensive no-op today (ignoring `Err`, which just
        // means it's already installed) that turns a future accidental
        // multi-provider build into a loud failure right here instead of a
        // silent panic on the first TLS handshake.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let rustls_config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(AcceptAnyClientCert::new())
            .with_single_cert(
                vec![self.0.cert_der.clone()],
                self.0.key_der.clone_key().into(),
            )
            .map_err(|err| IdentityError::TlsConfig(err.to_string()))?;
        let quic_config = QuicServerConfig::try_from(rustls_config)
            .map_err(|err| IdentityError::TlsConfig(err.to_string()))?;
        Ok(quinn::ServerConfig::with_crypto(Arc::new(quic_config)))
    }
}

/// A `rustls::server::danger::ClientCertVerifier` that accepts *any*
/// client certificate at the TLS layer — see
/// [`ServerIdentity::quinn_server_config`]'s doc comment for why that's the
/// design, not an oversight. Structurally the server-side mirror of the
/// client-side "trust any server cert" dangerous verifier
/// `tests/network.rs`'s `SkipServerVerification` (and, in real client code,
/// `net::tofu::TofuVerifier`'s first-use branch) already use.
#[derive(Debug)]
struct AcceptAnyClientCert(Arc<rustls::crypto::CryptoProvider>);

impl AcceptAnyClientCert {
    fn new() -> Arc<Self> {
        Arc::new(Self(Arc::new(rustls::crypto::ring::default_provider())))
    }
}

impl ClientCertVerifier for AcceptAnyClientCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // No CA-trust hints to offer: every client cert is self-signed and
        // accepted regardless of issuer.
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn default_key_path() -> Result<PathBuf, IdentityError> {
    let dirs = ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
        .ok_or(IdentityError::NoConfigDir)?;
    Ok(dirs.config_dir().join(KEY_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn fingerprint_is_stable_across_reloading_the_same_persisted_key() {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-identity-test-{}",
            std::process::id() as u64 * 1000 + 1
        ));
        let path = dir.join("server_identity.pem");
        let _ = fs::remove_dir_all(&dir);

        let first = ServerIdentity::load_or_generate_at(&path).expect("first load generates");
        let second = ServerIdentity::load_or_generate_at(&path).expect("second load reuses key");

        assert_eq!(first.fingerprint_bytes(), second.fingerprint_bytes());
        assert_eq!(first.fingerprint_hex(), second.fingerprint_hex());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn different_keypairs_produce_different_fingerprints() {
        let a = ServerIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate a"))
            .expect("identity a");
        let b = ServerIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate b"))
            .expect("identity b");
        assert_ne!(a.fingerprint_bytes(), b.fingerprint_bytes());
    }

    #[test]
    fn fingerprint_hex_is_64_lowercase_hex_chars() {
        let identity = ServerIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate"))
            .expect("identity");
        let hex = identity.fingerprint_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn a_corrupt_persisted_key_file_is_a_hard_error_not_silently_regenerated() {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-identity-corrupt-test-{}",
            std::process::id() as u64 * 1000 + 2
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("server_identity.pem");
        fs::write(&path, "not a valid PEM keypair").expect("write garbage");

        let err = ServerIdentity::load_or_generate_at(&path)
            .expect_err("corrupt key must not silently regenerate");
        assert!(matches!(err, IdentityError::CorruptKey { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quinn_server_config_builds_from_a_generated_identity() {
        let identity = ServerIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate"))
            .expect("identity");
        identity
            .quinn_server_config()
            .expect("a fresh self-signed identity must build a valid quinn ServerConfig");
    }
}

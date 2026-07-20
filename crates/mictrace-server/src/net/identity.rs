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

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use directories::ProjectDirs;
use quinn::crypto::rustls::QuicServerConfig;
use rcgen::{CertificateParams, KeyPair, PublicKeyData};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use thiserror::Error;

const QUALIFIER: &str = "org";
const ORGANIZATION: &str = "mictrace";
const APPLICATION: &str = "mictrace";
const KEY_FILE_NAME: &str = "server_identity.pem";

/// Anything that can go wrong establishing the server's TLS identity.
/// Every variant is something a technician launching the app for the first
/// time on a fresh machine (or a locked-down one) could plausibly hit, so
/// each carries the path/reason rather than just "identity failed."
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IdentityError {
    #[error("could not resolve a platform config directory to persist the server identity in")]
    NoConfigDir,
    #[error("failed to create config directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to read persisted server key at {path}: {source}")]
    ReadKey {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to write server key at {path}: {source}")]
    WriteKey {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("persisted server key at {path} is corrupt: {source}")]
    CorruptKey { path: PathBuf, source: rcgen::Error },
    #[error("failed to generate a new server keypair: {0}")]
    Generate(rcgen::Error),
    #[error("failed to self-sign the server certificate: {0}")]
    SelfSign(rcgen::Error),
    #[error("failed to build the QUIC/TLS server config: {0}")]
    TlsConfig(String),
}

/// The server's stable TLS identity: a self-signed cert usable directly by
/// `quinn`, plus the SPKI fingerprint M4.3 (client TOFU) and M4.4 (mDNS
/// `cert` TXT record) pin against.
#[derive(Debug)]
pub struct ServerIdentity {
    cert_der: CertificateDer<'static>,
    key_der: PrivatePkcs8KeyDer<'static>,
    spki_fingerprint: [u8; 32],
}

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
        let key_pair = match fs::read_to_string(path) {
            Ok(pem) => KeyPair::from_pem(&pem).map_err(|source| IdentityError::CorruptKey {
                path: path.to_path_buf(),
                source,
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let key_pair = KeyPair::generate().map_err(IdentityError::Generate)?;
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|source| IdentityError::CreateDir {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                fs::write(path, key_pair.serialize_pem()).map_err(|source| {
                    IdentityError::WriteKey {
                        path: path.to_path_buf(),
                        source,
                    }
                })?;
                // Private key: owner-only where the platform can express it.
                // Best-effort — a filesystem that can't (or refuses) doesn't
                // invalidate the identity itself.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                        tracing::warn!(path = %path.display(), error = %err, "could not restrict server key file permissions");
                    }
                }
                key_pair
            }
            Err(source) => {
                return Err(IdentityError::ReadKey {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        Self::from_key_pair(key_pair)
    }

    /// Builds an identity from an already-in-memory keypair without
    /// touching disk at all — what [`load_or_generate_at`](Self::load_or_generate_at)
    /// delegates to once it has a key, and the direct entry point for tests
    /// that want a throwaway identity with no filesystem involvement.
    pub fn from_key_pair(key_pair: KeyPair) -> Result<Self, IdentityError> {
        // DER-encoded SubjectPublicKeyInfo — the public key alone, not the
        // certificate that wraps it (see this module's doc comment for why
        // that's the right thing to hash for a restart-stable fingerprint).
        let spki_der = key_pair.subject_public_key_info();
        let spki_fingerprint: [u8; 32] = Sha256::digest(&spki_der).into();

        // "localhost" is an inert placeholder SAN: LAN clients connect by
        // IP or mDNS-discovered address, never by this name, and TOFU pins
        // the SPKI fingerprint above, not the SAN. rustls/quinn just need
        // *some* valid Subject Alternative Name to complete the handshake.
        let params = CertificateParams::new(vec!["localhost".to_string()])
            .map_err(IdentityError::SelfSign)?;
        let cert = params
            .self_signed(&key_pair)
            .map_err(IdentityError::SelfSign)?;
        let cert_der = cert.der().clone();
        let key_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der());

        Ok(Self {
            cert_der,
            key_der,
            spki_fingerprint,
        })
    }

    /// Lowercase-hex SHA-256 SPKI fingerprint (spec/03 §3.1's mDNS `cert`
    /// TXT record, M4.3's TOFU pin).
    pub fn fingerprint_hex(&self) -> String {
        self.spki_fingerprint
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Raw SHA-256 SPKI fingerprint bytes.
    pub fn fingerprint_bytes(&self) -> [u8; 32] {
        self.spki_fingerprint
    }

    /// Builds the `quinn::ServerConfig` this identity backs: TLS 1.3,
    /// self-signed, no client certificate required. Pairing/TOFU (M4.3) is
    /// an application-layer gate evaluated after the handshake completes
    /// (see `net::connection::handle_connection`'s doc comment for the
    /// exact insertion point), not a mutual-TLS one — a QUIC handshake
    /// always succeeds first, and only then does the server decide whether
    /// to `Welcome` or refuse the client.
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
            .with_no_client_auth()
            .with_single_cert(vec![self.cert_der.clone()], self.key_der.clone_key().into())
            .map_err(|err| IdentityError::TlsConfig(err.to_string()))?;
        let quic_config = QuicServerConfig::try_from(rustls_config)
            .map_err(|err| IdentityError::TlsConfig(err.to_string()))?;
        Ok(quinn::ServerConfig::with_crypto(Arc::new(quic_config)))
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
        let a = ServerIdentity::from_key_pair(KeyPair::generate().expect("generate a"))
            .expect("identity a");
        let b = ServerIdentity::from_key_pair(KeyPair::generate().expect("generate b"))
            .expect("identity b");
        assert_ne!(a.fingerprint_bytes(), b.fingerprint_bytes());
    }

    #[test]
    fn fingerprint_hex_is_64_lowercase_hex_chars() {
        let identity = ServerIdentity::from_key_pair(KeyPair::generate().expect("generate"))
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
        let identity = ServerIdentity::from_key_pair(KeyPair::generate().expect("generate"))
            .expect("identity");
        identity
            .quinn_server_config()
            .expect("a fresh self-signed identity must build a valid quinn ServerConfig");
    }
}

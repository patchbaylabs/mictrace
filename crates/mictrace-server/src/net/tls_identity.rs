//! Shared self-signed-TLS-keypair persistence mechanism behind both
//! [`crate::net::identity::ServerIdentity`] and
//! [`crate::net::client::ClientIdentity`] (spec/03 §3.1 "Discovery &
//! pairing"). `identity.rs`'s module doc comment has the full rationale for
//! *why* only the keypair is persisted (a fresh self-signed cert, fresh
//! serial number, is minted from it every process start — the SPKI
//! fingerprint is what stays stable across restarts, not the cert). This
//! module exists because M4.3 needed that identical mechanism a second time
//! for the client side (`client_identity.pem`, mutual TLS for pairing
//! identity) — factored out here rather than duplicated.

use std::fs;
use std::path::Path;

use rcgen::{CertificateParams, KeyPair, PublicKeyData};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::net::identity::IdentityError;

/// A self-signed TLS identity ready for `rustls`/`quinn`, plus the SPKI
/// fingerprint every TOFU/pairing pin in this codebase is built against.
/// Not `pub`: `ServerIdentity`/`ClientIdentity` are the public types,
/// each wrapping one of these with role-specific construction
/// (`quinn_server_config` vs. a client `rustls::ClientConfig`) — nothing
/// outside `net` needs to know they share an implementation.
#[derive(Debug)]
pub(crate) struct TlsIdentity {
    pub(crate) cert_der: CertificateDer<'static>,
    pub(crate) key_der: PrivatePkcs8KeyDer<'static>,
    pub(crate) spki_fingerprint: [u8; 32],
}

impl TlsIdentity {
    /// Loads the persisted keypair at `path`, generating and persisting a
    /// new one on first run, then mints a fresh self-signed cert from it.
    pub(crate) fn load_or_generate_at(path: &Path) -> Result<Self, IdentityError> {
        let key_pair = load_or_generate_keypair(path)?;
        Self::from_key_pair(key_pair)
    }

    /// Builds an identity from an already-in-memory keypair without
    /// touching disk — what [`load_or_generate_at`](Self::load_or_generate_at)
    /// delegates to once it has a key, and the direct entry point for tests
    /// that want a throwaway identity.
    pub(crate) fn from_key_pair(key_pair: KeyPair) -> Result<Self, IdentityError> {
        // DER-encoded SubjectPublicKeyInfo — the public key alone, not the
        // certificate that wraps it (see this module's doc comment for why
        // that's the right thing to hash for a restart-stable fingerprint).
        let spki_der = key_pair.subject_public_key_info();
        let spki_fingerprint: [u8; 32] = Sha256::digest(&spki_der).into();

        // "localhost" is an inert placeholder SAN — see
        // `identity::ServerIdentity::from_key_pair`'s original doc comment
        // for why: LAN peers connect by IP/mDNS-discovered address or a
        // manual `host:port`, never by this name, and both TOFU and
        // pairing pin the SPKI fingerprint above, not the SAN.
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

    pub(crate) fn fingerprint_hex(&self) -> String {
        self.spki_fingerprint
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Loads a persisted PEM keypair from `path`, generating and persisting a
/// new one (owner-only permissions where the platform can express it) on
/// first run. Shared by `ServerIdentity`/`ClientIdentity` — see this
/// module's doc comment. A corrupt persisted file is a hard error, never
/// silently regenerated: silently minting a new key would silently
/// invalidate every pin built against the old one (a paired client's server
/// pin, or a server's client-fingerprint pairing) with no visible signal as
/// to why.
pub(crate) fn load_or_generate_keypair(path: &Path) -> Result<KeyPair, IdentityError> {
    match fs::read_to_string(path) {
        Ok(pem) => KeyPair::from_pem(&pem).map_err(|source| IdentityError::CorruptKey {
            path: path.to_path_buf(),
            source,
        }),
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
                    tracing::warn!(path = %path.display(), error = %err, "could not restrict identity key file permissions");
                }
            }
            Ok(key_pair)
        }
        Err(source) => Err(IdentityError::ReadKey {
            path: path.to_path_buf(),
            source,
        }),
    }
}

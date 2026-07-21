//! Client-side connection helper (spec/03 §3.1, §3.6): builds the
//! `quinn::Endpoint`/`ClientConfig` a client uses to dial a server —
//! [`ClientIdentity`] (this client's own mutual-TLS cert, persisted as
//! `client_identity.pem` — identical mechanism to `identity::ServerIdentity`,
//! see `tls_identity`'s module doc comment) plus [`crate::net::tofu::TofuVerifier`]'s
//! SPKI pinning.
//!
//! Lives in `mictrace-server::net` rather than a new crate: every other
//! piece of M4's networking code has lived here since M4.2, and splitting
//! client-only code out into its own crate before there's a second
//! consumer (iOS/`mictrace-ffi`, M4.8+) would be premature — doc-noted here
//! for whoever does that extraction later.
//!
//! `mictrace-desktop`'s Connect window (TODO M4.4) now drives this module
//! through the higher-level [`crate::net::client_session::ClientSession`]
//! state machine, not directly — this module stays the low-level "build a
//! `quinn::ClientConfig`/dial a connection" layer both `ClientSession` and
//! this crate's own loopback integration tests (`tests/network.rs`) share.
//! Real desktop **client mode** (`--connect`, engine-fed views rendering
//! network frames) is still M4.8's job — M4.4 only proves connect→pair→
//! Welcome end to end and lets an operator initiate it from the UI.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use directories::ProjectDirs;
use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use thiserror::Error;

use crate::net::identity::IdentityError;
use crate::net::tls_identity::TlsIdentity;
use crate::net::tofu::TofuVerifier;

const QUALIFIER: &str = "org";
const ORGANIZATION: &str = "mictrace";
const APPLICATION: &str = "mictrace";
const KEY_FILE_NAME: &str = "client_identity.pem";

/// This client's stable TLS identity — the mutual-TLS certificate a server
/// fingerprints (`net::pairing::PairedClientsStore`) to recognize this
/// specific installation across reconnects. See `identity.rs`'s doc comment
/// for why only the keypair persists and a fresh cert is minted each start.
#[derive(Debug)]
pub struct ClientIdentity(TlsIdentity);

impl ClientIdentity {
    /// Loads the persisted keypair from the platform config dir, generating
    /// and persisting a new one on first run.
    pub fn load_or_generate() -> Result<Self, IdentityError> {
        Self::load_or_generate_at(&default_key_path()?)
    }

    /// Same behavior as [`load_or_generate`](Self::load_or_generate) at a
    /// caller-chosen path — lets tests exercise real persistence without
    /// touching the developer machine's actual config directory.
    pub fn load_or_generate_at(path: &Path) -> Result<Self, IdentityError> {
        Ok(Self(TlsIdentity::load_or_generate_at(path)?))
    }

    /// Builds an identity from an already-in-memory keypair, no filesystem
    /// involvement — what tests use for a throwaway identity per case.
    pub fn from_key_pair(key_pair: rcgen::KeyPair) -> Result<Self, IdentityError> {
        Ok(Self(TlsIdentity::from_key_pair(key_pair)?))
    }

    /// Lowercase-hex SHA-256 SPKI fingerprint — what a server's paired-
    /// clients list shows (prefix) and what a pairing entry is keyed by.
    pub fn fingerprint_hex(&self) -> String {
        self.0.fingerprint_hex()
    }

    pub fn fingerprint_bytes(&self) -> [u8; 32] {
        self.0.spki_fingerprint
    }

    fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![self.0.cert_der.clone()]
    }

    fn private_key(&self) -> PrivateKeyDer<'static> {
        self.0.key_der.clone_key().into()
    }
}

fn default_key_path() -> Result<PathBuf, IdentityError> {
    let dirs = ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
        .ok_or(IdentityError::NoConfigDir)?;
    Ok(dirs.config_dir().join(KEY_FILE_NAME))
}

/// Anything that can go wrong dialing a server. Separate from
/// [`IdentityError`]/[`crate::net::error::NetworkError`]: those are about
/// *this* process's own identity/server-listening concerns, this is about
/// the outbound half M4.3 introduces.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConnectError {
    #[error("failed to build client TLS identity/config: {0}")]
    Identity(#[from] IdentityError),
    #[error("failed to bind client QUIC endpoint: {0}")]
    Bind(std::io::Error),
    #[error("failed to start connecting to {addr}: {source}")]
    Connect {
        addr: SocketAddr,
        source: quinn::ConnectError,
    },
    #[error("connection to {addr} failed: {source}")]
    Connection {
        addr: SocketAddr,
        source: quinn::ConnectionError,
    },
}

/// Builds the `quinn::ClientConfig` a connection dials with: `identity`'s
/// mutual-TLS cert (spec/03 §3.1's client-identity design — see
/// `identity::ServerIdentity::quinn_server_config`'s doc comment for the
/// server side of the same mechanism) plus `verifier`'s pin-or-first-use
/// policy.
///
/// Takes the verifier as an already-`Arc`'d handle (rather than building
/// one internally, as [`client_config`] does) so a caller that needs to
/// read `verifier`'s state *after* the handshake — `net::client_session`'s
/// `observed_fingerprint_hex()` read once `Welcome` arrives, to persist a
/// first-use pairing (`tofu::TofuVerifier::trust_on_first_use`'s doc
/// comment on why that must happen only after pairing, never merely after
/// the handshake) — can keep its own clone of the `Arc` instead of losing
/// it inside this function.
pub fn client_config_with_verifier(
    identity: &ClientIdentity,
    verifier: Arc<TofuVerifier>,
) -> Result<quinn::ClientConfig, IdentityError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rustls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())
        .map_err(|err| IdentityError::TlsConfig(err.to_string()))?;
    let quic_config = QuicClientConfig::try_from(rustls_config)
        .map_err(|err| IdentityError::TlsConfig(err.to_string()))?;
    Ok(quinn::ClientConfig::new(Arc::new(quic_config)))
}

/// Convenience wrapper over [`client_config_with_verifier`] for callers
/// (this crate's own loopback tests, `net::client::tests` below) that don't
/// need to keep a handle to the verifier afterward.
pub fn client_config(
    identity: &ClientIdentity,
    tofu: TofuVerifier,
) -> Result<quinn::ClientConfig, IdentityError> {
    client_config_with_verifier(identity, Arc::new(tofu))
}

/// Binds a fresh client `quinn::Endpoint` on an OS-chosen ephemeral port
/// and connects to `addr`, presenting `identity`'s certificate and pinning
/// via `tofu`. The endpoint is returned alongside the connection because
/// dropping it tears the connection down — the caller owns both for as
/// long as the connection needs to live, same convention
/// `tests/network.rs`'s own `connect` helper already follows.
///
/// The SNI server name passed to `quinn` is always `"localhost"` — every
/// server cert in this codebase self-signs with that as its sole SAN
/// (`identity.rs`'s doc comment); real identity here comes entirely from
/// SPKI-fingerprint pinning, not from the name.
pub async fn connect(
    addr: SocketAddr,
    identity: &ClientIdentity,
    tofu: TofuVerifier,
) -> Result<(quinn::Endpoint, quinn::Connection), ConnectError> {
    connect_with_verifier(addr, identity, Arc::new(tofu)).await
}

/// Same as [`connect`], but takes an already-`Arc`'d verifier — see
/// [`client_config_with_verifier`]'s doc comment for why `net::
/// client_session::ClientSession` needs this variant instead of the plain
/// one.
pub async fn connect_with_verifier(
    addr: SocketAddr,
    identity: &ClientIdentity,
    verifier: Arc<TofuVerifier>,
) -> Result<(quinn::Endpoint, quinn::Connection), ConnectError> {
    let client_cfg = client_config_with_verifier(identity, verifier)?;
    let unspecified = SocketAddr::new(
        if addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        },
        0,
    );
    let mut endpoint = quinn::Endpoint::client(unspecified).map_err(ConnectError::Bind)?;
    endpoint.set_default_client_config(client_cfg);
    let connection = endpoint
        .connect(addr, "localhost")
        .map_err(|source| ConnectError::Connect { addr, source })?
        .await
        .map_err(|source| ConnectError::Connection { addr, source })?;
    Ok((endpoint, connection))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_identity_fingerprint_is_stable_across_reload() {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-client-identity-test-{}",
            std::process::id()
        ));
        let path = dir.join("client_identity.pem");
        let _ = std::fs::remove_dir_all(&dir);

        let first = ClientIdentity::load_or_generate_at(&path).expect("first load generates");
        let second = ClientIdentity::load_or_generate_at(&path).expect("second load reuses key");
        assert_eq!(first.fingerprint_bytes(), second.fingerprint_bytes());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_config_builds_from_a_generated_identity() {
        let identity = ClientIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate"))
            .expect("identity");
        client_config(&identity, TofuVerifier::trust_on_first_use())
            .expect("a fresh identity must build a valid quinn ClientConfig");
    }
}

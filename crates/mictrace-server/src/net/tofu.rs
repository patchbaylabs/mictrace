//! Client-side trust-on-first-use server store (spec/03 §3.1: "client
//! then stores the server's cert fingerprint (TOFU). Subsequent
//! connections are silent."). Two halves:
//!
//! - [`TofuStore`]: the persisted `{fingerprint, name, last_connected}`
//!   table (`tofu_servers.json`, same platform-config-dir + atomic-write
//!   convention as [`crate::net::pairing::PairedClientsStore`] — see
//!   [`crate::net::persist`]'s doc comment).
//! - [`TofuVerifier`]: a `rustls::client::danger::ServerCertVerifier` that
//!   either *pins* against a caller-supplied expected fingerprint (a known
//!   server's reconnect) or, when none is supplied, accepts whatever
//!   fingerprint the server presents on a first connection and records what
//!   it saw for the caller to persist — the actual "trust on first use"
//!   moment.
//!
//! **A fingerprint mismatch on a pinned connection is a hard TLS-handshake
//! error, before any application data flows.** That's the entire TOFU
//! promise spec/03 §3.1 describes: once a client has paired with a server,
//! a different device on the same LAN — even one that somehow knows the
//! right IP/port — can't silently swap in for it.
//!
//! Lives in `mictrace-server::net` alongside every other piece of M4's
//! networking code (`net`'s module doc comment), doc-noted here for
//! whoever extracts a client-only crate for iOS/`mictrace-ffi` reuse later:
//! nothing in this module reaches into anything server-specific.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};

use crate::net::peer_cert::spki_fingerprint_hex;
use crate::net::persist;

const FILE_NAME: &str = "tofu_servers.json";

/// One remembered server (spec/03 §3.1's TOFU record).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownServer {
    #[serde(default)]
    pub fingerprint_hex: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub last_connected_unix_s: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedFile {
    servers: Vec<KnownServer>,
}

/// Shared handle (`Arc` inside, cheap `Clone`) — same shape as
/// [`crate::net::pairing::PairedClientsStore`]. Meant to be loaded once by
/// whatever owns a client-mode session (M4.8) and handed to
/// [`TofuVerifier::pinned`]/[`TofuVerifier::trust_on_first_use`] for each
/// connection attempt.
#[derive(Clone)]
pub struct TofuStore {
    inner: Arc<Mutex<HashMap<String, KnownServer>>>,
    path: Option<PathBuf>,
}

impl TofuStore {
    pub fn load_or_default() -> Self {
        Self::load_or_default_at(persist::config_dir_file(FILE_NAME))
    }

    /// `path: None` = in-memory only (tests, or no resolvable config dir).
    pub fn load_or_default_at(path: Option<PathBuf>) -> Self {
        let file: PersistedFile = match &path {
            Some(p) => persist::read_json_or_default(p),
            None => PersistedFile::default(),
        };
        let inner = file
            .servers
            .into_iter()
            .map(|s| (s.fingerprint_hex.clone(), s))
            .collect();
        Self {
            inner: Arc::new(Mutex::new(inner)),
            path,
        }
    }

    fn persist(&self, table: &HashMap<String, KnownServer>) {
        let Some(path) = &self.path else { return };
        let mut servers: Vec<KnownServer> = table.values().cloned().collect();
        servers.sort_by(|a, b| a.fingerprint_hex.cmp(&b.fingerprint_hex));
        persist::write_json_atomic(path, &PersistedFile { servers });
    }

    pub fn get(&self, fingerprint_hex: &str) -> Option<KnownServer> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(fingerprint_hex)
            .cloned()
    }

    /// Records (or refreshes) a known server — called after a
    /// **successful, paired** connection, never merely after a TLS
    /// handshake completes (see [`TofuVerifier::observed_fingerprint_hex`]'s
    /// doc comment for why that distinction matters).
    pub fn remember(&self, fingerprint_hex: String, name: String) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        table.insert(
            fingerprint_hex.clone(),
            KnownServer {
                fingerprint_hex,
                name,
                last_connected_unix_s: now,
            },
        );
        self.persist(&table);
    }

    pub fn snapshot(&self) -> Vec<KnownServer> {
        let mut servers: Vec<KnownServer> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        servers
    }
}

/// `rustls::client::danger::ServerCertVerifier` implementing this module's
/// pin-or-first-use policy — see the module doc comment.
#[derive(Debug)]
pub struct TofuVerifier {
    /// `None` = trust-on-first-use (no prior pairing to check against yet);
    /// `Some(hex)` = pin, hard-fail on any other fingerprint.
    expected_fingerprint_hex: Option<String>,
    observed: Arc<Mutex<Option<String>>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl TofuVerifier {
    /// Every reconnect to an already-paired server uses this — a mismatch
    /// is a hard error before any application data flows.
    pub fn pinned(fingerprint_hex: String) -> Self {
        Self::new(Some(fingerprint_hex))
    }

    /// First-ever connection to a server this client hasn't paired with
    /// yet: accepts whatever fingerprint the server presents (spec/03
    /// §3.1's "trust on first use"). The caller reads
    /// [`observed_fingerprint_hex`](Self::observed_fingerprint_hex)
    /// **after pairing actually succeeds** (never merely after the TLS
    /// handshake completes) and persists it via
    /// [`TofuStore::remember`] — recording it any earlier would TOFU-trust
    /// an attacker who merely got the QUIC handshake to complete, without
    /// ever getting the six-digit code right.
    pub fn trust_on_first_use() -> Self {
        Self::new(None)
    }

    /// Whether this verifier pins a specific expected fingerprint (`true`)
    /// or is trust-on-first-use (`false`) — a pure read of which
    /// constructor built it, useful for callers (and tests, e.g.
    /// `client_session::resolve_verifier`'s own) that want to assert
    /// *which* policy was chosen without driving a real TLS handshake.
    pub fn is_pinned(&self) -> bool {
        self.expected_fingerprint_hex.is_some()
    }

    fn new(expected_fingerprint_hex: Option<String>) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self {
            expected_fingerprint_hex,
            observed: Arc::new(Mutex::new(None)),
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        }
    }

    /// The fingerprint actually observed on the most recent handshake —
    /// `None` until at least one verification has run. See
    /// [`trust_on_first_use`](Self::trust_on_first_use)'s doc comment for
    /// why the caller must wait for a successful pairing before persisting
    /// this.
    pub fn observed_fingerprint_hex(&self) -> Option<String> {
        self.observed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl ServerCertVerifier for TofuVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fingerprint_hex = spki_fingerprint_hex(end_entity)
            .map_err(|err| rustls::Error::General(format!("{err}")))?;
        *self.observed.lock().unwrap_or_else(|p| p.into_inner()) = Some(fingerprint_hex.clone());

        match &self.expected_fingerprint_hex {
            Some(expected) if *expected == fingerprint_hex => Ok(ServerCertVerified::assertion()),
            Some(expected) => {
                tracing::warn!(
                    expected,
                    observed = %fingerprint_hex,
                    "server certificate fingerprint mismatch — refusing (TOFU pin violated)"
                );
                Err(rustls::Error::General(format!(
                    "server SPKI fingerprint mismatch: expected {expected}, got {fingerprint_hex}"
                )))
            }
            None => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mictrace-tofu-test-{tag}-{}", std::process::id()))
    }

    #[test]
    fn remember_persists_and_reloads() {
        let dir = temp_path("persist-reload");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("tofu_servers.json");

        let store = TofuStore::load_or_default_at(Some(path.clone()));
        store.remember("abc123".into(), "FOH Server".into());

        let reloaded = TofuStore::load_or_default_at(Some(path));
        let server = reloaded.get("abc123").expect("must reload");
        assert_eq!(server.name, "FOH Server");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_leaves_no_temp_file_behind() {
        let dir = temp_path("atomic");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("tofu_servers.json");

        let store = TofuStore::load_or_default_at(Some(path.clone()));
        store.remember("f".into(), "n".into());

        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_reflects_multiple_remembered_servers() {
        let store = TofuStore::load_or_default_at(None);
        store.remember("z".into(), "Zeta Server".into());
        store.remember("a".into(), "Alpha Server".into());
        let names: Vec<String> = store.snapshot().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec!["Alpha Server".to_string(), "Zeta Server".to_string()]
        );
    }

    fn self_signed_cert(key_pair: &rcgen::KeyPair) -> CertificateDer<'static> {
        let params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("params");
        let cert = params.self_signed(key_pair).expect("self-sign");
        cert.der().clone()
    }

    #[test]
    fn trust_on_first_use_accepts_and_records_the_observed_fingerprint() {
        let key_pair = rcgen::KeyPair::generate().expect("generate");
        let cert = self_signed_cert(&key_pair);
        let verifier = TofuVerifier::trust_on_first_use();

        assert!(verifier.observed_fingerprint_hex().is_none());
        let now = UnixTime::now();
        let server_name = ServerName::try_from("localhost").expect("server name");
        verifier
            .verify_server_cert(&cert, &[], &server_name, &[], now)
            .expect("first-use must accept any fingerprint");

        assert_eq!(
            verifier.observed_fingerprint_hex(),
            Some(spki_fingerprint_hex(&cert).expect("compute expected fingerprint"))
        );
    }

    #[test]
    fn pinned_verifier_accepts_a_matching_fingerprint() {
        let key_pair = rcgen::KeyPair::generate().expect("generate");
        let cert = self_signed_cert(&key_pair);
        let fingerprint = spki_fingerprint_hex(&cert).expect("fingerprint");
        let verifier = TofuVerifier::pinned(fingerprint);

        let now = UnixTime::now();
        let server_name = ServerName::try_from("localhost").expect("server name");
        verifier
            .verify_server_cert(&cert, &[], &server_name, &[], now)
            .expect("matching pin must be accepted");
    }

    #[test]
    fn pinned_verifier_hard_fails_on_a_mismatched_fingerprint() {
        let key_pair = rcgen::KeyPair::generate().expect("generate");
        let cert = self_signed_cert(&key_pair);
        let verifier = TofuVerifier::pinned("0".repeat(64));

        let now = UnixTime::now();
        let server_name = ServerName::try_from("localhost").expect("server name");
        let err = verifier
            .verify_server_cert(&cert, &[], &server_name, &[], now)
            .expect_err("a fingerprint mismatch must be a hard error, not a silent accept");
        assert!(matches!(err, rustls::Error::General(_)));
    }
}

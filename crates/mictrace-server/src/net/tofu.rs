//! Client-side trust-on-first-use server store (spec/03 §3.1: "client
//! then stores the server's cert fingerprint (TOFU). Subsequent
//! connections are silent."). Two halves:
//!
//! - [`TofuStore`]: the persisted `{fingerprint, name, last_connected}`
//!   table (in `settings.db` under the `net.tofu` schema owner, like
//!   [`crate::net::pairing::PairedClientsStore`] — see
//!   [`crate::net::persist`]'s doc comment), plus the single
//!   [`LastServer`] record launch reconnect reads (spec/03 §3.7, TODO
//!   M4.22).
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
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};

use mictrace_core::machine_settings::MachineSettings;
use rusqlite::{params, OptionalExtension};

use crate::net::peer_cert::spki_fingerprint_hex;
use crate::net::persist;

/// The pre-`settings.db` JSON file, imported once by [`TofuStore::open`].
const LEGACY_FILE_NAME: &str = "tofu_servers.json";

/// Schema owner in `settings.db`.
const OWNER: &str = "net.tofu";

/// Append-only (`MachineSettings::ensure_schema`).
const MIGRATIONS: &[&str] = &[
    // v1
    "CREATE TABLE tofu_servers (
         fingerprint_hex TEXT PRIMARY KEY,
         name TEXT NOT NULL,
         last_connected_unix_s INTEGER NOT NULL
     );
     CREATE TABLE tofu_last_server (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         fingerprint_hex TEXT NOT NULL,
         address TEXT NOT NULL,
         auto_connect INTEGER NOT NULL
     );",
];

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

/// The one "last server" record (spec/03 §3.7 "Launch reconnect (client)",
/// TODO M4.22): which server the app reconnects to at launch, where it last
/// reached it, and whether launch reconnect is armed. At most one exists, so
/// "only one server is ever flagged" holds by construction. Clearing it (a
/// manual Disconnect, a cancelled launch reconnect) only drops
/// `auto_connect`; the fingerprint and address stay as history.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LastServer {
    pub fingerprint_hex: String,
    /// `host:port` as a `SocketAddr` rendered to text — the address that
    /// last reached `fingerprint_hex`.
    pub address: String,
    pub auto_connect: bool,
}

/// The pre-`settings.db` JSON file's shape, only for the one-time import.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LegacyFile {
    servers: Vec<KnownServer>,
    /// Absent in files written before M4.22.
    last_server: Option<LastServer>,
}

#[derive(Debug, Default)]
struct Inner {
    servers: HashMap<String, KnownServer>,
    last_server: Option<LastServer>,
}

/// Shared handle (`Arc` inside, cheap `Clone`) — same shape as
/// [`crate::net::pairing::PairedClientsStore`]. Meant to be loaded once by
/// whatever owns a client-mode session (M4.8) and handed to
/// [`TofuVerifier::pinned`]/[`TofuVerifier::trust_on_first_use`] for each
/// connection attempt.
#[derive(Clone)]
pub struct TofuStore {
    inner: Arc<Mutex<Inner>>,
    /// `None` = in-memory only.
    store: Option<MachineSettings>,
}

impl TofuStore {
    /// Loads the table from `store` (registering its schema first). When
    /// `store` is this machine's real `settings.db` and the table is still
    /// empty, the pre-`settings.db` `tofu_servers.json` is imported once and deleted
    /// (`persist::legacy_json_for`); any other store, such as a test's
    /// in-memory or scratch one, never looks for it.
    /// A read failure is logged and the store starts empty, same as a
    /// missing table: the cost is one TOFU prompt.
    pub fn open(store: &MachineSettings) -> Self {
        let legacy = persist::legacy_json_for(store, LEGACY_FILE_NAME);
        Self::open_with_legacy(store, legacy.as_deref())
    }

    /// [`open`](Self::open) with the legacy JSON location explicit (`None`
    /// = don't look for one), so tests can import from a scratch file.
    fn open_with_legacy(store: &MachineSettings, legacy_json: Option<&std::path::Path>) -> Self {
        if let Err(err) = store.ensure_schema(OWNER, MIGRATIONS) {
            tracing::warn!(error = %err, "known-servers schema failed; starting empty");
        }
        let mut inner = load(store).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not read known servers; starting empty");
            Inner::default()
        });
        let this = Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            store: Some(store.clone()),
        };
        let empty = inner.servers.is_empty() && inner.last_server.is_none();
        if let Some(legacy) = legacy_json
            .filter(|_| empty)
            .and_then(persist::take_legacy_json_at::<LegacyFile>)
        {
            inner = Inner {
                servers: legacy
                    .servers
                    .into_iter()
                    .map(|s| (s.fingerprint_hex.clone(), s))
                    .collect(),
                last_server: legacy.last_server,
            };
            this.persist(&inner);
            tracing::info!(
                count = inner.servers.len(),
                "imported known servers into machine settings"
            );
        }
        *this.inner.lock().unwrap_or_else(|p| p.into_inner()) = inner;
        this
    }

    /// A store that persists nothing (tests).
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            store: None,
        }
    }

    /// Writes the whole table: it's a handful of rows, and rewriting it in
    /// one transaction keeps the database matching memory exactly. A failed
    /// write is logged, never surfaced: the in-memory table is already
    /// updated and stays this process's source of truth.
    fn persist(&self, inner: &Inner) {
        let Some(store) = &self.store else { return };
        let result = store.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM tofu_servers", [])?;
            for server in inner.servers.values() {
                tx.execute(
                    "INSERT INTO tofu_servers (fingerprint_hex, name, last_connected_unix_s)
                     VALUES (?1, ?2, ?3)",
                    params![
                        server.fingerprint_hex,
                        server.name,
                        server.last_connected_unix_s as i64
                    ],
                )?;
            }
            tx.execute("DELETE FROM tofu_last_server", [])?;
            if let Some(last) = &inner.last_server {
                tx.execute(
                    "INSERT INTO tofu_last_server (id, fingerprint_hex, address, auto_connect)
                     VALUES (0, ?1, ?2, ?3)",
                    params![last.fingerprint_hex, last.address, last.auto_connect],
                )?;
            }
            tx.commit()
        });
        if let Err(err) = result {
            tracing::warn!(error = %err, "could not save known servers");
        }
    }

    pub fn get(&self, fingerprint_hex: &str) -> Option<KnownServer> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .servers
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
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.servers.insert(
            fingerprint_hex.clone(),
            KnownServer {
                fingerprint_hex,
                name,
                last_connected_unix_s: now,
            },
        );
        self.persist(&inner);
    }

    /// A connection to `fingerprint_hex` reached `Connected` at `address`
    /// (TODO M4.22): makes it *the* last server and arms launch reconnect,
    /// un-flagging whichever server held the flag before. Also refreshes
    /// the known-server entry (inserting one if the store had lost it), so
    /// the launch screen can name the server; `name` of `None` (a manual
    /// connect) keeps an existing name and otherwise falls back to the
    /// address.
    pub fn set_last_server(&self, fingerprint_hex: &str, address: SocketAddr, name: Option<&str>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = inner
            .servers
            .entry(fingerprint_hex.to_string())
            .or_insert_with(|| KnownServer {
                fingerprint_hex: fingerprint_hex.to_string(),
                name: address.to_string(),
                last_connected_unix_s: now,
            });
        if let Some(name) = name {
            entry.name = name.to_string();
        }
        entry.last_connected_unix_s = now;
        inner.last_server = Some(LastServer {
            fingerprint_hex: fingerprint_hex.to_string(),
            address: address.to_string(),
            auto_connect: true,
        });
        self.persist(&inner);
    }

    /// Disarms launch reconnect (the operator disconnected or cancelled).
    /// The record itself is kept; a later `Connected` re-arms it.
    pub fn clear_auto_connect(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(last) = inner.last_server.as_mut() {
            if last.auto_connect {
                last.auto_connect = false;
                self.persist(&inner);
            }
        }
    }

    /// The last-server record, flagged or not.
    pub fn last_server(&self) -> Option<LastServer> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_server
            .clone()
    }

    /// The record launch reconnect should act on: `Some` only while armed.
    pub fn auto_connect_target(&self) -> Option<LastServer> {
        self.last_server().filter(|last| last.auto_connect)
    }

    pub fn snapshot(&self) -> Vec<KnownServer> {
        let mut servers: Vec<KnownServer> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .servers
            .values()
            .cloned()
            .collect();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        servers
    }
}

fn load(store: &MachineSettings) -> mictrace_core::machine_settings::Result<Inner> {
    store.with_conn(|conn| {
        let mut stmt =
            conn.prepare("SELECT fingerprint_hex, name, last_connected_unix_s FROM tofu_servers")?;
        let servers = stmt
            .query_map([], |row| {
                Ok(KnownServer {
                    fingerprint_hex: row.get(0)?,
                    name: row.get(1)?,
                    last_connected_unix_s: row.get::<_, i64>(2)? as u64,
                })
            })?
            .map(|r| r.map(|s| (s.fingerprint_hex.clone(), s)))
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        let last_server = conn
            .query_row(
                "SELECT fingerprint_hex, address, auto_connect FROM tofu_last_server WHERE id = 0",
                [],
                |row| {
                    Ok(LastServer {
                        fingerprint_hex: row.get(0)?,
                        address: row.get(1)?,
                        auto_connect: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(Inner {
            servers,
            last_server,
        })
    })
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

    /// `Some((expected, observed))` if this pinned verifier has seen a
    /// certificate whose fingerprint is not the pin — how a failed
    /// handshake is told apart from a server that merely did not answer
    /// (TODO M4.22). Always `None` for trust-on-first-use.
    pub fn pin_mismatch(&self) -> Option<(String, String)> {
        let expected = self.expected_fingerprint_hex.as_ref()?;
        let observed = self.observed_fingerprint_hex()?;
        (*expected != observed).then(|| (expected.clone(), observed))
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

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mictrace-tofu-test-{tag}-{}", std::process::id()))
    }

    fn on_disk(dir: &std::path::Path) -> MachineSettings {
        MachineSettings::open(&dir.join("settings.db")).unwrap()
    }

    #[test]
    fn remember_persists_and_reloads() {
        let dir = temp_path("persist-reload");
        let _ = std::fs::remove_dir_all(&dir);

        let store = TofuStore::open(&on_disk(&dir));
        store.remember("abc123".into(), "FOH Server".into());

        let reloaded = TofuStore::open(&on_disk(&dir));
        let server = reloaded.get("abc123").expect("must reload");
        assert_eq!(server.name, "FOH Server");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_reflects_multiple_remembered_servers() {
        let store = TofuStore::in_memory();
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

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([192, 168, 1, 50], port))
    }

    #[test]
    fn the_legacy_json_imports_once_then_is_deleted() {
        let dir = temp_path("legacy-import");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("tofu_servers.json");
        std::fs::write(
            &json,
            r#"{"servers":[{"fingerprint_hex":"abc","name":"FOH","last_connected_unix_s":5}],
                "last_server":{"fingerprint_hex":"abc","address":"10.0.0.2:4433","auto_connect":true}}"#,
        )
        .unwrap();

        let store = TofuStore::open_with_legacy(&on_disk(&dir), Some(&json));
        assert_eq!(store.get("abc").expect("imported").name, "FOH");
        assert_eq!(
            store.auto_connect_target().unwrap().address,
            "10.0.0.2:4433"
        );
        assert!(!json.exists(), "the JSON is deleted once imported");

        // It's in settings.db now, not just memory.
        let reopened = TofuStore::open(&on_disk(&dir));
        assert_eq!(reopened.get("abc").unwrap().last_connected_unix_s, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Files written before M4.22 have no `last_server`.
    #[test]
    fn a_legacy_json_without_a_last_server_still_imports() {
        let dir = temp_path("legacy-old-format");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("tofu_servers.json");
        std::fs::write(
            &json,
            r#"{"servers":[{"fingerprint_hex":"abc","name":"FOH"}]}"#,
        )
        .unwrap();

        let store = TofuStore::open_with_legacy(&on_disk(&dir), Some(&json));
        assert_eq!(store.get("abc").expect("imports").name, "FOH");
        assert!(store.last_server().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_with_rows_ignores_a_reappeared_legacy_json() {
        let dir = temp_path("legacy-ignored");
        let _ = std::fs::remove_dir_all(&dir);
        let settings = on_disk(&dir);
        TofuStore::open(&settings).remember("mine".into(), "Mine".into());
        let json = dir.join("tofu_servers.json");
        std::fs::write(
            &json,
            r#"{"servers":[{"fingerprint_hex":"old","name":"Old"}]}"#,
        )
        .unwrap();

        let store = TofuStore::open_with_legacy(&settings, Some(&json));
        assert!(store.get("old").is_none());
        assert!(store.get("mine").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn last_server_lifecycle_set_clear_and_keep() {
        let store = TofuStore::in_memory();
        assert!(store.auto_connect_target().is_none());

        store.set_last_server("aaa", addr(1000), Some("FOH"));
        let target = store.auto_connect_target().expect("armed after Connected");
        assert_eq!(target.fingerprint_hex, "aaa");
        assert_eq!(target.address, "192.168.1.50:1000");
        assert_eq!(store.get("aaa").unwrap().name, "FOH");

        // Failed attempts and quitting never touch the store: nothing to
        // call, so the record is simply still armed.
        assert!(store.auto_connect_target().is_some());

        store.clear_auto_connect();
        assert!(store.auto_connect_target().is_none());
        let kept = store.last_server().expect("record kept, flag dropped");
        assert_eq!(
            (kept.fingerprint_hex.as_str(), kept.auto_connect),
            ("aaa", false)
        );

        // A new Connected re-arms it, and a manual connect keeps the name.
        store.set_last_server("aaa", addr(2000), None);
        assert_eq!(store.get("aaa").unwrap().name, "FOH");
        assert_eq!(
            store.auto_connect_target().unwrap().address,
            "192.168.1.50:2000"
        );
    }

    #[test]
    fn only_one_server_is_ever_flagged() {
        let store = TofuStore::in_memory();
        store.set_last_server("aaa", addr(1000), Some("A"));
        store.set_last_server("bbb", addr(2000), Some("B"));
        let target = store.auto_connect_target().expect("armed");
        assert_eq!(target.fingerprint_hex, "bbb");
        // Both stay known for pinning; only B is the launch target.
        assert!(store.get("aaa").is_some());
        assert_eq!(store.last_server().unwrap().fingerprint_hex, "bbb");
    }

    #[test]
    fn last_server_round_trips_through_disk_and_survives_remember() {
        let dir = temp_path("last-server-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);

        let store = TofuStore::open(&on_disk(&dir));
        store.set_last_server("aaa", addr(1000), Some("FOH"));
        store.remember("bbb".into(), "Other".into());

        let reloaded = TofuStore::open(&on_disk(&dir));
        assert_eq!(reloaded.auto_connect_target(), store.auto_connect_target());
        reloaded.clear_auto_connect();

        let again = TofuStore::open(&on_disk(&dir));
        assert!(again.auto_connect_target().is_none());
        assert_eq!(again.last_server().unwrap().fingerprint_hex, "aaa");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_mismatch_reports_expected_and_observed_only_when_they_differ() {
        let key_pair = rcgen::KeyPair::generate().expect("generate");
        let cert = self_signed_cert(&key_pair);
        let real = spki_fingerprint_hex(&cert).expect("fingerprint");
        let server_name = ServerName::try_from("localhost").expect("server name");

        let wrong = TofuVerifier::pinned("0".repeat(64));
        assert!(wrong.pin_mismatch().is_none(), "nothing observed yet");
        let _ = wrong.verify_server_cert(&cert, &[], &server_name, &[], UnixTime::now());
        assert_eq!(wrong.pin_mismatch(), Some(("0".repeat(64), real.clone())));

        let right = TofuVerifier::pinned(real);
        right
            .verify_server_cert(&cert, &[], &server_name, &[], UnixTime::now())
            .expect("match");
        assert!(right.pin_mismatch().is_none());

        let first_use = TofuVerifier::trust_on_first_use();
        first_use
            .verify_server_cert(&cert, &[], &server_name, &[], UnixTime::now())
            .expect("accepts");
        assert!(first_use.pin_mismatch().is_none());
    }
}

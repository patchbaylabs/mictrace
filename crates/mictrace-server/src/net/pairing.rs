//! Server-side pairing state (spec/03 §3.1 "Discovery & pairing", §3.6
//! "Permissions"; TODO M4.3). Two halves living in one module because
//! they're two faces of the same lifecycle:
//!
//! - [`PairedClientsStore`]: the durable, revocable list of clients that
//!   have completed pairing — persisted in `settings.db` (`net.pairing`
//!   schema owner, formerly `paired_clients.json`; same arrangement as
//!   [`crate::net::tofu::TofuStore`], see [`crate::net::persist`]'s doc
//!   comment) so it survives a server restart. Keyed by the client's TLS
//!   certificate SPKI fingerprint (`net::identity`'s doc comment covers why
//!   that's this codebase's stable, unspoofable per-client identifier).
//! - [`PendingPairings`]: the *ephemeral*, in-memory table of connections
//!   currently parked waiting for an operator to read the six-digit code
//!   off the server's screen — never persisted (an in-progress pairing has
//!   no meaning across a restart), reset every time a session's
//!   `NetworkServer` starts.
//!
//! ## Permissions (spec/03 §3.6)
//! `listen` is always granted ("listen (always)" per spec) — [`Permissions`]
//! doesn't even store it as a field, so there's no bit a hand-edited
//! persisted file (or a future bug) could flip off; [`Permissions::listen`]
//! unconditionally returns `true`, and Settings→Network renders it as an
//! always-checked, disabled checkbox. `mark`/`edit` default by client kind
//! (desktop: `listen+mark+edit`; iOS: `listen+mark`) and are freely
//! toggled from Settings→Network afterward.
//!
//! **Enforcement is M4.9's job, not this module's** (TODO.md) — nothing
//! here gates a `Command` on `mark`/`edit` yet. This module only stores and
//! exposes the bits; the pairing *gate* itself (unpaired ⇒ prompt for a
//! code before `Welcome`) is the one permission-adjacent thing M4.3 does
//! enforce, and that lives in `net::connection`, not here.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use mictrace_proto::ClientKind;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use mictrace_core::machine_settings::MachineSettings;
use rusqlite::params;

use crate::net::persist;

/// The pre-`settings.db` JSON file, imported once by
/// [`PairedClientsStore::open`].
const LEGACY_FILE_NAME: &str = "paired_clients.json";

/// Schema owner in `settings.db`.
const OWNER: &str = "net.pairing";

/// Append-only (`MachineSettings::ensure_schema`). `listen` has no column:
/// it isn't a stored permission ([`Permissions::listen`]).
const MIGRATIONS: &[&str] = &[
    // v1
    "CREATE TABLE paired_clients (
         fingerprint_hex TEXT PRIMARY KEY,
         name TEXT NOT NULL,
         kind TEXT NOT NULL,
         perm_mark INTEGER NOT NULL,
         perm_edit INTEGER NOT NULL,
         first_paired_unix_s INTEGER NOT NULL,
         last_seen_unix_s INTEGER NOT NULL
     );",
];

/// Per-paired-client permission bits (spec/03 §3.6). `mark` gates mic
/// check/notes/ack-alert commands, `edit` gates patch/groups/thresholds/
/// snapshots — see spec/03 §3.6 for the exact command list. `listen` is
/// intentionally not a stored field; see this module's doc comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub mark: bool,
    pub edit: bool,
}

impl Permissions {
    pub fn new(mark: bool, edit: bool) -> Self {
        Self { mark, edit }
    }

    /// Always `true` (spec/03 §3.6: "listen (always)") — not a stored bit,
    /// a stronger guarantee than "the constructor happens to set it";
    /// there is no code path, including a hand-edited persisted file, that
    /// can produce a `Permissions` where this reads `false`.
    pub fn listen(&self) -> bool {
        true
    }

    /// spec/03 §3.6's defaults: desktop clients get `listen+mark+edit`,
    /// iOS remotes `listen+mark`.
    pub fn default_for(kind: ClientKind) -> Self {
        match kind {
            ClientKind::Desktop => Self::new(true, true),
            ClientKind::Ios => Self::new(true, false),
            // `ClientKind` is `#[non_exhaustive]` in `mictrace-proto` (room
            // for a future client kind); until spec/03 §3.6 says otherwise
            // for whatever that turns out to be, the conservative default
            // is the narrower iOS-remote shape, not the fuller desktop one.
            _ => Self::new(true, false),
        }
    }
}

/// One completed pairing (spec/03 §3.1's "revocable list of paired
/// clients"). `#[serde(default)]` on every field individually (rather than
/// relying on a single derived `Default` for the whole struct) keeps this
/// tolerant of a future field a later milestone adds to old persisted JSON
/// that predates it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedClient {
    #[serde(default)]
    pub fingerprint_hex: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_client_kind")]
    pub kind: ClientKind,
    #[serde(default = "default_permissions")]
    pub permissions: Permissions,
    #[serde(default)]
    pub first_paired_unix_s: u64,
    #[serde(default)]
    pub last_seen_unix_s: u64,
}

fn default_client_kind() -> ClientKind {
    ClientKind::Desktop
}

fn default_permissions() -> Permissions {
    Permissions::default_for(ClientKind::Desktop)
}

/// The pre-`settings.db` JSON file's shape, only for the one-time import.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LegacyFile {
    clients: Vec<PairedClient>,
}

fn kind_text(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Ios => "ios",
        // `Desktop`, and any kind a later `mictrace-proto` adds before
        // this table learns it.
        _ => "desktop",
    }
}

/// An unknown kind reads as `Desktop`, the same fallback the old JSON's
/// `#[serde(default)]` used.
fn kind_from_text(text: &str) -> ClientKind {
    match text {
        "ios" => ClientKind::Ios,
        _ => ClientKind::Desktop,
    }
}

/// Shared handle (`Arc` inside, cheap `Clone`) — same convention as
/// `registry::ClientRegistry`. Lives at the `mictrace-desktop` app level
/// (loaded once, like `net::identity::ServerIdentity`) so Settings→Network
/// can show/edit the paired list whether or not an audio session (and
/// therefore a `NetworkServer`) is currently running, and is handed a clone
/// into `NetworkServer::spawn` for each session's connection tasks to
/// consult.
#[derive(Clone)]
pub struct PairedClientsStore {
    inner: Arc<Mutex<HashMap<String, PairedClient>>>,
    /// `None` = in-memory only.
    store: Option<MachineSettings>,
}

impl PairedClientsStore {
    /// Loads the table from `store` (registering its schema first). When
    /// `store` is this machine's real `settings.db` and the table is still
    /// empty, the pre-`settings.db` `paired_clients.json` is imported once and deleted
    /// (`persist::legacy_json_for`); any other store, such as a test's
    /// in-memory or scratch one, never looks for it.
    /// A read failure is logged and the store starts empty: already-paired
    /// clients just see the pairing prompt again, which is visible and
    /// self-healing.
    pub fn open(store: &MachineSettings) -> Self {
        let legacy = persist::legacy_json_for(store, LEGACY_FILE_NAME);
        Self::open_with_legacy(store, legacy.as_deref())
    }

    /// [`open`](Self::open) with the legacy JSON location explicit (`None`
    /// = don't look for one), so tests can import from a scratch file.
    fn open_with_legacy(store: &MachineSettings, legacy_json: Option<&std::path::Path>) -> Self {
        if let Err(err) = store.ensure_schema(OWNER, MIGRATIONS) {
            tracing::warn!(error = %err, "paired-clients schema failed; starting empty");
        }
        let mut table = load(store).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not read paired clients; starting empty");
            HashMap::new()
        });
        let this = Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            store: Some(store.clone()),
        };
        if let Some(legacy) = legacy_json
            .filter(|_| table.is_empty())
            .and_then(persist::take_legacy_json_at::<LegacyFile>)
        {
            table = legacy
                .clients
                .into_iter()
                .map(|c| (c.fingerprint_hex.clone(), c))
                .collect();
            this.persist(&table);
            tracing::info!(
                count = table.len(),
                "imported paired clients into machine settings"
            );
        }
        *this.inner.lock().unwrap_or_else(|p| p.into_inner()) = table;
        this
    }

    /// A store that persists nothing (tests): every mutation still updates
    /// the in-memory table, it just never reaches disk.
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            store: None,
        }
    }

    /// Writes the whole table in one transaction (a handful of rows). A
    /// failed write is logged, never surfaced: the in-memory table is
    /// already updated and stays this process's source of truth.
    fn persist(&self, table: &HashMap<String, PairedClient>) {
        let Some(store) = &self.store else { return };
        let result = store.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM paired_clients", [])?;
            for c in table.values() {
                tx.execute(
                    "INSERT INTO paired_clients
                         (fingerprint_hex, name, kind, perm_mark, perm_edit,
                          first_paired_unix_s, last_seen_unix_s)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        c.fingerprint_hex,
                        c.name,
                        kind_text(c.kind),
                        c.permissions.mark,
                        c.permissions.edit,
                        c.first_paired_unix_s as i64,
                        c.last_seen_unix_s as i64,
                    ],
                )?;
            }
            tx.commit()
        });
        if let Err(err) = result {
            tracing::warn!(error = %err, "could not save paired clients");
        }
    }

    pub fn is_paired(&self, fingerprint_hex: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(fingerprint_hex)
    }

    pub fn get(&self, fingerprint_hex: &str) -> Option<PairedClient> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(fingerprint_hex)
            .cloned()
    }

    /// A silent reconnect from an already-paired fingerprint (spec/03
    /// §3.1) — refreshes `name`/`kind`/`last_seen` without touching
    /// permissions, so an operator's earlier edit survives a client simply
    /// renaming itself or reconnecting.
    pub(crate) fn touch(&self, fingerprint_hex: &str, name: String, kind: ClientKind) {
        let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = table.get_mut(fingerprint_hex) {
            entry.name = name;
            entry.kind = kind;
            entry.last_seen_unix_s = now_unix_s();
        }
        self.persist(&table);
    }

    /// Records a completed pairing — inserts a fresh entry with kind-
    /// default permissions (spec/03 §3.6). `pub` (not crate-private like
    /// [`touch`](Self::touch)) because it's a reasonable direct API in its
    /// own right (pre-provisioning, tests seeding a known fingerprint), not
    /// just an internal step of `net::connection`'s pairing gate — that gate
    /// is still the only *normal* path that calls it in the real app, since
    /// nothing else knows a client's fingerprint before the six-digit code
    /// has been verified.
    pub fn pair(&self, fingerprint_hex: String, name: String, kind: ClientKind) {
        let now = now_unix_s();
        let entry = PairedClient {
            fingerprint_hex: fingerprint_hex.clone(),
            name,
            kind,
            permissions: Permissions::default_for(kind),
            first_paired_unix_s: now,
            last_seen_unix_s: now,
        };
        let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        table.insert(fingerprint_hex, entry);
        self.persist(&table);
    }

    /// Removes a client from the paired list. Takes effect at that client's
    /// *next* connect attempt — an already-connected revoked client stays
    /// connected until it disconnects on its own, **unless** the caller
    /// also closes its live connection (`registry::ClientRegistry::
    /// close_by_fingerprint`, which `mictrace-desktop`'s Settings→Network
    /// Revoke button calls right after this, when a session is running) —
    /// see that method's doc comment for why proactively closing turned
    /// out simple enough to do rather than merely documenting the cut.
    /// Returns whether a client was actually removed (a UI double-click on
    /// a stale row is a harmless no-op, not an error).
    pub fn revoke(&self, fingerprint_hex: &str) -> bool {
        let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let removed = table.remove(fingerprint_hex).is_some();
        if removed {
            self.persist(&table);
        }
        removed
    }

    /// Edits a paired client's `mark`/`edit` bits in place (Settings→
    /// Network's per-row checkboxes). `listen` isn't a parameter here — see
    /// [`Permissions`]'s doc comment for why it can't be turned off.
    pub fn set_permissions(&self, fingerprint_hex: &str, mark: bool, edit: bool) {
        let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = table.get_mut(fingerprint_hex) {
            entry.permissions = Permissions::new(mark, edit);
        }
        self.persist(&table);
    }

    /// A point-in-time snapshot for display, sorted by name then
    /// fingerprint so a UI list doesn't visibly reshuffle between frames.
    pub fn snapshot(&self) -> Vec<PairedClient> {
        let mut clients: Vec<PairedClient> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        clients.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.fingerprint_hex.cmp(&b.fingerprint_hex))
        });
        clients
    }
}

fn load(
    store: &MachineSettings,
) -> mictrace_core::machine_settings::Result<HashMap<String, PairedClient>> {
    store.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT fingerprint_hex, name, kind, perm_mark, perm_edit,
                    first_paired_unix_s, last_seen_unix_s
             FROM paired_clients",
        )?;
        let table = stmt
            .query_map([], |row| {
                Ok(PairedClient {
                    fingerprint_hex: row.get(0)?,
                    name: row.get(1)?,
                    kind: kind_from_text(&row.get::<_, String>(2)?),
                    permissions: Permissions::new(row.get(3)?, row.get(4)?),
                    first_paired_unix_s: row.get::<_, i64>(5)? as u64,
                    last_seen_unix_s: row.get::<_, i64>(6)? as u64,
                })
            })?
            .map(|r| r.map(|c| (c.fingerprint_hex.clone(), c)))
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(table)
    })
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A connection currently parked waiting for the operator to read a
/// six-digit code off the server's screen and the far end's operator to
/// type it in (`Command::Pair`) — spec/03 §3.1. Display-facing snapshot
/// shape; the fingerprint being paired isn't included since Settings→
/// Network never needs to show it for a *pending* row (only paired rows
/// show a fingerprint prefix, spec/05 §5.9).
#[derive(Debug, Clone)]
pub struct PendingPairing {
    pub id: u64,
    pub name: String,
    pub kind: ClientKind,
    pub remote_addr: SocketAddr,
    pub code: String,
}

struct PendingEntry {
    info: PendingPairing,
    cancel: oneshot::Sender<()>,
}

/// Shared handle (`Arc` inside, cheap `Clone`) for the ephemeral,
/// session-scoped pending-pairing table — see this module's doc comment for
/// why it's separate from [`PairedClientsStore`]. `net::connection`'s
/// per-connection task is the only writer (`insert`/`remove`, both
/// crate-private); Settings→Network reads via [`snapshot`](Self::snapshot)
/// and drives [`cancel`](Self::cancel) from the operator's Cancel button.
#[derive(Clone, Default)]
pub struct PendingPairings {
    inner: Arc<Mutex<HashMap<u64, PendingEntry>>>,
    next_id: Arc<AtomicU64>,
    waker: crate::net::waker::Waker,
}

impl PendingPairings {
    /// A table that calls `waker` whenever an entry is added or removed
    /// (TODO M4.20).
    pub(crate) fn with_waker(waker: crate::net::waker::Waker) -> Self {
        Self {
            waker,
            ..Self::default()
        }
    }

    pub(crate) fn insert(
        &self,
        name: String,
        kind: ClientKind,
        remote_addr: SocketAddr,
        code: String,
    ) -> (u64, oneshot::Receiver<()>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let info = PendingPairing {
            id,
            name,
            kind,
            remote_addr,
            code,
        };
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
            id,
            PendingEntry {
                info,
                cancel: cancel_tx,
            },
        );
        self.waker.wake();
        (id, cancel_rx)
    }

    /// Removed unconditionally once the parked connection task's pairing
    /// wait ends, whatever the path (success, wrong-code exhaustion,
    /// timeout, operator cancel, or the peer just disconnecting) — see
    /// `net::connection`'s pairing gate, which always calls this on every
    /// exit from that wait.
    pub(crate) fn remove(&self, id: u64) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        if removed.is_some() {
            self.waker.wake();
        }
    }

    /// A point-in-time snapshot for display, sorted by id (arrival order).
    pub fn snapshot(&self) -> Vec<PendingPairing> {
        let mut pending: Vec<PendingPairing> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|e| e.info.clone())
            .collect();
        pending.sort_by_key(|p| p.id);
        pending
    }

    /// Operator-side refusal (Settings→Network's Cancel button on a
    /// pending row). Best effort: if the parked connection task already
    /// ended on its own (timeout, wrong code ×3, peer disconnected), the
    /// receiving half of the channel is already gone and this is a
    /// harmless no-op — there's nothing left to cancel.
    pub fn cancel(&self, id: u64) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        if let Some(entry) = removed {
            let _ = entry.cancel.send(());
            self.waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_disk(dir: &std::path::Path) -> MachineSettings {
        MachineSettings::open(&dir.join("settings.db")).unwrap()
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mictrace-pairing-test-{tag}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn listen_is_always_true_regardless_of_constructor_args() {
        assert!(Permissions::new(false, false).listen());
        assert!(Permissions::new(true, true).listen());
    }

    #[test]
    fn default_permissions_match_spec_03_3_6_by_kind() {
        let desktop = Permissions::default_for(ClientKind::Desktop);
        assert!(desktop.listen() && desktop.mark && desktop.edit);

        let ios = Permissions::default_for(ClientKind::Ios);
        assert!(ios.listen() && ios.mark && !ios.edit);
    }

    #[test]
    fn pairing_persists_and_reloads_with_default_permissions() {
        let dir = temp_path("persist-reload");
        let _ = std::fs::remove_dir_all(&dir);

        let store = PairedClientsStore::open(&on_disk(&dir));
        store.pair("abc123".into(), "FOH iPad".into(), ClientKind::Ios);
        store.pair("def456".into(), "A2 Laptop".into(), ClientKind::Desktop);
        store.set_permissions("def456", true, false);

        let reloaded = PairedClientsStore::open(&on_disk(&dir));
        let client = reloaded
            .get("abc123")
            .expect("must reload the paired client");
        assert_eq!(client.name, "FOH iPad");
        assert_eq!(client.kind, ClientKind::Ios);
        assert!(client.permissions.listen() && client.permissions.mark && !client.permissions.edit);
        let laptop = reloaded.get("def456").unwrap();
        assert_eq!(laptop.kind, ClientKind::Desktop);
        assert_eq!(laptop.permissions, Permissions::new(true, false));

        reloaded.revoke("abc123");
        assert!(!PairedClientsStore::open(&on_disk(&dir)).is_paired("abc123"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_legacy_json_imports_once_then_is_deleted() {
        let dir = temp_path("legacy-import");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("paired_clients.json");
        std::fs::write(
            &json,
            r#"{"clients":[{"fingerprint_hex":"abc","name":"FOH iPad","kind":"Ios",
                "permissions":{"mark":true,"edit":false},
                "first_paired_unix_s":10,"last_seen_unix_s":20}]}"#,
        )
        .unwrap();

        let store = PairedClientsStore::open_with_legacy(&on_disk(&dir), Some(&json));
        assert_eq!(store.get("abc").expect("imported").kind, ClientKind::Ios);
        assert!(!json.exists());

        let reopened = PairedClientsStore::open(&on_disk(&dir));
        let client = reopened.get("abc").expect("in settings.db now");
        assert_eq!(
            (client.first_paired_unix_s, client.last_seen_unix_s),
            (10, 20)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoke_removes_and_persists() {
        let store = PairedClientsStore::in_memory();
        store.pair("fp".into(), "Desk".into(), ClientKind::Desktop);
        assert!(store.is_paired("fp"));

        assert!(store.revoke("fp"));
        assert!(!store.is_paired("fp"));
        // Revoking an already-gone fingerprint is a harmless no-op.
        assert!(!store.revoke("fp"));
    }

    #[test]
    fn touch_updates_name_and_last_seen_without_touching_permissions() {
        let store = PairedClientsStore::in_memory();
        store.pair("fp".into(), "Old Name".into(), ClientKind::Ios);
        store.set_permissions("fp", true, true);

        store.touch("fp", "New Name".into(), ClientKind::Ios);
        let client = store.get("fp").expect("still paired");
        assert_eq!(client.name, "New Name");
        // The earlier manual permission edit (mark+edit) must survive the
        // reconnect, not reset to iOS's mark-only default.
        assert!(client.permissions.edit);
    }

    #[test]
    fn set_permissions_edits_in_place() {
        let store = PairedClientsStore::in_memory();
        store.pair("fp".into(), "Desk".into(), ClientKind::Desktop);
        store.set_permissions("fp", false, false);
        let client = store.get("fp").expect("paired");
        assert!(client.permissions.listen());
        assert!(!client.permissions.mark);
        assert!(!client.permissions.edit);
    }

    #[test]
    fn snapshot_is_sorted_and_reflects_the_current_table() {
        let store = PairedClientsStore::in_memory();
        store.pair("z".into(), "Zeta".into(), ClientKind::Desktop);
        store.pair("a".into(), "Alpha".into(), ClientKind::Desktop);
        let names: Vec<String> = store.snapshot().into_iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["Alpha".to_string(), "Zeta".to_string()]);
    }

    #[test]
    fn pending_pairings_insert_snapshot_and_remove() {
        let pending = PendingPairings::default();
        let (id, _rx) = pending.insert(
            "New Client".into(),
            ClientKind::Desktop,
            "127.0.0.1:1234".parse().unwrap(),
            "042917".into(),
        );
        let snap = pending.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].id, id);
        assert_eq!(snap[0].code, "042917");

        pending.remove(id);
        assert!(pending.snapshot().is_empty());
    }

    #[test]
    fn cancel_signals_the_receiver_and_removes_the_entry() {
        let pending = PendingPairings::default();
        let (id, mut rx) = pending.insert(
            "New Client".into(),
            ClientKind::Desktop,
            "127.0.0.1:1234".parse().unwrap(),
            "000000".into(),
        );
        pending.cancel(id);
        assert!(pending.snapshot().is_empty());
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn cancel_on_an_already_gone_id_is_a_harmless_no_op() {
        let pending = PendingPairings::default();
        pending.cancel(999);
        assert!(pending.snapshot().is_empty());
    }
}

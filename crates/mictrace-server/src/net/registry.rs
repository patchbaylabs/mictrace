//! Connected-client registry (spec/03-network-protocol.md). Written to only
//! by `net::connection`'s per-connection task as clients join/leave;
//! readable from *outside* the tokio runtime (a plain `Arc<Mutex<...>>`
//! snapshot, same lock-briefly-then-drop convention as `engine_thread`'s
//! `LatestMeters`/`LatestFd`) so `mictrace-desktop`'s UI thread can feed the
//! Diagnostics window's "Network clients" slot (TODO.md's X.4 leftover:
//! "the display slot is there so M4 just needs to feed it") without
//! blocking on or reaching into the network runtime.
//!
//! Also the datagram send path (spec/03 §3.2's meters/timeline/audio rows):
//! each connected client's `quinn::Connection` handle lives here precisely
//! so a datagram can be addressed to one client (or broadcast to all) by
//! `ClientId` from ordinary sync code, without the caller needing to know
//! anything about the tokio runtime the connection actually lives on —
//! `quinn::Connection::send_datagram` itself is a non-blocking, sync-callable
//! method (it just enqueues onto the connection's internal send queue).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mictrace_proto::{encode_datagram, ClientKind, DatagramHeader};

use crate::net::error::NetworkError;

pub type ClientId = u64;

/// A connected client's display-facing info — everything the Diagnostics
/// window's client list (TODO X.4) and M4.3's paired-clients Settings list
/// need to show. Cheap to clone (no connection handle inside).
#[derive(Debug, Clone)]
pub struct ClientInfo {
    pub id: ClientId,
    pub name: String,
    pub kind: ClientKind,
    pub remote_addr: SocketAddr,
    pub connected_at: Instant,
    /// This client's TLS-certificate SPKI fingerprint (spec/03 §3.1,
    /// TODO M4.3) — what [`ClientRegistry::close_by_fingerprint`] matches
    /// against to proactively disconnect a client the operator just
    /// revoked from Settings→Network.
    pub fingerprint_hex: String,
}

struct Entry {
    info: ClientInfo,
    connection: quinn::Connection,
}

/// Shared handle: every clone refers to the same underlying table (`Arc`
/// inside), matching `engine_thread`'s `LatestMeters`-style latest-wins
/// handle types so this reads like the rest of the codebase's shared-state
/// convention rather than inventing a new one.
#[derive(Clone, Default)]
pub struct ClientRegistry {
    inner: Arc<Mutex<HashMap<ClientId, Entry>>>,
    next_id: Arc<AtomicU64>,
}

impl ClientRegistry {
    /// `net::connection`-internal: registers a newly `Welcome`d client.
    /// Not `pub` outside this crate's `net` module — `connection.rs` is the
    /// only writer, everything else only ever reads via `snapshot`/`len`
    /// or sends via `send_datagram`/`broadcast_datagram`.
    pub(crate) fn insert(
        &self,
        name: String,
        kind: ClientKind,
        remote_addr: SocketAddr,
        fingerprint_hex: String,
        connection: quinn::Connection,
    ) -> ClientId {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let info = ClientInfo {
            id,
            name,
            kind,
            remote_addr,
            connected_at: Instant::now(),
            fingerprint_hex,
        };
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Entry { info, connection });
        id
    }

    /// `net::connection`-internal: called once the per-connection task
    /// exits for any reason (clean close, error, malformed frame).
    pub(crate) fn remove(&self, id: ClientId) {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }

    /// A point-in-time snapshot for display or fan-out — never holds the
    /// lock across a paint call or an `.await`. Sorted by `id` (join
    /// order) so a UI list doesn't visibly reshuffle between frames the way
    /// `HashMap` iteration order could.
    pub fn snapshot(&self) -> Vec<ClientInfo> {
        let mut clients: Vec<ClientInfo> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|entry| entry.info.clone())
            .collect();
        clients.sort_by_key(|c| c.id);
        clients
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Sends one datagram (spec/03 §3.2's `DatagramHeader` + payload) to
    /// exactly one connected client. `Err(NetworkError::UnknownClient)` if
    /// that client already disconnected — a race any caller polling this
    /// registry from outside the runtime can hit, not a bug.
    ///
    /// No real meter/audio feed exists yet (that's M4.5/M4.6) — this method
    /// exists in M4.2 so the send path itself (header encoding, per-client
    /// connection lookup, `quinn::Connection::send_datagram`) is exercised
    /// and tested end-to-end before anything depends on it.
    pub fn send_datagram(
        &self,
        id: ClientId,
        header: DatagramHeader,
        payload: &[u8],
    ) -> Result<(), NetworkError> {
        let connection = {
            let table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            table.get(&id).map(|entry| entry.connection.clone())
        };
        let Some(connection) = connection else {
            return Err(NetworkError::UnknownClient(id));
        };
        let bytes = encode_datagram(header, payload)?;
        connection
            .send_datagram(bytes.into())
            .map_err(NetworkError::Datagram)
    }

    /// Sends the same datagram to every currently connected client,
    /// best-effort: one client's send failure (already gone, send queue
    /// full/disabled) is logged and skipped rather than aborting the rest —
    /// spec/03 §3.7's "a slow client only hurts itself."
    pub fn broadcast_datagram(
        &self,
        header: DatagramHeader,
        payload: &[u8],
    ) -> Result<(), NetworkError> {
        let bytes = encode_datagram(header, payload)?;
        let connections: Vec<(ClientId, quinn::Connection)> = {
            let table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            table
                .iter()
                .map(|(id, entry)| (*id, entry.connection.clone()))
                .collect()
        };
        for (id, connection) in connections {
            if let Err(err) = connection.send_datagram(bytes.clone().into()) {
                tracing::debug!(client = id, error = %err, "broadcast datagram send failed for one client");
            }
        }
        Ok(())
    }

    /// Proactively closes every currently connected client whose paired
    /// fingerprint matches `fingerprint_hex` — `mictrace-desktop`'s
    /// Settings→Network Revoke button calls this right after
    /// `PairedClientsStore::revoke` when a session is running, so a
    /// just-revoked client doesn't linger connected until it happens to
    /// disconnect on its own (`net::pairing::PairedClientsStore::revoke`'s
    /// doc comment covers why that's still acceptable v1 behavior if this
    /// call is skipped, e.g. no session running). In practice at most one
    /// entry ever matches (a fingerprint is only ever bound to the one
    /// connection that presented it), but this closes every match rather
    /// than assuming that.
    pub fn close_by_fingerprint(&self, fingerprint_hex: &str, code: u32, reason: &[u8]) {
        let connections: Vec<quinn::Connection> = {
            let table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            table
                .values()
                .filter(|entry| entry.info.fingerprint_hex == fingerprint_hex)
                .map(|entry| entry.connection.clone())
                .collect()
        };
        for connection in connections {
            connection.close(code.into(), reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry with zero real connections can't exercise `insert`
    /// directly (it needs a live `quinn::Connection`, which needs a real
    /// endpoint — covered by `tests/network.rs`'s loopback tests) — these
    /// unit tests instead cover the parts that don't: id allocation,
    /// snapshot ordering/content, and the empty-registry edge cases.
    #[test]
    fn new_registry_is_empty() {
        let registry = ClientRegistry::default();
        assert_eq!(registry.len(), 0);
        assert!(registry.is_empty());
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn ids_increment_and_are_never_reused_within_a_registry() {
        let registry = ClientRegistry::default();
        let first = registry.next_id.fetch_add(1, Ordering::Relaxed);
        let second = registry.next_id.fetch_add(1, Ordering::Relaxed);
        assert_eq!(second, first + 1);
    }

    #[test]
    fn send_datagram_to_an_unknown_client_errors_without_panicking() {
        let registry = ClientRegistry::default();
        let err = registry
            .send_datagram(999, DatagramHeader::new(0, 0), b"hello")
            .expect_err("no client 999 is registered");
        assert!(matches!(err, NetworkError::UnknownClient(999)));
    }

    #[test]
    fn broadcast_datagram_on_an_empty_registry_is_a_harmless_no_op() {
        let registry = ClientRegistry::default();
        registry
            .broadcast_datagram(DatagramHeader::new(0, 0), b"hello")
            .expect("broadcasting to nobody must not error");
    }
}

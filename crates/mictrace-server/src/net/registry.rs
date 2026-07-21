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
//!
//! A connected client's `Command::Listen` selection is **not** stored here
//! (TODO M4.6 moved it, see `crate::audio_stream::ClientAudioTaps::
//! set_listen`/`listen_selection`) — the engine tick thread needs to read
//! it every tick from the same tap it mixes into, so keeping a second copy
//! on this registry's `Entry` would just be a second, driftable source of
//! truth nothing else actually needed.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mictrace_proto::{encode_datagram, ChannelId, ClientKind, DatagramHeader, Event};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::net::connection::close_code;
use crate::net::error::NetworkError;

pub type ClientId = u64;

/// Bound on a connected client's outbound `Event` queue (spec/03 §3.2's
/// per-connection control-stream traffic — tiny per event, so this is
/// generous relative to how far behind a client could plausibly fall
/// between two broadcasts before something's actually wrong with it, not a
/// tight memory budget). A client that fills this queue is treated as
/// broken/stalled — see [`ClientRegistry::send_event`].
pub const OUTBOUND_QUEUE_CAPACITY: usize = 256;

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
    /// This client's bounded outbound `Event` queue (spec/03 §3.2, TODO
    /// M4.5) — `connection.rs`'s control-loop task owns the receiving half
    /// and drains it into `send_frame`; every `StateDelta` broadcast and
    /// this client's own `Welcome` reply travel through here.
    outbound_tx: mpsc::Sender<Event>,
    /// This client's in-flight `ReplayAudio` uni-stream sender task, keyed
    /// by channel (spec/03 §3.2, TODO M4.15) — at most one per channel: a
    /// newer `Command::RequestReplay` for the same channel supersedes
    /// whatever was already running here (`ClientRegistry::
    /// supersede_replay_task`) rather than letting two streams race each
    /// other onto the wire.
    replay_tasks: HashMap<ChannelId, ReplayTask>,
}

/// One in-flight `ReplayAudio` uni-stream sender task's handle plus its
/// cooperative-cancellation flag (spec/03 §3.2, TODO M4.15). Superseding
/// this task must *not* be a `JoinHandle::abort` — dropping an in-flight
/// `quinn::SendStream` without resetting it first calls `finish()` on
/// `Drop` (quinn 0.11's `SendStream::Drop` impl), which the client can't
/// tell apart from a genuinely complete, merely-short reply, so an
/// abort-dropped superseded stream would land as a clean (wrong) result
/// instead of a failed one. `cancel` lets `net::uni_stream::
/// send_replay_audio` notice at its own next checkpoint (before opening,
/// before the header write, and once per PCM chunk) and reset the stream
/// itself instead — see that function's doc comment.
struct ReplayTask {
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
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
    /// `net::connection`-internal: registers a newly `Welcome`d client,
    /// creating its bounded outbound `Event` queue and handing the
    /// receiving half back to the caller (`connection.rs`'s control-loop
    /// task owns and drains it into `send_frame`). Not `pub` outside this
    /// crate's `net` module — `connection.rs` is the only writer, everything
    /// else only ever reads via `snapshot`/`len` or sends via
    /// `send_datagram`/`broadcast_datagram`/`send_event`/`broadcast_event`.
    pub(crate) fn insert(
        &self,
        name: String,
        kind: ClientKind,
        remote_addr: SocketAddr,
        fingerprint_hex: String,
        connection: quinn::Connection,
    ) -> (ClientId, mpsc::Receiver<Event>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let info = ClientInfo {
            id,
            name,
            kind,
            remote_addr,
            connected_at: Instant::now(),
            fingerprint_hex,
        };
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
            id,
            Entry {
                info,
                connection,
                outbound_tx,
                replay_tasks: HashMap::new(),
            },
        );
        (id, outbound_rx)
    }

    /// `net::connection`-internal: called once the per-connection task
    /// exits for any reason (clean close, error, malformed frame). Also
    /// aborts any still-running `ReplayAudio` uni-stream sender tasks this
    /// client had in flight (`Entry::replay_tasks`) — they'd fail on their
    /// next write to the now-closed connection anyway, but aborting is
    /// immediate and tidier than waiting for that to happen.
    pub(crate) fn remove(&self, id: ClientId) {
        let entry = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        if let Some(entry) = entry {
            // The connection is already gone (or on its way out) by the
            // time this runs, so there's no client left to observe a
            // clean-finish-vs-reset distinction on these streams — a plain
            // abort is fine here (unlike `supersede_replay_task`'s
            // still-connected case, this doc comment's own concern).
            for (_, task) in entry.replay_tasks {
                task.handle.abort();
            }
        }
    }

    /// Registers `handle`/`cancel` as this client's now-current in-flight
    /// `ReplayAudio` stream task for `channel`, superseding whatever task
    /// was previously registered for that (client, channel) pair — spec/03
    /// §3.2's "a newer request for the same channel supersedes" (TODO
    /// M4.15). The *previous* task is asked to cancel cooperatively (its
    /// `cancel` flag set) rather than `JoinHandle::abort`-ed: aborting
    /// would drop its `quinn::SendStream` mid-write, which quinn 0.11
    /// finishes cleanly on `Drop` rather than resetting — indistinguishable
    /// from a genuinely short reply on the wire (`ReplayTask`'s own doc
    /// comment). Setting `cancel` lets that task reset the stream itself at
    /// its own next checkpoint, so the client's `handle_uni_stream` sees a
    /// real `Err` (reset) and discards rather than stores what arrived. Not
    /// joined/awaited here — this call itself never blocks its caller
    /// (`NetworkServer::request_replay`'s own doc comment), the superseded
    /// task simply finishes resetting on its own time. `pub(crate)`: only
    /// `net::mod`'s `NetworkServer::request_replay` calls this. A client
    /// that's already disconnected by the time this lands (the same
    /// "already gone" race every other per-`id` registry lookup can hit)
    /// just cancels `handle`'s task immediately via its own `cancel` flag
    /// rather than registering a task nothing will ever supersede.
    pub(crate) fn supersede_replay_task(
        &self,
        id: ClientId,
        channel: ChannelId,
        handle: JoinHandle<()>,
        cancel: Arc<AtomicBool>,
    ) {
        let previous = {
            let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            match table.get_mut(&id) {
                Some(entry) => entry
                    .replay_tasks
                    .insert(channel, ReplayTask { handle, cancel }),
                None => {
                    cancel.store(true, Ordering::Relaxed);
                    return;
                }
            }
        };
        if let Some(previous) = previous {
            previous.cancel.store(true, Ordering::Relaxed);
        }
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

    /// This client's TLS-certificate SPKI fingerprint (`ClientInfo::
    /// fingerprint_hex`'s doc comment), or `None` if it's already
    /// disconnected — the same "already gone" race every other per-`id`
    /// lookup on this registry can hit. `mictrace-desktop`'s M4.9 permission
    /// gate (`dispatch_command`'s doc-marked insertion point) calls this to
    /// resolve a `CommandOrigin::Client(id)`'s *live* fingerprint, then
    /// looks that up in `pairing::PairedClientsStore` fresh on every
    /// command — see that call site's doc comment for why it's never
    /// cached.
    pub fn fingerprint_of(&self, id: ClientId) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .map(|entry| entry.info.fingerprint_hex.clone())
    }

    /// This client's live `quinn::Connection` handle, or `None` if it's
    /// already disconnected — the same "already gone" race every other
    /// per-`id` lookup on this registry can hit. `net::uni_stream`'s
    /// `RequestReplay`/`HistoryBackfill` uni-stream senders (TODO M4.15) use
    /// this to `open_uni` on a client's connection from outside the network
    /// runtime's own per-connection task, the same "cheap lookup, no tokio
    /// context needed to call it" shape `send_datagram`/`send_event` already
    /// establish for this registry. `pub(crate)`: only `net::mod`'s
    /// `NetworkServer::request_replay`/history-backfill spawn path calls
    /// this — external callers go through those, not the registry directly.
    pub(crate) fn connection_of(&self, id: ClientId) -> Option<quinn::Connection> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .map(|entry| entry.connection.clone())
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

    /// Sends one `Event` (a `Welcome`, a `StateDelta`, ...) to exactly one
    /// connected client via its bounded outbound queue (spec/03 §3.2/§3.7,
    /// TODO M4.5). `Err(NetworkError::UnknownClient)` if that client already
    /// disconnected — the same race any caller polling this registry from
    /// outside the runtime can hit (`send_datagram`'s doc comment).
    ///
    /// A **full** queue means this client isn't draining fast enough (or
    /// its connection task has stalled) — rather than silently dropping the
    /// event or blocking the caller, this closes the connection with
    /// `PROTOCOL_VIOLATION` (spec/03 §3.7's "a slow client only hurts
    /// itself": the *policy* here is "hurts itself all the way to being
    /// disconnected," not just losing one update) and returns
    /// `Err(NetworkError::SendQueueFull)`; the registry entry itself is
    /// cleaned up the normal way once the connection task's `closed()` arm
    /// observes the close.
    pub fn send_event(&self, id: ClientId, event: Event) -> Result<(), NetworkError> {
        let (sender, connection) = {
            let table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let Some(entry) = table.get(&id) else {
                return Err(NetworkError::UnknownClient(id));
            };
            (entry.outbound_tx.clone(), entry.connection.clone())
        };
        match sender.try_send(event) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(client = id, "outbound event queue full; closing connection");
                connection.close(
                    close_code::PROTOCOL_VIOLATION.into(),
                    b"outbound queue overflow",
                );
                Err(NetworkError::SendQueueFull(id))
            }
            // The receiving half is gone -- the connection task already
            // exited (or is about to); nothing to close, this is the same
            // "already gone" race `UnknownClient` covers everywhere else.
            Err(mpsc::error::TrySendError::Closed(_)) => Err(NetworkError::UnknownClient(id)),
        }
    }

    /// Sends the same `Event` to every currently connected client,
    /// best-effort: one client's send failure (already gone, queue full —
    /// see [`send_event`](Self::send_event)) is logged and skipped rather
    /// than aborting the rest, matching `broadcast_datagram`'s identical
    /// "a slow client only hurts itself" convention.
    pub fn broadcast_event(&self, event: Event) {
        let ids: Vec<ClientId> = {
            let table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            table.keys().copied().collect()
        };
        for id in ids {
            if let Err(err) = self.send_event(id, event.clone()) {
                tracing::debug!(client = id, error = %err, "broadcast event send failed for one client");
            }
        }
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
    use mictrace_proto::datagram_kind;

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
    fn fingerprint_of_an_unknown_client_is_none() {
        let registry = ClientRegistry::default();
        assert_eq!(registry.fingerprint_of(999), None);
    }

    #[test]
    fn send_datagram_to_an_unknown_client_errors_without_panicking() {
        let registry = ClientRegistry::default();
        let err = registry
            .send_datagram(
                999,
                DatagramHeader::new(datagram_kind::METERS, 0, 0),
                b"hello",
            )
            .expect_err("no client 999 is registered");
        assert!(matches!(err, NetworkError::UnknownClient(999)));
    }

    #[test]
    fn broadcast_datagram_on_an_empty_registry_is_a_harmless_no_op() {
        let registry = ClientRegistry::default();
        registry
            .broadcast_datagram(DatagramHeader::new(datagram_kind::METERS, 0, 0), b"hello")
            .expect("broadcasting to nobody must not error");
    }

    #[test]
    fn send_event_to_an_unknown_client_errors_without_panicking() {
        let registry = ClientRegistry::default();
        let err = registry
            .send_event(
                999,
                Event::Pong {
                    t: 0,
                    server_clock: 0,
                },
            )
            .expect_err("no client 999 is registered");
        assert!(matches!(err, NetworkError::UnknownClient(999)));
    }

    #[test]
    fn broadcast_event_on_an_empty_registry_is_a_harmless_no_op() {
        let registry = ClientRegistry::default();
        // Must not panic/error broadcasting to nobody -- `broadcast_event`
        // has no `Result` to assert on, just that this returns at all.
        registry.broadcast_event(Event::Pong {
            t: 0,
            server_clock: 0,
        });
    }
}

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
use std::sync::{Arc, Mutex, OnceLock};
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

/// Process-wide monotonic reference point for [`ConnectedTime`]'s
/// nanosecond bookkeeping. Not wall-clock (an `Instant`, not a
/// `SystemTime`) — only ever used to compute elapsed deltas between two
/// `Instant::now()` reads, never rendered directly, so a single lazily-
/// initialized epoch shared by every `ClientRegistry` in the process is
/// exactly as good as a per-registry one and avoids storing an extra field
/// that would need to survive `#[derive(Clone)]` unchanged.
fn connected_time_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Sentinel `span_start_nanos` value meaning "no client is connected right
/// now" — realistic elapsed nanoseconds for any show (even a multi-day one)
/// stay many orders of magnitude below `u64::MAX`, so this can't collide
/// with a genuine timestamp.
const NO_OPEN_SPAN: u64 = u64::MAX;

/// Session-cumulative "at least one client was connected" tracker (TODO
/// X.39) — the direct answer to X.29(q)'s residual gap: a dump could prove
/// a client *was* connected at dump time but not bound *how long* any
/// client had been connected across the session. That matters because
/// X.29(p) established `net/broadcast.rs`'s 30 Hz/1 Hz/30 Hz
/// `LatestMeters`/`LatestTimeline`/`LatestWaveforms` arms all gate on
/// [`ClientRegistry::is_empty`] and only run while at least one client is
/// connected — so this counter *is* "how long was that contention path
/// active," in seconds, computable from a dump with no need to reconstruct
/// it from an untimestamped log ring.
///
/// Every mutation happens inside [`ClientRegistry::insert`]/[`remove`](
/// ClientRegistry::remove), still holding that method's own `inner` lock —
/// no separate lock is introduced, and the empty↔non-empty transitions are
/// observed in exactly the order the connection table itself changes (two
/// concurrent connects/disconnects can't race each other into recording the
/// wrong transition, because only one caller is ever inside that critical
/// section at a time). Reads (`connected_seconds`/`peak_concurrent_clients`)
/// are plain relaxed loads, no lock, safe to poll from the UI thread at any
/// cadence — and unlike TODO X.38's occupancy peak/history (which had to be
/// pulled out of a panel-gated refresh into its own always-called method to
/// stop losing data while the Diagnostics window was closed), this never
/// depended on UI-thread sampling in the first place: the accumulation
/// happens on `net::connection`'s per-connection tokio tasks the moment a
/// client connects or disconnects, whether or not anyone is looking.
#[derive(Debug)]
struct ConnectedTime {
    /// Nanoseconds since [`connected_time_epoch`] at which the current
    /// empty→non-empty span began, or [`NO_OPEN_SPAN`] if no client is
    /// connected right now.
    span_start_nanos: AtomicU64,
    /// Sum of every *closed* span's duration, in nanoseconds. Deliberately
    /// does not include the currently-open span, if any — that's added in
    /// on read (`connected_seconds_at`) so the figure is correct at any
    /// read moment, not only after the last disconnect.
    closed_nanos: AtomicU64,
    /// High-water mark of concurrently connected clients (`fetch_max` in
    /// `record_insert_at`) — falls out of the same transition bookkeeping
    /// for free (TODO X.39's "only if it's cheap" peak-clients ask).
    peak_concurrent: AtomicU64,
}

impl Default for ConnectedTime {
    fn default() -> Self {
        Self {
            span_start_nanos: AtomicU64::new(NO_OPEN_SPAN),
            closed_nanos: AtomicU64::new(0),
            peak_concurrent: AtomicU64::new(0),
        }
    }
}

impl ConnectedTime {
    fn now_nanos() -> u64 {
        Instant::now()
            .duration_since(connected_time_epoch())
            .as_nanos()
            .min(u128::from(u64::MAX - 1)) as u64
    }

    /// Called from `ClientRegistry::insert` with the table's length *after*
    /// the insert, still holding `inner`'s lock. `now_nanos` is a parameter
    /// (rather than always reading `Self::now_nanos()` internally) purely
    /// so unit tests can drive deterministic, non-sleeping timelines; the
    /// real call sites use `record_insert`, the zero-argument wrapper below.
    fn record_insert_at(&self, count: usize, now_nanos: u64) {
        self.peak_concurrent
            .fetch_max(count as u64, Ordering::Relaxed);
        if count == 1 {
            // Empty -> non-empty: a new span begins.
            self.span_start_nanos.store(now_nanos, Ordering::Relaxed);
        }
    }

    fn record_insert(&self, count: usize) {
        self.record_insert_at(count, Self::now_nanos());
    }

    /// Called from `ClientRegistry::remove` with the table's length *after*
    /// the removal, still holding `inner`'s lock. Only closes the open span
    /// on the non-empty -> empty transition (`count == 0`) — with two
    /// clients connected, the first disconnect must NOT end the span, only
    /// the last one leaving does. See `record_insert_at` for why `now_nanos`
    /// is a parameter.
    fn record_remove_at(&self, count: usize, now_nanos: u64) {
        if count == 0 {
            let start = self.span_start_nanos.swap(NO_OPEN_SPAN, Ordering::Relaxed);
            if start != NO_OPEN_SPAN {
                self.closed_nanos
                    .fetch_add(now_nanos.saturating_sub(start), Ordering::Relaxed);
            }
        }
    }

    fn record_remove(&self, count: usize) {
        self.record_remove_at(count, Self::now_nanos());
    }

    /// Session-cumulative seconds during which at least one client was
    /// connected, including the currently-open span if one is in progress —
    /// correct at any read moment, not only after the last disconnect.
    fn connected_seconds_at(&self, now_nanos: u64) -> f64 {
        let closed = self.closed_nanos.load(Ordering::Relaxed);
        let start = self.span_start_nanos.load(Ordering::Relaxed);
        let open = if start == NO_OPEN_SPAN {
            0
        } else {
            now_nanos.saturating_sub(start)
        };
        closed.saturating_add(open) as f64 / 1_000_000_000.0
    }

    fn connected_seconds(&self) -> f64 {
        self.connected_seconds_at(Self::now_nanos())
    }

    fn peak_concurrent_clients(&self) -> u64 {
        self.peak_concurrent.load(Ordering::Relaxed)
    }

    /// "Reset stats" hook. Zeroes `closed_nanos`/`peak_concurrent` exactly
    /// like every other Diagnostics counter resets, but a currently-open
    /// span survives — restarted at `now_nanos` rather than dropped —
    /// mirroring `DriftStats::last_pass_end`'s "state still in progress
    /// survives a reset" precedent: a client connected straight through a
    /// "Reset stats" click shouldn't silently stop being counted.
    ///
    /// `peak_concurrent` resets unconditionally to 0, even if clients are
    /// connected right now — accepted rather than engineered around (this
    /// task's own "skip if it complicates the design" guidance for the peak
    /// figure): if N clients stay connected across a reset with no further
    /// connect/disconnect for the rest of the session, the peak
    /// under-reports until the next transition. Same class of staleness
    /// `input_occupancy_peak_frac` already accepts (TODO X.29(g)), not a
    /// new kind of imprecision.
    fn reset_at(&self, now_nanos: u64) {
        self.closed_nanos.store(0, Ordering::Relaxed);
        self.peak_concurrent.store(0, Ordering::Relaxed);
        if self.span_start_nanos.load(Ordering::Relaxed) != NO_OPEN_SPAN {
            self.span_start_nanos.store(now_nanos, Ordering::Relaxed);
        }
    }

    fn reset(&self) {
        self.reset_at(Self::now_nanos());
    }
}

/// Shared handle: every clone refers to the same underlying table (`Arc`
/// inside), matching `engine_thread`'s `LatestMeters`-style latest-wins
/// handle types so this reads like the rest of the codebase's shared-state
/// convention rather than inventing a new one.
#[derive(Clone, Default)]
pub struct ClientRegistry {
    inner: Arc<Mutex<HashMap<ClientId, Entry>>>,
    next_id: Arc<AtomicU64>,
    /// TODO X.39: session-cumulative "at least one client connected" time
    /// and peak concurrent clients. See [`ConnectedTime`]'s doc comment.
    connected_time: Arc<ConnectedTime>,
    /// TODO M4.20: called after a client registers or unregisters.
    waker: crate::net::waker::Waker,
}

impl ClientRegistry {
    /// A registry that calls `waker` after every insert and effective remove.
    pub(crate) fn with_waker(waker: crate::net::waker::Waker) -> Self {
        Self {
            waker,
            ..Self::default()
        }
    }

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
        {
            let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            table.insert(
                id,
                Entry {
                    info,
                    connection,
                    outbound_tx,
                    replay_tasks: HashMap::new(),
                },
            );
            // TODO X.39: record the empty->non-empty transition (and the
            // peak-concurrent high-water mark) while `table`'s guard is
            // still held, so this observes the table mutation in the same
            // serialized order every other insert/remove does — see
            // `ConnectedTime`'s doc comment.
            self.connected_time.record_insert(table.len());
        }
        self.waker.wake();
        (id, outbound_rx)
    }

    /// `net::connection`-internal: called once the per-connection task
    /// exits for any reason (clean close, error, malformed frame). Also
    /// aborts any still-running `ReplayAudio` uni-stream sender tasks this
    /// client had in flight (`Entry::replay_tasks`) — they'd fail on their
    /// next write to the now-closed connection anyway, but aborting is
    /// immediate and tidier than waiting for that to happen.
    pub(crate) fn remove(&self, id: ClientId) {
        let entry = {
            let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let entry = table.remove(&id);
            // TODO X.39: same "while the table's guard is still held"
            // requirement as `insert` above — see `ConnectedTime`'s doc
            // comment. Harmless to call even on the "id already gone" race
            // this method's own doc comment notes: the table's length is
            // unchanged by a no-op removal, so `record_remove_at` only ever
            // closes a span when this really was the transition to empty.
            self.connected_time.record_remove(table.len());
            entry
        };
        if entry.is_some() {
            self.waker.wake();
        }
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

    /// TODO X.39: session-cumulative seconds during which at least one
    /// client was connected, including the currently-open span if one is in
    /// progress right now — see [`ConnectedTime`]'s doc comment for why
    /// this is what answers X.29(q)'s gap. A plain relaxed read, no lock.
    pub fn connected_seconds(&self) -> f64 {
        self.connected_time.connected_seconds()
    }

    /// TODO X.39: high-water mark of concurrently connected clients since
    /// the last reset (or session start). A plain relaxed read, no lock.
    pub fn peak_concurrent_clients(&self) -> u64 {
        self.connected_time.peak_concurrent_clients()
    }

    /// TODO X.39: "Reset stats" hook — zeroes the cumulative/peak counters
    /// exactly like every other Diagnostics counter's reset, keeping a
    /// currently-open span alive across the click (restarted at the reset
    /// instant rather than dropped). See [`ConnectedTime::reset_at`]'s doc
    /// comment for the full rationale, including the accepted peak-reset
    /// corner case.
    pub fn reset_connected_time(&self) {
        self.connected_time.reset();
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
        self.send_event_or_close(
            id,
            event,
            close_code::PROTOCOL_VIOLATION,
            b"outbound queue overflow",
        )
    }

    /// [`send_event`](Self::send_event), but a full queue closes the
    /// connection with the caller's `code`/`reason` instead of
    /// `PROTOCOL_VIOLATION`. The audio-state `Welcome` path
    /// (`net::session`) uses this with `close_code::RESYNC`, which the
    /// client treats as retryable: a client that could not be told about an
    /// epoch change must reconnect for a fresh handshake, and
    /// `PROTOCOL_VIOLATION` is terminal on the client.
    pub(crate) fn send_event_or_close(
        &self,
        id: ClientId,
        event: Event,
        code: u32,
        reason: &[u8],
    ) -> Result<(), NetworkError> {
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
                connection.close(code.into(), reason);
                Err(NetworkError::SendQueueFull(id))
            }
            // The receiving half is gone -- the connection task already
            // exited (or is about to); nothing to close, this is the same
            // "already gone" race `UnknownClient` covers everywhere else.
            Err(mpsc::error::TrySendError::Closed(_)) => Err(NetworkError::UnknownClient(id)),
        }
    }

    /// Free slots left in `id`'s outbound `Event` queue (`None` if it is
    /// gone) — Diagnostics/test surface for a client that is not draining.
    pub fn outbound_queue_free(&self, id: ClientId) -> Option<usize> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .map(|entry| entry.outbound_tx.capacity())
    }

    /// Asks every in-flight `ReplayAudio` stream task of `id` to cancel
    /// cooperatively (`ReplayTask`'s doc comment) and forgets them — what
    /// audio detach does so no replay stream outlives its session. Not
    /// joined; each task resets its stream at its next checkpoint.
    pub(crate) fn cancel_replay_tasks(&self, id: ClientId) {
        let tasks: Vec<ReplayTask> = {
            let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            match table.get_mut(&id) {
                Some(entry) => entry.replay_tasks.drain().map(|(_, task)| task).collect(),
                None => return,
            }
        };
        for task in tasks {
            task.cancel.store(true, Ordering::Relaxed);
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

    /// TODO X.39's accumulator (`ConnectedTime`), exercised directly via its
    /// count-based `record_insert_at`/`record_remove_at` -- `insert`/
    /// `remove` themselves need a live `quinn::Connection` (this module's
    /// own "can't exercise `insert` directly" note above), but the
    /// transition bookkeeping under test here only ever depends on the
    /// resulting table *length*, not on anything connection-specific. Uses
    /// the `_at` variants with hand-picked nanosecond timestamps rather than
    /// real sleeps, so this is deterministic and fast, never flaky.
    mod connected_time {
        use super::*;

        const SEC: u64 = 1_000_000_000;

        #[test]
        fn never_connected_reads_zero() {
            let ct = ConnectedTime::default();
            assert_eq!(ct.connected_seconds_at(50 * SEC), 0.0);
            assert_eq!(ct.peak_concurrent_clients(), 0);
        }

        #[test]
        fn open_span_is_included_at_read_time_even_before_any_disconnect() {
            let ct = ConnectedTime::default();
            ct.record_insert_at(1, 10 * SEC);
            // No disconnect yet -- the span is still open. A read "now"
            // must include the elapsed time of the in-progress span, not
            // just the (empty) closed total.
            assert_eq!(ct.connected_seconds_at(13 * SEC), 3.0);
            assert_eq!(ct.peak_concurrent_clients(), 1);
        }

        #[test]
        fn overlapping_clients_keep_the_span_open_until_the_last_one_leaves() {
            let ct = ConnectedTime::default();
            // First client connects at t=0.
            ct.record_insert_at(1, 0);
            // Second client connects at t=5s while the first is still up.
            ct.record_insert_at(2, 5 * SEC);
            // First client disconnects at t=8s -- one client (the second)
            // remains, so the span must NOT close here.
            ct.record_remove_at(1, 8 * SEC);
            assert_eq!(
                ct.connected_seconds_at(8 * SEC),
                8.0,
                "span must still be open with one client remaining"
            );
            // Last client disconnects at t=20s -- now the span closes.
            ct.record_remove_at(0, 20 * SEC);
            assert_eq!(ct.connected_seconds_at(20 * SEC), 20.0);
            // A read well after the last disconnect must not keep growing.
            assert_eq!(ct.connected_seconds_at(100 * SEC), 20.0);
            assert_eq!(ct.peak_concurrent_clients(), 2);
        }

        #[test]
        fn multiple_connect_disconnect_cycles_accumulate_across_gaps() {
            let ct = ConnectedTime::default();
            // First cycle: connected [0, 4s) -- 4s.
            ct.record_insert_at(1, 0);
            ct.record_remove_at(0, 4 * SEC);
            // Gap with nobody connected: [4s, 9s) -- must not accumulate.
            // Second cycle: connected [9s, 15s) -- 6s.
            ct.record_insert_at(1, 9 * SEC);
            ct.record_remove_at(0, 15 * SEC);
            assert_eq!(ct.connected_seconds_at(15 * SEC), 10.0);
            // Reading well after the second disconnect must stay flat.
            assert_eq!(ct.connected_seconds_at(60 * SEC), 10.0);
        }

        #[test]
        fn reset_zeroes_totals_and_peak_but_keeps_an_open_span_alive() {
            let ct = ConnectedTime::default();
            ct.record_insert_at(1, 0);
            ct.record_remove_at(0, 4 * SEC);
            // A closed span exists (4s) and peak is 1.
            assert_eq!(ct.connected_seconds_at(4 * SEC), 4.0);
            assert_eq!(ct.peak_concurrent_clients(), 1);
            ct.reset_at(4 * SEC);
            assert_eq!(ct.connected_seconds_at(4 * SEC), 0.0);
            assert_eq!(ct.peak_concurrent_clients(), 0);

            // Now with a client connected straight through the reset.
            ct.record_insert_at(1, 10 * SEC);
            ct.reset_at(20 * SEC);
            // The open span restarts at the reset instant rather than being
            // dropped -- reads 0 right at the reset, and grows from there.
            assert_eq!(ct.connected_seconds_at(20 * SEC), 0.0);
            assert_eq!(ct.connected_seconds_at(25 * SEC), 5.0);
            // Disconnecting afterward must still close the (restarted) span
            // correctly.
            ct.record_remove_at(0, 30 * SEC);
            assert_eq!(ct.connected_seconds_at(100 * SEC), 10.0);
        }
    }
}

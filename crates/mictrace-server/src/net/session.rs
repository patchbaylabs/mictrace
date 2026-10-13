//! The server's attachable audio session (spec/03-network-protocol.md §3.1,
//! §3.3 "Audio state rides `Welcome`", §3.4; TODO M4.19).
//!
//! A [`crate::net::NetworkServer`] outlives audio sessions. Everything that is
//! bound to one session — sample rate, sample clock, the per-client audio
//! taps, the replay readers, the meters/timeline/waveform broadcast task and
//! the per-client Opus encoder tasks — lives in an [`AttachedSession`] inside
//! the [`SessionHub`]'s single state mutex. `attach`/`detach` (UI thread)
//! swap it in and out and re-send `Welcome` + `ReplayConfig` to every
//! connected client; connection tasks (network runtime) register and
//! unregister clients against the same mutex.
//!
//! ## Why a connect racing attach/detach is consistent
//! Every change to "is a session attached" happens under the one state lock
//! and bumps `generation`. A client's registration (registry insert, "does it
//! need a tap and encoder", enqueue of a correcting `Welcome`) happens under
//! that same lock, so each client is registered entirely before or entirely
//! after any attach/detach:
//! - **Registered before** the change: it is in `clients`, so attach/detach
//!   creates/stops its tap and encoder and enqueues its `Welcome`.
//! - **Registered after**: `session` already has its final value, so it gets a
//!   tap and encoder iff a session is attached. Its first `Welcome` was built
//!   from a [`WelcomeView`] read earlier under the lock; if `generation`
//!   moved since, registration enqueues a fresh `Welcome` + `ReplayConfig`
//!   from the current state (a repeated `Welcome` is harmless to the client),
//!   so its last `Welcome` always matches the server's state, and there is
//!   exactly one encoder (`ClientSlot::encoder` is set once, under the lock,
//!   only when a session is attached).
//!
//! ## Detach and the lock
//! Detach must wait for the broadcast/encoder tasks to stop, and those need
//! the runtime's workers, which may themselves be waiting on this lock in
//! `register`. So detach takes the session out under the lock (new
//! registrations immediately see "detached"), *releases* it, waits, and only
//! then takes it again to enqueue the stopped `Welcome`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mictrace_engine::replay::ReplayReader;
use mictrace_proto::{ChannelId, ClientKind, Event, StateSnapshot};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::audio_stream::ClientAudioTaps;
use crate::engine_thread::{LatestLtc, LatestMeters, LatestTimeline, LatestWaveforms};
use crate::net::broadcast::{self, BroadcastSeq};
use crate::net::connection::close_code;
use crate::net::registry::{ClientId, ClientRegistry};
use crate::net::snapshot::SharedSnapshot;
use crate::net::{audio_encode, uni_stream, ClockSource};

/// How long [`SessionHub::detach`] waits for the broadcast and encoder tasks
/// to stop cooperatively. They watch the stop signal in a `select!` arm, so
/// the normal wait is well under a millisecond; this is a failsafe. After it
/// expires the stragglers are aborted and given the same budget again, so
/// detach blocks the UI thread for at most `2 * DETACH_GRACE`.
const DETACH_GRACE: Duration = Duration::from_millis(500);

/// Everything the server needs from one audio session, handed to
/// [`crate::net::NetworkServer::attach_session`]. The `Latest*` handles are
/// the same ones the local UI reads (`engine_thread::spawn`'s return values).
pub struct SessionInputs {
    /// The session's configured channel count — becomes the mDNS `chn`
    /// value.
    pub channel_count: u16,
    pub sample_rate: u32,
    pub clock: Arc<dyn ClockSource>,
    /// The *same* handle the session's `engine_thread::spawn` was given, so
    /// the tick thread's per-tick mix and the server's per-client
    /// insert/remove operate on one table.
    pub audio_taps: ClientAudioTaps,
    /// One reader per channel (`None` where that channel's ring failed to
    /// create).
    pub replay_readers: Vec<Option<ReplayReader>>,
    pub replay_window_secs: u32,
    pub meters: LatestMeters,
    pub timeline: LatestTimeline,
    pub waveforms: LatestWaveforms,
    pub ltc: LatestLtc,
}

struct AttachedSession {
    sample_rate: u32,
    clock: Arc<dyn ClockSource>,
    audio_taps: ClientAudioTaps,
    replay_readers: Arc<Vec<Option<ReplayReader>>>,
    replay_window_secs: u32,
    /// History-backfill source (spec/03 §3.2).
    history: (LatestWaveforms, LatestTimeline),
    /// Flipped to `true` at detach; the broadcast and every encoder task
    /// hold a receiver.
    stop_tx: watch::Sender<bool>,
    broadcast: JoinHandle<()>,
}

struct ClientSlot {
    connection: quinn::Connection,
    /// This connection's audio-datagram `seq`; survives detach/attach.
    audio_seq: Arc<AtomicU32>,
    /// `Some` iff a session is attached (and the task has not been reaped).
    encoder: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct HubState {
    /// Bumped by every attach and detach.
    generation: u64,
    session: Option<AttachedSession>,
    clients: HashMap<ClientId, ClientSlot>,
}

/// What a connection's first `Welcome` is built from, read atomically.
pub(crate) struct WelcomeView {
    pub generation: u64,
    pub sample_rate: u32,
    pub clock: u64,
    pub replay_window_secs: u32,
    /// `Some` iff audio is running — the pair a history backfill is built
    /// from.
    pub history: Option<(LatestWaveforms, LatestTimeline)>,
}

impl WelcomeView {
    pub fn audio_running(&self) -> bool {
        self.history.is_some()
    }
}

pub(crate) struct Registration {
    pub id: ClientId,
    pub outbound_rx: mpsc::Receiver<Event>,
    /// `false` when the session changed between the client's first `Welcome`
    /// and its registration: a correcting `Welcome` was enqueued instead, and
    /// a backfill built for the earlier state must be dropped.
    pub first_welcome_current: bool,
}

pub(crate) struct SessionHub {
    runtime: tokio::runtime::Handle,
    registry: ClientRegistry,
    latest_snapshot: SharedSnapshot,
    audio_bitrate_bps: u32,
    /// Outlives sessions (see [`BroadcastSeq`]).
    broadcast_seq: Arc<BroadcastSeq>,
    /// How many times `register` found the session changed since a client's
    /// first `Welcome` and enqueued a correcting one.
    late_welcomes: AtomicU64,
    state: Mutex<HubState>,
}

impl SessionHub {
    pub fn new(
        runtime: tokio::runtime::Handle,
        registry: ClientRegistry,
        latest_snapshot: SharedSnapshot,
        audio_bitrate_bps: u32,
    ) -> Self {
        Self {
            runtime,
            registry,
            latest_snapshot,
            audio_bitrate_bps,
            broadcast_seq: Arc::new(BroadcastSeq::default()),
            late_welcomes: AtomicU64::new(0),
            state: Mutex::new(HubState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn is_attached(&self) -> bool {
        self.lock().session.is_some()
    }

    /// Clients with a live encoder task — Diagnostics/test surface (there
    /// must be exactly one per client while attached, none while detached).
    pub fn encoder_count(&self) -> usize {
        self.lock()
            .clients
            .values()
            .filter(|c| c.encoder.as_ref().is_some_and(|h| !h.is_finished()))
            .count()
    }

    /// See the `late_welcomes` field.
    pub fn late_welcome_count(&self) -> u64 {
        self.late_welcomes.load(Ordering::Relaxed)
    }

    pub fn audio_taps(&self) -> Option<ClientAudioTaps> {
        self.lock().session.as_ref().map(|s| s.audio_taps.clone())
    }

    /// `Pong.server_clock`: the session's sample clock, or 0 while detached
    /// (spec/03 §3.3 "Values while audio is stopped").
    pub fn server_clock(&self) -> u64 {
        self.lock().session.as_ref().map_or(0, |s| s.clock.now())
    }

    pub fn welcome_view(&self) -> WelcomeView {
        let state = self.lock();
        match &state.session {
            Some(s) => WelcomeView {
                generation: state.generation,
                sample_rate: s.sample_rate,
                clock: s.clock.now(),
                replay_window_secs: s.replay_window_secs,
                history: Some(s.history.clone()),
            },
            None => WelcomeView {
                generation: state.generation,
                sample_rate: 0,
                clock: 0,
                replay_window_secs: 0,
                history: None,
            },
        }
    }

    /// `Welcome` + `ReplayConfig` for the state in `state`.
    fn epoch_events(state: &HubState, snapshot: StateSnapshot) -> [Event; 2] {
        let (sample_rate, clock, audio_running, window_secs) = match &state.session {
            Some(s) => (s.sample_rate, s.clock.now(), true, s.replay_window_secs),
            None => (0, 0, false, 0),
        };
        [
            Event::Welcome {
                snapshot,
                sample_rate,
                clock,
                audio_running,
            },
            Event::ReplayConfig { window_secs },
        ]
    }

    /// Enqueues an epoch's events on `id`'s outbound queue. A queue that
    /// cannot take them closes that connection with `RESYNC` (retryable on
    /// the client) so it reconnects for a fresh handshake; it is never left
    /// connected without having been told.
    fn send_epoch(&self, id: ClientId, events: &[Event; 2]) {
        for event in events {
            if let Err(err) = self.registry.send_event_or_close(
                id,
                event.clone(),
                close_code::RESYNC,
                b"could not deliver audio state; reconnect",
            ) {
                // `SendQueueFull` already closed the connection;
                // `UnknownClient` means it is already gone.
                tracing::debug!(client = id, error = %err, "audio-state Welcome not delivered");
                return;
            }
        }
    }

    /// Creates `id`'s tap and spawns its encoder for `session`.
    fn start_client_audio(&self, session: &AttachedSession, id: ClientId, client: &mut ClientSlot) {
        let tap = session.audio_taps.insert(id);
        client.encoder = Some(self.runtime.spawn(audio_encode::run(
            tap,
            self.registry.clone(),
            id,
            client.connection.clone(),
            self.audio_bitrate_bps,
            session.clock.clone(),
            session.replay_readers.clone(),
            client.audio_seq.clone(),
            session.stop_tx.subscribe(),
        )));
    }

    /// Registers a client that has completed its handshake. `seen_generation`
    /// is the [`WelcomeView::generation`] its first `Welcome` was built from.
    pub fn register(
        &self,
        name: String,
        kind: ClientKind,
        remote_addr: SocketAddr,
        fingerprint_hex: String,
        connection: quinn::Connection,
        seen_generation: u64,
    ) -> Registration {
        let mut state = self.lock();
        let (id, outbound_rx) =
            self.registry
                .insert(name, kind, remote_addr, fingerprint_hex, connection.clone());
        let mut client = ClientSlot {
            connection,
            audio_seq: Arc::new(AtomicU32::new(0)),
            encoder: None,
        };
        if let Some(session) = &state.session {
            self.start_client_audio(session, id, &mut client);
        }
        state.clients.insert(id, client);
        let first_welcome_current = state.generation == seen_generation;
        if !first_welcome_current {
            self.late_welcomes.fetch_add(1, Ordering::Relaxed);
            let events = Self::epoch_events(&state, self.latest_snapshot.get());
            self.send_epoch(id, &events);
        }
        Registration {
            id,
            outbound_rx,
            first_welcome_current,
        }
    }

    pub fn unregister(&self, id: ClientId) {
        let mut state = self.lock();
        // The encoder ends by itself on `connection.closed()`.
        state.clients.remove(&id);
        if let Some(session) = &state.session {
            session.audio_taps.remove(id);
        }
        self.registry.remove(id);
    }

    /// Attaches `inputs` and tells every connected client. `snapshot` is the
    /// caller's freshly built state; it is published into the mailbox and
    /// carried by the re-sent `Welcome`, which is enqueued on each client's
    /// outbound queue before this returns (so it is ordered against the
    /// deltas the same thread broadcasts around this call).
    pub fn attach(&self, inputs: SessionInputs, snapshot: StateSnapshot) {
        if self.is_attached() {
            tracing::warn!("attach_session while a session is attached; replacing it");
            self.detach(snapshot.clone());
        }
        self.latest_snapshot.publish(snapshot.clone());

        let (stop_tx, stop_rx) = watch::channel(false);
        let history = (inputs.waveforms.clone(), inputs.timeline.clone());
        let broadcast = self.runtime.spawn(broadcast::run(
            self.registry.clone(),
            inputs.meters,
            inputs.timeline,
            inputs.waveforms,
            inputs.ltc,
            inputs.clock.clone(),
            self.broadcast_seq.clone(),
            stop_rx,
        ));
        let session = AttachedSession {
            sample_rate: inputs.sample_rate,
            clock: inputs.clock,
            audio_taps: inputs.audio_taps,
            replay_readers: Arc::new(inputs.replay_readers),
            replay_window_secs: inputs.replay_window_secs,
            history,
            stop_tx,
            broadcast,
        };

        let mut state = self.lock();
        state.generation += 1;
        for (id, client) in state.clients.iter_mut() {
            self.start_client_audio(&session, *id, client);
        }
        state.session = Some(session);
        let events = Self::epoch_events(&state, snapshot);
        for id in state.clients.keys() {
            self.send_epoch(*id, &events);
        }
    }

    /// Detaches the session and tells every connected client. Blocks the
    /// caller for the tasks to stop (bounded, [`DETACH_GRACE`]); no datagram
    /// is sent after the stopped `Welcome` is enqueued.
    pub fn detach(&self, snapshot: StateSnapshot) {
        self.latest_snapshot.publish(snapshot.clone());

        // Phase 1 (locked): from here on the hub is detached, so a client
        // registering concurrently gets no tap/encoder.
        let (session, mut tasks, ids) = {
            let mut state = self.lock();
            let Some(session) = state.session.take() else {
                return;
            };
            state.generation += 1;
            let mut tasks = Vec::new();
            let mut ids = Vec::new();
            for (id, client) in state.clients.iter_mut() {
                tasks.extend(client.encoder.take());
                session.audio_taps.remove(*id);
                ids.push(*id);
            }
            (session, tasks, ids)
        };

        // Phase 2 (unlocked, see the module doc comment): stop the tasks and
        // wait. `request_replay` registers its task under the state lock, so
        // after phase 1 no new replay task can appear for this session.
        for id in ids {
            self.registry.cancel_replay_tasks(id);
        }
        // Errs only when every receiver is already gone, i.e. all tasks ended.
        let _ = session.stop_tx.send(true);
        tasks.push(session.broadcast);
        if !wait_until_finished(&tasks, DETACH_GRACE) {
            tracing::warn!("audio tasks did not stop in time at detach; aborting them");
            for task in &tasks {
                task.abort();
            }
            wait_until_finished(&tasks, DETACH_GRACE);
        }

        // Phase 3 (locked): the stopped `Welcome`, to every client connected
        // now (including ones that registered during phase 2, which at worst
        // receive it twice).
        let state = self.lock();
        let events = Self::epoch_events(&state, snapshot);
        for id in state.clients.keys() {
            self.send_epoch(*id, &events);
        }
    }

    /// Spawns the `ReplayAudio` stream task for `client_id` and registers it
    /// (superseding that channel's previous one). No-op while detached or for
    /// an unknown client/channel. Runs under the state lock so detach cannot
    /// miss a task registered concurrently.
    pub fn request_replay(&self, client_id: ClientId, channel: ChannelId, range: Range<u64>) {
        let state = self.lock();
        let Some(session) = &state.session else {
            tracing::debug!(
                client_id,
                channel,
                "RequestReplay with no audio session; ignoring"
            );
            return;
        };
        let Some(connection) = self.registry.connection_of(client_id) else {
            tracing::debug!(
                client_id,
                channel,
                "RequestReplay for an already-disconnected client; skipping"
            );
            return;
        };
        let Some(reader) = session
            .replay_readers
            .get(channel as usize)
            .and_then(|reader| reader.clone())
        else {
            tracing::debug!(
                client_id,
                channel,
                "RequestReplay for a channel with no replay ring; skipping"
            );
            return;
        };
        // Cooperative-cancellation flag (`registry::ReplayTask`'s doc
        // comment) — set by `supersede_replay_task`/`cancel_replay_tasks`,
        // checked by `send_replay_audio` at its own checkpoints so a
        // cancelled stream resets instead of quietly finishing short.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_task = cancel.clone();
        let handle = self.runtime.spawn(async move {
            uni_stream::send_replay_audio(connection, channel, range, &reader, cancel_for_task)
                .await;
        });
        self.registry
            .supersede_replay_task(client_id, channel, handle, cancel);
    }
}

/// Polls until every handle is finished or `grace` elapses. Plain polling
/// (not `block_on`) so it is safe from any thread, including one that is
/// itself inside a tokio runtime.
fn wait_until_finished(handles: &[JoinHandle<()>], grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if handles.iter().all(JoinHandle::is_finished) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

//! Client-side session state machine (spec/03 §3.1, TODO M4.4 — "this is
//! deliberately M4.8's foundation"): connects to a server over `net::
//! client`'s mutual-TLS + `net::tofu`'s pin-or-first-use machinery, drives
//! the control stream's `Hello`/pairing dance (spec/03 §3.1's pairing
//! exchange, mirroring `net::connection`'s server-side gate), and exposes a
//! UI-pollable state snapshot ([`ClientSession::state`]) — the same
//! `Arc<Mutex<...>>`-snapshot, own-tokio-runtime-as-an-opaque-handle shape
//! `net::NetworkServer` and `net::registry::ClientRegistry` already use, so
//! `mictrace-desktop`'s plain (non-async) UI thread can hold and poll it
//! without ever touching tokio directly.
//!
//! ## Reconnect supervisor (TODO M4.8, spec/03 §3.7, spec/07 §M4's "client
//! reconnect restores selection in < 3 s" acceptance)
//! [`ClientSession::connect`] spawns [`supervise`], a wrapper around
//! repeated [`run_once`] attempts (one QUIC connection each) rather than a
//! single connect-and-run — see `supervise`'s own doc comment for the full
//! terminal-vs-retryable decision tree. In short: once this session has
//! reached `Connected` at least once, an unexpected end (link lost,
//! connection error, the server restarting — *not* an operator Disconnect
//! and *not* a terminal refusal like revoked/version-too-old/pairing-failed)
//! moves to [`ClientSessionState::Reconnecting`] and retries with a short
//! capped backoff, reusing the same (already-known-good, TOFU-pinned)
//! identity/verifier, until reconnected or the operator cancels. The last
//! [`mictrace_proto::Command::Listen`] selection the operator sent is
//! remembered across the gap and re-sent immediately after the next
//! `Welcome` — that's the "restores selection" acceptance. Every fresh
//! `Welcome` (first connect or reconnect alike) resets this session's
//! [`ClientMirror`]/[`NetworkMeters`]/[`NetworkTimeline`]/[`ClockEstimator`]
//! — spec/03 §3.7's "sample clock restarts... epoch id in `Welcome` guards
//! this": a server restart is a new sample-clock epoch, and stale data from
//! a previous connection attempt must never linger and mix with the new
//! one. `Welcome` itself carries no explicit epoch id (TODO.md scope note —
//! see spec/03 §3.7); this build detects a *new* epoch simply as "a fresh
//! `Welcome` landed," which is precisely the same event spec/03 says the
//! epoch id would guard, so resetting unconditionally on every `Welcome`
//! achieves the same effect without a new wire field. M4.5's `desynced`
//! flag gets its remedy here too: `connected_loop` proactively closes the
//! connection and returns a retryable outcome the moment a state-hash
//! mismatch sets it, so a desync becomes "drop + reconnect for a fresh
//! snapshot" rather than a flag nothing ever clears.
//!
//! ## Launch reconnect (TODO M4.22, spec/03 §3.7)
//! [`ClientSession::connect_launch`] is the one entry point that differs: it
//! pins the saved fingerprint (never trust-on-first-use), dials the saved
//! address while [`ClientSession::offer_address`] may add an mDNS-found one
//! (first to reach the server wins, the other dial is dropped), retries from
//! the very first attempt on the same backoff, and treats `PairRequired`
//! and a different identity as terminal. Every other entry point behaves as
//! before.
//!
//! ## Scope cut (TODO M4.4, updated at M4.8; narrowed at X.49)
//! `Event::Alert` is still just logged — rendering it is
//! `mictrace-desktop`'s job (TODO M4.8's client-mode grid/alerts panel
//! render from [`ClientSession::mirror`]/[`ClientSession::network_meters`]/
//! [`ClientSession::network_timeline`] instead). `Event::Ltc` left the cut
//! at X.49: it lands in [`NetworkLtc`] and `mictrace-desktop`'s toolbar
//! readout + Big LTC window render it in client mode too.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mictrace_engine::decimate::WAVEFORM_COLUMNS_PER_SEC;
use mictrace_proto::{
    encode_frame, ClientKind, Command, DeltaPayload, DeniedPermission, Event, FrameDecoder,
    ListenSelection,
};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::MissedTickBehavior;

use crate::net::client::{self, ClientIdentity};
use crate::net::client_audio::{
    self, ActorPhotos, AudioOut, AudioStats, NetworkMeters, NetworkTimeline, NetworkWaveforms,
    ReplayExports,
};
use crate::net::clock_sync::{self, ClockEstimator};
use crate::net::jitter::JitterStats;
use crate::net::tofu::{TofuStore, TofuVerifier};

/// spec/03 §3.7's heartbeat cadence — control-stream `Ping` every 2 s.
/// Reused for both purposes TODO M4.7 needs a timer for: the failure-
/// detection heartbeat §3.7 already specifies, *and* the Ping/Pong exchange
/// [`ClockEstimator`] feeds on (spec/03 §3.5) — one timer, not two, since
/// they're the same wire message.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// Reconnect backoff schedule (TODO M4.8, design decision: "250 ms → 500 ms
/// → 1 s capped"): the Nth (1-indexed) reconnect attempt waits
/// `RECONNECT_BACKOFF[N-1]` before dialing again, falling back to
/// [`RECONNECT_BACKOFF_CAP`] once past the end of this list. Short enough
/// that a server restart (typically back within a second or two) is caught
/// well within spec/07 §M4's "< 3 s" acceptance, capped so a genuinely
/// down server doesn't get hammered.
const RECONNECT_BACKOFF: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(500)];
const RECONNECT_BACKOFF_CAP: Duration = Duration::from_secs(1);

fn reconnect_backoff(attempt: u32) -> Duration {
    RECONNECT_BACKOFF
        .get(attempt.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(RECONNECT_BACKOFF_CAP)
}

/// [`ClockSync`]'s inner state: the pure estimator plus the reference
/// instant its `local_micros` values are measured from — see
/// [`ClockSync::server_clock_now_live`]'s doc comment for why the instant
/// has to live here (impure glue) rather than inside [`ClockEstimator`]
/// itself (deliberately pure, no `Instant` reads of its own — that type's
/// own doc comment).
struct ClockSyncInner {
    estimator: ClockEstimator,
    /// The same `Instant` `run_once`'s own `started` local binds to for
    /// one connection attempt — mirrored here (via
    /// [`ClockSync::set_started`]) so a caller *outside* this module can
    /// compute a same-reference-frame "now" without needing access to that
    /// private local variable itself.
    started: Instant,
}

impl Default for ClockSyncInner {
    fn default() -> Self {
        Self {
            estimator: ClockEstimator::default(),
            started: Instant::now(),
        }
    }
}

/// Shared, pollable clock-sync estimator for one connection (spec/03 §3.5,
/// TODO M4.7) — same latest-wins-behind-a-`Mutex` shape as `client_audio::
/// AudioStats`: cheap to clone, reads as "nothing yet" before the first
/// `Pong` ever lands.
#[derive(Clone, Default)]
pub struct ClockSync(Arc<Mutex<ClockSyncInner>>);

impl ClockSync {
    fn record_pong(
        &self,
        sent_local_micros: u64,
        now_local_micros: u64,
        server_clock: u64,
        sample_rate: u32,
    ) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .estimator
            .on_pong(
                sent_local_micros,
                now_local_micros,
                server_clock,
                sample_rate,
            );
    }

    /// A `Pong` arrived but carries no usable clock (audio stopped,
    /// `server_clock == 0`): clears the missed-heartbeat count only.
    fn record_heartbeat_ack(&self) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .estimator
            .on_heartbeat_ack();
    }

    fn record_missed_pong(&self) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .estimator
            .on_missed_pong();
    }

    /// Extrapolates the server's sample clock at "now" (spec/03 §3.5):
    /// reads the mirrored `started` reference instant
    /// ([`set_started`](Self::set_started) keeps it in sync with
    /// `run_once`'s own private local of the same name, the reference
    /// `on_pong`'s `sent_local_micros`/`now_local_micros` are measured
    /// from), computes "local now" in that same reference frame itself,
    /// and extrapolates from it — so callers with no access to
    /// `run_once`'s private local (`mictrace-desktop`'s TODO M4.8
    /// client-mode rendering: the alerts-panel age readout, the card meter
    /// staleness check) can still get a live estimate. `None` until a
    /// `Pong` has ever landed on the *current* connection attempt — a
    /// stale reading from a previous, since-reset attempt is never
    /// returned, since [`reset`](Self::reset) clears the estimator back to
    /// `None` on every fresh `Welcome` (this module's own epoch-reset doc
    /// comment).
    pub fn server_clock_now_live(&self, sample_rate: u32) -> Option<u64> {
        let guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let local_now_micros = guard.started.elapsed().as_micros() as u64;
        guard
            .estimator
            .server_clock_now(local_now_micros, sample_rate)
    }

    pub fn rtt_stats(&self) -> Option<clock_sync::RttStats> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .estimator
            .rtt_stats()
    }

    fn link_lost(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .estimator
            .link_lost()
    }

    /// Mirrors this connection attempt's `started` reference instant
    /// (`run_once`'s own local, this struct's doc comment) so
    /// [`server_clock_now_live`](Self::server_clock_now_live) stays in the
    /// same reference frame `on_pong`'s calls use for *this* attempt.
    /// Called once per attempt, alongside [`reset`](Self::reset) (TODO
    /// M4.8's epoch-reset block in `run_once`).
    fn set_started(&self, started: Instant) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).started = started;
    }

    /// Back to a fresh `ClockEstimator` (TODO M4.8's reconnect epoch reset —
    /// see this module's doc comment). `server_clock_now`/
    /// `server_clock_now_live`/`rtt_stats` read as "nothing yet" again
    /// immediately after this, exactly like a brand-new connection, until
    /// the next `Pong` lands.
    fn reset(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).estimator = ClockEstimator::default();
    }
}

/// This connection's actual replay window (spec/03 §3.2 "Per-client replay
/// transport", TODO M4.14) — `Event::ReplayConfig`'s payload, `None` until
/// it lands (in practice, immediately after `Welcome`). Same latest-wins-
/// behind-a-`Mutex` shape as [`ClockSync`]; reset to `None` on every fresh
/// `Welcome` (this module's own epoch-reset doc comment) alongside
/// `network_waveforms`/`network_timeline` themselves, so a reconnect never
/// leaves a client scrubbing against a previous connection's (possibly
/// differently-configured) window.
#[derive(Clone, Default)]
pub struct ReplayWindow(Arc<Mutex<Option<u32>>>);

impl ReplayWindow {
    fn set(&self, window_secs: u32) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(window_secs);
    }

    /// `mictrace-desktop`'s TODO M4.14 client-mode Timeline Window reads
    /// this to size its scrub geometry — `None` before the first
    /// `Event::ReplayConfig` of this connection attempt has landed.
    pub fn get(&self) -> Option<u32> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn reset(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// This process's own monotonic epoch — `Instant::now()` isn't itself a
/// `u64`, so every "local monotonic micros" value this module hands to
/// [`ClockEstimator`] is measured from one fixed reference point captured
/// once per connection *attempt* (`run_once`'s own local `started`
/// binding — a fresh reference every reconnect, since a stale one from a
/// previous attempt would be meaningless for a heartbeat exchange that
/// hasn't happened yet), never wall-clock/UNIX time (spec/03 §3.5 doesn't
/// need inter-process epoch agreement, only "elapsed since this attempt
/// started").
fn local_micros(started: Instant) -> u64 {
    started.elapsed().as_micros() as u64
}

/// Session-side tracking of `Event::Denied` notifications (spec/03 §3.6,
/// TODO M4.9) — the pure half `mictrace-desktop`'s toast/affordance-gating
/// view-model logic is built on. Two things live here:
/// - the "last denial" surfaced to the UI: a message plus a monotonically
///   increasing count, so a polling view-model can detect a *new* denial
///   (even a rapid run of them) purely by watching the count change, never
///   losing one the way comparing just the message text could if two
///   denials landed between two UI frames.
/// - `mark_denied`/`edit_denied`: "has this connection attempt seen at
///   least one denial of this kind" — the documented v1 affordance-gating
///   heuristic (TODO.md M4.9's design decision): optimistic until the
///   first denial of a given kind, then that affordance stays disabled for
///   the rest of *this* connection attempt. A permission GRANT mid-session
///   isn't picked up automatically (the operator tells the technician to
///   just try again); only a fresh `Welcome` re-enables it — see
///   [`DenialTracker::reset`], called from `run_once`'s epoch-reset block
///   alongside `ClientMirror`/`NetworkMeters`/`ClockSync`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DenialState {
    pub last_message: Option<String>,
    pub denial_count: u64,
    mark_denied: bool,
    edit_denied: bool,
}

impl DenialState {
    fn record(&mut self, permission: DeniedPermission, detail: String) {
        self.last_message = Some(detail);
        self.denial_count += 1;
        match permission {
            DeniedPermission::Mark => self.mark_denied = true,
            DeniedPermission::Edit => self.edit_denied = true,
            // `DeniedPermission` is `#[non_exhaustive]`; a future kind this
            // build doesn't recognize still bumps `denial_count`/
            // `last_message` (the toast still fires) but has no known
            // affordance to gray out yet.
            _ => {}
        }
    }

    /// Whether the mark-gated affordances (client-mode alerts panel's
    /// Ack/Dismiss) should still be offered this connection attempt.
    pub fn mark_allowed(&self) -> bool {
        !self.mark_denied
    }

    /// Whether the edit-gated affordances should still be offered — no
    /// client-mode UI sends an edit-gated command yet (the Patch Editor and
    /// `RecallSnapshot` are both server-mode-only, TODO M4.8's scope cut),
    /// so nothing reads this today; it exists for the same reason
    /// `mark_allowed` does, ready for whichever client-mode affordance
    /// eventually needs it.
    pub fn edit_allowed(&self) -> bool {
        !self.edit_denied
    }
}

/// Shared, pollable handle for [`DenialState`] (spec/03 §3.6, TODO M4.9) —
/// same latest-wins-behind-a-`Mutex` shape as [`ClockSync`].
#[derive(Clone, Default)]
pub struct DenialTracker(Arc<Mutex<DenialState>>);

impl DenialTracker {
    fn record(&self, permission: DeniedPermission, detail: String) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record(permission, detail);
    }

    /// A point-in-time snapshot — cheap to call every UI frame, same
    /// convention as [`ClientSession::state`].
    pub fn snapshot(&self) -> DenialState {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Back to a fresh, all-allowed [`DenialState`] (TODO M4.9's
    /// reconnect-re-enables-affordances heuristic, [`DenialState`]'s own doc
    /// comment) — called from `run_once`'s epoch-reset block on every fresh
    /// `Welcome`, first connect or reconnect alike.
    fn reset(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = DenialState::default();
    }
}

/// This client's local mirror of the server's state (spec/03's `Welcome` +
/// `StateDelta` stream, TODO M4.5) — seeded from `Welcome`'s snapshot, then
/// kept up to date by applying every subsequent `Event::Delta`, in the same
/// canonical (id-sorted) order `mictrace_core::wire::build_state_snapshot`
/// produces server-side, so [`state_hash`](mictrace_core::wire::state_hash)
/// computed over this mirror agrees with the server's own periodic
/// `DeltaPayload::StateHash` broadcast when nothing has actually diverged.
///
/// `mictrace-desktop`'s network-fed client views (M4.8) read this via
/// [`ClientSession::mirror`]; nothing here renders anything itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientMirror {
    pub snapshot: mictrace_proto::StateSnapshot,
    /// Set once a `DeltaPayload::StateHash` broadcast doesn't match this
    /// mirror's own computed hash (this module's `apply_delta`). TODO M4.8's
    /// remedy: `connected_loop` treats this exactly like an unexpected
    /// connection end — it proactively drops the connection and the
    /// reconnect supervisor re-seeds a fresh mirror from the next `Welcome`,
    /// closing the "nothing auto-recovers a desync in place" gap spec/03
    /// §3.3's wire-details block originally left open.
    pub desynced: bool,
    /// The most recent `DeltaPayload::FocusChannel` (spec/03 §3.8, TODO
    /// M5.15), stamped with this mirror's own receipt time — the wire
    /// payload itself carries no timestamp. Deliberately outside
    /// `snapshot`: per spec, neither this nor `last_cue` is mirrored state
    /// (never joins `StateSnapshot`, never affects `state_hash`), so
    /// `mictrace-desktop`'s client-mode UI compares the `Instant` here
    /// against the last one it already processed to detect a fresh event
    /// each frame (`apply_delta`'s own doc comment explains why unknown/
    /// non-state deltas are otherwise no-ops here).
    pub last_focus: Option<(mictrace_proto::ChannelId, String, std::time::Instant)>,
    /// The most recent `DeltaPayload::CueFired` — same non-state,
    /// receipt-stamped shape as `last_focus`.
    pub last_cue: Option<(String, String, std::time::Instant)>,
}

impl ClientMirror {
    fn seed(snapshot: mictrace_proto::StateSnapshot) -> Self {
        Self {
            snapshot,
            desynced: false,
            last_focus: None,
            last_cue: None,
        }
    }

    /// Applies one decoded `StateDelta` payload, keeping every list
    /// canonically (id-)sorted exactly like the server-side snapshot
    /// builder — see this struct's doc comment for why that matters for
    /// `DeltaPayload::StateHash` comparisons. `DeltaPayload::Unknown` (a
    /// delta kind this build doesn't recognize) is a no-op.
    fn apply_delta(&mut self, payload: DeltaPayload) {
        match payload {
            DeltaPayload::ChannelUpdated(channel) => {
                match self
                    .snapshot
                    .channels
                    .iter_mut()
                    .find(|c| c.id == channel.id)
                {
                    Some(existing) => *existing = channel,
                    None => self.snapshot.channels.push(channel),
                }
                self.snapshot.channels.sort_by_key(|c| c.id);
            }
            DeltaPayload::PatchChanged(mut entries) => {
                entries.sort_by_key(|e| e.device_input);
                self.snapshot.patch = entries;
            }
            DeltaPayload::AlertUpdated(alert) => {
                // `StateSnapshot::alerts` only ever holds not-yet-`Cleared`
                // alerts (matching the server's own snapshot builder) --
                // a `Cleared` update means "remove it," not "upsert it."
                self.snapshot.alerts.retain(|a| a.id != alert.id);
                if !matches!(alert.status, mictrace_proto::AlertStatus::Cleared) {
                    self.snapshot.alerts.push(alert);
                    self.snapshot.alerts.sort_by_key(|a| a.id);
                }
            }
            DeltaPayload::MarkedEventAdded(event) => {
                if !self.snapshot.marked_events.iter().any(|e| e.id == event.id) {
                    self.snapshot.marked_events.push(event);
                    self.snapshot.marked_events.sort_by_key(|e| e.id);
                }
            }
            // spec/04 §4.2's "Start mic check" reset (TODO M5.10): the same
            // bulk mutation the server applied, replayed against this
            // mirror's channels/groups via the shared scope-membership
            // helper (`net::mic_check_commands::reset_channel_snapshots`'s
            // doc comment on why both sides must run the identical
            // decision). Handling this is required, not optional --
            // `state_hash` covers every channel's `mic_check`, so a no-op
            // here would desync every connected mirror the moment anyone
            // hit "Reset all"/"Reset group". Order untouched (in-place
            // field rewrite), so no re-sort is needed.
            DeltaPayload::MicCheckReset(scope) => {
                crate::net::mic_check_commands::reset_channel_snapshots(
                    &mut self.snapshot.channels,
                    &self.snapshot.groups,
                    scope,
                );
            }
            // spec/04 §4.5/§4.6, TODO M5.4: a full-list replace of both
            // (`delta_kind::TELEMETRY_CONFIG`'s doc comment), same "whole
            // table, not per-entry" handling `DeltaPayload::PatchChanged`
            // gets above. Re-sorted into `build_state_snapshot`'s canonical
            // order on apply, like every other arm here — `state_hash` is
            // computed over the canonical encoding, so adopting a
            // differently-ordered list verbatim would flag a false desync
            // on the next `StateHash` broadcast. Handling this is required,
            // not optional: `state_hash` covers these fields, so a no-op
            // here would desync every connected client's mirror the moment
            // an operator edited a telemetry source or binding.
            DeltaPayload::TelemetryConfigChanged {
                mut sources,
                mut bindings,
            } => {
                sources.sort_by(|a, b| a.source_id.cmp(&b.source_id));
                bindings.sort_by_key(|e| e.channel);
                self.snapshot.telemetry_sources = sources;
                self.snapshot.bindings = bindings;
            }
            // spec/04 §4.1, TODO M5.9: a full-list replace, same "whole
            // table, not per-entry" handling as `DeltaPayload::
            // TelemetryConfigChanged` right above — required, not optional,
            // for the identical `state_hash` reason that arm's own comment
            // gives.
            DeltaPayload::GroupsChanged(mut groups) => {
                groups.sort_by_key(|g| g.id);
                self.snapshot.groups = groups;
            }
            // spec/04 §4.1, spec/05 §5.7, TODO M5.11: an append, same
            // dedup-by-id-then-re-sort handling `DeltaPayload::
            // MarkedEventAdded` above already uses (a Notebook entry is
            // likewise never edited/removed once created). Required, not
            // optional, for the identical `state_hash` reason
            // `GroupsChanged`'s own comment gives — every connected
            // client's Notebook window would silently miss new entries
            // (and desync on the next `StateHash` broadcast) without this.
            DeltaPayload::NotebookEntryAdded(entry) => {
                if !self
                    .snapshot
                    .notebook_entries
                    .iter()
                    .any(|e| e.id == entry.id)
                {
                    self.snapshot.notebook_entries.push(entry);
                    self.snapshot.notebook_entries.sort_by_key(|e| e.id);
                }
            }
            // spec/03 §3.8, TODO M5.15: not mirrored state (this arm's own
            // doc comment on `last_focus`/`last_cue` explains why) —
            // `mictrace-desktop`'s client-mode UI polls these each frame to
            // drive the focus pin (spec/05 §5.2) and the transport strip's
            // live-cue readout (spec/05 §5.4).
            DeltaPayload::FocusChannel { channel, source } => {
                self.last_focus = Some((channel, source, std::time::Instant::now()));
            }
            DeltaPayload::CueFired { name, source } => {
                self.last_cue = Some((name, source, std::time::Instant::now()));
            }
            DeltaPayload::StateHash(server_hash) => {
                let mine = mictrace_core::wire::state_hash(&self.snapshot);
                if mine != server_hash {
                    tracing::warn!(
                        mine,
                        server_hash,
                        "state-hash mismatch: this client's mirror has desynced from the server"
                    );
                    self.desynced = true;
                }
            }
            // `DeltaPayload::Unknown` (a delta kind this build doesn't
            // recognize) and any future non-exhaustive addition this build
            // predates (the wildcard `#[non_exhaustive]` forces) are both
            // no-ops for the same reason: nothing here can apply a delta it
            // can't interpret.
            _ => {}
        }
    }
}

/// Generous bound on the graceful-shutdown wait when a `ClientSession`
/// drops — same rationale/duration as `net::NetworkServer::SHUTDOWN_GRACE`.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Read buffer size for draining the control stream — same size as
/// `net::connection::READ_BUF_SIZE`, for the same reason (generous relative
/// to any one `Event`, small relative to per-connection memory).
const READ_BUF_SIZE: usize = 8 * 1024;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ClientSessionError {
    #[error("failed to start the client network runtime: {0}")]
    Runtime(std::io::Error),
}

/// A UI-facing snapshot of where this connection is (`ClientSession::
/// state`). Mirrors spec/03 §3.1's pairing flow: sending `Hello` leads to
/// `Connecting`, then either straight to `Connected` (already-paired
/// fingerprint, silent reconnect) or through `PairingRequired` first;
/// `Reconnecting` is only reachable *from* `Connected` (TODO M4.8's
/// supervisor, see `supervise`'s doc comment) and always leads back to
/// either `Connected` or `Failed`/`Closed`.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientSessionState {
    Connecting,
    /// Unpaired: waiting for the operator to read the six-digit code off
    /// the server's screen and submit it via
    /// [`ClientSession::submit_pairing_code`]. A wrong code leaves this
    /// state unchanged — spec/03 §3.1's "server allows 3 attempts then
    /// closes with code 3" — surfaced separately as `Failed` only once
    /// that actually happens.
    PairingRequired,
    Connected {
        /// The label the caller connected with (an mDNS-discovered
        /// server's `name` TXT value, or `None` for a manual `host:port`
        /// entry) — `Event::Welcome` itself carries no server-name field
        /// (spec/03 §3.3), so this is not the server's own opinion of its
        /// name, just what the operator was shown when they chose to
        /// connect.
        server_name: Option<String>,
        /// The server's audio sample rate, or `0` while `audio_running` is
        /// false (spec/03 §3.3 "Values while audio is stopped") — a
        /// meaningless value then, so consumers must never divide by it.
        sample_rate: u32,
        clock: u64,
        /// `Event::Welcome::audio_running` (spec/03 §3.3, TODO M4.18): whether
        /// the server currently has an audio session. Updated in place
        /// (state stays `Connected`) whenever the server re-sends `Welcome`
        /// on this live connection because audio started or stopped.
        audio_running: bool,
        /// Set once 3 consecutive heartbeat `Ping`s have gone unanswered
        /// (spec/03 §3.7, TODO M4.7 — `net::clock_sync::
        /// MISSED_PONG_LINK_LOST_THRESHOLD`). As of TODO M4.8 this is no
        /// longer just a passive signal: the moment it flips true,
        /// `connected_loop` proactively closes the connection and the
        /// reconnect supervisor takes over (spec/03 §3.7's "3 misses ⇒
        /// client shows reconnecting *and retries*"), so in practice this
        /// field reads `true` only for the brief instant between the third
        /// missed heartbeat and the state moving on to `Reconnecting`.
        link_lost: bool,
    },
    /// TODO M4.8: this session reached `Connected` at least once, the
    /// connection then ended in a way that isn't an operator Disconnect or
    /// a terminal refusal (spec/03 §3.7 — link lost, a connection error, or
    /// the server restarting), and the supervisor is retrying with backoff.
    /// `attempt` is 1-indexed (the first reconnect attempt); `last_error`
    /// is a human-readable reason for the most recent attempt's failure,
    /// shown so the operator isn't staring at a bare "Reconnecting…" with
    /// no context.
    Reconnecting {
        attempt: u32,
        last_error: String,
    },
    /// Connection ended in a way the operator should see a reason for —
    /// includes decoded QUIC application close codes
    /// (`net::connection::close_code`, spec/03 §3.3's "QUIC application
    /// close codes" list) via [`describe_close_code`]. Terminal: the
    /// supervisor never retries past this (revoked / version too old /
    /// pairing failed / protocol violation, or a first-ever connect attempt
    /// that never reached `Connected` at all — see `supervise`'s doc
    /// comment).
    Failed {
        reason: String,
    },
    /// Launch reconnect only (TODO M4.22): the server at the dialed address
    /// presented a different certificate than the pinned one. Terminal and
    /// distinct from `Failed` so the UI can say "a different server answered"
    /// rather than "nothing answered". Both fields are fingerprint prefixes.
    IdentityMismatch {
        expected: String,
        observed: String,
    },
    /// Ended cleanly — the operator disconnected (dropping the
    /// `ClientSession`, see its `Drop` impl) or the server closed with
    /// `SERVER_SHUTDOWN` (close code 0) *before this session ever reached
    /// `Connected`* (once `Connected` has been reached, that same close
    /// code is treated as retryable instead — spec/03 §3.7's "server
    /// restart," see `supervise`'s doc comment).
    Closed,
}

/// Decides pinned-vs-trust-on-first-use for a connection attempt (spec/03
/// §3.1's TOFU promise) — the one place that policy is decided, shared by
/// mDNS-discovered rows (`advertised_fingerprint_hex = Some(the mDNS `cert`
/// TXT value)`) and manual `host:port` entry (`None` — spec/03 §3.1's
/// manual-entry fallback has no advertised cert to check against, so it
/// always falls through to first-use).
///
/// A cert fingerprint the store doesn't yet know about (an mDNS row for a
/// server this client has never paired with) also falls through to
/// trust-on-first-use rather than failing outright — the TXT `cert` value
/// is only a *hint* this check can use to skip an unnecessary pairing
/// prompt on an already-known server, never itself a substitute for real
/// TLS verification (the verifier still checks the certificate actually
/// presented during the handshake either way, pinned or not).
pub fn resolve_verifier(
    advertised_fingerprint_hex: Option<&str>,
    store: &TofuStore,
) -> TofuVerifier {
    match advertised_fingerprint_hex {
        Some(fingerprint) if store.get(fingerprint).is_some() => {
            TofuVerifier::pinned(fingerprint.to_string())
        }
        _ => TofuVerifier::trust_on_first_use(),
    }
}

/// Maps a QUIC application close code (spec/03 §3.3's list; `net::
/// connection::close_code`, not reused directly since that module is
/// server-only) to an operator-facing reason. `None` for codes this
/// codebase doesn't define (a future server version, or 0/
/// `SERVER_SHUTDOWN`, which isn't itself a *failure* — see
/// [`close_reason_message`]).
fn describe_close_code(code: u64) -> Option<&'static str> {
    match code {
        1 => Some("the server requires a newer client version than this build"),
        2 => Some("protocol violation"),
        3 => Some("pairing failed (wrong code entered too many times, timed out, or canceled by the server operator)"),
        4 => Some("this client was revoked by the server operator"),
        5 => Some("the server asked this client to resynchronize (reconnecting)"),
        _ => None,
    }
}

/// TODO M4.8's terminal-vs-retryable classification (`supervise`'s doc
/// comment): codes 1/3/4 are spec/03 §3.7's named terminal refusals
/// (version too old / pairing failed / revoked); 2 (protocol violation) is
/// grouped with them — it signals a build/protocol mismatch a retry can't
/// fix, not a transient network blip. 0 (`SERVER_SHUTDOWN`, spec/03 §3.7's
/// "server restart"), 5 (`RESYNC`, the server could not enqueue an
/// audio-state `Welcome` for this client) and any other/unrecognized code
/// are retryable.
fn is_terminal_close_code(code: u64) -> bool {
    matches!(code, 1..=4)
}

/// A human-readable reason for a QUIC application close code — like
/// [`describe_close_code`] but total (covers 0 and unrecognized codes too),
/// since [`outcome_from_close`] needs a message for every code, not just
/// the terminal ones.
fn close_reason_message(code: u64) -> String {
    match describe_close_code(code) {
        Some(msg) => msg.to_string(),
        None if code == 0 => "the server shut down (it may be restarting)".to_string(),
        None => format!("connection closed (code {code})"),
    }
}

fn set_state(state: &Arc<Mutex<ClientSessionState>>, new: ClientSessionState) {
    *state.lock().unwrap_or_else(|p| p.into_inner()) = new;
}

/// Generous-but-bounded wait for [`close_and_wait`]'s local close to
/// resolve — a loopback close should settle in microseconds; this is a
/// failsafe, not the expected common case.
const CLOSE_FLUSH_GRACE: Duration = Duration::from_millis(500);

/// Closes `connection` with `code`/`reason` and waits (bounded by
/// [`CLOSE_FLUSH_GRACE`]) for the local close to actually resolve before
/// the caller returns. `quinn::Connection::close` only *schedules* the
/// outgoing `CONNECTION_CLOSE` frame — every caller in this module returns
/// almost immediately afterward, which drops `run_once`'s `endpoint` local
/// and tears down its driver task; without waiting here, that teardown can
/// race ahead of the frame actually being flushed, delaying the *peer*
/// (the server) noticing the disconnect and clearing its registry entry.
/// Every proactive close this module makes (operator disconnect, link-lost,
/// desync) goes through this instead of calling `connection.close`
/// directly.
async fn close_and_wait(connection: &quinn::Connection, code: u32, reason: &[u8]) {
    connection.close(code.into(), reason);
    let _ = tokio::time::timeout(CLOSE_FLUSH_GRACE, connection.closed()).await;
}

/// Latest-wins received telemetry (spec/04 §4.5, TODO M5.4) — the
/// client-side mirror of `mictrace_server::net::telemetry_poller::
/// LatestTelemetry`'s identical shape, one level removed the same way
/// `NetworkMeters` mirrors `engine_thread::LatestMeters`. Unlike
/// `NetworkMeters`/`NetworkTimeline`/`NetworkWaveforms` (`net::client_audio`,
/// fed off the *datagram* loop), telemetry arrives over the **reliable
/// control stream** as `Event::Telemetry` (matching `Event::Alert`'s own
/// transport choice, `mictrace_proto::Event::Telemetry`'s doc comment), so
/// this lives here rather than in `client_audio` and is populated straight
/// from `connected_loop`'s own event match, not a second task. Cheap to
/// clone (`Arc` inside); `mictrace-desktop`'s client-mode card/Timeline RF
/// lane is the eventual consumer, via the exact same `join_channel_telemetry`/
/// `telemetry_history` pure helpers server mode's `LatestTelemetry` feeds
/// (spec/05 §5.2's client-mode parity rule, extended to telemetry).
#[derive(Clone, Default)]
pub struct NetworkTelemetry(Arc<Mutex<Vec<mictrace_proto::TelemetryUpdate>>>);

impl NetworkTelemetry {
    fn publish(&self, updates: Vec<mictrace_proto::TelemetryUpdate>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = updates;
    }

    /// Snapshot for the UI's `ViewModel` layer — never blocks on core locks
    /// held across painting, same convention as `NetworkMeters::snapshot`.
    /// Empty (not `None`) both before the first `Event::Telemetry` has ever
    /// arrived and once a poll tick reports no readings at all — both read
    /// as "nothing to join," matching `join_channel_telemetry`'s "unmatched
    /// channel reads every field `None`" contract either way.
    pub fn snapshot(&self) -> Vec<mictrace_proto::TelemetryUpdate> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Clears back to empty (TODO M4.8's epoch reset on every fresh
    /// `Welcome`, same rationale as `NetworkMeters::reset`'s doc comment) —
    /// a stale pre-reconnect telemetry reading must never be mistaken for
    /// current data.
    pub fn reset(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Vec::new();
    }
}

/// Latest-wins received LTC reading (spec/02 §2.6, spec/03 §3.3's
/// `Event::Ltc`) — `NetworkTelemetry`'s single-value sibling, populated
/// straight from `connected_loop`'s event match for the same
/// reliable-control-stream reasons that type's own doc comment gives.
/// `None` until the first `Event::Ltc` arrives (the server only sends one
/// when a source is designated and decoding), which `mictrace-desktop`'s
/// readouts render as the same "no signal" dashes server mode shows.
#[derive(Clone, Default)]
pub struct NetworkLtc(Arc<Mutex<Option<mictrace_proto::LtcFrame>>>);

impl NetworkLtc {
    fn publish(&self, frame: mictrace_proto::LtcFrame) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(frame);
    }

    /// Snapshot for the UI's `ViewModel` layer — never blocks on core locks
    /// held across painting, same convention as `NetworkMeters::snapshot`.
    pub fn snapshot(&self) -> Option<mictrace_proto::LtcFrame> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Epoch reset on every fresh `Welcome` (same rationale as
    /// `NetworkTelemetry::reset`): a stale pre-reconnect timecode must
    /// never render as current.
    pub fn reset(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// A running (or in-progress) client connection. Owns its dedicated tokio
/// runtime end to end, so `mictrace-desktop`'s plain (non-async) UI thread
/// can hold it as an opaque handle exactly like `net::NetworkServer` —
/// spawn one per connection attempt, poll [`state`](Self::state) every UI
/// frame, drop it to disconnect. **One at a time**: `mictrace-desktop`'s
/// Connect window replaces its `Option<ClientSession>` on every new connect
/// click, which drops (and gracefully tears down) whatever was there before
/// — spec/05 §5.1's "opening a new connection drops the old."
pub struct ClientSession {
    runtime: Option<tokio::runtime::Runtime>,
    /// The `supervise` task's handle — `Drop` actively `block_on`s this
    /// (bounded by `SHUTDOWN_GRACE`) rather than relying solely on
    /// `runtime.shutdown_timeout`'s own internal task draining, so an
    /// operator Disconnect deterministically gives `supervise` a chance to
    /// actually observe `cancel_tx`'s wake and run its graceful-close path
    /// (`close_and_wait`) before the runtime tears down — see `Drop`'s doc
    /// comment for why a passive wait alone isn't enough here.
    join_handle: Option<tokio::task::JoinHandle<()>>,
    state: Arc<Mutex<ClientSessionState>>,
    /// This connection's local mirror of server state (TODO M4.5) — `None`
    /// until `Welcome` actually lands (there's nothing to mirror before
    /// that); see [`ClientMirror`]'s doc comment. Reset (re-seeded) on
    /// every subsequent `Welcome` too, including a reconnect's (TODO
    /// M4.8's epoch handling, this module's doc comment).
    mirror: Arc<Mutex<Option<ClientMirror>>>,
    pair_tx: mpsc::UnboundedSender<String>,
    /// Arbitrary operator-originated `Command`s (TODO M4.8) — `Command::
    /// Listen` (grid solo/multi-listen clicks) and `Command::AckAlert`
    /// (alerts-panel Ack/Dismiss) are the two `mictrace-desktop` sends
    /// today. Queued (unbounded — commands are rare, human-paced clicks,
    /// never a hot path) rather than requiring a live connection: a click
    /// during a `Reconnecting` gap is held and sent as soon as the next
    /// connection reaches its post-`Welcome` steady state, same "harmless
    /// to queue, no live connection needed yet" shape `pair_tx` already
    /// has. See [`send_command`](Self::send_command).
    command_tx: mpsc::UnboundedSender<Command>,
    cancel_tx: Option<oneshot::Sender<()>>,
    /// Decoded PCM output (TODO M4.6) — allocated up front in
    /// [`connect`](Self::connect), same as `state`/`mirror`; it just stays
    /// empty until the receive/jitter/decode pipeline
    /// (`net::client_audio::run`) actually starts, which only happens once
    /// a connection attempt reaches `Connected`. TODO M4.8 wires this to a
    /// `cpal` output stream (`net::client_output`).
    audio_out: AudioOut,
    /// Jitter-buffer health for the same pipeline (TODO M4.6/M4.10's "< 1
    /// conceal/min" acceptance check, TODO M4.8's UI) — reads as
    /// `JitterStats::default()` until the pipeline actually starts, and is
    /// reset on every reconnect (this module's doc comment).
    audio_stats: AudioStats,
    /// Latest-wins received `MeterBatch` (TODO M4.7) — same "allocated
    /// eagerly, stays empty until the pipeline starts" shape as `audio_out`,
    /// reset on every reconnect.
    network_meters: NetworkMeters,
    /// Bounded per-channel received timeline history (TODO M4.7), reset on
    /// every reconnect.
    network_timeline: NetworkTimeline,
    /// Received per-channel waveform column ring (TODO M4.12), reset on
    /// every reconnect — same eager-allocation, "empty until the pipeline
    /// starts" shape as `network_meters`/`network_timeline`.
    network_waveforms: NetworkWaveforms,
    /// Latest-wins received telemetry (spec/04 §4.5, TODO M5.4), reset on
    /// every reconnect — same eager-allocation shape as `network_meters`,
    /// just populated from the control stream instead of a datagram (see
    /// [`NetworkTelemetry`]'s own doc comment).
    network_telemetry: NetworkTelemetry,
    /// Latest-wins received LTC reading (spec/02 §2.6), reset on every
    /// reconnect — `network_telemetry`'s single-value sibling (see
    /// [`NetworkLtc`]'s own doc comment).
    network_ltc: NetworkLtc,
    /// Per-channel pending/completed `ReplayAudio` uni-stream replies
    /// (spec/03 §3.2, TODO M4.15) — same eager-allocation shape as
    /// `network_waveforms`, reset on every reconnect (a previous
    /// connection's in-flight or completed export has no relationship to
    /// the fresh one).
    replay_exports: ReplayExports,
    /// Server-sent actor headshots by `photo_id` (spec/03 §3.2 "Actor photo
    /// transfer"). Downloads survive reconnects; only in-flight requests are
    /// forgotten ([`ActorPhotos`]'s doc comment).
    actor_photos: ActorPhotos,
    /// This connection's clock-sync estimator (spec/03 §3.5, TODO M4.7) —
    /// same eager-allocation shape as `audio_out`, reset on every
    /// reconnect.
    clock_sync: ClockSync,
    /// This connection's `Event::Denied` tracking (spec/03 §3.6, TODO
    /// M4.9) — same eager-allocation shape as `audio_out`/`clock_sync`,
    /// reset on every reconnect (`DenialState`'s own doc comment).
    denial: DenialTracker,
    /// This connection's actual replay window (spec/03 §3.2, TODO M4.14) —
    /// same eager-allocation shape as `clock_sync`/`denial`, reset on every
    /// reconnect.
    replay_window: ReplayWindow,
    /// Launch reconnect only (TODO M4.22): where [`offer_address`]
    /// (Self::offer_address) publishes an mDNS-found address to the supervisor.
    launch_addr_tx: Option<watch::Sender<Option<SocketAddr>>>,
}

/// What distinguishes a launch reconnect (TODO M4.22) inside the supervisor.
struct LaunchSpec {
    /// The pinned server identity.
    fingerprint_hex: String,
    /// The address dialed on every attempt; moves to whichever address last
    /// reached the server.
    saved_addr: SocketAddr,
    /// An address found by mDNS, if any.
    discovered: watch::Receiver<Option<SocketAddr>>,
}

impl ClientSession {
    /// Connects to `addr` in the background, then keeps that connection
    /// supervised for the rest of this `ClientSession`'s life (TODO M4.8 —
    /// see [`supervise`]'s doc comment for the full reconnect behavior):
    /// sends `Hello{proto_ver, name: display_name, kind: Desktop}` over
    /// `identity`'s mutual-TLS connection (pinned or first-use per
    /// `verifier` — see [`resolve_verifier`]), drives the pairing dance if
    /// the server asks for one, and — once `Connected` — silently retries
    /// with backoff on any unexpected end until reconnected or the operator
    /// cancels. Returns immediately with a `Connecting` snapshot already
    /// published; poll [`state`](Self::state) every UI frame the way
    /// `NetworkServer`'s registry is polled.
    ///
    /// `proto_ver` is almost always [`mictrace_proto::PROTO_VER`] — exposed
    /// as a parameter (rather than hardcoded) purely so this crate's own
    /// loopback tests can exercise the server's version-refusal path
    /// without a second code path pretending to be an old client.
    ///
    /// `tofu_store` is `None` for a caller that doesn't want first-use
    /// pairings persisted (tests exercising the pairing dance without
    /// caring about the store); real callers always pass one — a
    /// successful *first* pairing (`Welcome` after `PairRequired`) persists
    /// the observed server fingerprint via `TofuStore::remember`, honoring
    /// `TofuVerifier::trust_on_first_use`'s documented persist-only-after-
    /// pairing contract.
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        addr: SocketAddr,
        identity: ClientIdentity,
        verifier: Arc<TofuVerifier>,
        tofu_store: Option<TofuStore>,
        display_name: String,
        target_label: Option<String>,
        proto_ver: u16,
    ) -> Result<Self, ClientSessionError> {
        Self::spawn(
            addr,
            identity,
            verifier,
            tofu_store,
            display_name,
            target_label,
            proto_ver,
            None,
        )
    }

    /// Launch reconnect to the last server (TODO M4.22, spec/03 §3.7). Always
    /// pinned to `fingerprint_hex`: a different identity at `addr` fails the
    /// handshake ([`ClientSessionState::IdentityMismatch`]), never falls back
    /// to trust-on-first-use and never shows a pairing prompt (`PairRequired`
    /// is terminal here). Dials `addr`, plus any address passed to
    /// [`offer_address`](Self::offer_address); the first to reach the server
    /// wins and the other dial is dropped. Retries from the first attempt on
    /// the reconnect backoff until `Connected` or the session is dropped;
    /// terminal refusals (version, revoked, pairing, mismatch) still stop it.
    /// `target_label` is the server's saved name.
    pub fn connect_launch(
        addr: SocketAddr,
        identity: ClientIdentity,
        fingerprint_hex: String,
        tofu_store: Option<TofuStore>,
        display_name: String,
        target_label: Option<String>,
        proto_ver: u16,
    ) -> Result<Self, ClientSessionError> {
        let (tx, rx) = watch::channel(None);
        let launch = LaunchSpec {
            fingerprint_hex: fingerprint_hex.clone(),
            saved_addr: addr,
            discovered: rx,
        };
        let mut session = Self::spawn(
            addr,
            identity,
            Arc::new(TofuVerifier::pinned(fingerprint_hex)),
            tofu_store,
            display_name,
            target_label,
            proto_ver,
            Some(launch),
        )?;
        session.launch_addr_tx = Some(tx);
        Ok(session)
    }

    /// Launch reconnect only: tells the supervisor a server announcing the
    /// pinned fingerprint was found at `addr` (the mDNS side of the race).
    /// Idempotent; a no-op on any other kind of session.
    pub fn offer_address(&self, addr: SocketAddr) {
        if let Some(tx) = &self.launch_addr_tx {
            tx.send_if_modified(|current| {
                if *current == Some(addr) {
                    false
                } else {
                    *current = Some(addr);
                    true
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        addr: SocketAddr,
        identity: ClientIdentity,
        verifier: Arc<TofuVerifier>,
        tofu_store: Option<TofuStore>,
        display_name: String,
        target_label: Option<String>,
        proto_ver: u16,
        launch: Option<LaunchSpec>,
    ) -> Result<Self, ClientSessionError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("mictrace-client")
            .enable_all()
            .build()
            .map_err(ClientSessionError::Runtime)?;

        let state = Arc::new(Mutex::new(ClientSessionState::Connecting));
        let mirror = Arc::new(Mutex::new(None));
        let (
            audio_out,
            audio_stats,
            network_meters,
            network_timeline,
            network_waveforms,
            replay_exports,
            actor_photos,
        ) = client_audio::new_handles();
        let network_telemetry = NetworkTelemetry::default();
        let network_ltc = NetworkLtc::default();
        let clock_sync = ClockSync::default();
        let denial = DenialTracker::default();
        let replay_window = ReplayWindow::default();
        let (pair_tx, pair_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();

        let state_for_task = state.clone();
        let mirror_for_task = mirror.clone();
        let audio_out_for_task = audio_out.clone();
        let audio_stats_for_task = audio_stats.clone();
        let network_meters_for_task = network_meters.clone();
        let network_timeline_for_task = network_timeline.clone();
        let network_waveforms_for_task = network_waveforms.clone();
        let network_telemetry_for_task = network_telemetry.clone();
        let network_ltc_for_task = network_ltc.clone();
        let replay_exports_for_task = replay_exports.clone();
        let actor_photos_for_task = actor_photos.clone();
        let clock_sync_for_task = clock_sync.clone();
        let denial_for_task = denial.clone();
        let replay_window_for_task = replay_window.clone();
        let join_handle = runtime.spawn(supervise(
            addr,
            identity,
            verifier,
            tofu_store,
            display_name,
            target_label,
            proto_ver,
            state_for_task,
            mirror_for_task,
            audio_out_for_task,
            audio_stats_for_task,
            network_meters_for_task,
            network_timeline_for_task,
            network_waveforms_for_task,
            network_telemetry_for_task,
            network_ltc_for_task,
            replay_exports_for_task,
            actor_photos_for_task,
            clock_sync_for_task,
            denial_for_task,
            replay_window_for_task,
            pair_rx,
            command_rx,
            cancel_rx,
            launch,
        ));

        Ok(Self {
            runtime: Some(runtime),
            join_handle: Some(join_handle),
            state,
            mirror,
            pair_tx,
            command_tx,
            cancel_tx: Some(cancel_tx),
            audio_out,
            audio_stats,
            network_meters,
            network_timeline,
            network_waveforms,
            network_telemetry,
            network_ltc,
            replay_exports,
            actor_photos,
            clock_sync,
            denial,
            replay_window,
            launch_addr_tx: None,
        })
    }

    /// A point-in-time snapshot — cheap to call every UI frame, never holds
    /// a lock across a paint (same convention as `ClientRegistry::snapshot`).
    pub fn state(&self) -> ClientSessionState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// This connection's local mirror of server state (TODO M4.5) — `None`
    /// until `Welcome` has actually landed. Cheap to call every UI frame,
    /// same convention as [`state`](Self::state).
    pub fn mirror(&self) -> Option<ClientMirror> {
        self.mirror
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// This connection's decoded PCM output (TODO M4.6) — cheap to clone,
    /// reads as silence (nothing popped) before the pipeline starts or once
    /// the connection ends. `mictrace-desktop`'s M4.8 client-mode wiring is
    /// the eventual consumer; nothing plays these samples yet.
    pub fn audio_out(&self) -> AudioOut {
        self.audio_out.clone()
    }

    /// This connection's jitter-buffer health (TODO M4.6/M4.10's "< 1
    /// conceal/min" acceptance check, TODO M4.8's UI) — reads as
    /// `JitterStats::default()` before the pipeline starts.
    pub fn audio_stats(&self) -> JitterStats {
        self.audio_stats.snapshot()
    }

    /// This connection's latest received `MeterBatch` (TODO M4.7) — `None`
    /// until one has ever arrived. `mictrace-desktop`'s M4.8 client-mode
    /// views are the eventual consumer; nothing renders here.
    pub fn network_meters(&self) -> NetworkMeters {
        self.network_meters.clone()
    }

    /// This connection's bounded per-channel received timeline history
    /// (TODO M4.7).
    pub fn network_timeline(&self) -> NetworkTimeline {
        self.network_timeline.clone()
    }

    /// This connection's received per-channel waveform column ring (TODO
    /// M4.12) — `mictrace-desktop`'s client-mode card half-waveform row is
    /// the eventual consumer, painted with the exact same
    /// `card_waveform_amplitudes` path server mode uses (spec/05 §5.2's
    /// "client-mode card parity").
    pub fn network_waveforms(&self) -> NetworkWaveforms {
        self.network_waveforms.clone()
    }

    /// This connection's latest received telemetry (spec/04 §4.5, TODO
    /// M5.4) — empty until `Event::Telemetry` has ever arrived.
    /// `mictrace-desktop`'s client-mode card/Timeline RF lane is the
    /// eventual consumer.
    pub fn network_telemetry(&self) -> NetworkTelemetry {
        self.network_telemetry.clone()
    }

    /// This connection's per-channel pending/completed `ReplayAudio`
    /// uni-stream replies (spec/03 §3.2, TODO M4.15) —
    /// `mictrace-desktop`'s client-mode Timeline Window Export flow polls
    /// [`ReplayExports::take`] on this once per frame per outstanding
    /// request (non-blocking UI, same "poll a shared handle every frame"
    /// convention every other async client-mode state uses).
    pub fn replay_exports(&self) -> ReplayExports {
        self.replay_exports.clone()
    }

    /// Server-sent actor headshots by `photo_id`; the UI asks via
    /// [`ActorPhotos::mark_requested`] + [`Self::send_command`] and polls
    /// [`ActorPhotos::get`] each frame.
    pub fn actor_photos(&self) -> ActorPhotos {
        self.actor_photos.clone()
    }

    /// This connection's clock-sync estimator (spec/03 §3.5, TODO M4.7) —
    /// `server_clock_now`/`rtt_stats` read as "nothing yet" before the first
    /// `Pong` lands.
    pub fn clock_sync(&self) -> ClockSync {
        self.clock_sync.clone()
    }

    /// Latest received LTC reading (spec/02 §2.6) — `mictrace-desktop`'s
    /// client-mode toolbar readout + Big LTC window poll this once per
    /// frame, same convention as [`network_telemetry`](Self::network_telemetry).
    pub fn network_ltc(&self) -> NetworkLtc {
        self.network_ltc.clone()
    }

    /// This connection's `Event::Denied` tracking (spec/03 §3.6, TODO
    /// M4.9) — the last denial message + monotonically-increasing count for
    /// a toast view-model, and the mark/edit affordance-gating heuristic
    /// (`DenialState`'s own doc comment). Reads as `DenialState::default()`
    /// (nothing denied, everything allowed) before the first `Event::Denied`
    /// of this connection attempt.
    pub fn denial_state(&self) -> DenialState {
        self.denial.snapshot()
    }

    /// This connection's actual replay window (spec/03 §3.2, TODO M4.14) —
    /// `None` before the first `Event::ReplayConfig` of this connection
    /// attempt has landed (in practice, immediately after `Welcome`).
    pub fn replay_window_secs(&self) -> Option<u32> {
        self.replay_window.get()
    }

    /// Submits an operator-typed pairing code (spec/03 §3.1). A no-op if
    /// the background task has already ended (the receiving half is gone,
    /// e.g. the connection failed between the last poll and this call) —
    /// harmless, the state snapshot already reflects that.
    pub fn submit_pairing_code(&self, code: String) {
        let _ = self.pair_tx.send(code);
    }

    /// Sends an operator-originated `Command` — `Command::Listen` (grid
    /// solo/multi-listen clicks) and `Command::AckAlert` (alerts-panel
    /// Ack/Dismiss/"Ack all") are TODO M4.8's two callers. Queued rather
    /// than requiring a live `Connected` connection right now (see
    /// `command_tx`'s own doc comment) — a no-op only if the background
    /// task has ended entirely, same harmless-if-gone convention as
    /// [`submit_pairing_code`](Self::submit_pairing_code). No optimistic
    /// local mutation happens here or anywhere in this crate (spec/04
    /// §4.6's "local optimistic edits are dropped" philosophy) — the
    /// caller's view only updates once the resulting `Event` (an
    /// `AlertUpdated` delta, or nothing at all for `Listen` — spec/03's
    /// `Command::Listen` has no corresponding broadcast `Event`) actually
    /// lands back through [`mirror`](Self::mirror).
    pub fn send_command(&self, command: Command) {
        let _ = self.command_tx.send(command);
    }
}

impl Drop for ClientSession {
    /// Disconnecting is just dropping the `ClientSession` (this struct's
    /// own doc comment) — signal the background task to close the
    /// connection gracefully, then *actively* wait (bounded by
    /// `SHUTDOWN_GRACE`) for `supervise` to actually finish, before tearing
    /// the runtime down. Cancellation is checked at every `supervise`/
    /// `run_once` await point (including mid-backoff-sleep while
    /// `Reconnecting`), so an operator Disconnect during a reconnect gap
    /// stops immediately rather than waiting out the backoff.
    ///
    /// Actively `block_on`ing `join_handle` (rather than firing
    /// `cancel_tx` and going straight to `runtime.shutdown_timeout`, which
    /// only *passively* drains whatever the runtime's own worker thread
    /// happens to get around to) matters: it guarantees this calling
    /// thread itself drives the runtime forward at least once, so
    /// `supervise`'s pending `cancel_rx` wake is reliably observed and its
    /// graceful `close_and_wait` (spec/03's clean-close-before-teardown,
    /// this module's doc comment) actually runs — the same "drive it with
    /// `block_on`, don't just hope a passive shutdown notices" shape
    /// `NetworkServer::shutdown` already uses for its own endpoint
    /// teardown.
    fn drop(&mut self) {
        if let Some(cancel_tx) = self.cancel_tx.take() {
            let _ = cancel_tx.send(());
        }
        if let Some(runtime) = self.runtime.take() {
            if let Some(handle) = self.join_handle.take() {
                // `tokio::time::timeout(...)` eagerly registers its `Sleep`
                // with the *current* thread's reactor at construction time,
                // not lazily on first poll — calling it directly as a
                // `block_on` argument evaluates it on the calling thread
                // before any runtime context is entered, panicking with "no
                // reactor running" whenever this drop runs on a thread with
                // no ambient tokio context (e.g. `mictrace-desktop`'s UI
                // thread replacing an old `ClientSession`). Wrapping it in
                // an async block defers construction to first-poll time,
                // which happens inside `block_on` after it has entered
                // this runtime.
                let _ =
                    runtime.block_on(async { tokio::time::timeout(SHUTDOWN_GRACE, handle).await });
            }
            runtime.shutdown_timeout(SHUTDOWN_GRACE);
        }
    }
}

/// The outcome of one connection attempt (`establish`'s handshake phase or
/// `connected_loop`'s steady-state phase) — TODO M4.8's terminal-vs-
/// retryable classification, richer than the public [`ClientSessionState`]
/// (which only exposes a human string) since [`supervise`] needs to decide
/// *machine-readably* whether to retry.
enum AttemptOutcome {
    /// `establish` only: a `Welcome` landed. Never returned by
    /// `connected_loop`.
    Connected {
        sample_rate: u32,
        clock: u64,
        audio_running: bool,
        /// `Welcome`'s full snapshot (TODO M4.5) — seeds this attempt's
        /// [`ClientMirror`].
        snapshot: mictrace_proto::StateSnapshot,
        /// Whether this connection went through `PairingRequired` before
        /// reaching `Welcome` — gates whether `run_once` persists the
        /// observed fingerprint (this module's doc comment,
        /// `resolve_verifier`'s doc comment).
        first_pairing: bool,
        /// `Event::ReplayConfig`'s payload — `establish` waits for this
        /// frame too (the server always sends it immediately after
        /// `Welcome`, before this client is even added to the broadcast
        /// registry, so no other control-stream traffic can land in
        /// between) so `run_once` can size `network_timeline`/
        /// `network_waveforms` *before* spawning `client_audio::run_uni`.
        /// TODO M4.15's own race: spawning the backfill-receiving uni-stream
        /// loop before this resize had landed let a fast-arriving backfill
        /// get wiped out by the resize's own `.clear()` moments later
        /// (`connected_loop`'s stale doc comment, this module's history).
        replay_window_secs: u32,
    },
    /// The operator hit Disconnect (`cancel_rx` fired) — never retried,
    /// `supervise` stops immediately with `ClientSessionState::Closed`.
    OperatorDisconnect,
    /// A terminal refusal (`is_terminal_close_code`) — never retried,
    /// regardless of whether this session had ever reached `Connected`.
    Terminal { reason: String },
    /// Launch reconnect only: a pinned handshake met a different identity.
    /// Never retried. Fields are fingerprint prefixes.
    IdentityMismatch { expected: String, observed: String },
    /// Everything else: a clean server shutdown (close code 0, spec/03
    /// §3.7's "server restart"), any other/unrecognized close code, a raw
    /// connection/read error, or this attempt's own proactive close
    /// (link_lost/desync detected in `connected_loop`). `supervise` retries
    /// this *only* if the session has reached `Connected` at least once —
    /// see its doc comment.
    Retryable { reason: String },
}

/// Classifies however a QUIC connection ended (`connection.closed()`'s
/// resolved `quinn::ConnectionError`) into an [`AttemptOutcome`] — shared by
/// `establish` and `connected_loop`, and by [`outcome_for_read_error`]'s
/// fallback path.
fn outcome_from_close(reason: quinn::ConnectionError) -> AttemptOutcome {
    match reason {
        quinn::ConnectionError::ApplicationClosed(close) => {
            let code = close.error_code.into_inner();
            let reason = close_reason_message(code);
            if is_terminal_close_code(code) {
                AttemptOutcome::Terminal { reason }
            } else {
                AttemptOutcome::Retryable { reason }
            }
        }
        other => AttemptOutcome::Retryable {
            reason: format!("connection lost: {other}"),
        },
    }
}

/// `tokio::select!` between reading the control stream and
/// `connection.closed()` is a genuine race once the peer actually closes
/// the connection: `recv.read()` can surface a generic `ReadError`
/// ("connection lost") *before* the `closed()` future happens to get
/// polled, which would otherwise lose the real, human-readable close-code
/// reason (spec/03 §3.3) to a useless "connection lost" string. Once a read
/// fails, `quinn::Connection::close_reason()` is a synchronous, already-
/// resolved read of the terminal state if the connection has in fact
/// closed by then — preferred over the raw read error whenever it's
/// available; otherwise the raw error is retryable (a QUIC-level read
/// hiccup that hasn't (yet) actually closed the connection is exactly the
/// kind of thing worth retrying against).
fn outcome_for_read_error(
    connection: &quinn::Connection,
    err: ControlStreamError,
) -> AttemptOutcome {
    match connection.close_reason() {
        Some(reason) => outcome_from_close(reason),
        None => AttemptOutcome::Retryable {
            reason: err.to_string(),
        },
    }
}

/// Shown when a launch reconnect meets `PairRequired` (TODO M4.22).
const LAUNCH_PAIR_REQUIRED_MESSAGE: &str = "The server no longer recognizes this client (it was \
    unpaired or revoked there). Connect manually from the Connect window to pair again.";

/// How long one launch-reconnect attempt waits for the server to answer a
/// dial before the backoff takes over. A dead UDP port gives no refusal, so
/// without this a single attempt would hang for QUIC's idle timeout.
const LAUNCH_DIAL_TIMEOUT: Duration = Duration::from_secs(2);

/// First 8 hex chars of a fingerprint — the only form ever shown or put in a
/// state snapshot (`network_settings::fingerprint_prefix`'s convention).
fn fingerprint_prefix(fingerprint_hex: &str) -> String {
    fingerprint_hex.chars().take(8).collect()
}

/// Why a launch dial gave up (TODO M4.22).
enum LaunchDialError {
    Mismatch { expected: String, observed: String },
    Failed(String),
    Cancelled,
}

type DialResult = Result<(quinn::Endpoint, quinn::Connection), client::ConnectError>;

/// One pinned dial. Its own verifier, so two racing dials never share
/// `observed` state and a mismatch is attributed to the right one.
async fn dial_pinned(
    addr: SocketAddr,
    fingerprint_hex: &str,
    identity: &ClientIdentity,
) -> (SocketAddr, DialResult, Option<(String, String)>) {
    let verifier = Arc::new(TofuVerifier::pinned(fingerprint_hex.to_string()));
    let result = client::connect_with_verifier(addr, identity, verifier.clone()).await;
    (addr, result, verifier.pin_mismatch())
}

type BoxedDial<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = (SocketAddr, DialResult, Option<(String, String)>)>
            + Send
            + 'a,
    >,
>;

async fn poll_dial(
    slot: &mut Option<BoxedDial<'_>>,
) -> (SocketAddr, DialResult, Option<(String, String)>) {
    match slot {
        Some(dial) => dial.await,
        None => std::future::pending().await,
    }
}

/// The race (spec/03 §3.7): dial the saved address, and also any address
/// `discovered` offers, whichever completes first wins and the other future
/// is dropped (which abandons its handshake). A mismatch on either is
/// terminal. Bounded by [`LAUNCH_DIAL_TIMEOUT`] and cancellable.
async fn dial_launch(
    launch: &mut LaunchSpec,
    identity: &ClientIdentity,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> Result<(quinn::Endpoint, quinn::Connection, SocketAddr), LaunchDialError> {
    let fingerprint = launch.fingerprint_hex.clone();
    let saved = launch.saved_addr;
    let mut saved_dial: Option<BoxedDial<'_>> =
        Some(Box::pin(dial_pinned(saved, &fingerprint, identity)));
    let mut found_dial: Option<BoxedDial<'_>> = None;
    let mut found_addr: Option<SocketAddr> = None;
    let mut watch_open = true;
    let mut last_error = String::new();
    let deadline = tokio::time::sleep(LAUNCH_DIAL_TIMEOUT);
    tokio::pin!(deadline);

    loop {
        let offered = *launch.discovered.borrow_and_update();
        if let Some(addr) = offered {
            if addr != saved && found_addr != Some(addr) {
                found_dial = Some(Box::pin(dial_pinned(addr, &fingerprint, identity)));
                found_addr = Some(addr);
            }
        }
        if saved_dial.is_none() && found_dial.is_none() {
            return Err(LaunchDialError::Failed(last_error));
        }

        let finished = tokio::select! {
            done = poll_dial(&mut saved_dial) => {
                saved_dial = None;
                done
            }
            done = poll_dial(&mut found_dial) => {
                found_dial = None;
                done
            }
            changed = launch.discovered.changed(), if watch_open => {
                watch_open = changed.is_ok();
                continue;
            }
            _ = &mut deadline => {
                return Err(LaunchDialError::Failed(format!(
                    "no answer from {saved} within {} s",
                    LAUNCH_DIAL_TIMEOUT.as_secs()
                )));
            }
            _ = &mut *cancel_rx => return Err(LaunchDialError::Cancelled),
        };
        let (addr, result, mismatch) = finished;
        match result {
            Ok((endpoint, connection)) => {
                // Dropping the other slot abandons the losing dial.
                launch.saved_addr = addr;
                return Ok((endpoint, connection, addr));
            }
            Err(err) => {
                if let Some((expected, observed)) = mismatch {
                    return Err(LaunchDialError::Mismatch {
                        expected: fingerprint_prefix(&expected),
                        observed: fingerprint_prefix(&observed),
                    });
                }
                last_error = err.to_string();
            }
        }
    }
}

/// Waits for `Welcome`, handling an intervening `PairRequired` (spec/03
/// §3.1) by publishing `ClientSessionState::PairingRequired` and relaying
/// whatever code the operator submits via `pair_rx` as `Command::Pair`.
/// `pair_rx` is only polled once a `PairRequired` has actually been seen,
/// so a stray early submit (before the server even asks) can't be
/// misread as a reply to something that hasn't happened yet. Reused
/// unchanged on a reconnect attempt: a client with an already-pinned
/// fingerprint (TOFU) goes straight to `Welcome`, spec/03 §3.1's "known
/// fingerprint ⇒ straight to Welcome (silent reconnect)."
#[allow(clippy::too_many_arguments)]
async fn establish(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
    connection: &quinn::Connection,
    pair_rx: &mut mpsc::UnboundedReceiver<String>,
    cancel_rx: &mut oneshot::Receiver<()>,
    state: &Arc<Mutex<ClientSessionState>>,
    launch: bool,
) -> AttemptOutcome {
    let mut pairing = false;
    // Set the moment `Welcome` lands; `establish` keeps looping (instead of
    // returning immediately) until `Event::ReplayConfig` also arrives —
    // `AttemptOutcome::Connected`'s own doc comment explains why this
    // ordering matters to `run_once`.
    let mut welcome: Option<(u32, u64, bool, mictrace_proto::StateSnapshot)> = None;
    loop {
        tokio::select! {
            frame = read_event(recv, decoder) => {
                match frame {
                    Ok(Some(Event::Welcome {
                        snapshot,
                        sample_rate,
                        clock,
                        audio_running,
                    })) => {
                        welcome = Some((sample_rate, clock, audio_running, snapshot));
                    }
                    Ok(Some(Event::ReplayConfig { window_secs })) => {
                        let Some((sample_rate, clock, audio_running, snapshot)) = welcome else {
                            // Out-of-order relative to the server's own
                            // send order (`net::connection`'s doc comment:
                            // always Welcome, then ReplayConfig) -- forward-
                            // compat, same "log and keep waiting" treatment
                            // as any other unexpected pre-Welcome event.
                            tracing::debug!("ReplayConfig before Welcome; ignoring");
                            continue;
                        };
                        return AttemptOutcome::Connected {
                            sample_rate,
                            clock,
                            audio_running,
                            snapshot,
                            first_pairing: pairing,
                            replay_window_secs: window_secs,
                        };
                    }
                    // Launch reconnect never shows a pairing prompt (spec/03
                    // §3.7): the server no longer knows this client.
                    Ok(Some(Event::PairRequired)) if launch => {
                        close_and_wait(connection, 0, b"launch reconnect: not paired").await;
                        return AttemptOutcome::Terminal {
                            reason: LAUNCH_PAIR_REQUIRED_MESSAGE.to_string(),
                        };
                    }
                    Ok(Some(Event::PairRequired)) => {
                        pairing = true;
                        set_state(state, ClientSessionState::PairingRequired);
                    }
                    Ok(Some(other)) => {
                        // Forward-compat: an event we don't expect before
                        // Welcome/ReplayConfig. Log and keep waiting rather
                        // than treating it as fatal.
                        tracing::debug!(event = ?other, "unexpected event before Welcome/ReplayConfig; ignoring");
                    }
                    Ok(None) => {
                        return AttemptOutcome::Retryable {
                            reason: "server closed the control stream before completing the handshake".to_string(),
                        };
                    }
                    // spec/03 §3.3 "v4 client, v3 server": the older server's
                    // `Welcome` lacks the trailing `audio_running` byte, so it
                    // fails to decode. Not a transient fault -- retrying
                    // reconnects to the same server and fails identically.
                    Err(ControlStreamError::Decode(err)) if welcome.is_none() => {
                        tracing::warn!(error = %err, "server frame failed to decode before Welcome");
                        return AttemptOutcome::Terminal {
                            reason: format!(
                                "the server is running an older, incompatible version of mictrace \
                                 (its handshake could not be decoded: {err}); update the server"
                            ),
                        };
                    }
                    Err(err) => return outcome_for_read_error(connection, err),
                }
            }
            reason = connection.closed() => return outcome_from_close(reason),
            code = pair_rx.recv(), if pairing => {
                match code {
                    Some(code) => {
                        if let Err(err) = send_command(send, &Command::Pair { code }).await {
                            return AttemptOutcome::Retryable { reason: format!("failed to send pairing code: {err}") };
                        }
                    }
                    None => return AttemptOutcome::OperatorDisconnect,
                }
            }
            _ = &mut *cancel_rx => {
                close_and_wait(connection, 0, b"client disconnect").await;
                return AttemptOutcome::OperatorDisconnect;
            }
        }
    }
}

/// Every session-scoped store one connection's epoch reset touches, plus
/// the handles the datagram pipeline needs (TODO M4.18). Borrowed from
/// `supervise`'s owned handles for one `run_once`; shared by the first
/// `Welcome` (`run_once`) and any re-sent one (`connected_loop`) so the two
/// paths cannot drift apart.
#[derive(Clone, Copy)]
struct SessionHandles<'a> {
    mirror: &'a Arc<Mutex<Option<ClientMirror>>>,
    audio_out: &'a AudioOut,
    audio_stats: &'a AudioStats,
    network_meters: &'a NetworkMeters,
    network_timeline: &'a NetworkTimeline,
    network_waveforms: &'a NetworkWaveforms,
    network_telemetry: &'a NetworkTelemetry,
    network_ltc: &'a NetworkLtc,
    replay_exports: &'a ReplayExports,
    actor_photos: &'a ActorPhotos,
    clock_sync: &'a ClockSync,
    denial: &'a DenialTracker,
    replay_window: &'a ReplayWindow,
}

impl SessionHandles<'_> {
    /// Epoch reset (TODO M4.8, this module's doc comment; spec/03 §3.3
    /// "Audio state rides `Welcome`"): every `Welcome` -- first connect,
    /// reconnect, or one re-sent on a live connection when audio
    /// starts/stops -- is a new epoch, so stale data from the previous one
    /// (mirror, meters, timeline, clock estimate, ...) must never linger and
    /// mix with the new one. A no-op the very first time (everything is
    /// already at its default). Leaves the history rings' capacity alone:
    /// [`apply_replay_config`](Self::apply_replay_config) sets it.
    fn reset_epoch(&self, snapshot: mictrace_proto::StateSnapshot) {
        *self.mirror.lock().unwrap_or_else(|p| p.into_inner()) = Some(ClientMirror::seed(snapshot));
        self.network_meters.reset();
        self.network_timeline.reset();
        self.network_waveforms.reset();
        self.network_telemetry.reset();
        self.network_ltc.reset();
        self.replay_exports.reset();
        self.actor_photos.reset_pending();
        self.audio_stats.reset();
        self.clock_sync.reset();
        self.denial.reset();
        self.replay_window.reset();
    }

    /// spec/03 §3.2, TODO M4.14: size the history rings to the server's
    /// actual replay window. `window_secs == 0` (audio stopped, spec/03
    /// §3.3) is fine: `resize` clamps both rings to a capacity of 1.
    fn apply_replay_config(&self, window_secs: u32) {
        self.replay_window.set(window_secs);
        self.network_timeline.resize(window_secs as usize);
        self.network_waveforms
            .resize((window_secs as usize) * (WAVEFORM_COLUMNS_PER_SEC as usize));
    }

    /// Starts the datagram receive/jitter/decode task (TODO M4.6). Its
    /// jitter buffer, Opus decoder and per-kind last-seen `seq` state all
    /// live inside the task, so a fresh task is a fresh pipeline.
    ///
    /// While audio is stopped the server sends no datagrams (spec/03 §3.3),
    /// but one still in flight from the session that just ended can arrive
    /// after the stopped `Welcome`. Left unread it would sit in the
    /// connection's datagram buffer and be the first thing the *next*
    /// session's pipeline reads, landing an old-epoch column index in the
    /// fresh rings. So a stopped epoch runs a task that reads and discards.
    fn spawn_audio(
        &self,
        connection: &quinn::Connection,
        audio_running: bool,
    ) -> tokio::task::JoinHandle<()> {
        if !audio_running {
            let connection = connection.clone();
            return tokio::spawn(async move { while connection.read_datagram().await.is_ok() {} });
        }
        tokio::spawn(client_audio::run(
            connection.clone(),
            self.audio_out.clone(),
            self.audio_stats.clone(),
            self.network_meters.clone(),
            self.network_timeline.clone(),
            self.network_waveforms.clone(),
        ))
    }
}

/// Stops the datagram task, if any, and waits until it has actually been
/// dropped, so two tasks never both `read_datagram` on one connection.
async fn stop_audio_task(task: &mut Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = task.take() {
        handle.abort();
        // Resolves (with a cancelled `JoinError`) only once the task's
        // future has been dropped.
        let _ = handle.await;
    }
}

/// Re-sends the remembered listen selection, if any (TODO M4.8's
/// restore-selection; TODO M4.18: after every `Welcome`, spec/03 §3.3). A
/// send failure just means the connection is already on its way out.
async fn resend_listen_selection(
    send: &mut quinn::SendStream,
    last_listen_selection: &Option<ListenSelection>,
) {
    if let Some(selection) = last_listen_selection.clone() {
        if let Err(err) = send_command(send, &Command::Listen(selection)).await {
            tracing::debug!(error = %err, "failed to resend the listen selection after Welcome");
        }
    }
}

/// Updates a live `Connected` state in place for a re-sent `Welcome`,
/// keeping `server_name` and never moving to another state (it is not a
/// reconnect). `link_lost` clears: the clock estimator's missed-heartbeat
/// count was reset with the epoch.
fn update_connected_audio(
    state: &Arc<Mutex<ClientSessionState>>,
    new_sample_rate: u32,
    new_clock: u64,
    new_audio_running: bool,
) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    if let ClientSessionState::Connected {
        sample_rate,
        clock,
        audio_running,
        link_lost,
        ..
    } = &mut *guard
    {
        *sample_rate = new_sample_rate;
        *clock = new_clock;
        *audio_running = new_audio_running;
        *link_lost = false;
    }
}

/// The post-`Welcome` steady-state loop for one connection attempt: sends
/// the spec/03 §3.7 heartbeat, applies `Event::Delta`s to `mirror`, feeds
/// `Event::Pong` into `clock_sync`, and drains operator-originated
/// `Command`s (`command_rx`, TODO M4.8) onto the wire — until the
/// connection ends for any reason. Two conditions inside this loop
/// proactively end the attempt themselves (closing the connection first)
/// rather than waiting for the peer or a read error: `link_lost` (3 missed
/// heartbeats) and a mirror `desynced` (a state-hash mismatch) — both are
/// spec/03 §3.7/M4.5's "the remedy is a reconnect" cases, see this module's
/// doc comment. Never returns `AttemptOutcome::Connected`.
#[allow(clippy::too_many_arguments)]
async fn connected_loop(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
    connection: &quinn::Connection,
    state: &Arc<Mutex<ClientSessionState>>,
    handles: SessionHandles<'_>,
    mut audio_task: Option<tokio::task::JoinHandle<()>>,
    mut sample_rate: u32,
    mut audio_running: bool,
    started: Instant,
    command_rx: &mut mpsc::UnboundedReceiver<Command>,
    last_listen_selection: &mut Option<ListenSelection>,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> AttemptOutcome {
    let SessionHandles {
        mirror,
        clock_sync,
        denial,
        network_telemetry,
        network_ltc,
        ..
    } = handles;
    // A `Pong` whose `Ping` was sent before the latest `Welcome` was
    // processed may carry a clock from the previous epoch, so only later
    // pings feed the clock estimate (TODO M4.18).
    let mut epoch_floor_micros: u64 = 0;
    // One interval, reused for both purposes (`HEARTBEAT_INTERVAL`'s own
    // doc comment). Only one Ping is ever in flight at a time: if the timer
    // fires again before the last one's Pong arrived, that's a miss
    // (`pending_ping` still `Some`).
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_ping: Option<u64> = None;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if pending_ping.take().is_some() {
                    // The previous heartbeat's Ping never got a Pong back
                    // before this one fired -- spec/03 §3.7's missed-
                    // heartbeat counting.
                    clock_sync.record_missed_pong();
                    let link_lost = clock_sync.link_lost();
                    set_link_lost(state, link_lost);
                    if link_lost {
                        close_and_wait(connection, 0, b"link lost; reconnecting").await;
                        return AttemptOutcome::Retryable {
                            reason: "link lost (3 missed heartbeats)".to_string(),
                        };
                    }
                }
                let t = local_micros(started);
                pending_ping = Some(t);
                if let Err(err) = send_command(send, &Command::Ping { t }).await {
                    tracing::debug!(error = %err, "heartbeat ping send failed");
                }
            }
            command = command_rx.recv() => {
                // `command_rx.recv()` resolving `None` means `command_tx`'s
                // sending half is gone -- it lives on the same
                // `ClientSession` as `cancel_tx`, so both being gone at
                // once is already handled by the `cancel_rx` arm below;
                // `if let` (rather than a `None` arm) leaves that case a
                // harmless no-op for this branch, defense in depth rather
                // than an `unreachable!()`.
                if let Some(command) = command {
                    // Restore-selection bookkeeping (this module's doc
                    // comment): remembered regardless of whether the send
                    // below actually succeeds -- a transient send failure
                    // right as the connection is dying is exactly when the
                    // *next* attempt still needs to know what the operator
                    // last asked to hear.
                    if let Command::Listen(selection) = &command {
                        *last_listen_selection = Some(selection.clone());
                    }
                    if let Err(err) = send_command(send, &command).await {
                        tracing::debug!(error = %err, "operator command send failed");
                    }
                }
            }
            frame = read_event(recv, decoder) => {
                match frame {
                    Ok(Some(Event::Delta(delta))) => {
                        match delta.decode() {
                            Ok(payload) => {
                                let desynced = {
                                    let mut guard = mirror.lock().unwrap_or_else(|p| p.into_inner());
                                    if let Some(mirror) = guard.as_mut() {
                                        mirror.apply_delta(payload);
                                    }
                                    guard.as_ref().is_some_and(|m| m.desynced)
                                };
                                if desynced {
                                    close_and_wait(connection, 0, b"state desynced; reconnecting").await;
                                    return AttemptOutcome::Retryable {
                                        reason: "state desynced from the server; reconnecting for a fresh snapshot".to_string(),
                                    };
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "malformed StateDelta payload; ignoring");
                            }
                        }
                    }
                    Ok(Some(Event::Pong { t, server_clock })) => {
                        let now = local_micros(started);
                        if pending_ping == Some(t) {
                            pending_ping = None;
                        }
                        // Heartbeat bookkeeping and the clock sample are
                        // separate: while audio is stopped `server_clock`
                        // is 0 (spec/03 §3.3) and must not reach the
                        // estimator, but the Pong still proves the link
                        // is alive.
                        if audio_running && sample_rate > 0 && t >= epoch_floor_micros {
                            clock_sync.record_pong(t, now, server_clock, sample_rate);
                        } else {
                            clock_sync.record_heartbeat_ack();
                        }
                        set_link_lost(state, clock_sync.link_lost());
                    }
                    Ok(Some(Event::Denied { permission, detail })) => {
                        tracing::info!(?permission, %detail, "server denied our last command");
                        denial.record(permission, detail);
                    }
                    Ok(Some(Event::Welcome { snapshot, sample_rate: new_sample_rate, clock, audio_running: new_audio_running })) => {
                        // The server re-sends `Welcome` on this live
                        // connection whenever its audio starts or stops
                        // (spec/03 §3.3, TODO M4.18). A new epoch exactly
                        // like a reconnect's, but the connection, the
                        // `Connected` state and the control stream carry on.
                        tracing::debug!(sample_rate = new_sample_rate, audio_running = new_audio_running, "mid-connection Welcome; new epoch");
                        handles.reset_epoch(snapshot);
                        epoch_floor_micros = local_micros(started);
                        sample_rate = new_sample_rate;
                        audio_running = new_audio_running;
                        update_connected_audio(state, new_sample_rate, clock, new_audio_running);
                        // The old task must be gone before a new one reads
                        // datagrams from the same connection. A fresh task
                        // means a fresh jitter buffer, decoder and `seq`
                        // trackers; a stopped epoch gets the discarding
                        // task instead (`spawn_audio`'s doc comment).
                        stop_audio_task(&mut audio_task).await;
                        audio_task = Some(handles.spawn_audio(connection, audio_running));
                        resend_listen_selection(send, last_listen_selection).await;
                    }
                    Ok(Some(Event::ReplayConfig { window_secs })) => {
                        // Follows every mid-connection `Welcome` (spec/03
                        // §3.3); the first one is consumed by `establish`.
                        // Resizing clears the history rings, which the
                        // epoch reset just emptied anyway.
                        handles.apply_replay_config(window_secs);
                    }
                    Ok(Some(Event::Telemetry(updates))) => {
                        // Latest-wins, over the reliable control stream
                        // (spec/04 §4.5, TODO M5.4) — see `NetworkTelemetry`'s
                        // own doc comment for why this lands here rather
                        // than in `client_audio`'s datagram loop.
                        network_telemetry.publish(updates);
                    }
                    Ok(Some(Event::Ltc(frame))) => {
                        // Latest-wins timecode (spec/02 §2.6) — same
                        // control-stream residency rationale as Telemetry
                        // above; the server already dedupes per video
                        // frame (`broadcast::run`'s `last_ltc_sent`).
                        network_ltc.publish(frame);
                    }
                    Ok(Some(event)) => {
                        tracing::debug!(?event, "received event (consumption not yet wired, TODO M4.8)");
                    }
                    Ok(None) => {
                        return AttemptOutcome::Retryable {
                            reason: "server closed the control stream".to_string(),
                        };
                    }
                    Err(err) => return outcome_for_read_error(connection, err),
                }
            }
            reason = connection.closed() => return outcome_from_close(reason),
            _ = &mut *cancel_rx => {
                close_and_wait(connection, 0, b"client disconnect").await;
                return AttemptOutcome::OperatorDisconnect;
            }
        }
    }
}

/// One full connection attempt: dial, `Hello`, `establish` (handshake +
/// pairing dance), and — if it reaches `Welcome` — the epoch reset, the
/// listen-selection restore, spawning the audio/meters/timeline pipeline,
/// and `connected_loop`'s steady state. Returns `(reached_connected,
/// outcome)`; `reached_connected` is what [`supervise`] uses to decide
/// whether a `Retryable` outcome should actually retry (this module's doc
/// comment: a first-ever attempt that never reaches `Connected` doesn't
/// auto-retry, a reconnect attempt does).
#[allow(clippy::too_many_arguments)]
async fn run_once(
    addr: SocketAddr,
    identity: &ClientIdentity,
    verifier: Arc<TofuVerifier>,
    tofu_store: &Option<TofuStore>,
    target_label: &Option<String>,
    display_name: &str,
    proto_ver: u16,
    state: &Arc<Mutex<ClientSessionState>>,
    mirror: &Arc<Mutex<Option<ClientMirror>>>,
    audio_out: &AudioOut,
    audio_stats: &AudioStats,
    network_meters: &NetworkMeters,
    network_timeline: &NetworkTimeline,
    network_waveforms: &NetworkWaveforms,
    network_telemetry: &NetworkTelemetry,
    network_ltc: &NetworkLtc,
    replay_exports: &ReplayExports,
    actor_photos: &ActorPhotos,
    clock_sync: &ClockSync,
    denial: &DenialTracker,
    replay_window: &ReplayWindow,
    pair_rx: &mut mpsc::UnboundedReceiver<String>,
    command_rx: &mut mpsc::UnboundedReceiver<Command>,
    last_listen_selection: &mut Option<ListenSelection>,
    cancel_rx: &mut oneshot::Receiver<()>,
    launch: &mut Option<LaunchSpec>,
) -> (bool, AttemptOutcome) {
    // One fixed monotonic reference point for this one attempt
    // (`local_micros`'s own doc comment) -- both the heartbeat send times
    // and the Pong-arrival times below are measured from this.
    let started = Instant::now();
    let (endpoint, connection, addr, connected_fingerprint) = if let Some(launch) = launch.as_mut()
    {
        match dial_launch(launch, identity, cancel_rx).await {
            Ok((endpoint, connection, addr)) => (
                endpoint,
                connection,
                addr,
                Some(launch.fingerprint_hex.clone()),
            ),
            Err(LaunchDialError::Mismatch { expected, observed }) => {
                return (
                    false,
                    AttemptOutcome::IdentityMismatch { expected, observed },
                )
            }
            Err(LaunchDialError::Failed(reason)) => {
                return (false, AttemptOutcome::Retryable { reason })
            }
            Err(LaunchDialError::Cancelled) => return (false, AttemptOutcome::OperatorDisconnect),
        }
    } else {
        match client::connect_with_verifier(addr, identity, verifier.clone()).await {
            Ok((endpoint, connection)) => (endpoint, connection, addr, None),
            Err(err) => {
                return (
                    false,
                    AttemptOutcome::Retryable {
                        reason: err.to_string(),
                    },
                )
            }
        }
    };
    let launch_mode = launch.is_some();

    let (mut send, mut recv) = match connection.open_bi().await {
        Ok(pair) => pair,
        Err(err) => {
            endpoint.close(0u32.into(), b"control stream open failed");
            return (
                false,
                AttemptOutcome::Retryable {
                    reason: format!("failed to open control stream: {err}"),
                },
            );
        }
    };
    let mut decoder = FrameDecoder::new();

    if let Err(err) = send_command(
        &mut send,
        &Command::Hello {
            proto_ver,
            name: display_name.to_string(),
            kind: ClientKind::Desktop,
        },
    )
    .await
    {
        return (
            false,
            AttemptOutcome::Retryable {
                reason: format!("failed to send Hello: {err}"),
            },
        );
    }

    let outcome = establish(
        &mut send,
        &mut recv,
        &mut decoder,
        &connection,
        pair_rx,
        cancel_rx,
        state,
        launch_mode,
    )
    .await;

    let handles = SessionHandles {
        mirror,
        audio_out,
        audio_stats,
        network_meters,
        network_timeline,
        network_waveforms,
        network_telemetry,
        network_ltc,
        replay_exports,
        actor_photos,
        clock_sync,
        denial,
        replay_window,
    };
    let (sample_rate, clock, audio_running) = match outcome {
        AttemptOutcome::Connected {
            sample_rate,
            clock,
            audio_running,
            snapshot,
            first_pairing,
            replay_window_secs,
        } => {
            if first_pairing {
                if let (Some(store), Some(fingerprint)) =
                    (tofu_store, verifier.observed_fingerprint_hex())
                {
                    let label = target_label.clone().unwrap_or_else(|| addr.to_string());
                    store.remember(fingerprint, label);
                }
            }
            handles.reset_epoch(snapshot);
            // Sized here, before `client_audio::run_uni` is ever spawned
            // below, so a `HistoryBackfill` that finishes decoding fast can
            // never race this resize's own `.clear()` (TODO M4.15's own
            // regression: `establish` waits for `Event::ReplayConfig` right
            // after `Welcome` for exactly this ordering guarantee).
            handles.apply_replay_config(replay_window_secs);
            // Mirrors this attempt's `started` reference (this module's
            // "started" doc comments) so `ClockSync::server_clock_now_live`
            // stays usable from outside this module for the (this
            // module's own) heartbeat exchanges' duration.
            clock_sync.set_started(started);
            (sample_rate, clock, audio_running)
        }
        other => return (false, other),
    };

    set_state(
        state,
        ClientSessionState::Connected {
            server_name: target_label.clone(),
            sample_rate,
            clock,
            audio_running,
            link_lost: false,
        },
    );

    // Arm launch reconnect for this server (TODO M4.22): every time a
    // connection reaches `Connected`, a reconnect and an mDNS-found address
    // included. A launch session knows the identity it pinned; any other
    // session uses what the handshake observed.
    if let (Some(store), Some(fingerprint)) = (
        tofu_store,
        connected_fingerprint.or_else(|| verifier.observed_fingerprint_hex()),
    ) {
        store.set_last_server(&fingerprint, addr, target_label.as_deref());
    }

    // Restore the last operator-chosen listen selection across a reconnect
    // gap (TODO M4.8's "restores selection < 3 s" acceptance, spec/07 §M4)
    // -- sent immediately after Welcome, before anything else, so the
    // server's per-client audio tap picks it back up as soon as possible.
    // `None` on the very first connect (nothing to restore yet).
    resend_listen_selection(&mut send, last_listen_selection).await;

    // Audio receive/jitter/decode pipeline (spec/03 §3.4, TODO M4.6): its
    // own task, on this same connection, from `Connected` onward -- it
    // reads QUIC *datagrams* (a separate channel from the *bidi stream*
    // `connected_loop` reads `Event`s off), so it can't share that loop's
    // `tokio::select!` without starving one side or the other. Ends on its
    // own once `connection.closed()` resolves. A fresh task every attempt
    // (reconnect included) and every epoch (`connected_loop`'s mid-
    // connection `Welcome` arm) -- its own `net::jitter::JitterBuffer` is
    // therefore fresh too. While audio is stopped it only discards
    // (`spawn_audio`'s doc comment).
    let audio_task = Some(handles.spawn_audio(&connection, audio_running));

    // One `accept_uni` loop per connection (spec/03 §3.2 "Replay bulk
    // transfer + history backfill", TODO M4.15), alongside the datagram
    // loop above rather than folded into it (`client_audio::run_uni`'s own
    // doc comment). Same fresh-task-per-attempt lifecycle as the datagram
    // pipeline just above -- ends on its own once `connection.closed()`
    // resolves (`accept_uni` errors).
    tokio::spawn(client_audio::run_uni(
        connection.clone(),
        network_waveforms.clone(),
        network_timeline.clone(),
        replay_exports.clone(),
        actor_photos.clone(),
    ));

    let outcome = connected_loop(
        &mut send,
        &mut recv,
        &mut decoder,
        &connection,
        state,
        handles,
        audio_task,
        sample_rate,
        audio_running,
        started,
        command_rx,
        last_listen_selection,
        cancel_rx,
    )
    .await;
    (true, outcome)
}

/// Drives repeated [`run_once`] attempts for the lifetime of one
/// `ClientSession` (TODO M4.8, spec/03 §3.7, spec/07 §M4's "client
/// reconnect restores selection in < 3 s" acceptance).
///
/// Decision tree, evaluated after every attempt ends:
/// - `AttemptOutcome::OperatorDisconnect` — the operator hit Disconnect (or
///   dropped the `ClientSession`): stop immediately, `ClientSessionState::
///   Closed`. Never retried, regardless of how many times this session had
///   reconnected before.
/// - `AttemptOutcome::Terminal` — a refusal a retry can't fix (version too
///   old / pairing failed / revoked / protocol violation, `describe_close_
///   code`/`is_terminal_close_code`): stop immediately,
///   `ClientSessionState::Failed`. Also never retried.
/// - `AttemptOutcome::IdentityMismatch` (launch reconnect only): stop,
///   `ClientSessionState::IdentityMismatch`.
/// - `AttemptOutcome::Retryable` **and this session has never reached
///   `Connected`** (and is not a launch reconnect, which retries from the
///   start, TODO M4.22): the very first connect attempt failed (bad host,
///   unreachable server, a version-refusal-shaped-but-not-quite case, …) —
///   surfaced as `Failed` and stops, matching this module's pre-M4.8
///   connect-failure behavior (and its own tests): a technician typing the
///   wrong address should see that immediately, not have the app silently
///   retry forever against a server that was never there.
/// - `AttemptOutcome::Retryable` **and this session has reached `Connected`
///   at least once** — link lost, a desync-triggered drop, a raw
///   connection error, or the server closing for any reason including a
///   restart's `SERVER_SHUTDOWN` (close code 0): move to
///   `ClientSessionState::Reconnecting`, wait [`reconnect_backoff`] (or
///   stop immediately if the operator cancels during the wait), and try
///   [`run_once`] again — reusing the same identity/TOFU-pinned verifier
///   (spec/03 §3.1: the fingerprint is already known by then, so every
///   reconnect attempt is a silent one, no re-pairing needed) — until
///   reconnected or the operator cancels.
#[allow(clippy::too_many_arguments)]
async fn supervise(
    addr: SocketAddr,
    identity: ClientIdentity,
    verifier: Arc<TofuVerifier>,
    tofu_store: Option<TofuStore>,
    display_name: String,
    target_label: Option<String>,
    proto_ver: u16,
    state: Arc<Mutex<ClientSessionState>>,
    mirror: Arc<Mutex<Option<ClientMirror>>>,
    audio_out: AudioOut,
    audio_stats: AudioStats,
    network_meters: NetworkMeters,
    network_timeline: NetworkTimeline,
    network_waveforms: NetworkWaveforms,
    network_telemetry: NetworkTelemetry,
    network_ltc: NetworkLtc,
    replay_exports: ReplayExports,
    actor_photos: ActorPhotos,
    clock_sync: ClockSync,
    denial: DenialTracker,
    replay_window: ReplayWindow,
    mut pair_rx: mpsc::UnboundedReceiver<String>,
    mut command_rx: mpsc::UnboundedReceiver<Command>,
    mut cancel_rx: oneshot::Receiver<()>,
    mut launch: Option<LaunchSpec>,
) {
    // A launch reconnect retries from its very first attempt (TODO M4.22);
    // every other session only once it has reached `Connected`.
    let retry_from_start = launch.is_some();
    let mut ever_connected = false;
    let mut last_listen_selection: Option<ListenSelection> = None;
    let mut reconnect_attempt: u32 = 0;

    loop {
        let (reached_connected, outcome) = run_once(
            addr,
            &identity,
            verifier.clone(),
            &tofu_store,
            &target_label,
            &display_name,
            proto_ver,
            &state,
            &mirror,
            &audio_out,
            &audio_stats,
            &network_meters,
            &network_timeline,
            &network_waveforms,
            &network_telemetry,
            &network_ltc,
            &replay_exports,
            &actor_photos,
            &clock_sync,
            &denial,
            &replay_window,
            &mut pair_rx,
            &mut command_rx,
            &mut last_listen_selection,
            &mut cancel_rx,
            &mut launch,
        )
        .await;
        if reached_connected {
            ever_connected = true;
        }

        // The connection just dropped — every arm below reflects that,
        // whether it's the operator disconnecting, a terminal refusal, or a
        // retryable failure about to enter `Reconnecting`. Without this,
        // `NetworkTelemetry` only ever reset on the *next* `Welcome`
        // (`connected_loop`'s existing per-Welcome reset, this struct's own
        // `reset` doc comment) — so during the gap in between (the
        // reconnect backoff, or simply sitting in `Failed`/`Closed` until
        // the operator acts), `mictrace-desktop`'s cards/Timeline RF lane
        // kept rendering whatever `TelemetryUpdate`s the last poll tick
        // published before the drop, with nothing to mark them stale. A
        // fresh `Welcome` (if a reconnect succeeds) reseeds this from
        // scratch regardless, so resetting here can only ever matter for
        // this gap.
        network_telemetry.reset();
        // Same stale-gap reasoning, worse failure mode: a frozen timecode
        // still reads as a live clock.
        network_ltc.reset();

        match outcome {
            AttemptOutcome::Connected { .. } => {
                unreachable!("run_once never returns AttemptOutcome::Connected")
            }
            AttemptOutcome::OperatorDisconnect => {
                set_state(&state, ClientSessionState::Closed);
                return;
            }
            AttemptOutcome::Terminal { reason } => {
                set_state(&state, ClientSessionState::Failed { reason });
                return;
            }
            AttemptOutcome::IdentityMismatch { expected, observed } => {
                set_state(
                    &state,
                    ClientSessionState::IdentityMismatch { expected, observed },
                );
                return;
            }
            AttemptOutcome::Retryable { reason } => {
                if !ever_connected && !retry_from_start {
                    set_state(&state, ClientSessionState::Failed { reason });
                    return;
                }
                reconnect_attempt += 1;
                set_state(
                    &state,
                    ClientSessionState::Reconnecting {
                        attempt: reconnect_attempt,
                        last_error: reason,
                    },
                );
                tokio::select! {
                    _ = tokio::time::sleep(reconnect_backoff(reconnect_attempt)) => {}
                    _ = &mut cancel_rx => {
                        set_state(&state, ClientSessionState::Closed);
                        return;
                    }
                }
            }
        }
    }
}

/// Updates `link_lost` on a live `Connected` state in place, leaving every
/// other field untouched — a no-op if the connection has since moved past
/// `Connected` (e.g. a race between a heartbeat result and the connection
/// closing), matching this module's existing "state races are harmless"
/// convention (`ClientSession::submit_pairing_code`'s doc comment).
fn set_link_lost(state: &Arc<Mutex<ClientSessionState>>, link_lost: bool) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    if let ClientSessionState::Connected {
        link_lost: current, ..
    } = &mut *guard
    {
        *current = link_lost;
    }
}

/// Internal-only, never surfaced past `run_once`/`establish`/
/// `connected_loop` as anything but a `String` reason folded into an
/// [`AttemptOutcome`] — same "never escapes this module as a real error
/// type" shape as `net::connection`'s `ConnectionTaskError`.
#[derive(Debug, Error)]
enum ControlStreamError {
    #[error("control-stream write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("control-stream read error: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("control-stream frame error: {0}")]
    Frame(#[from] mictrace_proto::ProtoError),
    /// A complete, well-framed `Event` whose payload failed to decode
    /// (kept apart from `Frame` so `establish` can recognise an older
    /// server's `Welcome`).
    #[error("control-stream event decode error: {0}")]
    Decode(mictrace_proto::ProtoError),
}

async fn send_command(
    send: &mut quinn::SendStream,
    command: &Command,
) -> Result<(), ControlStreamError> {
    let payload = command.encode().map_err(ControlStreamError::Frame)?;
    let framed = encode_frame(&payload).map_err(ControlStreamError::Frame)?;
    send.write_all(&framed).await?;
    Ok(())
}

/// Pulls bytes off `recv` until the `FrameDecoder` yields a complete
/// `Event`, `Ok(None)` at a clean stream end, or an error — the client-side
/// mirror of `net::connection::read_frame`.
async fn read_event(
    recv: &mut quinn::RecvStream,
    decoder: &mut FrameDecoder,
) -> Result<Option<Event>, ControlStreamError> {
    loop {
        if let Some(frame) = decoder.next_frame().map_err(ControlStreamError::Frame)? {
            return Ok(Some(
                Event::decode(&frame).map_err(ControlStreamError::Decode)?,
            ));
        }
        let mut buf = [0u8; READ_BUF_SIZE];
        match recv.read(&mut buf).await? {
            Some(n) => decoder.push(&buf[..n]),
            None => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// spec/04 §4.5/§4.6, TODO M5.4: `DeltaPayload::TelemetryConfigChanged`
    /// must actually be applied to the mirror's snapshot, not silently
    /// dropped like an unrecognized delta kind — `apply_delta`'s own doc
    /// comment on this arm explains why that matters (state-hash coverage).
    #[test]
    fn apply_delta_telemetry_config_changed_replaces_both_lists() {
        use mictrace_proto::{ReceiverBindingEntry, TelemetrySourceEntry, TelemetrySourceKind};

        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::default());
        assert!(mirror.snapshot.telemetry_sources.is_empty());
        assert!(mirror.snapshot.bindings.is_empty());

        let sources = vec![TelemetrySourceEntry::new(
            "mock:demo".into(),
            "Demo receiver".into(),
            TelemetrySourceKind::MockDemo { channels: 4 },
        )];
        let bindings = vec![ReceiverBindingEntry {
            channel: 1,
            source_id: "mock:demo".into(),
            rx_channel: 0,
        }];
        mirror.apply_delta(DeltaPayload::TelemetryConfigChanged {
            sources: sources.clone(),
            bindings: bindings.clone(),
        });
        assert_eq!(mirror.snapshot.telemetry_sources, sources);
        assert_eq!(mirror.snapshot.bindings, bindings);

        // A later replace really replaces, not merges.
        mirror.apply_delta(DeltaPayload::TelemetryConfigChanged {
            sources: Vec::new(),
            bindings: Vec::new(),
        });
        assert!(mirror.snapshot.telemetry_sources.is_empty());
        assert!(mirror.snapshot.bindings.is_empty());
    }

    /// The mirror's own computed hash (what `DeltaPayload::StateHash`
    /// compares against) must actually change when a
    /// `TelemetryConfigChanged` delta lands — otherwise a real desync
    /// (server and mirror disagreeing about telemetry config) would never
    /// be caught, defeating the point of `state_hash` covering these
    /// fields at all (`mictrace_core::wire::build_state_snapshot`'s own doc
    /// comment).
    #[test]
    fn apply_delta_telemetry_config_changed_is_reflected_in_the_mirrors_state_hash() {
        use mictrace_proto::{ReceiverBindingEntry, TelemetrySourceEntry, TelemetrySourceKind};

        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::default());
        let before = mictrace_core::wire::state_hash(&mirror.snapshot);
        mirror.apply_delta(DeltaPayload::TelemetryConfigChanged {
            sources: vec![TelemetrySourceEntry::new(
                "mock:demo".into(),
                "Demo receiver".into(),
                TelemetrySourceKind::MockDemo { channels: 4 },
            )],
            bindings: vec![ReceiverBindingEntry {
                channel: 1,
                source_id: "mock:demo".into(),
                rx_channel: 0,
            }],
        });
        let after = mictrace_core::wire::state_hash(&mirror.snapshot);
        assert_ne!(before, after);
    }

    /// spec/04 §4.2's "Start mic check" reset (TODO M5.10): the mirror's
    /// `DeltaPayload::MicCheckReset` arm must apply the same bulk mutation
    /// the server did — all-scope resets everything, group-scope resets
    /// only that group's members — and the resulting mirror hash must match
    /// a server-side snapshot of the identically-reset state (the
    /// `StateHash` agreement the whole arm exists for).
    #[test]
    fn apply_delta_mic_check_reset_applies_both_scopes_to_the_mirror() {
        use mictrace_proto::{ChannelSnapshot, CheckState, GroupColor, GroupEntry};

        let checked = |by: &str| CheckState::Checked {
            by: by.into(),
            at: 1,
        };
        let seed = mictrace_proto::StateSnapshot::new(
            vec![
                ChannelSnapshot::new(0, "A".into(), checked("x")),
                ChannelSnapshot::new(1, "B".into(), CheckState::Attention),
                ChannelSnapshot::new(2, "C".into(), checked("y")),
            ],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![GroupEntry::new(
                0,
                "Stage L".into(),
                GroupColor::new(1, 2, 3, 255),
                vec![1, 2],
            )],
        );

        // Group scope: members 1/2 reset, non-member 0 untouched.
        let mut mirror = ClientMirror::seed(seed.clone());
        mirror.apply_delta(DeltaPayload::MicCheckReset(
            mictrace_proto::MicCheckResetScope::Group(0),
        ));
        assert_eq!(mirror.snapshot.channels[0].mic_check, checked("x"));
        assert_eq!(mirror.snapshot.channels[1].mic_check, CheckState::Unchecked);
        assert_eq!(mirror.snapshot.channels[2].mic_check, CheckState::Unchecked);

        // All scope: everything resets.
        let mut mirror = ClientMirror::seed(seed);
        mirror.apply_delta(DeltaPayload::MicCheckReset(
            mictrace_proto::MicCheckResetScope::All,
        ));
        assert!(mirror
            .snapshot
            .channels
            .iter()
            .all(|c| c.mic_check == CheckState::Unchecked));
    }

    /// A `ChannelUpdated` delta carrying a mic-check change (the tap path,
    /// TODO M5.10) must move the mirror's computed hash — mic-check state
    /// is inside `state_hash`'s coverage, so a dropped/ignored change here
    /// would false-desync (or worse, silently diverge without detection).
    #[test]
    fn apply_delta_channel_updated_mic_check_is_reflected_in_the_mirrors_state_hash() {
        use mictrace_proto::{ChannelSnapshot, CheckState};

        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![ChannelSnapshot::new(0, "A".into(), CheckState::Unchecked)],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        let before = mictrace_core::wire::state_hash(&mirror.snapshot);
        mirror.apply_delta(DeltaPayload::ChannelUpdated(ChannelSnapshot::new(
            0,
            "A".into(),
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000,
            },
        )));
        let after = mictrace_core::wire::state_hash(&mirror.snapshot);
        assert_ne!(before, after);
        assert_eq!(
            mirror.snapshot.channels[0].mic_check,
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000
            }
        );
    }

    fn sample_notebook_entry(id: u64, text: &str) -> mictrace_proto::NotebookEntry {
        mictrace_proto::NotebookEntry::new(
            id,
            480_000,
            "Cole".into(),
            text.into(),
            vec!["rf".into()],
            false,
            mictrace_proto::NoteTarget::Channel(4),
            Some(7),
        )
    }

    /// spec/04 §4.1, spec/05 §5.7, TODO M5.11: a `NotebookEntryAdded` delta
    /// must append to the mirror's `notebook_entries`, canonically sorted by
    /// id (same "`state_hash` is computed over the canonical encoding"
    /// requirement every other list-carrying arm here documents).
    #[test]
    fn apply_delta_notebook_entry_added_appends_in_canonical_order() {
        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        mirror.apply_delta(DeltaPayload::NotebookEntryAdded(sample_notebook_entry(
            5, "second",
        )));
        mirror.apply_delta(DeltaPayload::NotebookEntryAdded(sample_notebook_entry(
            1, "first",
        )));
        let ids: Vec<u64> = mirror
            .snapshot
            .notebook_entries
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec![1, 5], "must stay canonically sorted by id");
    }

    /// A duplicate `NotebookEntryAdded` (e.g. a redelivered broadcast) must
    /// not double-insert — same "entries are never edited/removed once
    /// created, so a repeat is always the exact same entry" reasoning
    /// `DeltaPayload::MarkedEventAdded`'s own dedup-by-id handling follows.
    #[test]
    fn apply_delta_notebook_entry_added_is_idempotent_on_a_duplicate_id() {
        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        mirror.apply_delta(DeltaPayload::NotebookEntryAdded(sample_notebook_entry(
            1, "first",
        )));
        mirror.apply_delta(DeltaPayload::NotebookEntryAdded(sample_notebook_entry(
            1, "first",
        )));
        assert_eq!(mirror.snapshot.notebook_entries.len(), 1);
    }

    /// A `NotebookEntryAdded` delta must move the mirror's computed hash —
    /// `notebook_entries` is inside `state_hash`'s coverage (`mictrace_core
    /// ::wire::build_state_snapshot`'s own doc comment), so a dropped/
    /// ignored entry here would silently desync every connected mirror the
    /// moment anyone added a note, same class of bug
    /// `apply_delta_channel_updated_mic_check_is_reflected_in_the_mirrors_
    /// state_hash` guards against for mic-check.
    #[test]
    fn apply_delta_notebook_entry_added_is_reflected_in_the_mirrors_state_hash() {
        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        let before = mictrace_core::wire::state_hash(&mirror.snapshot);
        mirror.apply_delta(DeltaPayload::NotebookEntryAdded(sample_notebook_entry(
            1,
            "buzzing on cue 12",
        )));
        let after = mictrace_core::wire::state_hash(&mirror.snapshot);
        assert_ne!(before, after);
    }

    /// spec/03 §3.8, TODO M5.15: `FocusChannel`/`CueFired` must land in the
    /// mirror's new non-state fields, never in `snapshot` — a client-mode
    /// desktop reads these to drive the focus pin/live-cue readout, but
    /// they must never move `state_hash` (this file's own `apply_delta` doc
    /// comment on the arm).
    #[test]
    fn apply_delta_focus_channel_sets_last_focus_without_touching_snapshot_or_hash() {
        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        let before_hash = mictrace_core::wire::state_hash(&mirror.snapshot);
        mirror.apply_delta(DeltaPayload::FocusChannel {
            channel: 4,
            source: "console".into(),
        });
        let (channel, source, _at) = mirror.last_focus.clone().expect("last_focus set");
        assert_eq!(channel, 4);
        assert_eq!(source, "console");
        assert_eq!(
            mictrace_core::wire::state_hash(&mirror.snapshot),
            before_hash,
            "FocusChannel must never affect state_hash"
        );
    }

    #[test]
    fn apply_delta_cue_fired_sets_last_cue_without_touching_snapshot_or_hash() {
        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        let before_hash = mictrace_core::wire::state_hash(&mirror.snapshot);
        mirror.apply_delta(DeltaPayload::CueFired {
            name: "12".into(),
            source: "osc".into(),
        });
        let (name, source, _at) = mirror.last_cue.clone().expect("last_cue set");
        assert_eq!(name, "12");
        assert_eq!(source, "osc");
        assert_eq!(
            mictrace_core::wire::state_hash(&mirror.snapshot),
            before_hash,
            "CueFired must never affect state_hash"
        );
    }

    /// A second `FocusChannel` supersedes the first (spec/05 §5.2: "holds a
    /// pin until superseded by the next focus") — the mirror only ever
    /// tracks the single latest one.
    #[test]
    fn apply_delta_focus_channel_replaces_the_previous_one() {
        let mut mirror = ClientMirror::seed(mictrace_proto::StateSnapshot::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ));
        mirror.apply_delta(DeltaPayload::FocusChannel {
            channel: 1,
            source: "a".into(),
        });
        mirror.apply_delta(DeltaPayload::FocusChannel {
            channel: 2,
            source: "b".into(),
        });
        let (channel, source, _at) = mirror.last_focus.expect("last_focus set");
        assert_eq!(channel, 2);
        assert_eq!(source, "b");
    }

    #[test]
    fn network_telemetry_starts_empty_and_publishes_and_resets() {
        let telemetry = NetworkTelemetry::default();
        assert!(telemetry.snapshot().is_empty());

        let updates = vec![mictrace_proto::TelemetryUpdate::new(
            "mock:demo".into(),
            0,
            Some(1),
            Some(80),
            Some(-45),
            Some(-48),
            Some(5),
            true,
        )];
        telemetry.publish(updates.clone());
        assert_eq!(telemetry.snapshot(), updates);

        telemetry.reset();
        assert!(telemetry.snapshot().is_empty());
    }

    #[test]
    fn describe_close_code_covers_every_defined_code() {
        assert_eq!(
            describe_close_code(1),
            Some("the server requires a newer client version than this build")
        );
        assert!(describe_close_code(2)
            .unwrap()
            .contains("protocol violation"));
        assert!(describe_close_code(3).unwrap().contains("pairing failed"));
        assert!(describe_close_code(4).unwrap().contains("revoked"));
    }

    #[test]
    fn describe_close_code_is_none_for_shutdown_and_unknown_codes() {
        assert_eq!(describe_close_code(0), None);
        assert_eq!(describe_close_code(99), None);
    }

    #[test]
    fn is_terminal_close_code_matches_the_named_refusals_and_protocol_violation() {
        for code in [1, 2, 3, 4] {
            assert!(is_terminal_close_code(code), "code {code} must be terminal");
        }
    }

    #[test]
    fn resync_close_code_is_retryable_and_described() {
        let resync = u64::from(crate::net::connection::close_code::RESYNC);
        assert!(!is_terminal_close_code(resync));
        assert!(close_reason_message(resync).contains("resynchronize"));
    }

    #[test]
    fn is_terminal_close_code_is_false_for_shutdown_and_unknown_codes() {
        assert!(!is_terminal_close_code(0));
        assert!(!is_terminal_close_code(99));
    }

    #[test]
    fn close_reason_message_is_never_empty_and_names_shutdown_specially() {
        assert!(close_reason_message(0).contains("shut down"));
        assert_eq!(
            close_reason_message(1),
            "the server requires a newer client version than this build"
        );
        assert!(close_reason_message(77).contains("77"));
    }

    #[test]
    fn clock_sync_reset_clears_a_populated_estimator_back_to_nothing_yet() {
        let clock_sync = ClockSync::default();
        assert_eq!(clock_sync.rtt_stats(), None);
        clock_sync.record_pong(0, 20_000, 1_000_000, 48_000);
        assert!(clock_sync.rtt_stats().is_some());
        clock_sync.reset();
        assert_eq!(
            clock_sync.rtt_stats(),
            None,
            "reset must clear a populated estimator back to \"nothing yet\", matching a brand-new connection"
        );
        assert_eq!(clock_sync.server_clock_now_live(48_000), None);
    }

    #[test]
    fn clock_sync_reset_also_clears_link_lost() {
        let clock_sync = ClockSync::default();
        for _ in 0..3 {
            clock_sync.record_missed_pong();
        }
        assert!(clock_sync.link_lost());
        clock_sync.reset();
        assert!(!clock_sync.link_lost());
    }

    #[test]
    fn server_clock_now_live_is_none_before_any_pong_even_with_started_set() {
        let clock_sync = ClockSync::default();
        clock_sync.set_started(Instant::now());
        assert_eq!(clock_sync.server_clock_now_live(48_000), None);
    }

    #[test]
    fn server_clock_now_live_extrapolates_from_the_mirrored_started_reference() {
        let clock_sync = ClockSync::default();
        let started = Instant::now();
        clock_sync.set_started(started);
        // A pong exchanged 10ms after `started`, with a fresh (fast-start)
        // estimate reading exactly 480_000 samples at the midpoint (5ms in).
        clock_sync.record_pong(0, 10_000, 480_000, 48_000);

        // Called right away (a few microseconds after the anchor, in real
        // wall-clock terms) must read very close to the anchor value
        // itself -- proving `server_clock_now_live` is actually reading
        // `started` in the same reference frame `on_pong` just used, not
        // some unrelated epoch (which would produce a wildly different,
        // effectively-random value here).
        let live = clock_sync
            .server_clock_now_live(48_000)
            .expect("a pong has landed");
        assert!(
            (live as i64 - 480_000).abs() < 4_800, // within ~100ms of samples
            "expected ~480_000, got {live}"
        );
    }

    #[test]
    fn server_clock_now_live_is_reset_by_reset() {
        let clock_sync = ClockSync::default();
        clock_sync.set_started(Instant::now());
        clock_sync.record_pong(0, 10_000, 480_000, 48_000);
        assert!(clock_sync.server_clock_now_live(48_000).is_some());
        clock_sync.reset();
        assert_eq!(clock_sync.server_clock_now_live(48_000), None);
    }

    #[test]
    fn reconnect_backoff_follows_the_documented_schedule_then_caps() {
        assert_eq!(reconnect_backoff(1), Duration::from_millis(250));
        assert_eq!(reconnect_backoff(2), Duration::from_millis(500));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(50), Duration::from_secs(1));
    }

    #[test]
    fn resolve_verifier_pins_when_the_advertised_fingerprint_is_already_known() {
        let store = TofuStore::load_or_default_at(None);
        store.remember("abc123".into(), "FOH Server".into());
        let verifier = resolve_verifier(Some("abc123"), &store);
        assert!(verifier.is_pinned());
    }

    #[test]
    fn resolve_verifier_falls_back_to_first_use_for_an_unknown_advertised_fingerprint() {
        let store = TofuStore::load_or_default_at(None);
        let verifier = resolve_verifier(Some("never-seen"), &store);
        assert!(!verifier.is_pinned());
    }

    #[test]
    fn denial_state_starts_with_nothing_denied() {
        let state = DenialState::default();
        assert_eq!(state.last_message, None);
        assert_eq!(state.denial_count, 0);
        assert!(state.mark_allowed());
        assert!(state.edit_allowed());
    }

    #[test]
    fn denial_state_record_bumps_the_count_and_stores_the_message() {
        let mut state = DenialState::default();
        state.record(DeniedPermission::Mark, "no mark".to_string());
        assert_eq!(state.denial_count, 1);
        assert_eq!(state.last_message.as_deref(), Some("no mark"));
        state.record(DeniedPermission::Mark, "still no mark".to_string());
        assert_eq!(
            state.denial_count, 2,
            "the count must increase on every denial, even the same kind twice"
        );
        assert_eq!(state.last_message.as_deref(), Some("still no mark"));
    }

    #[test]
    fn denial_state_record_only_disables_the_denied_kinds_affordance() {
        let mut state = DenialState::default();
        state.record(DeniedPermission::Mark, "no mark".to_string());
        assert!(!state.mark_allowed());
        assert!(
            state.edit_allowed(),
            "an edit-affordance must stay enabled until an edit denial actually happens"
        );

        state.record(DeniedPermission::Edit, "no edit".to_string());
        assert!(!state.mark_allowed());
        assert!(!state.edit_allowed());
    }

    #[test]
    fn denial_tracker_snapshot_reflects_recorded_denials() {
        let tracker = DenialTracker::default();
        assert_eq!(tracker.snapshot(), DenialState::default());
        tracker.record(DeniedPermission::Edit, "no edit".to_string());
        let snap = tracker.snapshot();
        assert_eq!(snap.denial_count, 1);
        assert!(!snap.edit_allowed());
        assert!(snap.mark_allowed());
    }

    #[test]
    fn denial_tracker_reset_clears_back_to_a_fresh_all_allowed_state() {
        let tracker = DenialTracker::default();
        tracker.record(DeniedPermission::Mark, "no mark".to_string());
        tracker.record(DeniedPermission::Edit, "no edit".to_string());
        assert_eq!(tracker.snapshot().denial_count, 2);

        tracker.reset();
        assert_eq!(
            tracker.snapshot(),
            DenialState::default(),
            "reset must clear the count/message/both affordance flags back to a brand-new connection's state"
        );
    }

    fn connected_state(sample_rate: u32, audio_running: bool) -> ClientSessionState {
        ClientSessionState::Connected {
            server_name: Some("FOH".into()),
            sample_rate,
            clock: 5,
            audio_running,
            link_lost: true,
        }
    }

    /// A re-sent `Welcome` updates the live state in place: new audio
    /// fields, `server_name` kept, `link_lost` cleared, still `Connected`.
    #[test]
    fn update_connected_audio_rewrites_fields_in_place_keeping_server_name() {
        let state = Arc::new(Mutex::new(connected_state(48_000, true)));
        update_connected_audio(&state, 0, 0, false);
        assert_eq!(
            *state.lock().unwrap(),
            ClientSessionState::Connected {
                server_name: Some("FOH".into()),
                sample_rate: 0,
                clock: 0,
                audio_running: false,
                link_lost: false,
            }
        );
    }

    /// Never resurrects a connection that has since moved on.
    #[test]
    fn update_connected_audio_leaves_other_states_alone() {
        let state = Arc::new(Mutex::new(ClientSessionState::Closed));
        update_connected_audio(&state, 48_000, 1, true);
        assert_eq!(*state.lock().unwrap(), ClientSessionState::Closed);
    }

    /// `ReplayConfig { window_secs: 0 }` (audio stopped) must not panic or
    /// size anything absurdly, and the epoch reset must re-seed the mirror
    /// and clear the window.
    #[test]
    fn session_handles_reset_epoch_and_zero_replay_window() {
        let mirror = Arc::new(Mutex::new(None));
        let (audio_out, audio_stats, meters, timeline, waveforms, exports, photos) =
            client_audio::new_handles();
        let (telemetry, ltc, clock_sync, denial, window) = (
            NetworkTelemetry::default(),
            NetworkLtc::default(),
            ClockSync::default(),
            DenialTracker::default(),
            ReplayWindow::default(),
        );
        let handles = SessionHandles {
            mirror: &mirror,
            audio_out: &audio_out,
            audio_stats: &audio_stats,
            network_meters: &meters,
            network_timeline: &timeline,
            network_waveforms: &waveforms,
            network_telemetry: &telemetry,
            network_ltc: &ltc,
            replay_exports: &exports,
            actor_photos: &photos,
            clock_sync: &clock_sync,
            denial: &denial,
            replay_window: &window,
        };
        handles.apply_replay_config(300);
        assert_eq!(window.get(), Some(300));
        denial.record(DeniedPermission::Mark, "no".into());
        clock_sync.record_pong(0, 1_000, 500, 48_000);
        assert!(clock_sync.rtt_stats().is_some());

        handles.reset_epoch(mictrace_proto::StateSnapshot::default());
        assert_eq!(window.get(), None);
        assert_eq!(denial.snapshot(), DenialState::default());
        assert!(clock_sync.rtt_stats().is_none());
        assert!(mirror.lock().unwrap().is_some());

        handles.apply_replay_config(0);
        assert_eq!(window.get(), Some(0));
    }

    #[test]
    fn resolve_verifier_is_always_first_use_for_manual_entry() {
        let store = TofuStore::load_or_default_at(None);
        store.remember("abc123".into(), "FOH Server".into());
        // No advertised fingerprint (manual `host:port` entry, spec/03
        // §3.1) — must never consult the store, even though it happens to
        // already know a fingerprint.
        let verifier = resolve_verifier(None, &store);
        assert!(!verifier.is_pinned());
    }
}

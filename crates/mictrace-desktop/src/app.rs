use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mictrace_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKind, AlertThresholds, ChannelId, ChannelReading,
    TelemetryReading,
};
use mictrace_core::diagnostics::LogRing;
use mictrace_core::groups::{self, Group, GroupId, Snapshot, SnapshotId};
use mictrace_core::marked_events::{FeatureSlice, MarkedEvent};
use mictrace_core::mic_inventory::{
    evaluate_maintenance_advisories, finalize_show_fingerprints, mic_swap_note_text, Date,
    FingerprintAccumulator, FingerprintTick, IncidentRule, MicAsset, MicAssetId, MicInventory,
    RawFingerprint,
};
use mictrace_core::patch::{OutputPatch, Patch};
use mictrace_core::project::{ChannelEntry, LtcConfig, Project};
use mictrace_core::telemetry_cfg::{BindingTable, TelemetrySourceConfig};
use mictrace_engine::decimate::{TimelinePoint, WaveformColumn};
use mictrace_engine::ltc::LtcFrame;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::{FrozenClip, ReplayHandle, ReplayReader, ReplayWriter};
use mictrace_engine::ring::SampleRing;
use mictrace_engine::transport::TransportCommand;
use mictrace_server::capture::{self, CaptureHost};
use mictrace_server::device::{self, DeviceInfo, DeviceKind};
use mictrace_server::engine_thread::{
    self, DriftStats, EngineClock, EngineThreadHandle, LatestFd, LatestLtc, LatestMeters,
    LatestTimeline, LatestTransport, LatestWaveforms, PendingImpulse, SharedLtcControl,
    SharedSelection, TickLoad, TransportControl, TransportSnapshot, CARD_WAVEFORM_COLUMNS,
};
use mictrace_server::latency::{self, LatencyResult};
use mictrace_server::net::telemetry_poller::{
    self, LatestTelemetry, StandalonePollerRuntime, TelemetryPollerHandle,
};

use crate::actor_library_view;
use crate::actor_photo;
use crate::alerts_panel::{self, AlertSoundSettings};
use crate::card_photo::{self, AppearanceSettings, ClientPhotoTextures, PhotoTextureCache};
use crate::channel_card::{self, CardZoom};
use crate::cli::CliOptions;
use crate::connect_window;
use crate::contribute_dialog;
use crate::cue_readout;
use crate::deny_toast::DenyToast;
use crate::groups_panel::{self, GroupAction, GroupsPanelState};
use crate::keymap::{command_for_key, UiCommand};
use crate::ltc_window::{build_ltc_readout, digit_segments, LtcReadoutState, SEGMENT_ENDPOINTS};
use crate::mic_asset_view::{self, MicLinkAction};
use crate::mic_check_view::{self, MicCheckAction};
use crate::network_settings::{self, ListenSettings};
use crate::notebook_panel::{self, NotebookAction, NotebookPanelState};
use crate::patch_editor;
use crate::settings::{self, AudioSettings};
use crate::setup_wizard::{self, WizardMode, WizardScreen};
use crate::show_file::{self, ShowFile};
use crate::telemetry_history::{self, TelemetryHistory, TelemetrySample};
use crate::telemetry_scan;
use crate::telemetry_settings::{self, TelemetryAction, TelemetrySourceForm};
use crate::theme;
use crate::timeline_window::{
    fault_class_label, fault_class_options, feature_samples_from_pcm, TimelineDragState,
};
use crate::viewmodel::{
    apply_card_click, apply_solo_mode_click, build_channel_cards, build_network_channel_cards,
    build_transport_strip, card_waveform_amplitudes, card_window, crosshair_at, drag_select_range,
    export_range, fd_amplitudes, fd_score_fraction, marker_fraction, resolve_double_click_revert,
    scrub_seek_sample, scrub_window_amplitudes, timeline_points_from_network_windowed,
    ChannelCardVm, FocusPinState,
};
use crate::wire_photos::WirePhotos;
use patchbay_ui::md3;

/// A Timeline window's drag-select "Export selection" Save-As dialog result
/// (channel, absolute sample range, destination path) — named so
/// `Arc<Mutex<Option<RangeExportRequest>>>` reads as one thing rather than
/// clippy's `type_complexity` lint tripping on the raw tuple type spelled out
/// inline (see `pending_range_export`'s doc comment for the field it backs).
type RangeExportRequest = (u32, Range<u64>, PathBuf);

/// M1 has no persisted project yet (M2+ wires load/save into the UI), so the
/// grid starts sized to the default input device's channel count (falling
/// back to this when no default input is found) with a 1:1 patch.
const FALLBACK_CHANNEL_COUNT: u16 = 16;
/// Spec ceiling (00-overview.md: "up to 128 channels").
const MAX_CHANNEL_COUNT: u16 = 128;
const TICK_BLOCK_MS: usize = 5;

/// Which rings a channel card's history lanes read from — the entire
/// remaining difference between the server-mode and client-mode grids
/// (spec/05 §5.2's "client-mode card parity").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardFeed {
    /// The local engine's `LatestWaveforms`/`LatestTimeline`.
    Local,
    /// `ClientSession`'s network rings, fed by 03 §3.2's `WAVEFORM`
    /// datagrams and `TimelineBatch`.
    Network,
}

/// Space between cards in the grid's flex-wrap layout.
const CARD_GAP: f32 = 8.0;

/// Diagnostics counters/tick-load refresh on their own fixed cadence,
/// decoupled from how often the Diagnostics *window* actually repaints.
/// egui repaints reactively on every input event a viewport receives (hover,
/// move — not just its own repaint timer), so without this a value could
/// visibly update dozens of times a second while the mouse moves over that
/// window and appear frozen otherwise. Caching the computed stats and only
/// refreshing them at this interval makes the readout advance at one
/// consistent rate no matter how often the window itself repaints.
const DIAGNOSTICS_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
/// Cadence for the state-hash desync check's broadcast (spec/03, TODO
/// M4.5) — see `MictraceApp::publish_network_state`'s doc comment for the
/// per-broadcast cost reasoning that makes this interval, not "every
/// frame", the right choice (unlike the snapshot publish itself, which
/// *does* run every frame).
const HASH_BROADCAST_INTERVAL: Duration = Duration::from_secs(5);

/// The Settings→Network values a running server was started with (TODO
/// M4.20): what the live edits are compared against to decide whether Apply
/// has anything to do. Port, listen interfaces and OSC settings are the only
/// things that need a server restart (spec/03 §3.1, spec/05 §5.9).
#[derive(Debug, Clone, PartialEq)]
struct AppliedNetworkSettings {
    port: u16,
    listen: ListenSettings,
    osc: network_settings::OscBridgeSettings,
}
/// How often `poll_autosave_at` rebuilds the `ShowFile` snapshot for its
/// dirty compare. Coarser than the 2 s debounce itself would tolerate is
/// pointless (a change could wait a whole extra interval before even
/// arming the debounce); finer just burns clones — 1 s keeps worst-case
/// change-to-disk latency at ~3 s for work that only has to beat a crash.
const AUTOSAVE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Which side of the identical command path (spec/04 §4.6, TODO M4.5)
/// originated a `Command` passed to [`MictraceApp::dispatch_command`] — the
/// desktop app's own local UI (alerts panel Ack/Dismiss/"Ack all", Timeline
/// "Create mark", Patch Editor channel rename), or a connected client.
///
/// **M4.9 permission enforcement** (spec/03 §3.6) checks a `Client` origin's
/// command against that client's live `mark`/`edit` permission at the very
/// top of `dispatch_command`, before any match arm applies it — this was
/// the "leave the match arm structure ready" doc-marked spot M4.2 left for
/// M4.3's pairing gate, and is now where the permission gate itself lives.
/// `Server` bypasses it unconditionally (the operator owns the machine).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandOrigin {
    Server,
    Client(mictrace_server::net::ClientId),
}

// Note on spec/03 §3.8's OSC bridge (TODO M5.15): the spec frames inbound
// cue/note as going "through the same `dispatch_command` chokepoint... under
// a new `CommandOrigin::Osc(peer)`." In practice, `CommandOrigin::Client`/
// `Server` never carry more than an identity because `dispatch_command`
// always resolves the author itself (`command_actor_name`) from live
// server-side state (a registry lookup, a constant) — but OSC's author is a
// *per-message* string (`source`, or "osc") that travels with the packet,
// not with the peer's identity, so a bare `CommandOrigin::Osc(SocketAddr)`
// can't carry it without either losing this enum's `Copy` (ripples through
// ~50 existing call sites) or growing a non-`Copy` field just for this one
// caller. `dispatch_osc_focus`/`dispatch_osc_annotation` (below) take the
// resolved peer/source directly instead, and call the exact same write path
// `dispatch_add_note`/`add_auto_note` already use — one Notebook mutation +
// broadcast, satisfying spec's actual intent ("no second write path")
// without a `CommandOrigin` variant that would otherwise sit unconstructed.

/// Encodes `payload` into `Event::Delta` and broadcasts it to every
/// connected client via that connection's bounded outbound event queue
/// (spec/03 §3.2, TODO M4.5). A free function (rather than a `MictraceApp`
/// method) so call sites already holding a live `&mut AudioSession` borrow
/// (`evaluate_alerts`) can pass `self.network.as_ref()` straight through
/// without re-borrowing `self` — a `self.broadcast_delta(..)` method call
/// there would conflict with that still-live `&mut self.audio` borrow. A
/// no-op when `network` is `None` (networking disabled, client mode, or the
/// `NetworkServer` failed to bind).
fn broadcast_delta_via_network(
    network: Option<&mictrace_server::net::NetworkServer>,
    payload: mictrace_proto::DeltaPayload,
) {
    let Some(network) = network else {
        return;
    };
    match mictrace_proto::StateDelta::encode(&payload) {
        Ok(delta) => network
            .registry()
            .broadcast_event(mictrace_proto::Event::Delta(delta)),
        Err(err) => tracing::warn!(error = %err, "failed to encode delta for broadcast"),
    }
}

/// `Event::Denied`'s `detail` string (spec/03 §3.6, TODO M4.9) — short and
/// human-readable, meant for a client-side toast. Keyed on the permission
/// kind rather than the specific `Command` that got refused: every command
/// a given permission gates gets the same message, which is simpler and
/// just as actionable (spec/03 §3.6 already tells the operator which
/// commands each permission covers).
fn denial_detail(permission: mictrace_proto::DeniedPermission) -> &'static str {
    match permission {
        mictrace_proto::DeniedPermission::Mark => {
            "marking faults requires the mark permission — ask the server operator"
        }
        mictrace_proto::DeniedPermission::Edit => {
            "editing requires the edit permission — ask the server operator"
        }
        // `DeniedPermission` is `#[non_exhaustive]`; a future kind this
        // build doesn't recognize still gets a (generic) message rather
        // than a panic.
        _ => "this action requires a permission you don't have — ask the server operator",
    }
}

/// `mictrace_proto::LtcFrame` (client mode's `Event::Ltc` mirror) -> the
/// engine type every LTC readout in this crate renders from
/// (`ltc_window::build_ltc_readout`) — the inverse of `mictrace-server`'s
/// `broadcast::ltc_frame_to_proto`. `None` only for an fps variant this
/// build doesn't know (`mictrace_proto::Fps` is `#[non_exhaustive]`; a
/// newer server could grow one) — dropping the reading renders honest "no
/// signal" dashes rather than guessing a rate.
fn ltc_frame_from_proto(frame: mictrace_proto::LtcFrame) -> Option<LtcFrame> {
    let fps = match frame.fps {
        mictrace_proto::Fps::Fps24 => mictrace_engine::ltc::Fps::Fps24,
        mictrace_proto::Fps::Fps25 => mictrace_engine::ltc::Fps::Fps25,
        mictrace_proto::Fps::Fps2997Df => mictrace_engine::ltc::Fps::Fps2997Df,
        mictrace_proto::Fps::Fps30 => mictrace_engine::ltc::Fps::Fps30,
        _ => return None,
    };
    Some(LtcFrame {
        hms_f: mictrace_engine::ltc::LtcTimecode {
            hours: frame.hms_f.hours,
            minutes: frame.hms_f.minutes,
            seconds: frame.hms_f.seconds,
            frames: frame.hms_f.frames,
        },
        fps,
        drop_frame: frame.drop_frame,
        locked: frame.locked,
        user_bits: frame.user_bits,
        age_frames: frame.age_frames,
    })
}

struct AudioSession {
    capture: CaptureHost,
    /// The engine tick loop's own `channel_count` (`engine_thread::spawn`'s
    /// param of the same name) — the logical channel range `0..channel_count`
    /// it actually fans the patch out over and drains rings for each tick.
    /// Kept alongside the session (rather than re-derived from
    /// `capture.input_rings().len()`, which is the *device's* input count and
    /// can be larger than the active/capped channel count) so
    /// `refresh_diagnostics_stats` can bound `patched_input_xruns`/
    /// `patched_input_occupancy_frac` by the same range the engine drains —
    /// see those functions' doc comments for why that bound matters.
    channel_count: usize,
    engine: EngineThreadHandle,
    /// The engine tick thread's own sample clock (`engine_thread::spawn`'s
    /// `EngineClock`) — "samples since engine start," the same clock
    /// `DriftStats::last_pass_end` and alerts/timeline are keyed to
    /// (`transport.rs`). Diagnostics' session-uptime readout divides this by
    /// `sample_rate` (TODO X.28) so every per-session counter in the panel
    /// has an actual duration to be read against, not just a raw sample
    /// count or (worse) nothing at all.
    engine_clock: EngineClock,
    /// Input-ring drift-correction activity published by the tick thread
    /// (TODO X.22). Read once per Diagnostics refresh; see `DriftStats`'
    /// own doc comment for why the tick thread only publishes atomics and
    /// leaves formatting/logging to this thread.
    drift_stats: DriftStats,
    meters: LatestMeters,
    tick_load: TickLoad,
    pending_impulse: PendingImpulse,
    /// Local listener's transport command queue (spec/05 §5.4) — the tick
    /// thread drains it into its `Transport` each tick.
    transport: TransportControl,
    /// Latest-wins transport state for the strip readout.
    transport_view: LatestTransport,
    /// Latest-wins per-channel card waveform windows (spec/05 §5.2, M2.6),
    /// snapshotted per card each frame like `meters`.
    waveforms: LatestWaveforms,
    /// Latest-wins per-channel fused FD score (spec/02 §2.5, TODO M3.15),
    /// published every tick (unlike `meters`' 30 Hz decoupling — see
    /// `LatestFd::publish`'s doc comment) — feeds `evaluate_alerts`'
    /// `ChannelReading::fd_score`.
    fd: LatestFd,
    /// Latest-wins per-channel 1 Hz timeline series (RMS/peak + fused FD
    /// score, spec/02 §2.7/§2.5, TODO M3.15), snapshotted for the card FD
    /// sparkline (spec/05 §5.2) and the Timeline window's FD lane
    /// (spec/05 §5.3) like `waveforms` is for the level lane.
    timeline: LatestTimeline,
    /// Latest-wins LTC reading from the tick thread's decoder (spec/02
    /// §2.6) — feeds `self.ltc_frame` (toolbar readout + Big LTC window)
    /// once per frame, exactly like its `meters`/`fd` siblings.
    ltc: LatestLtc,
    /// Live-editable LTC source/override handle into the tick thread —
    /// written on every Patch-editor LTC edit and on show load, so a
    /// designation change takes effect mid-session without a restart
    /// (mirroring `patch`'s own live-edit contract).
    ltc_control: SharedLtcControl,
    /// The "paused ring" snapshot a Timeline window is currently holding, if
    /// any (spec/05 §5.3) — see `engine_thread::SharedFrozenClip`. Written by
    /// the Timeline's ⏸/▶/LIVE handling here, read by the tick thread on the
    /// replay path, and read back by the UI so lanes, drag-select and mark
    /// creation all resolve against the exact audio playback is hearing
    /// rather than a live ring that has since rolled on.
    frozen_clip: engine_thread::SharedFrozenClip,
    /// This session's replay rings — RAM-resident and transient (spec/02
    /// §2.3): they free themselves when the session (and any in-flight
    /// export worker's clone) drops, nothing to clean up on stop.
    replay: ReplayStore,
    /// `replay`'s total occupied RAM, computed once at session start
    /// (spec/01 §memory budget, M2.2).
    replay_ram_bytes: u64,
    /// Set at session start when `needed_replay_ram_bytes` exceeded
    /// available system RAM (M2.8's low-memory guard) — advisory only, the
    /// session still starts; per-channel allocation failures (logged
    /// separately) are what actually costs a channel its replay.
    replay_low_memory: bool,
    /// Peak/FD/Silence threshold evaluation (spec/04 §4.3, M3.9), fed one
    /// `ChannelReading` per channel per UI frame from the latest meters
    /// snapshot (`evaluate_alerts`) — session-scoped like `meters`/
    /// `waveforms`: a fresh session starts with a clean alert history rather
    /// than carrying stale events across a Stop/Start.
    alert_engine: AlertEngine,
    /// FD event capture buffers (spec/08 §8.10 "FD event capture buffer", TODO
    /// M3.17): one per open `AlertKind::Fd` event, independent of `replay`
    /// above — filled starting 5 s before the alert fired so a technician
    /// can inspect the onset even after `replay`'s rolling window has
    /// overwritten it. Session-scoped like `alert_engine`/`replay`: frees
    /// itself when the session drops.
    fd_captures: crate::fd_capture_store::FdCaptureStore,
    /// Wall-clock time of the last `evaluate_alerts` call, driving the
    /// `ChannelReading::dt_s` the hysteresis dwell timers integrate against
    /// (the UI's evaluation cadence isn't fixed — see that field's doc
    /// comment).
    alert_last_eval: Instant,
    /// Manual fault labels (spec/04 §4.8, M3.10's data model; this session's
    /// in-memory store — M3.13 is the "creation, UI/host integration" half
    /// M3.10's own doc comment deferred to it). Session-scoped like
    /// `alert_engine`: a `MarkedEvent::range` is an absolute sample time on
    /// *this* session's replay clock (spec/02 §2.3), so it's meaningless
    /// (and would misplace its marker pin) once a session stops and a new
    /// one's clock restarts at 0 — there's no project-file persistence wired
    /// into `MictraceApp` yet for these to survive a Stop/Start into anyway
    /// (`mictrace_core::project::Project` exists, but nothing here loads or
    /// saves one).
    marked_events: Vec<mictrace_core::marked_events::MarkedEvent>,
    /// Per-channel qualified-audio fingerprint accumulation (spec/04 §4.7,
    /// spec/08 §8.4, TODO M5.7) — fed one `FingerprintTick` per channel per
    /// UI frame from the same latest-meters/telemetry/alert-engine snapshot
    /// `evaluate_alerts` already assembles for Peak/Fd/Silence/Battery/LowRf
    /// (see that method's own fingerprint-feeding block). Session-scoped
    /// like `alert_engine`/`marked_events`: only channels with a `mic_link`
    /// get an entry, and it starts fresh each session — see `write_show_to`'s
    /// doc comment for why every explicit Save (not just session stop) is
    /// treated as a "show end" finalize point in this v1 wiring, and for the
    /// `hf_ratio`/`click_rate` availability gap this accumulator's inputs
    /// carry (`mictrace_core::mic_inventory::FingerprintTick`'s own doc
    /// comment).
    fingerprint_accs:
        HashMap<(mictrace_core::patch::ChannelId, MicAssetId), FingerprintAccumulator>,
    /// Next id to assign a newly created `MarkedEvent` (mirrors
    /// `AlertEvent::id`'s plain incrementing `u64` — see
    /// `mictrace_core::alerts::AlertEngine`'s identical counter). Starts at 1
    /// each session, alongside `marked_events` itself.
    next_marked_event_id: u64,
    /// The session's sample rate (the negotiated device rate): what
    /// `MictraceApp::session_inputs` re-attaches to a restarted server
    /// (TODO M4.20).
    sample_rate: u32,
    /// The per-client audio taps the engine tick thread mixes into and the
    /// server's per-connection encoders read from (TODO M4.6); kept so a
    /// server restart (Settings→Network Apply) can re-attach this session.
    audio_taps: mictrace_server::audio_stream::ClientAudioTaps,
    /// The replay window (seconds) this session's rings were built with —
    /// the `ReplayConfig` a re-attach advertises.
    replay_window_secs: u32,
    /// The T3 telemetry-polling task's config handle (spec/04 §4.5, TODO
    /// M5.4). Rides the app's QUIC server's tokio runtime when
    /// `MictraceApp::network` is `Some`, and a standalone runtime
    /// (`telemetry_runtime` below) when it isn't — receiver telemetry never depends on client networking
    /// (X.60; it used to die with a failed bind or `--no-network`). `None`
    /// only when even the standalone runtime failed to build.
    /// `dispatch_command`'s `UpsertTelemetrySource`/
    /// `RemoveTelemetrySource` handlers push a fresh source list here —
    /// never for `SetReceiverBinding`, which the poller resolves live
    /// through the shared `bindings` table instead (design note in
    /// `MictraceApp::dispatch_set_receiver_binding`'s doc comment).
    telemetry_poller: Option<TelemetryPollerHandle>,
    /// The standalone runtime the poller runs on when there's no
    /// `NetworkServer` to ride (`telemetry_poller`'s doc comment just
    /// above) — held only so it lives as long as the session; dropping it
    /// with the session stops the poll task without blocking the UI thread
    /// (`StandalonePollerRuntime`'s own `Drop`). `None` whenever the
    /// poller rides the server's runtime instead. Never read — it exists
    /// only to be dropped at the right time.
    #[allow(dead_code)]
    telemetry_runtime: Option<StandalonePollerRuntime>,
    /// Latest-wins resolved telemetry (spec/04 §4.5, TODO M5.4) — the
    /// server-mode desktop UI's own source for card RF/battery rows, the
    /// Timeline RF lane's history ring, and Settings→Telemetry's live probe.
    /// Reads empty (never a fake reading) whenever `telemetry_poller` is
    /// `None` or hasn't published a tick yet.
    latest_telemetry: LatestTelemetry,
}

/// This session's per-channel replay ring handles (spec/01 §memory budget:
/// replay is RAM-resident). `None` where that channel's ring failed to
/// create. `Clone` so the export worker thread can carry its own cheap view
/// (each element is an `Arc` clone).
#[derive(Clone, Default)]
struct ReplayStore(Vec<Option<ReplayHandle>>);

impl ReplayStore {
    /// Opens the M2.4 read path over one channel's ring.
    fn open_reader(&self, channel: u32) -> std::io::Result<ReplayReader> {
        self.0
            .get(channel as usize)
            .and_then(Option::as_ref)
            .map(ReplayReader::open)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no replay ring for this channel",
                )
            })
    }

    /// Total RAM every successfully created ring in this session actually
    /// occupies (spec/01 §memory budget, M2.2's "total usage"). Channels
    /// whose ring failed to create contribute nothing — this is real
    /// occupied memory, not the theoretical need `needed_replay_ram_bytes`
    /// computes.
    fn total_ram_bytes(&self) -> u64 {
        self.0.iter().flatten().map(ReplayHandle::ram_bytes).sum()
    }
}

/// Theoretical replay RAM `channel_count` channels at `sample_rate` would
/// need for a `window_secs` window, computed *before* any ring is created
/// (spec/01 §memory budget's low-memory guard, M2.8) — the number to compare
/// against available system RAM, since by the time rings are actually
/// created some may have already failed and under-report the real ask.
fn needed_replay_ram_bytes(channel_count: usize, sample_rate: u32, window_secs: u64) -> u64 {
    mictrace_engine::replay::ram_bytes_for(sample_rate, window_secs)
        .saturating_mul(channel_count as u64)
}

/// Creates the session's replay rings — one `ReplayWriter` per channel
/// (spec/02 §2.3; every channel gets one since the patch is live-editable).
/// Failures are per-channel and non-fatal: a channel whose ring allocation
/// is refused simply has no replay (logged), and monitoring is never
/// blocked on it.
fn create_replay_rings(
    channel_count: usize,
    sample_rate: u32,
    window_secs: u64,
) -> (Vec<Option<ReplayWriter>>, ReplayStore) {
    let capacity_samples = u64::from(sample_rate) * window_secs;
    let results = build_replay_rings_parallel(channel_count, sample_rate, capacity_samples);

    let mut writers = Vec::with_capacity(channel_count);
    let mut handles = Vec::with_capacity(channel_count);
    for (channel, result) in results.into_iter().enumerate() {
        match result {
            Ok((writer, handle)) => {
                writers.push(Some(writer));
                handles.push(Some(handle));
            }
            Err(err) => {
                tracing::warn!("replay disabled for channel {channel}: {err}");
                writers.push(None);
                handles.push(None);
            }
        }
    }
    (writers, ReplayStore(handles))
}

/// Builds `channel_count` independent replay rings across a pool of worker
/// threads sized to the machine's parallelism (spec/01 §memory budget). Each
/// ring is a multi-million-element allocation
/// (`ReplayWriter::create_with_capacity` — 28.8 MB at the standard 300 s/
/// 48 kHz window) with zero shared state between channels, so building them
/// one at a time on the caller (`start_audio`'s UI thread) turned into a
/// multi-second freeze at 128 channels — with nothing draining the input
/// rings meanwhile, since the engine tick thread doesn't spawn until this
/// finishes (see `capture::start`'s doc comment for the xrun fallout).
/// Splitting the work round-robin across threads bounds the wall-clock cost
/// by the slowest worker's share instead of the sum of every channel.
fn build_replay_rings_parallel(
    channel_count: usize,
    sample_rate: u32,
    capacity_samples: u64,
) -> Vec<std::io::Result<(ReplayWriter, ReplayHandle)>> {
    let worker_count = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(channel_count.max(1));
    if worker_count <= 1 {
        return (0..channel_count)
            .map(|_| ReplayWriter::create_with_capacity(sample_rate, capacity_samples))
            .collect();
    }

    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..worker_count)
            .map(|worker| {
                let channels: Vec<usize> = (worker..channel_count).step_by(worker_count).collect();
                scope.spawn(move || {
                    channels
                        .into_iter()
                        .map(|ch| {
                            (
                                ch,
                                ReplayWriter::create_with_capacity(sample_rate, capacity_samples),
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();

        // Each channel index appears in exactly one worker's round-robin
        // share, so every `ordered` slot is filled unless that worker
        // panicked — `unwrap_or_else` below turns an unfilled slot into a
        // reported (rather than silently dropped) per-channel failure.
        let mut ordered: Vec<Option<std::io::Result<(ReplayWriter, ReplayHandle)>>> =
            (0..channel_count).map(|_| None).collect();
        for worker in workers {
            let Ok(built) = worker.join() else {
                continue;
            };
            for (ch, result) in built {
                ordered[ch] = Some(result);
            }
        }
        ordered
            .into_iter()
            .enumerate()
            .map(|(ch, slot)| {
                slot.unwrap_or_else(|| {
                    Err(std::io::Error::other(format!(
                        "replay ring worker for channel {ch} panicked"
                    )))
                })
            })
            .collect()
    })
}

/// Where the scrub window's Export Save-As dialog defaults to (spec/02
/// §2.3's "save this crackle for the shop" — replay itself never survives
/// the session, so exports are the only durable copy): the user's home
/// directory, falling back to the temp dir when the platform reports none.
/// The user can browse elsewhere in the dialog; this is just the starting
/// point. Project persistence (M2.8+) will move this into the project dir
/// per §2.3.
fn export_output_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_else(std::env::temp_dir)
}

/// Exports one channel straight to `path` — an exact destination the user
/// picked via the scrub window's Export Save-As dialog, unlike
/// `export_channel`'s auto-generated filename under `export_output_dir()`.
/// Same clamp-to-what's-still-valid rule as every other export (see
/// `export_channel`'s doc comment).
fn run_export_to(store: &ReplayStore, channel: u32, range: &Range<u64>, path: &Path) -> String {
    let reader = match store.open_reader(channel) {
        Ok(reader) => reader,
        Err(err) => return format!("Export failed: {err}"),
    };
    let valid = reader.valid_range();
    let clamped = range.start.max(valid.start)..range.end.min(valid.end);
    if clamped.start >= clamped.end {
        return "Export failed: range no longer in the replay window".to_string();
    }
    match reader.export_wav(clamped, path) {
        Ok(()) => format!("Exported to {}", path.display()),
        Err(err) => format!("Export failed: {err}"),
    }
}

/// Canonical 44-byte header for a mono 16-bit PCM WAV stream — hand-rolled
/// here rather than reused from `mictrace_engine::replay`'s identical
/// `wav_header`/`export_wav` (spec's own note on this insertion point: reuse
/// only if trivially extractable *without* touching engine semantics,
/// otherwise hand-roll in desktop) because that helper is `pub(crate)` to
/// `mictrace-engine`, and there is no local `ReplayReader` to write through
/// on the client-mode Export path anyway (TODO M4.15) — this is raw `i16`
/// PCM received over the wire (`Command::RequestReplay`'s `ReplayAudio` uni
/// stream), not a local replay ring. Byte-for-byte the same layout:
/// RIFF/WAVE/`fmt `/`data` chunks, PCM format 1, 1 channel, 16 bits/sample.
fn wav_header_bytes(sample_rate: u32, byte_rate: u32, data_bytes: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36u32 + data_bytes).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // format: PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // channels: mono
    header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align (2 bytes/sample, mono)
    header[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

/// Builds a complete mono 16-bit PCM WAV file's bytes (44-byte header +
/// little-endian `i16` samples verbatim) from raw PCM — the pure half of
/// the client-mode Export flow (TODO M4.15), split out from
/// [`write_replay_export_wav`]'s file-I/O so the byte layout itself is
/// unit-testable without touching the filesystem. `data_bytes` saturates at
/// `u32::MAX` rather than panicking on overflow — unreachable in practice
/// (the spec's worst-case 300 s export is ~28.8 MB, nowhere near 4 GiB) but
/// this stays a safe, well-defined header either way.
fn wav_bytes_from_i16_mono(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = u32::try_from(samples.len().saturating_mul(2)).unwrap_or(u32::MAX);
    let byte_rate = sample_rate.saturating_mul(2);
    let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
    bytes.extend_from_slice(&wav_header_bytes(sample_rate, byte_rate, data_bytes));
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// Writes a completed client-mode `ReplayAudio` reply to `path` as a WAV
/// file (spec/05 §5.3, TODO M4.15) — the file-I/O wrapper around
/// [`wav_bytes_from_i16_mono`], called on a background thread
/// ([`MictraceApp::apply_pending_client_replay_exports`]'s doc comment),
/// same message-string convention (`"Exported to …"` / `"Export failed:
/// …"`) every other export path in this file uses for `export_status`. An
/// empty `samples` (the server clamped the requested range to nothing —
/// `net::uni_stream::send_replay_audio`'s own doc comment on a range that
/// clamps to empty) is reported as a failure rather than writing an empty
/// WAV file the operator would otherwise have to notice is silent.
fn write_replay_export_wav(
    result: &mictrace_server::net::client_audio::ReplayAudioResult,
    path: &Path,
) -> String {
    if result.samples.is_empty() {
        return "Export failed: the server had nothing left in range to send".to_string();
    }
    let bytes = wav_bytes_from_i16_mono(result.sample_rate, &result.samples);
    match std::fs::write(path, bytes) {
        Ok(()) => format!("Exported to {}", path.display()),
        Err(err) => format!("Export failed: {err}"),
    }
}

/// Whether `range` still has *any* overlap with `channel`'s replay ring
/// (spec/04 §4.8) — the guard `feature_samples_from_pcm`'s own doc comment
/// calls out as "the caller's job to reject before offering 'Create mark'":
/// a mark built from a range with zero overlap would embed an empty
/// `FeatureSlice`, defeating the embedded copy's whole stated purpose ("the
/// replay ring holding the audio is gone hours later, but the mark must
/// still be reviewable"). `false` both when the channel has no ring at all
/// and when the range has genuinely aged out — either way there is nothing
/// left to sample. Used by the Timeline window's mark-as-fault form to
/// disable "Create mark" and warn instead of silently creating a featureless
/// mark (M3.13 review major finding).
///
/// A frozen ring (spec/05 §5.3) answers from the snapshot instead: its range
/// is the audio that will actually be read, and it deliberately outlives the
/// live ring's own window — holding a range still while it gets annotated is
/// the entire point of pausing, so consulting the live ring here would
/// disable "Create mark" on exactly the selection the freeze was taken to
/// protect.
fn selection_still_replayable(
    store: &ReplayStore,
    frozen: Option<&FrozenClip>,
    channel: u32,
    range: &Range<u64>,
) -> bool {
    let valid = match frozen {
        Some(clip) => clip.range(),
        None => {
            let Ok(reader) = store.open_reader(channel) else {
                return false;
            };
            reader.valid_range()
        }
    };
    range.start.max(valid.start) < range.end.min(valid.end)
}

/// The UI-side companion to the engine's `FrozenClip` (spec/05 §5.3's "pause
/// the ring"): the Timeline's lane *data*, captured once at freeze time.
///
/// Pinning the window's `live_edge` to the clip's fixed end freezes every
/// coordinate the lanes are measured in, but not what they plot — the level
/// and FD lanes re-read `LatestWaveforms`/`LatestTimeline` on every repaint,
/// and those keep advancing because the engine never stops decimating. So the
/// lanes kept scrolling under a paused transport. Holding the snapshots here
/// and painting them verbatim while frozen is what actually stops the picture.
///
/// The RF lane needs its clock pinned too, not just its data: it positions
/// samples as "elapsed behind `Instant::now()`", so leaving `now` live would
/// walk a frozen history leftward off the lane.
struct FrozenLanes {
    channel: u32,
    columns: Vec<mictrace_engine::decimate::WaveformColumn>,
    fd_points: Vec<mictrace_engine::decimate::TimelinePoint>,
    rf_history: Vec<TelemetrySample>,
    /// Wall clock at freeze time — the RF lane's "now".
    at: Instant,
}

/// `session`'s frozen snapshot, but only if it belongs to `channel` (spec/05
/// §5.3's "pause the ring"). A free function rather than a `MictraceApp`
/// method so the `[Contribute…]`/mark paths can call it while they already
/// hold a `&session` borrow.
fn frozen_clip_of(session: &AudioSession, channel: u32) -> Option<Arc<FrozenClip>> {
    session
        .frozen_clip
        .get()
        .filter(|(frozen_channel, _)| *frozen_channel == channel)
        .map(|(_, clip)| clip)
}

/// Builds a marked event's embedded `FeatureSlice` (spec/04 §4.8) by reading
/// `channel`'s replay ring over `range` and handing the raw PCM to
/// `crate::timeline_window::feature_samples_from_pcm` — the IO-boundary
/// wrapper around that pure function, same split `run_export_to` draws
/// between "read from the ring" and "do the actual work". Clamps to what the
/// ring still holds (same rule every other range-taking read in this file
/// follows) rather than padding a range that's partly aged out.
///
/// Returns `Err` instead of silently building an empty slice when there is
/// nothing left to sample — the caller (the Timeline window's "Create mark"
/// button) should already have gated on [`selection_still_replayable`], but
/// this re-checks rather than trusting a value computed on an earlier frame
/// (the ring keeps aging between renders). Also retries `ReplayReader::
/// read_at` a bounded number of times when it returns 0 samples for a range
/// `valid_range()` still reports as covered: per `read_at`'s own doc
/// comment, that can be a torn read racing the live writer rather than a
/// genuine miss, and a retry against the (possibly shifted) *current* valid
/// range often succeeds where the first attempt raced (M3.13 review major
/// finding — this path previously swallowed both cases into a silently
/// empty `FeatureSlice`).
///
/// A frozen ring (spec/05 §5.3) short-circuits all of that: the snapshot has
/// no writer to race and a range that never moves, so one clamped read either
/// succeeds or the range genuinely lies outside the held clip.
fn sample_feature_slice(
    store: &ReplayStore,
    frozen: Option<&FrozenClip>,
    channel: u32,
    range: &Range<u64>,
) -> Result<FeatureSlice, String> {
    if let Some(clip) = frozen {
        let valid = clip.range();
        let clamped = range.start.max(valid.start)..range.end.min(valid.end);
        if clamped.start >= clamped.end {
            return Err("selection lies outside the paused clip".to_string());
        }
        let mut buf = vec![0i16; (clamped.end - clamped.start) as usize];
        let read = clip.read_at(clamped.start, &mut buf);
        buf.truncate(read);
        return Ok(FeatureSlice::new(feature_samples_from_pcm(
            &buf,
            clamped.start,
            store
                .open_reader(channel)
                .map(|r| r.sample_rate())
                .unwrap_or_default(),
        )));
    }
    let reader = store
        .open_reader(channel)
        .map_err(|err| format!("no replay ring for this channel: {err}"))?;
    const MAX_ATTEMPTS: u32 = 3;
    for _ in 0..MAX_ATTEMPTS {
        let valid = reader.valid_range();
        let clamped = range.start.max(valid.start)..range.end.min(valid.end);
        if clamped.start >= clamped.end {
            return Err("selection has aged out of the replay window".to_string());
        }
        let n = (clamped.end - clamped.start) as usize;
        let mut buf = vec![0i16; n];
        let read = reader.read_at(clamped.start, &mut buf);
        if read > 0 {
            buf.truncate(read);
            return Ok(FeatureSlice::new(feature_samples_from_pcm(
                &buf,
                clamped.start,
                reader.sample_rate(),
            )));
        }
        // `read_at` returned 0 even though `clamped` was non-empty a moment
        // ago — a torn read racing the live writer. Retry against whatever
        // `valid_range()` reports next rather than reporting failure on the
        // first race.
    }
    Err("replay read raced the live writer repeatedly; try marking again".to_string())
}

// --- Pure dispatch-command helpers (spec/04 §4.6, TODO M4.5) ---------------
//
// `MictraceApp::dispatch_command`'s per-`Command` handlers are thin wrappers
// around these three free functions, factored out specifically so the
// "apply this command's mutation" logic is unit-testable without a live
// `AudioSession` (which needs a real `cpal` device/`CaptureHost` to
// construct) — each one only touches the plain data structure(s) the
// mutation actually needs.

/// `Command::AckAlert`'s engine transition (spec/03 §3.3, spec/04 §4.3's
/// `Active -> Acked|Dismissed` lifecycle), freeing any open FD capture on
/// `Dismiss` (spec/08 §8.10: Dismiss is the "not a real fault" verdict).
/// Returns the transitioned event on success; `None` for an illegal
/// transition (unknown id, already resolved) — the caller treats that as a
/// no-op toward the network (`dispatch_ack_alert`'s doc comment).
fn apply_ack_alert(
    engine: &mut AlertEngine,
    fd_captures: &mut crate::fd_capture_store::FdCaptureStore,
    alert: u64,
    verdict: mictrace_proto::AckVerdict,
    actor: &str,
) -> Option<AlertEvent> {
    let result = match verdict {
        mictrace_proto::AckVerdict::Dismiss => engine.dismiss(alert, actor),
        // `AckVerdict` is `#[non_exhaustive]`; the only other variant it has
        // today is `Ack`. A future variant this build predates falls back
        // to `Ack` too -- the safer of the two lifecycle transitions to
        // default to, and this branch can't actually be hit today.
        _ => engine.ack(alert, actor),
    };
    result.ok()?;
    if verdict == mictrace_proto::AckVerdict::Dismiss {
        fd_captures.remove(alert);
    }
    engine.event(alert).cloned()
}

/// Side of the Actor Library's per-row headshot preview, in points.
const ACTOR_THUMB_SIZE: f32 = 72.0;

/// Paints one Actor Library row's headshot thumbnail (spec/05 §5.11): the
/// stored image if it resolves, otherwise the same initials placeholder a
/// card without a headshot shows (`card_photo::initials_for`), so a row
/// always reads as a person rather than an empty box.
///
/// A *picked-but-not-yet-saved* photo is previewed straight from its source
/// path — the operator has to see what they just chose, and the copy into
/// the project directory deliberately doesn't happen until Save
/// (`actor_library_view`'s doc comment).
fn paint_actor_thumbnail(
    ui: &mut egui::Ui,
    textures: &mut card_photo::PhotoTextureCache,
    project_dir: Option<&Path>,
    actor: &actor_library_view::DraftActor,
) {
    let size = egui::vec2(ACTOR_THUMB_SIZE, ACTOR_THUMB_SIZE);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    let path = if let Some(picked) = &actor.picked_photo {
        Some(picked.clone())
    } else if actor.remove_photo {
        None
    } else {
        actor
            .existing_photo
            .as_ref()
            .zip(project_dir)
            .map(|(relative, dir)| dir.join(relative))
    };
    let texture = path.and_then(|p| textures.get_or_load(ui.ctx(), &p));

    match texture {
        Some(texture) => {
            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        None => {
            painter.rect_filled(rect, 4.0, theme::ACTOR_THUMB_PLACEHOLDER_BG);
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                // No channel name to fall back on here — a library row is
                // an actor, not a channel — so an unnamed row shows "?"
                // rather than borrowing some other identity.
                card_photo::initials_for(Some(actor.name.as_str()), "?"),
                theme::text(24.0),
                theme::ACTOR_THUMB_PLACEHOLDER_TEXT,
            );
        }
    }
}

/// `Command::EditChannel`'s name and/or actor change (spec/03 §3.3, spec/05
/// §5.2's card context menu "Edit actor…", TODO M5.11) applied to
/// `channels`, returning the updated channel's wire snapshot for
/// broadcasting. `None` when neither `name` nor `actor` is set (nothing to
/// apply) or the channel id is unknown.
///
/// ## Why an actor edit writes to the library (TODO X.31)
///
/// The command's `ChannelPatch::actor` is a whole-value `ActorProfileEntry`
/// — it predates the library and is still exactly what a *client* sends
/// (spec/05 §5.11 keeps the Actor Library window itself server-mode-only,
/// so a connected client's own "Edit actor…" modal remains its only way to
/// touch an actor, and that path stayed unchanged rather than growing new
/// wire messages). Landing it means **upserting the linked library entry**:
///
/// - `Some(Some(profile))` on a channel that already has an `actor_link`
///   overwrites that entry's profile in place — so the edit follows the
///   person, reaching every channel they're on, which is the whole point of
///   holding each actor once;
/// - `Some(Some(profile))` on an *unlinked* channel adds a new library
///   entry and links it;
/// - `Some(None)` clears the channel's link but deliberately **leaves the
///   library entry alone**: "this channel has nobody on it" is not "delete
///   this person from the show". Removing an actor outright is the Actor
///   Library window's own explicit action (`Project::remove_actor`).
fn apply_edit_channel(
    channels: &mut [ChannelEntry],
    library: &mut mictrace_core::actor::ActorLibrary,
    channel: mictrace_proto::ChannelId,
    patch: mictrace_proto::ChannelPatch,
) -> Option<mictrace_proto::ChannelSnapshot> {
    if patch.name.is_none() && patch.actor.is_none() {
        return None;
    }
    let entry = channels.iter_mut().find(|c| c.id == channel)?;
    if let Some(name) = patch.name {
        entry.name = name;
    }
    if let Some(actor) = patch.actor {
        match actor
            .as_ref()
            .map(mictrace_core::wire::actor_profile_from_proto)
        {
            Some(profile) => match entry.actor_link.and_then(|id| library.get_mut(id)) {
                Some(existing) => existing.profile = profile,
                None => entry.actor_link = Some(library.add(profile)),
            },
            None => {
                entry.actor_link = None;
                entry.spare = false;
            }
        }
    }
    let resolved = library.profile_for(entry.actor_link).cloned();
    Some(mictrace_core::wire::channel_snapshot(
        entry,
        resolved.as_ref(),
    ))
}

/// Wall-clock `HH:MM:SS` for spec/04 §4.2's "Mic check complete 18/18 —
/// 19:42:05" auto note (TODO M5.10). UTC, not local time: this workspace
/// deliberately has no timezone-database dependency (`std` alone cannot
/// resolve the local offset), and the note is a tracing hook until M5.11's
/// Notebook lands a real destination — revisit the formatting there if
/// local time matters then.
/// Current wall-clock time as Unix seconds, `0` if the clock is somehow
/// before the epoch — same `unwrap_or(0)`-never-panics convention as
/// [`wall_clock_hms`]. Used wherever a "how long ago" label
/// (`network_settings::relative_time_label`) needs a "now" to compare
/// against: the Settings→Network paired-clients list, and the first-run
/// setup wizard's Load screen (spec/05 §5.13, TODO X.48).
fn unix_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What a frame of the first-run setup wizard (spec/05 §5.13, TODO X.48)
/// wants `render_setup_wizard` to do with `MictraceApp::setup_wizard` once
/// rendering finishes — `Continue` (put the possibly-edited state back),
/// `Close` (leave it `None` — Launch, or "just close" when audio/a client
/// session is already running), or `Restart` (replace it with a fresh
/// `SetupWizardState` — "Run setup again").
enum WizardExit {
    Continue,
    Close,
    Restart,
}

/// Every screen transition in the wizard goes through this — even the ones
/// that don't need it (most just do `wiz.screen = target`) — because
/// navigating *to* the Load screen has a side effect (building the recents
/// cache, `setup_wizard::build_recent_show_rows`'s own doc comment on why
/// that must happen once per visit, never per frame) that every call site
/// would otherwise have to remember to special-case. A free function, not a
/// method: it needs nothing from `MictraceApp`, and every wizard click
/// handler already holds a `&mut SetupWizardState` (taken out of `self.
/// setup_wizard` — see `render_setup_wizard`'s doc comment on why) that
/// this can just take directly instead of routing through `&mut self`.
fn wizard_go(wiz: &mut setup_wizard::SetupWizardState, target: WizardScreen) {
    if target == WizardScreen::Load {
        wiz.recents = setup_wizard::build_recent_show_rows(unix_now_s());
        wiz.load_pick = 0;
    }
    wiz.screen = target;
}

fn wall_clock_hms() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

/// The Timeline header's mic-check readout (spec/05 §5.3's "actor photo,
/// name, role, mic-check state, ...", TODO M5.10) — one formatter for both
/// modes (client mode converts its wire state first), so the header reads
/// identically on every screen.
fn mic_check_status_label(state: &mictrace_core::mic_check::CheckState) -> String {
    match state {
        mictrace_core::mic_check::CheckState::Unchecked => "Mic check: unchecked".to_string(),
        mictrace_core::mic_check::CheckState::Checked { by, .. } if by.is_empty() => {
            "Mic check: checked".to_string()
        }
        mictrace_core::mic_check::CheckState::Checked { by, .. } => {
            format!("Mic check: checked by {by}")
        }
        mictrace_core::mic_check::CheckState::Attention => "Mic check: ATTENTION".to_string(),
    }
}

/// `Command::MarkFault` (spec/03 §3.3, spec/04 §4.8): samples the embedded
/// `FeatureSlice` from `replay` over `range` and creates a real
/// `MarkedEvent` via the existing creation path, resolving `mic` from
/// `mic_links` (the channel -> `MicAssetId` snapshot `dispatch_mark_fault`
/// builds fresh off `MictraceApp::channels` each call, spec/04 §4.8: "mic:
/// resolved from the channel's `mic_link` AT MARK TIME"). Prior to M5.8 this
/// always passed an empty map (`mictrace_core::mic_inventory::MicAsset`
/// hadn't landed yet, M5.7) — every mark's `mic` was silently `None`, which
/// would have made the mic-asset history view's incident list (spec/05
/// §5.3, M5.8) permanently empty; wiring the real snapshot through here is
/// what that list actually needs. Appends the result to `marked_events` and
/// advances `next_id`. `Err` (nothing appended, `next_id` untouched) when
/// the selection has aged out of the replay window — the caller decides how
/// to surface that (`dispatch_mark_fault`'s doc comment).
#[allow(clippy::too_many_arguments)]
fn apply_mark_fault(
    replay: &ReplayStore,
    frozen: Option<&FrozenClip>,
    marked_events: &mut Vec<MarkedEvent>,
    next_id: &mut u64,
    at: mictrace_core::alerts::SampleTime,
    channel: mictrace_proto::ChannelId,
    range: Range<u64>,
    class: Option<mictrace_core::marked_events::FaultClass>,
    actor: String,
    mic_links: &HashMap<mictrace_proto::ChannelId, MicAssetId>,
) -> Result<MarkedEvent, String> {
    let features = sample_feature_slice(replay, frozen, u32::from(channel), &range)?;
    let event = MarkedEvent::create(
        *next_id, channel, range, class, features, actor, at, mic_links,
    );
    *next_id += 1;
    marked_events.push(event.clone());
    Ok(event)
}

/// Applies the Timeline header chip/menu's link/create/unlink edit (spec/04
/// §4.7: "swapping a mic mid-show is a one-field edit") directly to
/// `channels`/`inventory` — no `Command` round trip, since `ChannelEntry::
/// mic_link`/`MicInventory` aren't wire-synced yet
/// (`crate::mic_asset_view`'s own doc comment) — the same direct-local-
/// mutation path `patch_editor::show`'s device-input `ComboBox` already uses
/// for a different not-wire-synced field. Returns the swap's auto-note text
/// (spec/04 §4.7: "auto-notes it") for the caller to log — there's no real
/// `Notebook` entity to write it to yet (M5.11), the identical "log it via
/// tracing and leave a documented hook" precedent
/// `mictrace_core::mic_inventory::mic_swap_note_text`'s own doc comment
/// sets. `None` for an unknown channel id (nothing to mutate).
fn apply_mic_link_action(
    channels: &mut [ChannelEntry],
    inventory: &mut MicInventory,
    channel: mictrace_core::patch::ChannelId,
    action: MicLinkAction,
) -> Option<String> {
    let new_id = match action {
        MicLinkAction::Link(id) => Some(id),
        MicLinkAction::Unlink => None,
        MicLinkAction::CreateAndLink { label, kind } => Some(inventory.add(label, kind)),
    };
    let entry = channels.iter_mut().find(|c| c.id == channel)?;
    let old_asset: Option<MicAsset> = entry.mic_link.and_then(|id| inventory.get(id)).cloned();
    let new_asset: Option<MicAsset> = new_id.and_then(|id| inventory.get(id)).cloned();
    let note = mic_swap_note_text(&entry.name, old_asset.as_ref(), new_asset.as_ref());
    entry.mic_link = new_id;
    Some(note)
}

/// The latency loopback test blocks its thread for ~300ms and must not race
/// the engine tick thread's reads/writes on the audio rings (see
/// `mictrace_server::latency::run_loopback_test`'s doc comment), so it runs
/// on a dedicated background thread; `update()` polls this each frame rather
/// than calling it inline from the button handler, which would freeze the
/// whole UI for the duration of the test.
enum LatencyTestState {
    Idle,
    Running,
    Done(Option<LatencyResult>),
}

/// Same "background thread + polled state" pattern as [`LatencyTestState`],
/// for the same reason: building this session's replay rings
/// (`create_replay_rings`, one multi-million-element allocation per channel)
/// is the one part of starting audio that can't be made instant, even
/// parallelized across cores (see `build_replay_rings_parallel`'s doc
/// comment). Running it inline in the "Start audio" click handler would
/// still freeze `update()` for however long that takes; this way the button
/// can flip to a disabled "Starting…" label on the very next frame instead.
enum AudioStartState {
    Idle,
    Starting,
    Done {
        replay_writers: Vec<Option<ReplayWriter>>,
        replay: ReplayStore,
        replay_ram_bytes: u64,
    },
}

/// Held between `start_audio` kicking off the background replay-ring build
/// and `poll_audio_start` picking up its result: everything needed to finish
/// the session once the rings are ready, computed up front on the UI thread
/// since it's all cheap. `host` in particular *must* stay put — `capture`'s
/// underlying cpal `Stream`s are thread-affine (see `capture::start`'s doc
/// comment) and this struct only ever lives on the UI thread, so that's
/// satisfied by construction; only the (`Send`) replay-ring build result
/// crosses into the background thread.
struct PendingAudioStart {
    host: CaptureHost,
    channel_count: usize,
    sample_rate: u32,
    block_len: usize,
    replay_window_secs_u32: u32,
    replay_low_memory: bool,
}

/// Diagnostics' counters/tick-load, refreshed at most every
/// `DIAGNOSTICS_REFRESH_INTERVAL` — see that const's doc comment for why.
#[derive(Clone, Copy)]
struct DiagnosticsStats {
    input_xruns: u64,
    /// Combined clock-slip total (`output_drops + output_duplicates`) — see
    /// those fields' doc comments for the direction split
    /// `OutputRings::drops`/`duplicates` exist to make diagnosable.
    output_slips: u64,
    /// Output ring backing up (dropped a frame) — device draining slower
    /// than fed, or the input device running fast.
    output_drops: u64,
    /// Output ring running dry (duplicated a frame) — device draining
    /// faster than fed, or the input device running slow. A combined
    /// `output_slips` total alone can't tell these two opposite root causes
    /// apart (TODO.md's X.22 field run: 14658 slips over 2h, ~42ppm,
    /// plausible ordinary drift either way — but which way was invisible).
    output_duplicates: u64,
    output_underruns: u64,
    /// The I/O buffer size cpal actually negotiated for each stream, in
    /// frames (spec/05 §5.9's "Buffer size" readout — `None` when the
    /// device didn't report a supported range) — lets an operator confirm
    /// what Settings→Audio's Auto/manual choice actually landed on.
    input_buffer_frames: Option<u32>,
    output_buffer_frames: Option<u32>,
    tick_load_fraction: f32,
    tick_load_last_duration: Duration,
    /// Peak/average/percentile/over-budget tick-load stats (TODO X.25) —
    /// see `engine_thread::TickLoad`'s own doc comment for why a single
    /// instantaneous sample (the two fields above) can't catch a transient
    /// stall: a field run showed 1% average tick load with 5304 input
    /// xruns and the input ring peaked at 97% occupancy, and nothing in the
    /// old readout could show it. Percentiles are approximate (bucketed —
    /// see `TickLoad::percentile_duration`); everything else is exact.
    tick_load_peak: Duration,
    tick_load_average: Duration,
    tick_load_p50: Option<Duration>,
    tick_load_p99: Option<Duration>,
    tick_load_p999: Option<Duration>,
    tick_load_over_budget_count: u64,
    tick_load_tick_count: u64,
    /// Scheduling-deficit ("forgiveness branch") counters (TODO X.37) — how
    /// many times the tick loop's `next_tick = now` branch fired since the
    /// last reset, and how much schedule it discarded. See
    /// `tick_load_deficit_line`'s doc comment for why this is distinct from
    /// `tick_load_over_budget_count` above.
    tick_load_deficit_count: u64,
    tick_load_deficit_cumulative: Duration,
    tick_load_deficit_max: Duration,
    /// Session-cumulative seconds during which at least one client was
    /// connected (TODO X.39), including the currently-open span if a client
    /// is connected right now. Accumulated registry-side
    /// (`ClientRegistry::connected_seconds`, `mictrace-server`'s
    /// `net/registry.rs`) from connect/disconnect events, never sampled
    /// here — see `client_connected_line`'s doc comment for why this exists
    /// (X.29(q)'s gap) and what it answers (X.29(p)'s broadcast-lock
    /// contention window). `0.0` when no client has ever connected this
    /// session, including when networking itself is disabled or no audio
    /// session is running.
    client_connected_seconds: f64,
    /// High-water mark of concurrently connected clients since the last
    /// reset (or session start) — falls out of the same registry-side
    /// bookkeeping as `client_connected_seconds` for free (TODO X.39).
    client_peak_concurrent: u64,
    /// Total replay RAM occupied by this session's rings (spec/01 §memory
    /// budget, M2.2).
    replay_ram_bytes: u64,
    /// M2.8's low-memory guard: set at session start if the window×channel
    /// ask exceeded available system RAM.
    replay_low_memory: bool,
    /// Lowest-numbered unpatched device input, if any — the one the latency
    /// test will use for its loopback cable.
    spare_input: Option<u16>,
    /// Current worst-case patched-input-ring occupancy (0.0 = empty, 1.0 =
    /// full/dropping) — see `patched_input_occupancy_frac`'s doc comment for
    /// why this matters beyond the cumulative xrun counter.
    input_occupancy_frac: f32,
    /// Peak occupancy seen since the last "Reset stats" click (or session
    /// start). Persists even after the value that caused it has since
    /// drained back down, so a transient spike that self-corrects still
    /// shows up here.
    input_occupancy_peak_frac: f32,
    /// Input-ring drift-correction activity (TODO X.22), snapshotted from
    /// `DriftStats`. Surfaced because a correction pass removes one sample
    /// per tick from every drained ring — resampled away since TODO X.27,
    /// not discarded, but still worth an operator being able to see — so
    /// "was the engine re-centring when FD fired?" is a question an operator
    /// (or whoever they send a diagnostics dump to) has to be able to answer.
    drift_passes: u64,
    drift_samples_discarded: u64,
    drift_last_pass_samples: u64,
    /// Engine-clock sample time the last completed pass ended — the same
    /// clock alerts and the timeline use, which is what makes a pass
    /// correlatable rather than merely countable. `None` before any pass.
    drift_last_pass_end: Option<u64>,
    drift_correcting: bool,
    /// Needed to render the sample counts above as seconds/timecode.
    sample_rate: u32,
    /// How long the *current audio session* has been running, in raw
    /// samples on the engine clock (TODO X.28) — the exact same quantity
    /// `drift_last_pass_end` is stamped with, kept as raw samples (not a
    /// pre-formatted `Duration`) so it renders through `format_engine_clock`
    /// identically to every other engine-clock timestamp in this panel.
    /// Every counter in this struct above except `input_occupancy_peak_frac`
    /// (which can span a "Reset stats" click, not the whole session) is
    /// session-scoped, so this is their shared denominator — without it, an
    /// xrun/drift/tick count in a diagnostics dump has no rate (xruns/sec,
    /// ppm drift) computable from the dump alone. See
    /// `session_uptime_line`'s doc comment for the field-run gap this
    /// closed.
    session_uptime_samples: u64,
}

/// Diagnostics' client-mode section (TODO M4.8, design decision:
/// "Diagnostics window in client mode: connection state, server name/addr,
/// RTT stats, estimated server clock, jitter-buffer stats (concealments/
/// late/depth — M4.10's '< 1 conceal/min' needs this visible), desync
/// flag, mDNS N/A"). Snapshotted on `update()`'s side (same convention as
/// `DiagnosticsStats`/`network_clients`/etc.) since the viewport's own
/// closure can't call `&mut self` methods.
#[derive(Debug, Clone)]
struct ClientDiagnosticsVm {
    /// `connect_window::status_line`'s formatting, reused verbatim.
    status_line: String,
    rtt: Option<mictrace_server::net::clock_sync::RttStats>,
    jitter: mictrace_server::net::jitter::JitterStats,
    /// Set once the mirror's computed state hash disagrees with the
    /// server's periodic broadcast (spec/03's state-hash desync check,
    /// TODO M4.5) — the reconnect supervisor already treats this as an
    /// unexpected-end-and-retry condition (TODO M4.8's epoch handling), so
    /// in practice this reads `true` only for the brief instant before
    /// that reconnect lands.
    desynced: bool,
    /// `ClockSync::server_clock_now_live` — `None` before the first `Pong`
    /// of the *current* connection attempt lands.
    estimated_server_clock: Option<u64>,
    output_open: bool,
    output_error: Option<String>,
}

fn client_diagnostics_snapshot(
    session: &mictrace_server::net::client_session::ClientSession,
    output_open: bool,
    output_error: Option<String>,
) -> ClientDiagnosticsVm {
    let state = session.state();
    let sample_rate = match &state {
        mictrace_server::net::client_session::ClientSessionState::Connected {
            sample_rate, ..
        } => Some(*sample_rate),
        _ => None,
    };
    let clock_sync = session.clock_sync();
    ClientDiagnosticsVm {
        status_line: crate::connect_window::status_line(Some(&state)),
        rtt: clock_sync.rtt_stats(),
        jitter: session.audio_stats(),
        desynced: session.mirror().is_some_and(|m| m.desynced),
        estimated_server_clock: sample_rate.and_then(|sr| clock_sync.server_clock_now_live(sr)),
        output_open,
        output_error,
    }
}

/// Diagnostics' "I/O buffer size" readout (spec/05 §5.9): what cpal actually
/// negotiated, distinct from device's own unreported default when
/// `request_buffer_size` had to leave `BufferSize::Default` in place.
fn buffer_frames_label(frames: Option<u32>) -> String {
    match frames {
        Some(f) => format!("{f} frames"),
        None => "device default".to_string(),
    }
}

/// The three-colour `[inactive, hovered, active]` array every solid
/// semantic-fill toolbar toggle below wants: `base` at rest, lifted toward
/// `label` on hover/press — the same technique `md3::filled_button` uses
/// for [`theme::PRIMARY`]/[`theme::ON_PRIMARY`], generalised to whatever
/// state colour a toolbar toggle is keyed on (`theme::DANGER`/`theme::OK`/
/// `theme::ACCENT`). Kept local to `app.rs` since these toggles (X.39 stage
/// 4) aren't one of `md3.rs`'s five button-emphasis variants — see
/// `md3::variant_button`'s doc comment.
fn filled_toggle_colors(base: egui::Color32, label: egui::Color32) -> [egui::Color32; 3] {
    [
        base,
        theme::mix(base, label, theme::STATE_HOVER),
        theme::mix(base, label, theme::STATE_PRESSED),
    ]
}

/// The stock inactive/hovered/active fill triple, for a toolbar toggle's
/// "off" state — see `plain_variant_button`'s doc comment for why this has
/// to be reproduced through `md3::variant_button` rather than reached via a
/// plain `ui.button()`.
///
/// Read off `ui.visuals()` rather than a fixed const: `theme::apply` writes
/// exactly these three fills into `widgets.{inactive,hovered,active}`, and
/// which ladder they resolve from depends on `theme::Options::extra_dark` —
/// a compile-time literal would be wrong under extra-dark mode.
fn plain_button_colors(ui: &egui::Ui) -> [egui::Color32; 3] {
    let w = &ui.visuals().widgets;
    [w.inactive.bg_fill, w.hovered.bg_fill, w.active.bg_fill]
}

/// A toolbar toggle's "off" state, styled to look exactly like a stock
/// `ui.button()` (same fills as `theme::apply`'s `visuals.widgets` block)
/// but built through `md3::variant_button` like every other state the same
/// button can be in.
///
/// This isn't cosmetic. `solo_button`/`settings_button`/`mic_check_button`/
/// `alerts_button` used to fall back to a bare `ui.button(label)` for their
/// "off" state and only reach for `md3::variant_button` once they had a
/// colour to show — cheaper-looking code, since the off state doesn't need
/// per-state fills. But `variant_button` renders its `Button` inside a
/// `ui.scope()`, and `ui.button()` doesn't: switching between the two across
/// a state toggle changes the *egui id* of the widget occupying that exact
/// toolbar rect, even though nothing about its position or size moves. The
/// central-panel comment above (`render_root`'s explicit id, X.46) and
/// `opening_a_sidebar_does_not_renumber_widget_ids` cover the same failure
/// mode one level up (a *sibling* count changing renumbers every widget
/// after it); this is the single-widget version of it — one control
/// silently changing its own id on every click, dropping whatever egui
/// keyed on it (hover/press animation state, in-progress focus) and, in a
/// debug build, painting the toolbar's ⚙ Settings cog with
/// `Style::debug.warn_if_rect_changes_id`'s 2px red rect on every open *and*
/// close (reported against this exact button). Going through
/// `variant_button` unconditionally, for every state, keeps the widget's
/// shape — and so its id — identical across the toggle; only the fill
/// array changes.
fn plain_variant_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    md3::variant_button(ui, label, plain_button_colors(ui), None, theme::TEXT)
}

/// Start/Stop audio (spec/05 §5.1's transport strip). Always shown in its
/// "on" colour when it's shown at all — Stop is danger-red the moment
/// audio is running, Start is OK-green the moment it isn't — so there is
/// no separate active/inactive rendering to model, unlike `solo_button`/
/// `mic_check_button` below. Goes through `md3::variant_button` (never
/// `Button::fill()`) purely so the fill lifts toward the label on hover
/// instead of staying one flat colour across every state — see
/// `md3.rs`'s header comment on why a plain `.fill()` is a hover-feedback
/// regression, separate from the footprint bug `.stroke()` causes.
fn start_stop_button(ui: &mut egui::Ui, label: &str, base: egui::Color32) -> egui::Response {
    md3::variant_button(
        ui,
        label,
        filled_toggle_colors(base, theme::BG_APP),
        None,
        theme::BG_APP,
    )
}

/// The toolbar's Solo-mode arm button (spec/05 §5.2). Three visual states:
/// armed (solid `ACCENT` fill), selection-lives-on-but-unarmed (an
/// `ACCENT` outline with no fill), and plain. The middle state used to be
/// built with `Button::stroke()`, which is the exact bug X.38 and
/// `md3.rs`'s module doc are about — an outline applied after egui has
/// already computed the frame's margin from the *previous* state's stroke
/// width, so the footprint became state-dependent. `md3::variant_button`'s
/// scoped `Style` mutation keeps the outline's width constant across every
/// state instead.
///
/// Extracted so `solo_button_footprint_does_not_move_on_hover` can measure
/// the real widget — the same reason the toolbar's old Connect button (now
/// a menu item, TODO X.46) used to be extracted too.
fn solo_button(ui: &mut egui::Ui, armed: bool, solo_count: usize) -> egui::Response {
    let label = if solo_count > 0 {
        format!("Solo  {solo_count}")
    } else {
        "Solo".to_string()
    };
    if armed {
        md3::variant_button(
            ui,
            label,
            filled_toggle_colors(theme::ACCENT, theme::BG_APP),
            None,
            theme::BG_APP,
        )
    } else if solo_count > 0 {
        // Not armed, but something *is* audible — the selection outlives
        // the mode (spec/05 §5.2), so the button keeps saying so via an
        // outline rather than competing with the armed state's solid fill.
        md3::variant_button(
            ui,
            label,
            [
                egui::Color32::TRANSPARENT,
                theme::mix(
                    patchbay_ui::theme::surface_container(ui.visuals()),
                    theme::ACCENT,
                    theme::STATE_HOVER,
                ),
                theme::mix(
                    patchbay_ui::theme::surface_container(ui.visuals()),
                    theme::ACCENT,
                    theme::STATE_PRESSED,
                ),
            ],
            Some((1.0, theme::ACCENT)),
            theme::TEXT,
        )
    } else {
        plain_variant_button(ui, label)
    }
}

/// The toolbar's Mic Check mode toggle (spec/05 §5.6): solid OK-green while
/// active, a plain button otherwise. Same `md3::variant_button` reasoning
/// as `start_stop_button` — the active fill needs to lift on hover instead
/// of staying flat, which `Button::fill()` can't do.
fn mic_check_button(ui: &mut egui::Ui, active: bool) -> egui::Response {
    if active {
        md3::variant_button(
            ui,
            "Mic check",
            filled_toggle_colors(theme::OK, theme::BG_APP),
            None,
            theme::BG_APP,
        )
    } else {
        plain_variant_button(ui, "Mic check")
    }
}

/// The toolbar's Alerts button, carrying its badge count as fill (spec/05
/// §5.8): solid danger-red once anything is unacknowledged, a dimmed label
/// on the plain button otherwise. The inactive label stays an explicit
/// `RichText` colour (`TEXT_DIM`, not the theme's overridden default
/// `TEXT`) so a quiet Alerts button still reads as less urgent than an
/// active one — that's a label-colour choice, not a `Button::fill()`/
/// `::stroke()` override, so it carries none of the footprint/hover-feedback
/// risk those do.
fn alerts_button(ui: &mut egui::Ui, badge: usize) -> egui::Response {
    let label = if badge > 0 {
        format!("Alerts  {badge}")
    } else {
        "Alerts".to_string()
    };
    if badge > 0 {
        md3::variant_button(
            ui,
            label,
            filled_toggle_colors(theme::DANGER, theme::BG_APP),
            None,
            theme::BG_APP,
        )
    } else {
        md3::variant_button(ui, label, plain_button_colors(ui), None, theme::TEXT_DIM)
    }
}

/// The toolbar's ⚙ Settings button (TODO X.46) — replaces the old text
/// "Settings" button now that Groups/Notebook/Actors/Patch/Connect/
/// Diagnostics moved to the menu bar (Show/Window, `app_menu.rs`) and
/// Settings is the one window-opener still worth a hand landing on mid-show
/// (audio device swaps, alert threshold tweaks). U+2699 ⚙ is present in the
/// vendored DejaVu Sans Mono (`theme::install_fonts` prepends it to both
/// egui families, X.44) — no tofu, no font work.
///
/// Same active/inactive shape as `mic_check_button`: lifts to a lit fill
/// while the Settings window is open, plain at rest — through
/// `md3::variant_button_sized` in *both* states (`plain_variant_button`'s
/// doc comment: a bare `ui.button()` for the rest state used to change this
/// button's egui id on every open/close, flashing the debug build's red
/// "id changed" rect right on the cog), never `Button::stroke()`
/// (`connect_button`'s old doc comment, now only living in git history, has
/// the footprint-jitter mechanism this still avoids). Square 28px-tall
/// footprint (`min_size(vec2(28.0, 0.0))`), matching the density −/+
/// steppers this button shares its toolbar row with, rather than MD3's
/// 48×32 floor sized for a text label.
///
/// The lit fill is a neutral raised surface (`patchbay_ui::theme::surface_container_high`/
/// `ON_SURFACE`), not one of the toolbar's semantic colours (`ACCENT`/`OK`/
/// `DANGER`) — "Settings is open" carries no urgency of its own, and
/// `ACCENT` specifically is reserved for "this channel is in my ears"
/// (`theme::PRIMARY`'s doc comment on the X.45 split); reusing it here would
/// blur that signal.
fn settings_button(ui: &mut egui::Ui, open: bool) -> egui::Response {
    let resp = if open {
        md3::variant_button_sized(
            ui,
            "⚙",
            filled_toggle_colors(
                patchbay_ui::theme::surface_container_high(ui.visuals()),
                theme::ON_SURFACE,
            ),
            None,
            theme::ON_SURFACE,
            egui::vec2(28.0, 0.0),
        )
    } else {
        md3::variant_button_sized(
            ui,
            "⚙",
            plain_button_colors(ui),
            None,
            theme::TEXT,
            egui::vec2(28.0, 0.0),
        )
    };
    // An icon-only button's AccessKit name would otherwise be the glyph
    // itself — spec/05 §5.10 wants labels added as widgets land, not
    // retrofitted.
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "Settings")
    });
    resp
}

/// Renders `history` (oldest → newest, values in `0.0..=1.0`) as a small
/// filled sparkline — a coarse but immediate "is a backlog building and
/// staying elevated" view that a bare cumulative xrun counter can't give
/// (see `patched_input_occupancy_frac`'s doc comment). No plotting crate in
/// this dependency-light desktop app; a hand-rolled polyline is simpler than
/// pulling one in for a single sparkline.
fn draw_occupancy_sparkline(ui: &mut egui::Ui, history: &[f32]) {
    let height = 28.0;
    let width = ui.available_width().max(1.0);
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    if history.len() < 2 {
        return;
    }
    let points: Vec<egui::Pos2> = history
        .iter()
        .enumerate()
        .map(|(i, &frac)| {
            let x = rect.left() + (i as f32 / (history.len() - 1) as f32) * rect.width();
            let y = rect.bottom() - frac.clamp(0.0, 1.0) * rect.height();
            egui::pos2(x, y)
        })
        .collect();
    painter.add(egui::Shape::line(
        points,
        egui::Stroke::new(1.5, theme::OCCUPANCY_SPARKLINE),
    ));
}

/// Sums `overruns()` only across device inputs `patch` currently has a
/// channel mapped to, restricted further to entries whose `channel` is
/// actually inside `0..channel_count`. An unpatched input (e.g. the latency
/// test's spare loopback channel) has no consumer — the engine tick thread
/// only drains rings a logical channel maps to — so it overflows continuously
/// by design, not because anything is actually wrong. Counting it toward
/// "xruns" would make the M1.12 zero-xruns bar unmeetable the moment any
/// input is intentionally left unpatched, which is exactly what happened
/// before this was fixed (`rings[i]` indexes by raw device input, matching
/// `Patch`'s `device_input` field directly — no channel-id translation
/// needed here).
///
/// `channel_count` bound: `Patch::ensure_default_mapping` is grow-only and
/// `resize_channels_for_device` resizes the channel grid without touching the
/// patch, so whenever the active channel count *shrinks* (Settings→Audio's
/// "Active input channels" cap lowered, a device swap to fewer inputs, or a
/// show file carrying a larger patch than the current device exposes), the
/// patch can retain entries whose `channel` is `>= channel_count`. The engine
/// tick loop (`engine_thread.rs`'s `for ch in 0..channel_count` fan-out) never
/// asks the patch for those channels, so their device ring is never drained —
/// exactly the same "no consumer" situation an unpatched input is in, just
/// reached through a different path (a stale patch entry instead of no entry
/// at all). Without this bound, such a ring overflows at the full sample rate
/// for the rest of the session and this counter climbs without bound (a real
/// 3-hour/38-channel show hit ~7x the physical per-ring overflow ceiling this
/// way). `channel_count` must be the same value passed to the engine thread
/// as its own `channel_count` — anything else would disagree with which
/// rings the tick loop is actually draining.
fn patched_input_xruns(rings: &[Arc<SampleRing>], patch: &Patch, channel_count: usize) -> u64 {
    let drained_inputs: HashSet<u16> = patch
        .entries()
        .iter()
        .filter(|e| (e.channel as usize) < channel_count)
        .map(|e| e.device_input)
        .collect();
    rings
        .iter()
        .enumerate()
        .filter(|(i, _)| drained_inputs.contains(&(*i as u16)))
        .map(|(_, r)| r.overruns())
        .sum()
}

/// Worst-case (highest) occupancy fraction across patched input rings —
/// same "only count what's actually monitored" filtering as
/// `patched_input_xruns`, for the same reason (an intentionally unpatched
/// spare input has no consumer and sits permanently full by design), *and*
/// the same `channel_count` bound `patched_input_xruns` applies (see that
/// function's doc comment for why a patch entry with `channel >=
/// channel_count` is a stale, un-drained entry rather than a live one). `0.0`
/// with nothing patched.
///
/// The `channel_count` bound matters even more here than for the xrun sum:
/// this uses `fold(0.0, f32::max)`, so a *single* stale ring — left at 100%
/// forever because nothing ever drains it — pins the whole readout at 100%
/// regardless of how healthy every real channel is, which would make the
/// occupancy sparkline useless for spotting an actual backlog on the
/// channels that matter.
///
/// This exists because the tick loop only ever pops one fixed-size block per
/// tick (`tick.rs::run_with`'s `ring.pop_into(buf)`), so backlog accumulates
/// rather than being drained faster than it arrived. `InputDriftCompensator`
/// (X.8) now walks that backlog back down once it passes the high watermark,
/// so occupancy no longer sticks wherever drift or a stall left it until the
/// stream is restarted — but surfacing occupancy (current + history, see
/// `OccupancyHistory`) is still what makes a backlog visible while it builds,
/// and the cumulative xrun counter alone only tells you about one *once it
/// overflows the ring*, not that a smaller, still-elevated backlog is quietly
/// sitting there. The drift-correction counters (X.22) are the other half:
/// they say how much the compensator had to remove (resampled away since
/// TODO X.27) to get occupancy back.
fn patched_input_occupancy_frac(
    rings: &[Arc<SampleRing>],
    patch: &Patch,
    channel_count: usize,
) -> f32 {
    let drained_inputs: HashSet<u16> = patch
        .entries()
        .iter()
        .filter(|e| (e.channel as usize) < channel_count)
        .map(|e| e.device_input)
        .collect();
    rings
        .iter()
        .enumerate()
        .filter(|(i, _)| drained_inputs.contains(&(*i as u16)))
        .map(|(_, r)| r.len() as f32 / r.capacity() as f32)
        .fold(0.0_f32, f32::max)
}

/// ~20 minutes of history at `DIAGNOSTICS_REFRESH_INTERVAL` (250ms) — enough
/// to still show a contention-induced backlog after the operator notices the
/// xrun counter moved and switches over to look, without growing unbounded
/// over an hours-long session.
const OCCUPANCY_HISTORY_CAPACITY: usize = 4800;

/// Plain-text Diagnostics dump for the "Copy" button (TODO X.22). Exists
/// because the realistic support path is a tech on site pasting this into a
/// message, not screenshotting a scrolling panel — and a screenshot loses the
/// log lines, which is where the drift-pass history actually lives.
///
/// Deliberately rebuilt from the same snapshot the panel renders rather than
/// scraped from the widgets: egui is immediate-mode, so there is no retained
/// widget tree to walk, and duplicating a handful of `format!`s is cheaper
/// than the machinery that would avoid it.
fn diagnostics_report(
    stats: Option<&DiagnosticsStats>,
    process_ram_bytes: Option<u64>,
    app_uptime: Duration,
    log_lines: &[String],
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "mictrace {} ({} build)",
        crate::version::VERSION,
        crate::version::BUILD_KIND
    );
    // App uptime sits right next to the RAM figure it's the denominator
    // for — see `session_uptime_line`'s doc comment for why this pairing
    // matters (TODO X.28): without it, RSS has no duration to be read
    // against, and it's easy to mistake it for the (usually shorter, and
    // differently-scoped) audio session's own denominator below.
    match process_ram_bytes {
        Some(bytes) => {
            let _ = writeln!(
                out,
                "App RAM (RSS): {:.1} MB   ·   App uptime: {} (process lifetime)",
                bytes as f64 / 1e6,
                format_duration_hms(app_uptime),
            );
        }
        None => {
            let _ = writeln!(
                out,
                "App RAM (RSS): unavailable   ·   App uptime: {} (process lifetime)",
                format_duration_hms(app_uptime),
            );
        }
    }
    match stats {
        None => {
            let _ = writeln!(out, "Audio not running.");
        }
        Some(stats) => {
            // Session-lifetime denominator for every counter below —
            // deliberately printed first in this branch so it reads as the
            // header for "everything from here down is per-session, not
            // per-process" (see `session_uptime_line`'s doc comment).
            let _ = writeln!(out, "{} (session lifetime)", session_uptime_line(stats));
            let _ = writeln!(out, "Input xruns: {}", stats.input_xruns);
            let _ = writeln!(
                out,
                "Input ring occupancy: {:.0}% (peak {:.0}%)",
                stats.input_occupancy_frac * 100.0,
                stats.input_occupancy_peak_frac * 100.0,
            );
            let _ = writeln!(
                out,
                "I/O buffer size: in {} / out {}",
                buffer_frames_label(stats.input_buffer_frames),
                buffer_frames_label(stats.output_buffer_frames),
            );
            let _ = writeln!(
                out,
                "Output clock slips: {} (drop {} / dup {})   underruns: {}",
                stats.output_slips,
                stats.output_drops,
                stats.output_duplicates,
                stats.output_underruns
            );
            let _ = writeln!(
                out,
                "Tick load: {:.0}% ({:.2} ms / 5 ms budget)",
                stats.tick_load_fraction * 100.0,
                stats.tick_load_last_duration.as_secs_f32() * 1000.0,
            );
            let _ = writeln!(out, "  {}", tick_load_percentiles_line(stats));
            let _ = writeln!(out, "  {}", tick_load_over_budget_line(stats));
            let _ = writeln!(out, "  {}", tick_load_deficit_line(stats));
            let _ = writeln!(out, "{}", client_connected_line(stats));
            let _ = writeln!(out, "{}", drift_summary_line(stats));
            if let Some(detail) = drift_detail_line(stats) {
                let _ = writeln!(out, "  {detail}");
            }
            if stats.drift_correcting {
                let _ = writeln!(out, "  (correcting right now)");
            }
            let _ = writeln!(
                out,
                "Replay RAM: {:.1} MB{}",
                stats.replay_ram_bytes as f64 / 1e6,
                if stats.replay_low_memory {
                    "  [LOW MEMORY at startup — some channels may have lost replay]"
                } else {
                    ""
                },
            );
            let _ = writeln!(out, "Sample rate: {} Hz", stats.sample_rate);
        }
    }
    if !log_lines.is_empty() {
        let _ = writeln!(out, "\n--- log ({} lines) ---", log_lines.len());
        for line in log_lines {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

/// Diagnostics' one-line drift-correction summary (TODO X.22). Reads as
/// "nothing has happened" when nothing has, rather than three zeroes an
/// operator has to interpret.
fn drift_summary_line(stats: &DiagnosticsStats) -> String {
    if stats.drift_passes == 0 && !stats.drift_correcting {
        return "Input drift corrections: none this session".to_string();
    }
    let seconds = stats.drift_samples_discarded as f32 / stats.sample_rate.max(1) as f32;
    format!(
        "Input drift corrections: {} pass{} · {} samples resampled ({:.1}s of latency recovered)",
        stats.drift_passes,
        if stats.drift_passes == 1 { "" } else { "es" },
        stats.drift_samples_discarded,
        seconds,
    )
}

/// The correlation line: when the last pass ended, on the engine clock alerts
/// and the timeline share. `None` before any pass completes, so the summary
/// line stands alone rather than being followed by an em dash and nothing.
fn drift_detail_line(stats: &DiagnosticsStats) -> Option<String> {
    let end = stats.drift_last_pass_end?;
    Some(format!(
        "Last pass ended {} (engine clock) · {} samples. Passes resample real captured \
         audio (Catmull-Rom cubic, TODO X.27), one sample removed per 5ms tick — worth \
         checking against FD alerts near that time.",
        format_engine_clock(end, stats.sample_rate),
        stats.drift_last_pass_samples,
    ))
}

/// Engine-clock sample count rendered as `HH:MM:SS.mmm` since engine start —
/// the form an operator can line up against alert and timeline times, which
/// are keyed to the same clock (`transport.rs`). Used for the drift-pass
/// readout and log line (TODO X.22).
fn format_engine_clock(samples: u64, sample_rate: u32) -> String {
    let total_ms = samples.saturating_mul(1000) / u64::from(sample_rate.max(1));
    let (ms, total_s) = (total_ms % 1000, total_ms / 1000);
    let (s, total_m) = (total_s % 60, total_s / 60);
    let (m, h) = (total_m % 60, total_m / 60);
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// Wall-clock `Duration` rendered as `HH:MM:SS` — the App-uptime counterpart
/// to `format_engine_clock` (TODO X.28). Whole seconds only: this is a
/// process-lifetime readout ("how long has mictrace been open"), not
/// something anyone lines up against a sample-accurate alert time, so
/// `format_engine_clock`'s millisecond precision would be false precision
/// here.
fn format_duration_hms(d: Duration) -> String {
    let total_s = d.as_secs();
    let (s, total_m) = (total_s % 60, total_s / 60);
    let (m, h) = (total_m % 60, total_m / 60);
    format!("{h:02}:{m:02}:{s:02}")
}

/// Diagnostics' session-vs-process uptime line (TODO X.28). A real 6h app
/// run containing a ~2h show produced a dump with `App RAM (RSS)` (an
/// app-lifetime figure) sitting directly above xrun/drift/tick-load counters
/// (session-lifetime figures) with no duration given for *either* — every
/// rate anyone might compute from the dump (xruns/sec, ppm drift, percent
/// over budget) was unrecoverable guesswork unless the two counters happened
/// to bracket a loggable event (that dump's drift rate was only recoverable
/// because two drift-pass timestamps happened to be far enough apart to
/// difference). This line exists so a diagnostics dump is self-contained:
/// `session_uptime_samples` is on the same engine clock `drift_last_pass_end`
/// already used (so it costs nothing extra to read, just needed surfacing),
/// and app uptime is computed by the caller from `MictraceApp::process_start`
/// (the process-lifetime denominator, same span `App RAM (RSS)` belongs to).
fn session_uptime_line(stats: &DiagnosticsStats) -> String {
    format!(
        "Audio session uptime: {}",
        format_engine_clock(stats.session_uptime_samples, stats.sample_rate)
    )
}

/// Renders a duration in milliseconds to two decimal places, or an em dash
/// if there's no reading yet (`TickLoad::percentile_duration` returns `None`
/// before any tick has been recorded — a brief window right after audio
/// starts).
fn tick_load_ms(duration: Option<Duration>) -> String {
    match duration {
        Some(d) => format!("{:.2} ms", d.as_secs_f64() * 1000.0),
        None => "—".to_string(),
    }
}

/// Tick load's avg/percentile/peak detail line (TODO X.25). Sits under the
/// existing instantaneous "Tick load: N% (x ms / 5ms budget)" line — that
/// one line was all Diagnostics had before, and a single instantaneous
/// sample can't distinguish a healthy session from one with rare
/// multi-millisecond stalls (a field run read 1% average tick load with
/// 5304 input xruns and the input ring at 97% peak occupancy — nothing in
/// the old readout could show it). Percentiles come from `TickLoad`'s
/// fixed-size log-scale histogram and are approximate — labelled as such
/// here rather than presented as a precise measurement; see
/// `TickLoad::percentile_duration`'s doc comment for the bucket-boundary
/// error bound.
fn tick_load_percentiles_line(stats: &DiagnosticsStats) -> String {
    format!(
        "avg {} · p50 {} · p99 {} · p99.9 {} · peak {}  (percentiles approximate)",
        tick_load_ms(Some(stats.tick_load_average)),
        tick_load_ms(stats.tick_load_p50),
        tick_load_ms(stats.tick_load_p99),
        tick_load_ms(stats.tick_load_p999),
        tick_load_ms(Some(stats.tick_load_peak)),
    )
}

/// Tick load's exact over-budget rate (TODO X.25). Kept exact and computed
/// directly by `TickLoad::record`, never derived from the percentile
/// histogram above (bucket boundaries don't land on exactly the 5ms budget,
/// so a histogram-derived count would only be approximate) — this is the
/// headline actionable number, a bare count would be meaningless without
/// its denominator.
fn tick_load_over_budget_line(stats: &DiagnosticsStats) -> String {
    let rate = if stats.tick_load_tick_count > 0 {
        stats.tick_load_over_budget_count as f64 / stats.tick_load_tick_count as f64 * 100.0
    } else {
        0.0
    };
    format!(
        "Ticks over budget: {} / {} ({:.3}%)",
        stats.tick_load_over_budget_count, stats.tick_load_tick_count, rate
    )
}

/// Tick load's scheduling-deficit ("forgiveness branch") line (TODO X.37):
/// how many times the tick loop's `next_tick = now` branch fired since the
/// last reset, and how much schedule it discarded (cumulative and worst
/// single hit).
///
/// **Read this against `tick_load_over_budget_line` above — the difference
/// between the two is the diagnostic, not either one alone.** Since X.37
/// moved `TickLoad::record` to the bottom of the loop, over-budget counts
/// ticks whose *measured work* exceeded `TICK_INTERVAL`, while this counts
/// deadlines missed in *total wall-clock time*. `next_tick` advances by
/// exactly one interval per iteration and the loop sleeps until it, so
/// there is no accumulated slack to absorb an overrun: in steady state a
/// tick that genuinely runs long fires both counters together.
///
/// A deficit **without** a matching over-budget tick is therefore the
/// interesting case — it means the wall clock advanced past the deadline
/// while the measured work did not, i.e. time vanished somewhere outside
/// this thread's own processing: scheduler preemption, sleep overshoot, or
/// a lock held by another thread. That is precisely the "the tick's own
/// work is fast, so something is *blocking* the thread" signature TODO.md's
/// X.29(a) is hunting, and it is the one thing the load histogram cannot
/// show no matter where `record` sits. See X.29(m)/X.23 for why this needed
/// a direct counter.
fn tick_load_deficit_line(stats: &DiagnosticsStats) -> String {
    format!(
        "Scheduling deficit (forgiven): {} tick{} · {} discarded (max {})",
        stats.tick_load_deficit_count,
        if stats.tick_load_deficit_count == 1 {
            ""
        } else {
            "s"
        },
        tick_load_ms(Some(stats.tick_load_deficit_cumulative)),
        tick_load_ms(Some(stats.tick_load_deficit_max)),
    )
}

/// Diagnostics' session-cumulative "at least one client connected" line
/// (TODO X.39) — the direct answer to X.29(q)'s residual gap: a dump could
/// prove a client *was* connected at dump time (an untimestamped log line
/// with no matching disconnect) but couldn't bound *how long* any client
/// had been connected across the session. That matters because X.29(p)
/// established `net/broadcast.rs`'s 30 Hz/1 Hz/30 Hz `LatestMeters`/
/// `LatestTimeline`/`LatestWaveforms` arms all gate on
/// `ClientRegistry::is_empty()` and only run while at least one client is
/// connected — so this line *is* "how long was that contention path
/// active," in seconds, computable directly from a dump rather than
/// reconstructed from log-ring guesswork.
///
/// **How to read it:** compare against `session_uptime_line` above it — the
/// fraction of the session this duration covers is an upper bound on how
/// much of the session ran with the broadcast locks live (an upper bound,
/// not exact, because a connected-but-idle client still gates those arms
/// open the whole time it's connected — X.29(p)'s "no" answer to whether
/// client activity, as opposed to mere presence, drives this path).
/// Accumulated registry-side (`ClientRegistry`'s `ConnectedTime`, driven by
/// connect/disconnect events on `net::connection`'s per-connection tasks),
/// never sampled on a UI timer and never derived from the log ring — so,
/// unlike TODO X.38's pre-fix occupancy peak, this is correct whether or
/// not the Diagnostics panel has ever been opened or a frame ever painted.
/// Peak concurrent clients falls out of the same bookkeeping for free.
///
/// Reads `Client-connected time: 00:00:00 (peak 0 concurrent)` when no
/// client has ever connected this session, rather than an absent line.
fn client_connected_line(stats: &DiagnosticsStats) -> String {
    format!(
        "Client-connected time: {} (peak {} concurrent)",
        format_duration_hms(Duration::from_secs_f64(stats.client_connected_seconds)),
        stats.client_peak_concurrent,
    )
}

/// Bounded history of `patched_input_occupancy_frac` samples, oldest first.
/// Cheap to clone (shares the same underlying ring, same pattern as
/// `LogRing`) so the Diagnostics deferred-viewport closure can hold its own
/// handle.
#[derive(Clone, Default)]
struct OccupancyHistory(Arc<Mutex<std::collections::VecDeque<f32>>>);

impl OccupancyHistory {
    fn push(&self, frac: f32) {
        let mut buf = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if buf.len() == OCCUPANCY_HISTORY_CAPACITY {
            buf.pop_front();
        }
        buf.push_back(frac);
    }

    /// Oldest first, at most `OCCUPANCY_HISTORY_CAPACITY` samples.
    fn recent(&self) -> Vec<f32> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .copied()
            .collect()
    }

    fn clear(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

/// Last size the operator resized each deferred-viewport *window type* to.
/// Session-scoped only (resets to these defaults on next launch — M1 has no
/// project/settings file yet, see `AudioSettings`'s doc comment for the same
/// caveat) and shared across every instance of a window type rather than
/// tracked per-window: all per-channel waveform windows read/write the same
/// `waveform` field, so resizing channel 3's scrub window and then opening
/// channel 7's reuses that size instead of the hardcoded default, and
/// closing/reopening Diagnostics keeps whatever size it was last resized to
/// instead of snapping back every time.
#[derive(Debug, Clone, Copy)]
struct WindowSizes {
    waveform: egui::Vec2,
    patch_editor: egui::Vec2,
    settings: egui::Vec2,
    diagnostics: egui::Vec2,
    /// Big LTC Window (spec/05 §5.5, M3.14) — "resizable to projector-size"
    /// means this one gets resized far more than the others; the default is
    /// just a sane starting point, same as every other entry here.
    big_ltc: egui::Vec2,
    /// Connect window (spec/05 §5.1, TODO M4.4).
    connect: egui::Vec2,
    /// Mic-asset history view (spec/05 §5.3, M5.8).
    mic_history: egui::Vec2,
    /// Actor Library (spec/05 §5.11, X.31) — wider than most: each row
    /// carries a headshot thumbnail beside a four-field form plus a channel
    /// picker.
    actor_library: egui::Vec2,
    /// Groups window (spec/05 §5.1, TODO M5.9) — moved from a docked sidebar
    /// panel to its own deferred viewport.
    groups: egui::Vec2,
    /// Notebook window (spec/05 §5.1/§5.7, TODO M5.11) — same move as
    /// `groups`.
    notebook: egui::Vec2,
    /// `[Contribute…]` export dialog (spec/08 §8.6) — a form, not a
    /// data view, so it starts narrow and tall enough for the consent
    /// controls without scrolling.
    contribute: egui::Vec2,
}

impl Default for WindowSizes {
    fn default() -> Self {
        Self {
            // Taller than M2's 240 px default: M3.13 stacks an FD lane and
            // a drag-select toolbar/mark-form under the level lane (spec/05
            // §5.3), which a 240 px window cramped badly. Still just a
            // starting point — the operator's own resize wins from then on.
            waveform: egui::vec2(680.0, 420.0),
            // Wide enough for the LTC strip's label column plus a full
            // `md3::select`, tall enough that its two stacked selects and
            // the status readout fit under a usable patch grid (X.50) —
            // at the old 420x480 the strip was cut off at the bottom and
            // the window had to be dragged bigger on every open.
            patch_editor: egui::vec2(480.0, 560.0),
            // Section rail + one section body at its fixed width, plus the
            // margins between them — i.e. the window's own `min_inner_size`
            // (see the Settings viewport's builder). Opening at exactly the
            // floor means nothing is ever scrolled sideways at rest.
            settings: egui::vec2(settings::NAV_WIDTH + settings::CONTENT_WIDTH + 40.0, 560.0),
            diagnostics: egui::vec2(520.0, 460.0),
            big_ltc: egui::vec2(560.0, 220.0),
            connect: egui::vec2(520.0, 480.0),
            mic_history: egui::vec2(480.0, 460.0),
            actor_library: egui::vec2(620.0, 560.0),
            groups: egui::vec2(360.0, 520.0),
            notebook: egui::vec2(380.0, 520.0),
            contribute: egui::vec2(420.0, 560.0),
        }
    }
}

/// The card context menu's "Edit actor…" modal draft (spec/05 §5.2, TODO
/// M5.11) — name/role/pronouns text fields plus whatever headshot the
/// operator has picked (copied into the project directory, spec/04 §4.6,
/// only on Save, not eagerly on pick — a Cancel must never leave an unused
/// file behind in the project folder).
#[derive(Debug, Clone, Default)]
struct ActorEditForm {
    name: String,
    role: String,
    pronouns: String,
    /// The channel's *existing* headshot path (relative to the project
    /// dir), carried through unedited unless `picked_photo` replaces it.
    existing_photo: Option<String>,
    /// An operator-picked source file this Save should copy into the
    /// project directory (`crate::actor_photo::copy_into_project_dir`) —
    /// `None` until "Choose photo…" is clicked.
    picked_photo: Option<PathBuf>,
    /// "Remove photo" was clicked — Save clears `existing_photo` instead of
    /// copying `picked_photo` (mutually exclusive with it by construction:
    /// picking a new photo clears this flag and vice versa).
    remove_photo: bool,
}

/// The pre-toggle state an armed plain card click saves, so a following
/// `double_clicked()` on the same card can undo it — see
/// `MictraceApp::pending_solo_click`'s doc comment for why this is needed
/// and why matching on `channel` alone is **not** sound (a `clicked_at`
/// timestamp is also required — see `resolve_double_click_revert`).
struct PendingSoloClick {
    channel: u32,
    prior_selection: ListenSelection,
    prior_awaiting_first_click: bool,
    /// `ui.input(|i| i.time)` at the moment this record was written, so a
    /// stale record (surviving a mode disarm, or an intervening click on a
    /// different card) can be told apart from the actual first half of the
    /// double-click currently firing — see `resolve_double_click_revert`.
    clicked_at: f64,
}

pub struct MictraceApp {
    devices: Vec<DeviceInfo>,
    log_ring: LogRing,
    /// Replay window length in seconds (spec/01 §memory budget), set from
    /// `--replay-seconds` at startup and applied to every session.
    replay_window_secs: u64,
    show_diagnostics: bool,
    show_about: bool,
    show_patch_editor: bool,
    /// Actor Library window toggle (spec/05 §5.11, TODO X.31/X.46) — a
    /// deferred viewport like the Patch Editor, opened from the menu bar's
    /// Show menu, or a card's "Edit actor…".
    show_actor_library: bool,
    /// The Actor Library's edit buffer (`actor_library_view`'s doc comment
    /// on why casting gets an explicit Save rather than write-through).
    /// Shared with the deferred viewport, and deliberately **not** cleared
    /// when the window closes — see `UiCommand::CloseActorLibrary`.
    actor_library_draft: Arc<Mutex<actor_library_view::ActorLibraryDraft>>,
    /// Headshot textures for the Actor Library's row thumbnails. Separate
    /// from `photo_textures` (the card grid's own cache) because the
    /// deferred viewport closure is `'static` and can't borrow `self` —
    /// same reason every other window here gets `Arc<Mutex<..>>` handles.
    actor_library_photos: Arc<Mutex<card_photo::PhotoTextureCache>>,
    show_settings: bool,
    /// Which section the Settings window's left rail has selected
    /// (`settings::SettingsSection`). `Arc<Mutex<>>` for the same reason
    /// `audio_settings` below is — the deferred viewport's closure owns the
    /// click that changes it and can't call `&mut self`.
    settings_section: Arc<Mutex<settings::SettingsSection>>,
    /// Settings→Audio's device pickers/buffer-size choice (spec/05 §5.9,
    /// TODO X.6). `Arc<Mutex<>>` for the same reason `patch` is: the
    /// Settings deferred viewport's closure can't call `&mut self` methods,
    /// so it mutates through this lock instead — see `patch_editor`'s
    /// viewport block for the established pattern.
    audio_settings: Arc<Mutex<AudioSettings>>,
    /// Settings→Network's "Listen on" interface picker (spec/05 §5.9). Same
    /// `Arc<Mutex<>>`-for-the-deferred-viewport-closure reasoning as
    /// `audio_settings`.
    network_listen: Arc<Mutex<ListenSettings>>,
    /// Settings→Network's OSC bridge sub-section (spec/03 §3.8, TODO
    /// M5.15). Same `Arc<Mutex<>>`-for-the-deferred-viewport-closure
    /// reasoning as `network_listen`, persisted alongside it
    /// (`show_file::ShowFile::osc_bridge`).
    network_osc: Arc<Mutex<network_settings::OscBridgeSettings>>,
    /// Transient (not persisted) text-entry scratch for the OSC bridge's
    /// allowlist/alert-target add rows (`network_settings::
    /// show_osc_bridge_settings`'s own doc comment on why these live
    /// outside `OscBridgeSettings` itself) — `(allowlist_input,
    /// alert_target_input)`.
    network_osc_input: Arc<Mutex<(String, String)>>,
    /// Settings→Appearance's card photo style + global opacity (spec/05
    /// §5.2/§5.9, TODO M5.12). Same `Arc<Mutex<>>`-for-the-deferred-
    /// viewport-closure reasoning as `audio_settings`; read directly (no
    /// lock dance) by `show_card`/`show_network_card` via
    /// [`Self::paint_card_photo`] since those run in ordinary `&mut self`
    /// context, not a deferred viewport.
    appearance_settings: Arc<Mutex<AppearanceSettings>>,
    /// Per-path `egui::TextureHandle` cache backing the card photo overlay
    /// (`card_photo::paint`) — plain field, not `Arc<Mutex<>>`, since only
    /// `show_card`/`show_network_card` ever touch it, both ordinary
    /// `&mut self` methods on the main-window pass, never a deferred
    /// viewport closure.
    photo_textures: PhotoTextureCache,
    /// Server mode: headshot ids for the snapshot + the encoder behind
    /// `Command::RequestActorPhoto` (spec/03 §3.2 "Actor photo transfer").
    wire_photos: WirePhotos,
    /// Client mode: decoded textures for server-sent headshots, keyed by
    /// `photo_id`. Separate from `photo_textures` (path-keyed) so the two
    /// namespaces can never collide, and deliberately *not* reset on
    /// reconnect — ids are version keys, the bytes stay valid.
    client_photo_textures: ClientPhotoTextures,
    diagnostics_stats: Option<DiagnosticsStats>,
    diagnostics_last_refresh: Instant,
    /// See [`OccupancyHistory`]. Sampled on its own `DIAGNOSTICS_REFRESH_
    /// INTERVAL` cadence by [`Self::refresh_occupancy_stats`] (TODO X.38),
    /// independent of whether the Diagnostics panel is open — cleared
    /// alongside the other counters by "Reset stats".
    occupancy_history: OccupancyHistory,
    /// Peak of `patched_input_occupancy_frac` since the last reset — see
    /// `DiagnosticsStats::input_occupancy_peak_frac`.
    occupancy_peak_frac: f32,
    /// Throttle for [`Self::refresh_occupancy_stats`] (TODO X.38) — a
    /// dedicated timer, separate from `diagnostics_last_refresh`, since that
    /// one only advances while the Diagnostics panel is open and this must
    /// not be gated on that.
    occupancy_last_refresh: Instant,
    /// Highest `DriftStats::completed_passes()` this thread has already
    /// written a log line for, so `refresh_diagnostics_stats` emits exactly
    /// one line per completed drift-correction pass rather than one per
    /// 250ms refresh (TODO X.22). MUST be reset alongside "Reset stats" —
    /// `DriftStats::reset` zeroes `completed_passes` back to 0, and a stale
    /// high-water mark left above that would silently swallow every pass
    /// logged until the fresh count climbed back past the old mark (this was
    /// a real bug: fixed 2026-07-25, see TODO.md's X.22 entry).
    drift_passes_logged: u64,
    /// This process's own RSS (`mictrace_server::memory::process_ram_bytes`),
    /// refreshed on the same `DIAGNOSTICS_REFRESH_INTERVAL` cadence as
    /// `diagnostics_stats` but independent of it — the app itself occupies
    /// RAM (UI, engine, everything) whether or not an audio session is
    /// running, unlike `replay_ram_bytes` which only exists while one is.
    process_ram_bytes: Option<u64>,
    process_ram_last_refresh: Instant,
    /// Wall-clock time this `MictraceApp` was constructed (TODO X.28) —
    /// process-lifetime denominator for Diagnostics' "App uptime" readout,
    /// shown beside `App RAM (RSS)` so it's visually obvious that figure
    /// belongs to the *process* lifetime, not the audio *session* one (see
    /// `DiagnosticsStats::session_uptime`'s doc comment for why conflating
    /// the two produced an unanchored field dump: app-lifetime RSS sitting
    /// next to session-lifetime xrun/drift counters with no duration for
    /// either, so no rate — xruns/sec, ppm drift — was ever computable
    /// without externally timestamping the dump).
    process_start: Instant,

    /// Shared with the Patch Editor viewport (`Arc<Mutex<Patch>>`'s own
    /// pattern, right below) so renaming a channel there is visible back
    /// here the next frame without a `UiCommand` round trip.
    channels: Arc<Mutex<Vec<ChannelEntry>>>,
    patch: Arc<Mutex<Patch>>,
    /// Monitor-output routing (spec/05 §5.9's Patch editor → Output tab).
    /// Shared into the patch-editor viewport like `patch`; pushed to the live
    /// audio callback via `CaptureHost::routing()` whenever it changes.
    output_patch: Arc<Mutex<OutputPatch>>,
    /// LTC source designation + manual fps override (spec/02 §2.6,
    /// `mictrace_core::project::LtcConfig`'s own doc comment). Shared into
    /// the patch-editor viewport like `patch`/`output_patch`; pushed to the
    /// live tick thread via the session's `SharedLtcControl` whenever it
    /// changes, persisted in the project like `patch`.
    ltc_config: Arc<Mutex<LtcConfig>>,
    /// Which patch-editor tab is showing.
    patch_tab: Arc<Mutex<patch_editor::PatchTab>>,
    /// Settings→Audio's "Active input channels" **Apply** click, as a channel
    /// count to resize the grid to (spec/05 §5.9). Queued from the Settings
    /// deferred viewport, which has no `&mut self`, and drained on the next
    /// `ui()` pass by `apply_pending_channel_resize` — the same convention as
    /// `pending_telemetry_actions`.
    pending_channel_resize: Arc<Mutex<Option<u16>>>,
    /// Configured wireless-receiver telemetry sources (spec/04 §4.5/§4.6,
    /// TODO M5.4) — project-persisted, same `Arc<Mutex<>>`-shared-with-
    /// deferred-viewport shape as `channels`/`patch`. Mutated only through
    /// `dispatch_command`'s `UpsertTelemetrySource`/`RemoveTelemetrySource`
    /// handlers (spec/04 §4.6's single command chokepoint) — unlike
    /// `channels`/`patch`, Settings→Telemetry never writes here directly
    /// (`telemetry_settings::show`'s own doc comment on why it returns
    /// actions instead).
    telemetry_sources: Arc<Mutex<Vec<TelemetrySourceConfig>>>,
    /// The channel <-> receiver-channel binding table (spec/04 §4.5, TODO
    /// M5.4) — the exact `SharedBindingTable` handle both `dispatch_
    /// set_receiver_binding` and (once a session is running)
    /// `NetworkServer::spawn_telemetry_poller`'s T3 task read/write live, so
    /// a binding edit takes effect on the very next poll tick with no
    /// `TelemetryPollerHandle::set_sources` round trip needed (`net::
    /// telemetry_poller`'s own doc comment).
    bindings: Arc<Mutex<BindingTable>>,
    /// Physical mic assets + health fingerprints (spec/04 §4.1/§4.7, TODO
    /// M5.7) — project-persisted, same `Arc<Mutex<>>`-shared-with-a-future-
    /// viewport shape as `channels`/`patch`/`bindings`. `write_show_to`
    /// finalizes each mic-linked channel's live `FingerprintAccumulator`
    /// (`AudioSession::fingerprint_accs`) into this inventory before saving
    /// (spec/04 §4.7: "show end / project save") — see that method's doc
    /// comment. There is no UI to create/edit assets or set a channel's
    /// `mic_link` yet — M5.8 builds the chip/history view that is the
    /// natural home for it; this task only needs the data model, the
    /// accumulation/finalize pipeline, and enough of a host hook to prove it
    /// actually runs, all covered by this module's own unit tests plus
    /// `mictrace_core::mic_inventory`'s.
    mic_inventory: Arc<Mutex<MicInventory>>,
    /// The show's cast (spec/04 §4.1's `ActorLibrary`, spec/05 §5.11, TODO
    /// X.31) — project-persisted, same `Arc<Mutex<>>`-shared-with-a-
    /// deferred-viewport shape as `mic_inventory`/`groups`, since the Actor
    /// Library window is itself a deferred viewport. Every channel's actor
    /// is a `ChannelEntry::actor_link` into this, resolved for display by
    /// `ActorLibrary::profile_for` and resolved *before* going on the wire
    /// (`mictrace_core::wire::channel_snapshot`) — the library itself is
    /// server-mode-only project state and never rides the network.
    actor_library: Arc<Mutex<mictrace_core::actor::ActorLibrary>>,
    /// Notebook entries (spec/04 §4.1, spec/05 §5.7, TODO M5.11) —
    /// project-persisted, same `Arc<Mutex<>>`-shared-with-a-future-viewport
    /// shape as `mic_inventory`/`groups`. Mutated through `dispatch_command`'s
    /// `AddNote` handler (manual entries) and the four auto-note call sites
    /// this task converted (`mictrace_core::notebook`'s own doc comment
    /// lists them) — same "never written to directly" rule `telemetry_
    /// sources` follows, except the one `mic_asset_view` chip closure that
    /// (like its `mic_link`/`MicInventory` writes right next to it) mutates
    /// directly rather than through `dispatch_command`, a documented scope
    /// cut shared with that call site's own doc comment.
    notebook: Arc<Mutex<mictrace_core::notebook::Notebook>>,
    /// Groups (spec/04 §4.1, TODO M5.9) — project-persisted, same
    /// `Arc<Mutex<>>`-shared-with-a-future-viewport shape as `channels`/
    /// `bindings`/`mic_inventory`, mutated only through `dispatch_command`'s
    /// group-command handlers (spec/04 §4.6's single chokepoint) — same
    /// "never written to directly" rule `telemetry_sources` follows.
    groups: Arc<Mutex<Vec<Group>>>,
    /// Per-group saved member state (spec/04 §4.4, TODO M5.9) — project-
    /// persisted but server-side/project-only, not wire-synced (`Project::
    /// snapshots`'s own doc comment), so this stays local state exactly like
    /// `mic_inventory` before M5.8's chip UI existed.
    snapshots: Arc<Mutex<Vec<Snapshot>>>,
    /// Groups window toggle (spec/05 §5.1) — a deferred viewport like the
    /// Actor Library/Diagnostics windows, toggled from the menu bar's Show
    /// menu.
    show_groups_panel: bool,
    /// The Groups window's own text-field drafts (new group name, rename,
    /// snapshot name) — `Arc<Mutex<>>` since this now renders in its own
    /// deferred viewport, whose `'static` closure can't borrow `self`
    /// directly, same reasoning as `actor_library_draft`.
    groups_panel_state: Arc<Mutex<GroupsPanelState>>,
    /// [`GroupAction`]s the Groups window's deferred-viewport closure
    /// produced this frame, queued for `apply_pending_group_actions` to
    /// apply through `dispatch_command` next — same "closure can't call
    /// `&mut self`" reasoning as `pending_ui_commands`.
    pending_group_actions: Arc<Mutex<Vec<GroupAction>>>,
    /// Notebook window toggle (spec/05 §5.1/§5.7, TODO M5.11) — a deferred
    /// viewport like `show_groups_panel`. Available in both modes (spec/07's
    /// M6 note that iOS notebook rides the same command path — client mode
    /// isn't a special case here).
    show_notebook_panel: bool,
    /// The Notebook window's own filter/search/composer draft state —
    /// `Arc<Mutex<>>`, same deferred-viewport reasoning as
    /// `groups_panel_state`.
    notebook_panel_state: Arc<Mutex<NotebookPanelState>>,
    /// [`NotebookAction`]s the Notebook window's deferred-viewport closure
    /// produced this frame, queued for `apply_pending_notebook_actions` —
    /// same reasoning as `pending_group_actions`.
    pending_notebook_actions: Arc<Mutex<Vec<NotebookAction>>>,
    /// spec/05 §5.2's card context menu "Edit actor…" (TODO M5.11): `Some`
    /// while the modal is open, carrying which channel it's editing. A
    /// plain field, not `Arc<Mutex<>>`, same reasoning as
    /// `notebook_panel_state` — the modal renders inline in `ui()`, not a
    /// deferred viewport.
    actor_edit_target: Option<mictrace_proto::ChannelId>,
    /// The actor-edit modal's own draft fields, valid only while
    /// `actor_edit_target` is `Some` — reset by
    /// [`open_actor_edit`](Self::open_actor_edit) every time the modal opens
    /// on a (possibly different) channel.
    actor_edit_form: ActorEditForm,
    /// Settings→Telemetry's add/edit-source form draft state (spec/05 §5.9),
    /// same `Arc<Mutex<>>`-for-the-deferred-viewport-closure reasoning as
    /// `audio_settings`/`network_listen`.
    telemetry_source_form: Arc<Mutex<TelemetrySourceForm>>,
    /// Settings→Telemetry's Scan sub-panel state (TODO X.17). Shares the
    /// `Arc<Mutex<_>>` shape `telemetry_source_form` uses for the same
    /// reason: the Settings deferred viewport can't reach `&mut self`.
    telemetry_scan_panel: Arc<Mutex<telemetry_scan::ScanPanel>>,
    /// Settings→Telemetry's queued add/remove-source/set-binding clicks
    /// (`telemetry_settings::TelemetryAction`) — same "deferred viewport
    /// can't call `&mut self`, so queue and apply next frame" shape as
    /// `pending_network_actions`, but translated into the identical
    /// `Command` chokepoint (`apply_pending_telemetry_actions`) rather than
    /// applied directly, since telemetry config mutation must only ever
    /// happen through `dispatch_command` (spec/04 §4.6).
    pending_telemetry_actions: Arc<Mutex<Vec<TelemetryAction>>>,
    /// In-app per-channel RF/quality history (spec/05 §5.3's Timeline RF
    /// lane, TODO M5.4) — see `crate::telemetry_history`'s module doc
    /// comment for why this has to be built UI-side rather than replayed
    /// from a server-authoritative ring the way the level/FD lanes are. Fed
    /// once per frame from whichever telemetry holder is active (server
    /// mode's `AudioSession::latest_telemetry`, client mode's
    /// `ClientSession::network_telemetry`) by `show_waveform_windows`/
    /// `show_network_waveform_window`, regardless of which channel's
    /// Timeline window (if any) is currently open — a plain field, not
    /// `Arc<Mutex<>>`, since only `&mut self` code (never a deferred
    /// viewport closure) ever writes it; the per-channel slice a Timeline
    /// window's own closure paints is cloned out before entering it, same
    /// as `waveforms`/`timeline`'s per-channel snapshots.
    telemetry_history: HashMap<u32, TelemetryHistory>,
    /// This frame's snapshot of whichever telemetry holder is currently
    /// active (server mode's `AudioSession::latest_telemetry`, client mode's
    /// `ClientSession::network_telemetry`) — taken exactly once per frame in
    /// `ui()` right after `client_mode_active()` is known, and read by every
    /// consumer that needs it that frame (the channel-grid cards, the
    /// Timeline RF lane's history feed, Settings→Telemetry's live probe)
    /// instead of each doing its own separate lock+clone (spec/05 §5.10's
    /// snapshot-once discipline — `waveforms`/`timeline`'s per-frame
    /// snapshots follow the identical rule). A plain field, not
    /// `Arc<Mutex<>>`, same reasoning as `telemetry_history` just above:
    /// only `&mut self` code ever writes it, and a deferred viewport that
    /// needs a copy clones it out before entering the closure.
    telemetry_now: Vec<mictrace_proto::TelemetryUpdate>,
    /// Show-file save/load (`show_file::ShowFile`, pulled forward from its
    /// later-milestone home — see `TODO.md`'s cross-cutting entry). `None`
    /// until the first Save/Save As/Open — plain "Save Show" then reuses
    /// this path instead of prompting again.
    current_show_path: Option<PathBuf>,
    show_file_error: Option<String>,
    /// In-flight Save As panel. The panel runs on a worker thread, never
    /// inside the egui frame: `NSSavePanel::runModal` spins a nested run
    /// loop, and resizing it re-enters winit's handler mid-frame, which
    /// panics across an FFI boundary and aborts the process.
    save_as_rx: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    /// Autosave (spec/01 §Persistence: "autosaves the project on change
    /// (debounced 2 s)"): the core debounce tracker plus the last-saved
    /// `ShowFile` it compares against. Dirty detection is a whole-snapshot
    /// compare in `poll_autosave_at` rather than mark-dirty calls sprinkled
    /// through every dispatch/viewport edit path — one place to be right,
    /// and a reverted edit correctly reads as "nothing to save". `None`
    /// baseline means "seed from current state on the next poll" (fresh
    /// load, path change) — never "everything is dirty".
    autosave: mictrace_core::project::Autosave,
    autosave_baseline: Option<ShowFile>,
    /// Throttles the snapshot compare to `AUTOSAVE_CHECK_INTERVAL` — a
    /// full `build_show_file` clone every frame would be wasted work,
    /// same internal-throttle shape as `refresh_occupancy_stats`.
    autosave_last_check: Instant,
    /// The app menu — App/File/Show/Window (see `app_menu.rs`) — native via
    /// `muda` on macOS/Windows, an in-window `egui::MenuBar` everywhere
    /// else, behind one `egui_appmenu::AppMenu` API. Built by
    /// [`Self::build_menu`], which substitutes the in-window backend under
    /// `cfg(test)` regardless of target OS: `muda` can only create menu
    /// items on the real process main thread, which `cargo test`'s harness
    /// threads aren't.
    menu: crate::app_menu::AppMenu,
    selection: ListenSelection,
    shared_selection: SharedSelection,
    focused_index: usize,
    /// Grid Solo mode's global arm state (spec/05 §5.2 rev. 2026-07-17,
    /// M3.16): lives in the transport strip as the `[SOLO]` toggle (`S`).
    /// While armed, a plain card click toggles that channel in the listen
    /// selection instead of opening its Timeline Window — see `show_card`.
    /// Toggling this off never touches `selection` itself (spec: "the mode
    /// changes what clicks do, never what you hear").
    solo_mode_armed: bool,
    /// Set on every armed transition (off→on) and cleared by the next card
    /// click; drives [`apply_solo_mode_click`]'s "first click after arming
    /// is exclusive, every click after that is additive" rule (spec/05
    /// §5.2). Meaningless while `solo_mode_armed` is false.
    solo_awaiting_first_click: bool,
    /// Undo record for the plain-click half of a double-click landing on an
    /// armed card (spec/05 §5.2, M3.16 review fix): egui 0.35 has no click
    /// delay, so `clicked()` fires on the *first* click's own frame — a
    /// double-click meant purely as the "inspect mid-listen" escape hatch
    /// still runs the armed single-click toggle first, one frame before
    /// `double_clicked()` fires and opens the Timeline Window. Every armed
    /// plain click stashes the channel it touched, the selection/
    /// `solo_awaiting_first_click` state from *before* that toggle, and the
    /// click's own timestamp here; if `double_clicked()` then fires for that
    /// same card, `show_card` restores the selection/awaiting state from this
    /// record before opening the window, so the escape hatch never leaves a
    /// stray listen-selection mutation behind.
    ///
    /// A channel match alone is **not** sound (round-2 review finding): this
    /// field is only overwritten by the next armed plain click, never
    /// invalidated by one — so without more, a click on card 12 while armed,
    /// a later disarm (which by itself never touched the field), and a much
    /// later unrelated double-click back on card 12 would still match and
    /// resurrect a minutes-old selection. Nor is egui's `double_clicked()`
    /// itself a per-widget guarantee that the *immediately preceding* click
    /// on this same field was the one that wrote it: it's a pointer-global
    /// time+distance check (see `egui::input_state::InputOptions`), so a
    /// stale record on card X plus an unrelated later click merely *near* X
    /// can also satisfy it. Both are closed the same way, in
    /// `resolve_double_click_revert`: the record also carries the
    /// `ui.input(|i| i.time)` timestamp it was written at, and is only
    /// honored when that's within egui's own `max_double_click_delay` of
    /// now. `set_solo_mode_armed` and the disarmed-click branch below also
    /// clear this field outright whenever it can no longer be the pending
    /// half of anything, as defense in depth on top of the timestamp check.
    pending_solo_click: Option<PendingSoloClick>,
    /// Mic Check mode (spec/05 §5.6, spec/04 §4.2, TODO M5.10): the modal
    /// overlay over the grid (spec/05 §5.1's "Mic Check Overlay"). While
    /// active, the central panel renders `mic_check_view::show` instead of
    /// the channel grid, and `keymap::command_for_key` remaps Space/`a`/
    /// Escape to the check/attention/[Done] actions. Available in **both**
    /// modes — a client tapping cards is exactly the "two people can split
    /// the stage" story — with every mutation routed through
    /// [`send_mic_check_command`](Self::send_mic_check_command)'s
    /// mode-aware chokepoint.
    mic_check_mode: bool,
    /// Whether the *global* mic-check progress read complete on the last
    /// `dispatch_set_mic_check` apply — the edge detector behind spec/04
    /// §4.2's "Mic check complete 18/18 — 19:42:05" auto note, so crossing
    /// into complete fires the note exactly once rather than on every
    /// subsequent tap of an already-complete board.
    mic_check_was_complete: bool,

    audio: Option<AudioSession>,
    audio_error: Option<String>,
    /// Background replay-ring build in flight (see [`AudioStartState`]),
    /// polled every frame by `poll_audio_start`.
    audio_start: Arc<Mutex<AudioStartState>>,
    /// Set by `start_audio` once `capture::start` succeeds, cleared by
    /// `poll_audio_start` once the background build lands — `Some` is what
    /// the UI checks to show the disabled "Starting…" button state.
    pending_audio_start: Option<PendingAudioStart>,
    last_latency: Option<LatencyResult>,
    /// Latency-test-specific errors ("no spare input", "no signal
    /// detected"), kept separate from `audio_error` so they display in
    /// Diagnostics next to the latency test controls, not the main window.
    latency_error: Option<String>,
    latency_test: Arc<Mutex<LatencyTestState>>,
    /// Set from the Diagnostics deferred viewport's button handler (which
    /// can't call `&mut self` methods directly — same reason keyboard
    /// commands go through `pending_command`), picked up and cleared by the
    /// next `update()`.
    latency_test_requested: Arc<AtomicBool>,
    pending_command: Option<UiCommand>,
    /// Cross-viewport-closure command relay: a deferred viewport's closure
    /// can't call `&mut self` methods (same reason `pending_command` exists
    /// for keyboard events), and unlike `pending_command` a scrub click in a
    /// waveform window needs to queue *two* commands at once (solo this
    /// channel, then seek) — so this is a queue, not a single slot, and
    /// every open waveform window's closure shares the same clone of it.
    /// Drained in FIFO order at the top of `update()`.
    pending_ui_commands: Arc<Mutex<Vec<UiCommand>>>,
    /// Reused scratch for the card half-waveform paint path (spec/05 §5.2):
    /// each card's window snapshot and its re-decimated per-pixel amplitudes
    /// land here, cleared and refilled card by card, so a steady-state frame
    /// allocates nothing for waveforms (§5.10's "keep painting O(columns)").
    waveform_columns: Vec<WaveformColumn>,
    waveform_amps: Vec<f32>,
    /// Reused scratch for the card FD sparkline paint path (spec/05 §5.2,
    /// TODO M3.15) — same allocation-free-once-settled convention as the
    /// waveform scratch pair above.
    timeline_points: Vec<TimelinePoint>,
    fd_amps: Vec<f32>,
    /// The channel with an open Timeline window (spec/05 §5.3), scoped for
    /// M2 to just the audio lane; the FD lane, crosshair, and drag-select
    /// (export/mark) land in M3.13. Opened by clicking a card while Solo
    /// mode is off, or double-clicking one in any mode (spec/05 §5.2,
    /// M3.16 — see `show_card`). At most one may be open at a time: opening
    /// a different channel's window replaces this rather than adding to it
    /// (both perf — one deferred viewport is already the app's heaviest
    /// per-frame cost — and intent, an operator inspecting a new channel is
    /// done with the last one). Set by a card click; cleared either by that
    /// replacement or by `CloseWaveformWindow` (OS chrome close button).
    open_waveform_window: Option<u32>,
    /// The OSC bridge's current focus pin (spec/03 §3.8, spec/05 §5.2, TODO
    /// M5.15) — a show-control tool's "look at this channel now" gesture.
    /// Global, not per-channel: spec says a focus pin "holds ... until
    /// superseded by the next focus," i.e. there is only ever one live pin
    /// at a time, wherever it currently points. Set by
    /// [`apply_focus_pin`](Self::apply_focus_pin) — server mode from
    /// [`dispatch_osc_focus`](Self::dispatch_osc_focus) directly, client
    /// mode by diffing `ClientMirror::last_focus` each frame (`update`'s own
    /// client-mode osc-mirror-diff step) — display-only, never touches the
    /// listen selection. Cleared by clicking the pin badge
    /// (`channel_card::paint_focus_pin`'s click region).
    focus_pin: Option<(mictrace_proto::ChannelId, FocusPinState)>,
    /// The most recent `/mictrace/cue` (spec/03 §3.8, spec/05 §5.4) — name,
    /// resolved author (`source` or `"osc"`), and local receipt time (for
    /// the transport strip's "dimmed once stale (> 2 min)" rule,
    /// `cue_readout::build_cue_readout`). Same dual-producer shape as
    /// `focus_pin`.
    last_cue: Option<(String, String, std::time::Instant)>,
    /// Client-mode-only: the `Instant` from the last `ClientMirror::
    /// last_focus`/`last_cue` this app already applied to `focus_pin`/
    /// `last_cue` above — lets the per-frame mirror diff (`update`'s
    /// client-mode step) tell "a new delta arrived" apart from "still the
    /// same one as last frame" without a dedicated sequence number on the
    /// wire (`ClientMirror`'s own doc comment on why these fields carry no
    /// wire timestamp).
    osc_mirror_seen: (Option<std::time::Instant>, Option<std::time::Instant>),
    /// The asset with an open mic-asset history view (spec/05 §5.3, M5.8) —
    /// opened by clicking the Timeline header's chip
    /// (`crate::mic_asset_view::show_chip`), closed by `CloseMicHistory`
    /// (OS chrome close button). Server-mode only, same reasoning as
    /// `mic_inventory` itself: `mic_link` isn't wire-synced, so nothing in
    /// client mode ever sets this.
    mic_history_open: Option<MicAssetId>,
    /// The one-line export result ("Exporting…", "Exported to …", or an
    /// error), written by the export worker thread (see
    /// `export_channel_to`) and displayed in every open waveform window
    /// until superseded.
    export_status: Arc<Mutex<Option<String>>>,
    /// A waveform window's own [Export] button pops a native Save-As dialog
    /// (blocking, so it runs straight from the click handler — same as any
    /// other OS-modal file dialog) to let the user rename/relocate the file,
    /// unlike the auto-named-into-the-home-dir path every other export
    /// uses. The deferred viewport closure can't call `&mut self` methods
    /// (same constraint `pending_ui_commands` works around), so the chosen
    /// `(channel, path)` lands here for `update()` to pick up and clear.
    pending_channel_export: Arc<Mutex<Option<(u32, PathBuf)>>>,
    /// Per-channel Timeline window drag-select/mark-as-fault form state
    /// (spec/05 §5.3, M3.13) — same `Arc<Mutex<>>`-behind-a-`HashMap`
    /// cross-closure pattern `pending_channel_export` uses, keyed by channel
    /// since multiple Timeline windows may be open at once. See
    /// `crate::timeline_window::TimelineDragState`'s doc comment.
    timeline_drag: Arc<Mutex<HashMap<u32, TimelineDragState>>>,
    /// A Timeline window's drag-select "Export selection" button's Save-As
    /// dialog result: `(channel, absolute sample range, path)` — the same
    /// cross-closure relay `pending_channel_export` uses for the whole-
    /// channel Export button, just carrying an explicit range instead of
    /// `export_range()`'s cursor-derived one.
    pending_range_export: Arc<Mutex<Option<RangeExportRequest>>>,
    /// Which channel's Timeline window holds OS focus this frame, written by
    /// that deferred viewport's own closure (which can't touch `&mut self`)
    /// and cleared by `update()` after it reads it — a per-frame level, not
    /// an edge, so a window that stops reporting focus simply stops setting
    /// it.
    timeline_focus: Arc<Mutex<Option<u32>>>,
    /// The listen selection to restore when the focused Timeline window loses
    /// focus (spec/05 §5.3): while one is focused, that channel is
    /// exclusively audible, so whatever the operator had solo'd before is
    /// parked here and put back on the way out.
    ///
    /// `Some` exactly while a Timeline is holding the selection hostage,
    /// which is also how `update()` recognizes the focus-lost edge. Deliberately
    /// not persisted — a session that ends with a Timeline focused restores
    /// nothing, because there is no "before" left to restore to.
    timeline_prior_selection: Option<ListenSelection>,
    /// Lane data held still while a ring is frozen — see [`FrozenLanes`].
    /// Captured by `freeze_ring`, dropped by `thaw_ring`, so its lifetime is
    /// exactly the engine-side `FrozenClip`'s.
    frozen_lanes: Option<FrozenLanes>,
    /// `Command`s a deferred-viewport closure (which can't call `&mut self`
    /// methods) queued for dispatch through the identical command path
    /// (spec/04 §4.6, TODO M4.5) — the Timeline window's "Create mark"
    /// button (`Command::MarkFault`) and the Patch Editor's channel-name
    /// field (`Command::EditChannel`). Drained by
    /// `apply_pending_server_commands`, which calls `dispatch_command(
    /// CommandOrigin::Server, ..)` for each — the same chokepoint a
    /// connected client's commands go through, per spec/04 §4.6: "The
    /// server's own UI uses the identical command path." A queue (unlike
    /// `pending_channel_export`'s single slot) since two different
    /// Timeline/Patch Editor windows could each queue one in the same
    /// frame.
    pending_server_commands: Arc<Mutex<Vec<mictrace_proto::Command>>>,
    /// `Command`s a deferred-viewport closure queued for the *client-mode*
    /// wire (spec/03 §3.2, TODO M4.14) — the client-mode Timeline window's
    /// drag-select "Mark as fault" button (`Command::MarkFault`), same
    /// cross-closure-relay shape as `pending_server_commands` but drained by
    /// `apply_pending_client_commands` into `ClientSession::send_command`
    /// instead of the local `dispatch_command` chokepoint: a client has no
    /// local state to mutate for a mark, only the server does.
    pending_client_commands: Arc<Mutex<Vec<mictrace_proto::Command>>>,
    /// The client-mode Timeline window's drag-select "Export selection…"
    /// Save-As dialog result (spec/05 §5.3, TODO M4.15): the destination
    /// path a `Command::RequestReplay` for `channel` is awaiting a reply
    /// for, keyed by channel so more than one channel's export can be
    /// in flight (matching the server's own "one in-flight `ReplayAudio`
    /// stream per channel per client" rule) without one clobbering another
    /// the way a single `Option` slot (`pending_range_export`'s shape)
    /// would. Polled every frame by
    /// [`apply_pending_client_replay_exports`](Self::apply_pending_client_replay_exports)
    /// against `ClientSession::replay_exports` — non-blocking, the same
    /// "poll a shared handle every frame" convention every other async
    /// client-mode state in this file uses (`poll_client_output`,
    /// `advance_client_transport`) — rather than awaiting the reply
    /// synchronously, which would stall the UI thread for however long the
    /// export takes to stream over the wire.
    pending_client_replay_export: Arc<Mutex<HashMap<u32, PathBuf>>>,
    /// Set by the Patch Editor's deferred-viewport closure whenever the
    /// device-input <-> channel mapping itself changed this frame (Map 1:1,
    /// a `ComboBox` selection) — spec/03's `Command::EditChannel` only
    /// covers a channel's *name*, so there's no `Command` for this (doc-note,
    /// TODO M4.5: device-input mapping is server-hardware-bound, remote
    /// patch editing has little use in v1). `apply_pending_patch_broadcast`
    /// checks-and-clears this every frame and, if set, broadcasts the whole
    /// patch table as `DeltaPayload::PatchChanged` directly (spec/04 §4.6's
    /// "mutations without a Command still broadcast their delta").
    pending_patch_broadcast: Arc<Mutex<bool>>,
    /// See [`WindowSizes`]. `Arc<Mutex<>>` for the same reason `patch`/
    /// `audio_settings` are: each deferred viewport's closure can't call
    /// `&mut self` methods, so it writes its current size back through this
    /// lock every frame instead.
    window_sizes: Arc<Mutex<WindowSizes>>,
    /// Alerts panel (spec/05 §5.8, M3.12) — part of the Main Window's own
    /// sidebar (spec/05 §5.1), not a separate viewport like Patch
    /// Editor/Settings/Diagnostics, so it's rendered inline from `ui()`
    /// (plain `&mut self` access, no `Arc<Mutex<>>` cross-closure relay
    /// needed) and toggled the same way those are.
    show_alerts_panel: bool,
    /// The consent-gated `*.mtfixture` export dialog (spec/08 §8.6, spec/05
    /// §5.8), opened by `[Contribute…]` on an alert row or a mark row — the
    /// alerts panel's two entry points, which are all of them.
    ///
    /// Its own deferred OS viewport, so `Arc<Mutex<>>` like every other
    /// window's state (`window_sizes`' own doc comment covers why: the
    /// closure can't call `&mut self` methods). It began as an inline modal
    /// next to the alerts sidebar — see `contribute_dialog::show` for why it
    /// stays a window even now that both entry points are back in this one.
    contribute_dialog: Arc<Mutex<contribute_dialog::ContributeDialogState>>,
    /// Clicks the contribute viewport's closure collected this frame, drained
    /// by `render_contribute_dialog` — same cross-closure relay as
    /// `pending_ui_commands`, since the closure can't apply them itself.
    pending_contribute_actions: Arc<Mutex<Vec<contribute_dialog::ContributeDialogAction>>>,
    /// Per-kind sound preference (spec/05 §5.8), edited from Settings→Alerts
    /// (`settings::show_alerts`). `Arc<Mutex<>>` for the same reason
    /// `audio_settings` is: the Settings deferred viewport's closure can't
    /// call `&mut self` methods, so it mutates through this lock instead.
    /// Persisted in the show file (`ShowFile::alert_sound_settings`).
    alert_sound_settings: Arc<Mutex<AlertSoundSettings>>,
    /// Global alert thresholds (spec/04 §4.3's `AlertThresholds`), all six
    /// fields edited from Settings→Alerts (`settings::show_alerts`).
    /// `fd_score`'s default (60) is a placeholder pending real calibration
    /// (M3.7, spec/08 §8.8) -- with the shipped placeholder fusion weights,
    /// no single isolated fault can cross 60 alone, so a session never sees
    /// a live FD alert unless an operator lowers this. Synced into
    /// `session.alert_engine`'s live `AlertConfig` every `evaluate_alerts()`
    /// call, same `Arc<Mutex<>>` cross-closure relay as
    /// `alert_sound_settings`; persisted in the show file
    /// (`ShowFile::alert_thresholds`).
    alert_thresholds: Arc<Mutex<AlertThresholds>>,
    /// Per-group threshold overrides (spec/04 §4.1's group leg of
    /// `alert_overrides`, spec/05 §5.9's "per-group override matrix"),
    /// edited from Settings→Alerts (`settings::show_group_overrides`). A
    /// group absent from the map uses the globals; resolution order is
    /// core's `AlertConfig::thresholds_for` (channel override > group >
    /// global). Synced into the live engine each `evaluate_alerts()`
    /// alongside `alert_thresholds` — deliberately *only* the group map:
    /// `channel_overrides` stays engine-owned (alert-row threshold
    /// suggestions and snapshot recall both write it there) and a sync
    /// here would clobber it. Entries are pruned when their group is
    /// removed (`dispatch_remove_group`); persisted in the show file
    /// (`ShowFile::alert_group_overrides`).
    alert_group_overrides: Arc<Mutex<HashMap<GroupId, AlertThresholds>>>,
    /// Whether the panel's "Ack all" confirm ("Ack all open alerts?") is
    /// currently showing.
    alert_ack_all_confirm: bool,
    /// Big LTC Window toggle (spec/05 §5.5, M3.14) — one instance, so a
    /// plain bool like `show_diagnostics`/`show_settings` rather than the
    /// waveform windows' per-channel `BTreeSet`.
    show_big_ltc: bool,
    /// The Big LTC Window's "Always on top" checkbox state — read by that
    /// deferred viewport's own closure every frame it's open and sent on as
    /// a `ViewportCommand::WindowLevel` (cheap/idempotent to resend, so a
    /// freshly (re)created viewport picks up the current preference
    /// immediately rather than only on the frame it's toggled). `Arc<Atomic
    /// Bool>` rather than a plain field for the same reason every other
    /// deferred-viewport-owned bit of state here is: the closure can't call
    /// `&mut self` methods.
    big_ltc_always_on_top: Arc<AtomicBool>,
    /// Live LTC reading for the Big LTC Window + transport-strip mini
    /// readout (spec/05 §5.5). Refreshed once per frame from the session's
    /// `LatestLtc` (server mode); `None` while no session is running, no
    /// LTC source is designated (spec/02 §2.6's device-input designation,
    /// Patch editor → LTC section), or nothing has decoded yet — all of
    /// which the readouts render as the dashed "no signal" state.
    ltc_frame: Option<LtcFrame>,
    /// The server's persisted TLS identity (spec/03 §3.1, TODO M4.2) —
    /// loaded once at startup so its SPKI fingerprint stays stable across
    /// every session Start/Stop in this process run, not just across app
    /// restarts (`ServerIdentity::load_or_generate`'s own doc comment
    /// covers restart-stability; this is the "don't reload it every
    /// session either" half). `None` if the platform config dir couldn't
    /// be resolved or the persisted key was corrupt — see
    /// `network_identity_error`; a session still starts, just without
    /// networking.
    network_identity: Option<Arc<mictrace_server::net::ServerIdentity>>,
    /// Set once at startup if `network_identity` failed to load — shown in
    /// Diagnostics next to the client list so a technician can see *why*
    /// no clients can ever connect, rather than just "0".
    network_identity_error: Option<String>,
    /// The QUIC server (spec/03 §3.1 "Server lifetime", TODO M4.20): owned by
    /// the app, not by an audio session. Runs whenever networking is enabled,
    /// an identity loaded and the app is not in client mode
    /// (`MictraceApp::network_eligible`); started at launch
    /// (`start_network_at_launch`) and when client mode ends, stopped when
    /// the operator connects out, on drop, and replaced by Settings→Network
    /// Apply (`apply_network_settings`). `None` when it is not eligible to run
    /// or its bind failed (`network_error`) — never affects audio. Read it
    /// through `MictraceApp::network`.
    network: Option<mictrace_server::net::NetworkServer>,
    /// The settings `network` was last started with (or last attempted to
    /// start with), compared against the live Settings→Network edits to tell
    /// whether Apply has anything to do (`network_apply_view`).
    network_applied: Option<AppliedNetworkSettings>,
    /// Last time `publish_network_state` broadcast a `DeltaPayload::StateHash`
    /// (spec/03's state-hash desync check, TODO M4.5) — checked against
    /// `HASH_BROADCAST_INTERVAL` every frame; the snapshot publish itself
    /// (feeding a freshly-`Welcome`d client) runs every frame regardless.
    /// App-level since TODO M4.20: the hash goes out while audio is stopped
    /// too.
    last_hash_broadcast: Instant,
    /// Handle used to build the server's repaint waker (`network_waker`):
    /// the network runtime asks for a repaint when it has something the UI
    /// thread must service, so an idle stopped UI still drains the inbox
    /// and shows a pairing prompt.
    repaint_ctx: egui::Context,
    /// `--port` (`CliOptions`), edited live by Settings→Network's port field
    /// and the setup wizard; takes effect only on Apply/start
    /// (`network_applied`). `Arc<Mutex<>>` for the deferred Settings viewport,
    /// like `network_listen`.
    network_port: Arc<Mutex<u16>>,
    /// `--no-network` (`CliOptions`): the only switch for networking — there
    /// is no in-app enable/disable control — so a `--no-network` launch never
    /// binds a socket at all.
    network_enabled: bool,
    /// Set when `NetworkServer::spawn` fails (port in use, permission
    /// denied) — audio is unaffected either way (TODO M4.2: "Bind failure =
    /// a surfaced error ... never a panic," scoped here to mean "never
    /// blocks audio," not "silently ignored"). Cleared by the next
    /// successful start or when networking stops being eligible. Shown in
    /// Diagnostics and next to Settings→Network's Apply button.
    network_error: Option<String>,
    /// The durable paired-clients list (spec/03 §3.1/§3.6, TODO M4.3) —
    /// loaded once at startup like `network_identity`, so Settings→Network
    /// can show/edit it whether or not a `NetworkServer` is currently
    /// running. A clone is handed to every `NetworkServer::spawn` call for
    /// the pairing gate to consult; edits from Settings→Network (`apply_pending_network_actions`)
    /// go straight through this handle, server or no server.
    paired_clients: mictrace_server::net::pairing::PairedClientsStore,
    /// Settings→Network's queued Revoke/permission-edit/Cancel-pending
    /// clicks (`network_settings::NetworkAction`) — same "deferred viewport
    /// can't call `&mut self`, so queue and apply next frame" shape as
    /// `pending_server_commands`/`pending_range_export`.
    pending_network_actions: Arc<Mutex<Vec<crate::network_settings::NetworkAction>>>,
    /// Connect window toggle (spec/05 §5.1, TODO M4.4) — same plain-`bool`
    /// shape as `show_settings`/`show_diagnostics`.
    show_connect_window: bool,
    /// Live mDNS browse (spec/03 §3.1), owned directly on `self` and polled
    /// from `&mut self` context (`connect_window::MdnsBrowser`'s own doc
    /// comment covers why, not from inside the deferred viewport closure) —
    /// `Some` for exactly as long as `show_connect_window` is `true`.
    mdns_browser: Option<crate::connect_window::MdnsBrowser>,
    /// This client's persisted TOFU server store (spec/03 §3.1) — loaded
    /// once at startup, same "long-lived handle, session or no session"
    /// convention as `paired_clients`. `client_session::resolve_verifier`
    /// reads it to decide pinned-vs-first-use per connect attempt; a
    /// successful first pairing writes back into it.
    client_tofu_store: mictrace_server::net::tofu::TofuStore,
    /// Set once at startup if this client's own mutual-TLS identity
    /// (`client_identity.pem`) failed to load — shown in the Connect window
    /// so a technician sees *why* every connect attempt fails, rather than
    /// a generic error each time. `mictrace_server::net::client::
    /// ClientIdentity::load_or_generate` is re-probed (not cached) on every
    /// actual connect attempt (`start_client_connect`) since it's a cheap
    /// file read + self-sign, not because this cached error is unreliable.
    client_identity_error: Option<String>,
    /// The single active outbound connection (spec/03 §3.1, TODO M4.4 —
    /// "one active ClientSession at a time; opening a new connection drops
    /// the old"). Replacing this field with a new session drops (and
    /// gracefully tears down, `ClientSession`'s `Drop` impl) whatever was
    /// here before; `None` means never connected, or the operator hit
    /// Disconnect/Dismiss.
    client_session: Option<mictrace_server::net::client_session::ClientSession>,
    /// Client-mode's local replay-transport mirror (spec/03 §3.2 "client-
    /// side mirror, no server feedback in v1", TODO M4.14) — driven by the
    /// same `TransportCommand`s this app sends over the wire
    /// ([`apply_transport`](Self::apply_transport)), and ticked once per
    /// frame ([`advance_client_transport`](Self::advance_client_transport))
    /// so its cursor extrapolates at `sample_rate` between commands the
    /// exact same way the server-side per-listener `Transport` does. Reused
    /// directly (not a bespoke mirror type) since it's already the pure,
    /// dependency-light state machine spec/03 §3.2 points at; `live_edge`
    /// comes from `client_session`'s `ClockEstimator`, never a server
    /// round trip. Reset to a fresh `Live` state whenever a new
    /// `ClientSession` is created (`start_client_connect`) *and* whenever
    /// [`advance_client_transport`](Self::advance_client_transport) finds no
    /// `Connected` context on any given frame — the latter also covers
    /// `ClientSession`'s own internal auto-reconnect (Reconnecting ->
    /// Connected on a fresh `Welcome`, no new `ClientSession` object), which
    /// resets every other per-connection store and always lands on a
    /// server-side `Transport` that starts `Live`. A stale mirror from a
    /// previous connection or connection epoch must never linger.
    client_transport: mictrace_engine::transport::Transport,
    /// The `Instant` [`advance_client_transport`](Self::advance_client_transport)
    /// last ticked `client_transport` from — `None` right after a fresh
    /// connect (nothing to extrapolate from yet, this frame's tick is a
    /// zero-length no-op).
    client_transport_last_tick: Option<Instant>,
    /// Client-mode's "you were denied" toast timing (spec/03 §3.6, TODO
    /// M4.9's design decision) — observed every frame against
    /// `client_session`'s live `denial_state()`, painted near the top of
    /// the channel grid in `client_mode`'s status area. Reset by
    /// `start_client_connect` whenever a brand-new `ClientSession` replaces
    /// the old one (that method's own doc comment covers why); left alone
    /// across a mere automatic reconnect of the *same* session — the
    /// underlying `DenialState` resetting to `denial_count: 0` on its own
    /// epoch reset already makes this render nothing until a real
    /// post-reconnect denial happens (`DenyToast::observe`'s doc comment).
    client_deny_toast: DenyToast,
    /// The Connect window's manual `host:port` text field — `Arc<Mutex<>>`
    /// so its deferred-viewport closure can edit it directly via the mutex
    /// guard (`audio_settings`'s established convention for a deferred
    /// viewport's own simple text state), no action-queueing needed for a
    /// plain keystroke.
    connect_manual_text: Arc<Mutex<String>>,
    /// The Connect window's pairing-code entry field — same direct-mutation
    /// convention as `connect_manual_text`.
    connect_pairing_code_input: Arc<Mutex<String>>,
    /// The Connect window's last connect-attempt error (a manual-entry
    /// parse/DNS-resolution failure, or `ClientSession::connect` itself
    /// failing) — set by `apply_pending_connect_actions`/
    /// `start_client_connect`, cleared at the start of the next attempt.
    connect_error: Arc<Mutex<Option<String>>>,
    /// The Connect window's queued Connect/SubmitPairingCode/Disconnect
    /// clicks (`connect_window::ConnectAction`) — same "deferred viewport
    /// can't call `&mut self`, so queue and apply next frame" shape as
    /// `pending_network_actions`.
    pending_connect_actions: Arc<Mutex<Vec<crate::connect_window::ConnectAction>>>,
    /// `--connect=<host[:port]>` (TODO M4.8, `cli::CliOptions::connect`'s
    /// own doc comment): applied once, on the very first `update()` frame
    /// (`apply_cli_connect`), then left `None` — this is CLI *sugar* for
    /// what the Connect window's manual-entry field already does, not a
    /// live setting anything re-reads.
    pending_cli_connect: Option<(String, u16)>,
    /// Whether a client-mode `cpal` output stream (`mictrace_server::
    /// client_output`) is currently open on this thread (TODO M4.8, design
    /// decision #3: "Stream lifecycle tied to the session — open on
    /// Connected, close on disconnect/failure"). Polled/driven every frame
    /// by `poll_client_output` against `self.client_session`'s live state;
    /// never touched from anywhere else.
    client_output_open: bool,
    /// Set the moment `poll_client_output` has made *one* attempt to open
    /// the stream for the current "should be open" span (success or
    /// failure), so a device error doesn't retry every single frame —
    /// `device::device_by_name`/`default_output_device` walk the whole
    /// cpal host device list, not free to call at 60 Hz. Reset back to
    /// `false` whenever the span ends (disconnect/failure), so the *next*
    /// connection gets a fresh attempt in case the operator fixed the
    /// device in the meantime.
    client_output_attempted: bool,
    /// Set by `poll_client_output` when opening the client-mode output
    /// stream fails (e.g. the default/configured output device isn't
    /// 48 kHz — `client_output::ClientOutputError::SampleRateMismatch`,
    /// resampling out of scope per that module's doc comment) — shown in
    /// the Connect window/Diagnostics so a technician sees *why* a
    /// connected session is silent, rather than a generic "no sound."
    /// Cleared on every successful open and whenever the session ends.
    client_output_error: Option<String>,
    /// First-run setup wizard (spec/05 §5.13, TODO X.48): `Some` while
    /// active, in which case `render_root` renders it and returns before
    /// the menu bar/grid/deferred viewports. `None` on every existing test
    /// path (`MictraceApp::new` never sets this — see
    /// `activate_first_run_wizard_if_needed`'s doc comment) and whenever
    /// the wizard's own Launch/"Run setup again" close it.
    setup_wizard: Option<setup_wizard::SetupWizardState>,
}

/// Ids are 0-indexed to match `Patch`/`EngineTick`/`MeterFrame`, which all
/// address channels as device input `0..count` — the display name is
/// 1-indexed for humans, but `id` itself must never be shifted from that
/// internal indexing or the patch/meter join in `viewmodel.rs` silently
/// mismatches (a channel always reads as unpatched/silent).
fn build_channel_entries(count: u16) -> Vec<ChannelEntry> {
    (0..count)
        .map(|i| ChannelEntry {
            id: i,
            name: format!("Ch {}", i + 1),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        })
        .collect()
}

/// Resizes `channels` to match a newly opened device's channel count —
/// `start_audio`'s doc comment covers why this can't just stay at whatever
/// `channels` already held. A no-op when the count hasn't changed, so a
/// same-device restart leaves any manual patch edits alone. `focused_index`
/// is clamped along with it so a shrink can't leave it pointing past the end
/// of the new grid.
fn resize_channels_for_device(
    channels: &mut Vec<ChannelEntry>,
    focused_index: &mut usize,
    device_channel_count: u16,
) {
    let target = usize::from(device_channel_count);
    if target == channels.len() {
        return;
    }
    // Grow/shrink in place rather than rebuilding the list. Rebuilding threw
    // away every channel's name, actor, mic link and mic-check state, which
    // was survivable when this only ran once at audio start but is not: the
    // Active-Input-Channels Apply button (spec/05 §5.9) makes resizing a thing
    // an operator does repeatedly while setting up, and losing the names they
    // just typed each time would make the control unusable.
    if target < channels.len() {
        channels.truncate(target);
    } else {
        let existing = channels.len();
        channels.extend(
            build_channel_entries(device_channel_count)
                .into_iter()
                .skip(existing),
        );
    }
    *focused_index = (*focused_index).min(channels.len().saturating_sub(1));
}

/// Applies Settings→Audio's "Active input channels" cap (`AudioSettings::
/// active_input_channels`) to the device's actual opened channel count,
/// before that count reaches `resize_channels_for_device`. `None` (the
/// default) passes the device count through unchanged — today's behavior of
/// exposing every channel the device reports. Clamped to `1..=
/// device_channel_count` so a stale setting from a previously-larger device
/// can't ask for more channels than are actually open, and never down to 0
/// (an empty grid).
fn active_channel_count(device_channel_count: u16, active_input_channels: Option<u16>) -> u16 {
    active_input_channels.map_or(device_channel_count, |n| n.clamp(1, device_channel_count))
}

/// The pure mode-branch half of
/// [`MictraceApp::apply_selection`](MictraceApp::apply_selection) (TODO
/// M4.13), factored into a free function purely so the routing decision is
/// unit-testable without constructing a live `ClientSession` — `true`
/// (client mode) routes a selection over the wire
/// (`set_client_selection`/`Command::Listen`); `false` (server mode) routes
/// it through `SharedSelection` (`set_selection`).
fn selection_route_is_wire(client_mode_active: bool) -> bool {
    client_mode_active
}

/// A brand-new show's starting grid: sized to whichever input device is the
/// OS default (falling back to `FALLBACK_CHANNEL_COUNT`), 1:1 patched.
/// Shared by `new()` (no show file to load, or the remembered one is
/// missing/corrupt) and the File menu's "New".
fn default_channels_and_patch(devices: &[DeviceInfo]) -> (Vec<ChannelEntry>, Patch) {
    let channel_count = devices
        .iter()
        .find(|d| d.kind == DeviceKind::Input && d.is_default)
        .map_or(FALLBACK_CHANNEL_COUNT, |d| d.channels)
        .clamp(1, MAX_CHANNEL_COUNT);
    let channels = build_channel_entries(channel_count);
    let mut patch = Patch::new();
    patch.map_one_to_one(channel_count);
    (channels, patch)
}

/// spec/05 §5.2's card mock "RF A ▂▄▆  B ▂▃▁   Q ●●●●○" (TODO M5.4) — two
/// mini bar meters scaled -120..-20 dBm (matching the Timeline RF lane's own
/// scale, `paint_rf_lane`) plus a 5-dot quality readout, shared between
/// `show_card` (server mode) and `show_network_card` (client mode) so the
/// row grows both card paths by the same amount (design note: "keep card
/// height changes minimal and consistent between server/client card
/// paths"). Dot/bar shapes are `Painter`-drawn rather than text glyphs —
/// this codebase's own established convention (see `show_card`'s "pk"
/// comment): egui's bundled font subset doesn't cover geometric dingbats
/// like ▲/● the spec mock itself uses, even though it covers common emoji.
/// Absent telemetry (every field `None` — an unbound channel or no
/// telemetry source configured, spec/05 §5.2 "unbound... reads as silence")
/// paints a single dim placeholder rather than fake zero bars.
/// The subslice of `rf_history` still inside `window` behind `now` — the
/// pure "which samples are still on-screen" half of [`paint_rf_lane`], split
/// out so it's unit-testable without an `egui::Painter`/`Context`.
/// `rf_history` is oldest-first (`TelemetryHistory::samples`'s doc comment),
/// and "behind now" only ever grows older going backward through it, so
/// there's a single crossover point — a `partition_point` binary search
/// rather than a linear filter. [`paint_rf_lane`]'s own doc comment covers
/// why this has to be a hard cull (drop entirely) rather than the clamp its
/// `x_for` used to do: the ring holds ~5 min but `window` can be much
/// smaller, and clamping left every sample older than the window piled up
/// at the left edge instead of just not being there.
fn rf_samples_in_window(
    rf_history: &[TelemetrySample],
    now: Instant,
    window: Duration,
) -> &[TelemetrySample] {
    let first_visible =
        rf_history.partition_point(|s| now.saturating_duration_since(s.at) > window);
    &rf_history[first_visible..]
}

/// Clean lead-in/lead-out padded around a contributed clip's fault region
/// (spec/08 §8.9: "recordings need generous clean lead-in/lead-out around
/// each fault region — the negative context _inside_ a positive file is part
/// of the test"). Matches §8.10's own 5 s FD-capture pre-roll rather than
/// inventing a second number for the same idea.
const CONTRIBUTE_LEAD_SECS: u64 = 5;

/// Widens a fault's own range by [`CONTRIBUTE_LEAD_SECS`] on each side,
/// clamped to what the replay ring still actually holds — the exported clip
/// for a mark, as distinct from the fault region *inside* it that
/// [`regions_within_clip`] annotates.
///
/// An alert doesn't go through this: its `replay_range` is already
/// `at-10s..at+5s` (`open_contribute_for_alert`), which is lead-in/lead-out
/// by construction.
fn padded_clip_range(valid: &Range<u64>, range: &Range<u64>, sample_rate: u32) -> Range<u64> {
    let lead = CONTRIBUTE_LEAD_SECS * u64::from(sample_rate.max(1));
    let start = range.start.saturating_sub(lead).max(valid.start);
    let end = range.end.saturating_add(lead).min(valid.end);
    // A range that no longer intersects the ring at all leaves the caller's
    // own aged-out handling to fire, rather than being silently inverted.
    if start >= end {
        return range.clone();
    }
    start..end
}

/// The `MarkedEvent`s on `channel` that overlap `clip`, rebased to seconds
/// from the clip's start — spec/08 §8.9's `regions`, which is what makes the
/// lead-in/lead-out [`padded_clip_range`] adds meaningful: §8.9 wants clean
/// negative context inside a positive file, and that only reads as negative
/// if the positive part is bounded.
///
/// Every overlapping mark contributes, not just the one that opened the
/// dialog: a tech who marked three separate crackles inside one stretch has
/// annotated all three, and dropping the other two would relabel them as
/// clean context. Clamped to the clip (a mark running past either edge
/// contributes only its visible part) and sorted, since `fixture.json`'s
/// regions read as an ordered annotation.
fn regions_within_clip(
    marks: &[MarkedEvent],
    channel: ChannelId,
    clip: &Range<u64>,
    sample_rate: u32,
) -> Vec<mictrace_core::mtfixture::FaultRegion> {
    let rate = f64::from(sample_rate.max(1));
    let mut regions: Vec<mictrace_core::mtfixture::FaultRegion> = marks
        .iter()
        .filter(|mark| mark.channel == channel)
        .filter_map(|mark| {
            let start = mark.range.start.max(clip.start);
            let end = mark.range.end.min(clip.end);
            (start < end).then(|| mictrace_core::mtfixture::FaultRegion {
                start_s: (start - clip.start) as f64 / rate,
                end_s: (end - clip.start) as f64 / rate,
            })
        })
        .collect();
    regions.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
    regions
}

/// Rebases a channel's retained RF/telemetry ring onto an exported clip's
/// own timebase — spec/08 §8.6's `telemetry.json`, "RF A/B, quality,
/// battery, carrier over the same window". Split out as a free function for
/// the same reason [`rf_samples_in_window`] is: unit-testable without a
/// live `AudioSession`.
///
/// **The two clocks don't match, and that's the documented cost here.** The
/// ring is a UI-side accumulation stamped with wall-clock `Instant`s
/// (`crate::telemetry_history::TelemetrySample::at`'s own doc comment: there
/// is no server-authoritative telemetry series to replay, so there is no
/// shared sample clock to place it on), while `range` is in absolute
/// samples. `live_edge` is the one point the two are known to coincide at,
/// so each sample's position in the clip is derived by walking back from
/// there: a reading `elapsed` behind `now` sits `elapsed` behind the live
/// edge, and the clip starts `(live_edge - range.start) / rate` behind it.
/// Any drift between the audio device's clock and the host's accumulates
/// across that gap — at the ring's 500 ms sample cadence and the ≤ 65 s
/// clips §8.10 caps captures at, it stays far below the cadence itself, so
/// it cannot move a reading into the wrong second of the fixture. A
/// fixture whose fusion test needs tighter alignment than that wants
/// scripted telemetry (spec/08 §8.9: "real or scripted"), not this.
///
/// Readings outside the clip are dropped rather than clamped, same hard-cull
/// reasoning [`rf_samples_in_window`] documents: a bundle claiming a reading
/// at `t_s: 0` that was actually taken a minute later is worse than a
/// bundle with no reading there.
fn telemetry_series_for_clip(
    rf_history: &[TelemetrySample],
    now: Instant,
    live_edge: u64,
    range: &Range<u64>,
    sample_rate: u32,
) -> Vec<mictrace_core::mtfixture::TelemetryEntry> {
    let rate = f64::from(sample_rate.max(1));
    let clip_start_behind_now_s = live_edge.saturating_sub(range.start) as f64 / rate;
    let clip_len_s = range.end.saturating_sub(range.start) as f64 / rate;
    rf_history
        .iter()
        .filter_map(|sample| {
            let t_s =
                clip_start_behind_now_s - now.saturating_duration_since(sample.at).as_secs_f64();
            (t_s >= 0.0 && t_s <= clip_len_s).then_some(mictrace_core::mtfixture::TelemetryEntry {
                t_s,
                rf_a_dbm: sample.rf_a_dbm,
                rf_b_dbm: sample.rf_b_dbm,
                quality: sample.quality,
                battery: sample.battery,
                carrier: sample.carrier,
            })
        })
        .collect()
}

/// The pure "find this channel's resolved telemetry, if any" half of
/// [`MictraceApp::evaluate_alerts`]'s per-channel join, split out so it's
/// unit-testable without a live `AudioSession` (same reasoning as
/// [`rf_samples_in_window`] just above) — `evaluate_alerts` calls this once
/// per channel per frame, exactly like its `meters`/`fd_scores` sibling
/// joins. Returns `None` for a channel with no matching, bound
/// `TelemetryUpdate` (spec/04 §4.5: `channel` is `None` for an unbound
/// receiver reading, and there may be no reading — bound or not — at all)
/// so [`AlertKind::Battery`]/[`AlertKind::LowRf`] never evaluate for it.
fn telemetry_reading_for_channel(
    telemetry_now: &[mictrace_proto::TelemetryUpdate],
    channel: mictrace_core::patch::ChannelId,
) -> Option<TelemetryReading> {
    telemetry_now
        .iter()
        .find(|t| t.channel == Some(channel))
        .map(|t| TelemetryReading {
            battery: t.battery,
            rf_a_dbm: t.rf_a_dbm,
            rf_b_dbm: t.rf_b_dbm,
            carrier: t.carrier,
            quality: t.quality,
        })
}

/// One RF antenna's (A or B) polyline point-runs from `visible` (already
/// [`rf_samples_in_window`]-culled) — `dbm_of` selects which field. Split
/// into a new segment (a separate `Vec`, drawn as a separate `egui::Shape::
/// line`) wherever a sample lacks that field, so a real telemetry gap (the
/// receiver stopped reporting for a while) or a single-antenna receiver's
/// permanently-absent B reading never bridges into a straight line that
/// would read as continuous data — same "never a fake reading" rule
/// [`paint_rf_lane`]'s own doc comment already applies to an unbound
/// channel's whole lane, just at the per-sample level. A segment shorter
/// than 2 points is dropped (nothing to draw a line between).
fn rf_line_segments(
    visible: &[TelemetrySample],
    dbm_of: impl Fn(&TelemetrySample) -> Option<i16>,
    x_for: impl Fn(Instant) -> f32,
    dbm_to_y: impl Fn(i16) -> f32,
) -> Vec<Vec<egui::Pos2>> {
    let mut segments = Vec::new();
    let mut current: Vec<egui::Pos2> = Vec::new();
    for sample in visible {
        match dbm_of(sample) {
            Some(dbm) => current.push(egui::pos2(x_for(sample.at), dbm_to_y(dbm))),
            None if current.len() >= 2 => segments.push(std::mem::take(&mut current)),
            None => current.clear(),
        }
    }
    if current.len() >= 2 {
        segments.push(current);
    }
    segments
}

/// Alert timeline markers (spec/05 §5.3), extended for TODO M5.6: colored
/// by the event's fused `likely_cause` and hoverable for a text tooltip —
/// spec/08 §8.3: "UIs render it as a badge on the alert row and in the
/// timeline marker tooltip". `alerts_panel::likely_cause_color`/
/// `likely_cause_label` are the same mapping the alerts panel row badge
/// uses, so a tech sees one consistent color vocabulary across both views.
/// `LikelyCause::Unknown` (the common case: only `AlertKind::Fd` with bound
/// telemetry is ever classified) keeps the original plain-red tick, so every
/// other kind's marker looks exactly as it did before this task. Shared
/// between server- and client-mode Timeline windows
/// (`show_waveform_windows`/`show_network_waveform_window`) so both render
/// identically, same precedent `paint_rf_lane` (just below) already follows
/// for the RF lane (spec/05 §5.2's client-mode parity rule).
#[allow(clippy::too_many_arguments)]
fn paint_alert_markers(
    ui: &egui::Ui,
    painter: &egui::Painter,
    rect: egui::Rect,
    marks: &[(u64, mictrace_core::alerts::LikelyCause)],
    live_edge: u64,
    sample_rate: u32,
    window_secs: u64,
    marker_len: f32,
    id_salt: &str,
) {
    for (idx, &(at, cause)) in marks.iter().enumerate() {
        let x =
            rect.left() + marker_fraction(at, live_edge, sample_rate, window_secs) * rect.width();
        let stroke = egui::Stroke::new(2.0_f32, alerts_panel::likely_cause_color(cause));
        painter.line_segment(
            [
                egui::pos2(x, rect.top()),
                egui::pos2(x, rect.top() + marker_len),
            ],
            stroke,
        );
        // A narrow interact-only hit region right at the tick, purely for
        // the hover tooltip -- the level lane underneath stays
        // click-to-seek-anywhere (this fn's own callers' existing comment on
        // why a dedicated marker hit-test is otherwise out of scope).
        let hit_rect = egui::Rect::from_min_max(
            egui::pos2(x - 3.0, rect.top()),
            egui::pos2(x + 3.0, rect.top() + marker_len),
        );
        ui.interact(
            hit_rect,
            ui.id().with(id_salt).with(idx),
            egui::Sense::hover(),
        )
        .on_hover_text(format!(
            "cause: {}",
            alerts_panel::likely_cause_label(cause)
        ));
    }
}

/// Height of the RF lane's quality ribbon, and the gap between it and the
/// dBm plot above it — see [`paint_rf_lane`] for why quality was moved out
/// from behind the traces into a strip of its own.
const RF_QUALITY_RIBBON_H: f32 = 7.0;
const RF_QUALITY_RIBBON_GAP: f32 = 3.0;

/// The RF lane's quality ribbon as contiguous `(x0, x1, quality)` spans,
/// each sample filling the horizontal span up to the next one and runs of
/// equal quality merged into a single span. The pure half of the ribbon,
/// split out for the same reason [`rf_samples_in_window`] is (unit-testable
/// without an `egui::Painter`).
///
/// Contiguity is the whole point, not an optimisation: the ribbon used to
/// be one 2 px vertical tick per sample at a sub-pixel x, so as `now`
/// advanced the ticks beat against the pixel grid and the strip visibly
/// crawled sideways under a lane whose data wasn't moving that way at all.
/// A merged span is a solid band that simply slides.
///
/// Samples with no quality reading contribute no span — the lane background
/// shows through as a gap, which reads as "no reading" rather than as the
/// dark end of a colour ramp (`theme::rf_quality_color`'s own doc comment).
fn rf_quality_spans(
    visible: &[TelemetrySample],
    x_for: impl Fn(Instant) -> f32,
    right: f32,
) -> Vec<(f32, f32, u8)> {
    let mut spans: Vec<(f32, f32, u8)> = Vec::new();
    for (i, sample) in visible.iter().enumerate() {
        let Some(quality) = sample.quality else {
            continue;
        };
        let x0 = x_for(sample.at);
        // The newest sample runs out to the live edge: it's the current
        // reading until the next poll says otherwise.
        let x1 = visible.get(i + 1).map_or(right, |next| x_for(next.at));
        if x1 <= x0 {
            continue;
        }
        match spans.last_mut() {
            // Extend only across an exact seam: a gap left by a sample with
            // no quality has to stay a gap even if the readings either side
            // of it agree.
            Some(last) if last.2 == quality && (last.1 - x0).abs() < 0.01 => last.1 = x1,
            _ => spans.push((x0, x1, quality)),
        }
    }
    spans
}

/// The Timeline window's RF lane (spec/05 §5.3 item 3: "RF A / RF B — two
/// overlaid lines (dBm) + quality as a background heat strip", TODO M5.4),
/// shared between `show_waveform_windows` (server mode) and
/// `show_network_waveform_window` (client mode) so both render it
/// identically (spec/05 §5.2's client-mode parity rule, extended to
/// telemetry — `crate::telemetry_history`'s own doc comment). Empty
/// `rf_history` (a channel with no bound telemetry) paints an empty lane,
/// never a flatlined fake reading (spec/05 §5.2 "unbound... reads as
/// silence").
/// `now` is passed in rather than read here so a frozen ring can pin it
/// (spec/05 §5.3): this lane positions every sample as "elapsed behind now",
/// so a live clock would walk a held history leftward off the lane even
/// though the samples themselves never change.
///
/// The lane is split into a dBm plot and a quality ribbon along its bottom
/// edge, rather than §5.3's literal "quality as a background heat strip"
/// behind the traces. The spec's phrasing assumes quality is quiet
/// background; in practice a healthy channel painted the *entire* lane a
/// bright green and the two traces it was supposed to sit behind became
/// unreadable, so the two data series now get disjoint space. Everything
/// §5.3 asks the lane to show is still shown, in the same lane — this is a
/// layout choice within it, not a scope change.
///
/// `rf_min_dbm` is the channel's resolved `AlertThresholds::rf_min_dbm`,
/// drawn as a labelled rule exactly the way the FD lane draws its own
/// threshold, so "is this dip actually going to alert?" is answerable by
/// looking rather than by remembering the setting. `None` (client mode,
/// which has no resolved thresholds) simply omits the rule.
fn paint_rf_lane(
    painter: &egui::Painter,
    rect: egui::Rect,
    rf_history: &[TelemetrySample],
    window_secs: u64,
    now: Instant,
    rf_min_dbm: Option<i16>,
) {
    painter.rect_filled(rect, 2.0, theme::TIMELINE_SUBLANE_BG);
    // Quality ribbon pinned to the bottom edge, dBm plot above it. Clamped
    // so a lane squeezed shorter than the ribbon still paints something
    // sane instead of an inverted rect.
    let ribbon = egui::Rect::from_min_max(
        egui::pos2(
            rect.left(),
            (rect.bottom() - RF_QUALITY_RIBBON_H).max(rect.top()),
        ),
        rect.max,
    );
    let plot = egui::Rect::from_min_max(
        rect.min,
        egui::pos2(
            rect.right(),
            (ribbon.top() - RF_QUALITY_RIBBON_GAP).max(rect.top() + 1.0),
        ),
    );
    // -120..-20 dBm scale, matching the card RF row's own bar scaling
    // (`theme::rf_fraction`).
    let dbm_to_y = |dbm: i16| -> f32 { plot.bottom() - theme::rf_fraction(dbm) * plot.height() };
    // Mid-scale rule, so a trace's height is readable without counting
    // pixels off the lane edges.
    painter.line_segment(
        [
            egui::pos2(plot.left(), dbm_to_y(-70)),
            egui::pos2(plot.right(), dbm_to_y(-70)),
        ],
        egui::Stroke::new(1.0, theme::TIMELINE_LANE_GRID),
    );
    let window = Duration::from_secs(window_secs.max(1));
    let visible = rf_samples_in_window(rf_history, now, window);
    if !visible.is_empty() {
        let x_for = |at: Instant| -> f32 {
            let behind = now.saturating_duration_since(at);
            let frac = 1.0 - (behind.as_secs_f32() / window.as_secs_f32()).clamp(0.0, 1.0);
            rect.left() + frac * rect.width()
        };
        for (x0, x1, quality) in rf_quality_spans(visible, x_for, rect.right()) {
            // Whole-pixel edges: adjacent spans still tile exactly (each
            // one starts where the last ended), and the band stops
            // shimmering as it slides.
            let (x0, x1) = (x0.round(), x1.round());
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(x0, ribbon.top()),
                    egui::pos2(x1.max(x0 + 1.0), ribbon.bottom()),
                ),
                0.0,
                theme::rf_quality_color(quality),
            );
        }
        // B first and thinner, so A stays on top where the two cross.
        for segment in rf_line_segments(visible, |s| s.rf_b_dbm, x_for, dbm_to_y) {
            painter.add(egui::Shape::line(
                segment,
                egui::Stroke::new(1.2, theme::RF_TRACE_B),
            ));
        }
        for segment in rf_line_segments(visible, |s| s.rf_a_dbm, x_for, dbm_to_y) {
            painter.add(egui::Shape::line(
                segment,
                egui::Stroke::new(1.6, theme::RF_TRACE_A),
            ));
        }
    }
    if let Some(min_dbm) = rf_min_dbm {
        let y = dbm_to_y(min_dbm);
        painter.extend(egui::Shape::dashed_line(
            &[egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)],
            egui::Stroke::new(1.0, theme::AMBER_ADVISORY),
            4.0,
            4.0,
        ));
    }
    // Scale ends in the left gutter, matching the FD lane's "100"/"0".
    painter.text(
        egui::pos2(plot.left() + 3.0, plot.top() + 1.0),
        egui::Align2::LEFT_TOP,
        "-20",
        theme::mono(9.0),
        theme::TIMELINE_LANE_LABEL,
    );
    painter.text(
        egui::pos2(plot.left() + 3.0, plot.bottom() - 1.0),
        egui::Align2::LEFT_BOTTOM,
        "-120",
        theme::mono(9.0),
        theme::TIMELINE_LANE_LABEL,
    );
    paint_rf_legend(painter, plot, visible.last(), rf_min_dbm);
}

/// The RF lane's top-right legend: what the two traces are, and what the
/// newest visible sample actually reads. Split out of [`paint_rf_lane`]
/// purely to keep that function's paint order readable.
///
/// This is the readability half of the lane's redesign: the old lane
/// labelled itself "RF A/B (dBm) -120..-20" — a string that says what the
/// axis *is* but never what it currently *says*, so reading a value off it
/// meant eyeballing a polyline against an unmarked scale. Colour-keyed A/B
/// swatches carry the "which line is which" half of that string, and the
/// numbers carry the half the operator actually wants.
///
/// Painted over a translucent chip because the live edge is the right-hand
/// end of the lane: the newest trace samples run underneath this text, and
/// on a booth screen legibility of the number wins over an unobstructed
/// last few pixels of line.
fn paint_rf_legend(
    painter: &egui::Painter,
    plot: egui::Rect,
    latest: Option<&TelemetrySample>,
    rf_min_dbm: Option<i16>,
) {
    let font = theme::mono(9.0);
    // "--" rather than a number for an axis this receiver doesn't report,
    // same "never a fake reading" contract as the traces themselves.
    let dbm_text = |dbm: Option<i16>| dbm.map_or_else(|| "--".to_string(), |d| d.to_string());
    let mut chips: Vec<(String, egui::Color32)> = vec![("RF".to_string(), theme::TEXT_DIM)];
    match latest {
        Some(sample) => {
            // Below the alert threshold reads in the threshold's own amber,
            // so the number and the dashed rule agree at a glance.
            let dbm_color = |dbm: Option<i16>, base: egui::Color32| match (dbm, rf_min_dbm) {
                (Some(d), Some(min)) if d < min => theme::AMBER_ADVISORY,
                _ => base,
            };
            chips.push((
                format!("A {}", dbm_text(sample.rf_a_dbm)),
                dbm_color(sample.rf_a_dbm, theme::RF_TRACE_A),
            ));
            chips.push((
                format!("B {}", dbm_text(sample.rf_b_dbm)),
                dbm_color(sample.rf_b_dbm, theme::RF_TRACE_B),
            ));
            if let Some(quality) = sample.quality {
                chips.push((
                    format!("Q {}/5", quality.min(5)),
                    theme::rf_quality_color(quality.min(5)),
                ));
            }
            chips.push(("dBm".to_string(), theme::TEXT_FAINT));
        }
        // An empty lane says so, rather than leaving the operator to decide
        // whether "no line" means no signal or no telemetry.
        None => chips.push(("no telemetry".to_string(), theme::TEXT_FAINT)),
    }
    let galleys: Vec<_> = chips
        .into_iter()
        .map(|(text, color)| painter.layout_no_wrap(text, font.clone(), color))
        .collect();
    let gap = 6.0;
    let width: f32 =
        galleys.iter().map(|g| g.size().x).sum::<f32>() + gap * (galleys.len() - 1) as f32;
    let height = galleys.iter().fold(0.0_f32, |h, g| h.max(g.size().y));
    let top = plot.top() + 1.0;
    let left = (plot.right() - 4.0 - width).max(plot.left());
    painter.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(left - 3.0, top - 1.0),
            egui::vec2(width + 6.0, height + 2.0),
        ),
        2.0,
        theme::TIMELINE_CROSSHAIR_LABEL_BG,
    );
    let mut x = left;
    for galley in galleys {
        let w = galley.size().x;
        painter.galley(egui::pos2(x, top), galley, theme::TEXT);
        x += w + gap;
    }
}

impl MictraceApp {
    /// `cc` is only read for `egui_appmenu::AppMenu::new` (it needs
    /// `cc.egui_ctx` everywhere, and the window's HWND on Windows) — every
    /// other field here is built the same way it always was. Test call
    /// sites pass `&test_creation_context()` (below), which `AppMenu::new`
    /// never actually inspects under `cfg(test)`.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        devices: Vec<DeviceInfo>,
        log_ring: LogRing,
        options: CliOptions,
    ) -> Self {
        let (mut channels, mut patch) = default_channels_and_patch(&devices);
        let mut output_patch = OutputPatch::stereo_front();
        let mut ltc_config = LtcConfig::default();
        let mut audio_settings = AudioSettings::default();
        let mut alert_thresholds = AlertThresholds::default();
        let mut alert_group_overrides: HashMap<GroupId, AlertThresholds> = HashMap::new();
        let mut alert_sound_settings = AlertSoundSettings::default();
        let mut network_listen = ListenSettings::default();
        let mut network_osc = network_settings::OscBridgeSettings::default();
        let mut appearance_settings = AppearanceSettings::default();
        let mut telemetry_sources = Vec::new();
        let mut bindings = BindingTable::default();
        let mut mic_inventory = MicInventory::default();
        let mut actor_library = mictrace_core::actor::ActorLibrary::default();
        let mut notebook = mictrace_core::notebook::Notebook::default();
        let mut groups: Vec<Group> = Vec::new();
        let mut snapshots: Vec<Snapshot> = Vec::new();
        // "open the previously opened show file when opening, if it doesn't
        // exist then start new" — the remembered path is only ever written
        // by a successful Save/Save As/Open (see `show_file::remember_last_show_path`),
        // so a missing file here just means "nothing to reopen," not an error.
        let mut current_show_path = None;
        let mut show_file_error = None;
        if let Some(last_path) = show_file::last_show_path() {
            if last_path.is_file() {
                match ShowFile::load(&last_path) {
                    Ok(show) => {
                        patch = show.project.patch;
                        // The launch reopen restores field-for-field what
                        // `apply_show_file` does — output_patch included
                        // (missed when X.59 fixed the other three legs:
                        // a saved monitor routing reverted to stereo-front
                        // on every relaunch).
                        output_patch = show.project.output_patch;
                        ltc_config = show.project.ltc;
                        channels = show.project.channels;
                        audio_settings = show.audio_settings;
                        alert_thresholds = show.alert_thresholds;
                        alert_group_overrides = show.alert_group_overrides;
                        alert_sound_settings = show.alert_sound_settings;
                        network_listen = show.network_listen;
                        network_osc = show.osc_bridge;
                        appearance_settings = show.appearance_settings;
                        telemetry_sources = show.project.telemetry_sources;
                        bindings = show.project.bindings;
                        mic_inventory = show.project.mic_inventory;
                        actor_library = show.project.actor_library;
                        notebook = show.project.notebook;
                        groups = show.project.groups;
                        snapshots = show.project.snapshots;
                        current_show_path = Some(last_path);
                    }
                    Err(e) => {
                        show_file_error = Some(format!(
                            "Failed to reopen last show ({}): {e}",
                            last_path.display()
                        ));
                    }
                }
            }
        }

        // Loaded once, independent of whether `--no-network` was passed:
        // the identity's persistence (and any error resolving/reading it)
        // doesn't depend on whether this run intends to use it — surfacing
        // the error in Diagnostics either way is more honest than pretending
        // it succeeded just because networking is off this run.
        let (network_identity, network_identity_error) =
            match mictrace_server::net::ServerIdentity::load_or_generate() {
                Ok(identity) => (Some(Arc::new(identity)), None),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to load/generate server TLS identity; networking disabled");
                    (None, Some(err.to_string()))
                }
            };
        // Loaded once, independent of `network_enabled`/session state —
        // same rationale as `network_identity` just above (Settings→Network
        // must be able to show/edit this list even with no session
        // running). A missing/corrupt persisted file just starts empty
        // (`PairedClientsStore::load_or_default`'s own doc comment covers
        // why that's an acceptable, self-healing failure mode here, unlike
        // the TLS identity's hard error).
        let paired_clients = mictrace_server::net::pairing::PairedClientsStore::load_or_default();
        // Loaded once, independent of session state — the Connect window
        // (TODO M4.4) must work whether or not a *local* audio session
        // (and therefore a `NetworkServer`) is running, since it's about
        // this instance connecting *out* to some other server, an
        // orthogonal concern. A missing/corrupt persisted file just starts
        // empty (`TofuStore::load_or_default`'s doc comment covers the same
        // self-healing rationale `PairedClientsStore`'s does).
        let client_tofu_store = mictrace_server::net::tofu::TofuStore::load_or_default();
        // Probed once here purely to have something to show in the Connect
        // window before the operator's first connect attempt; the actual
        // identity used for each connection is freshly loaded again at
        // that point (`start_client_connect`'s doc comment covers why: it's
        // cheap, and avoids needing a `Clone` impl for a private-key type).
        let client_identity_error =
            match mictrace_server::net::client::ClientIdentity::load_or_generate() {
                Ok(_) => None,
                Err(err) => {
                    tracing::warn!(error = %err, "failed to load/generate client TLS identity; outbound connections disabled");
                    Some(err.to_string())
                }
            };

        Self {
            output_patch: Arc::new(Mutex::new(output_patch)),
            ltc_config: Arc::new(Mutex::new(ltc_config)),
            patch_tab: Arc::new(Mutex::new(patch_editor::PatchTab::default())),
            pending_channel_resize: Arc::new(Mutex::new(None)),
            devices,
            log_ring,
            replay_window_secs: options.replay_window_secs,
            network_identity,
            network_identity_error,
            network: None,
            network_applied: None,
            last_hash_broadcast: Instant::now(),
            repaint_ctx: cc.egui_ctx.clone(),
            network_port: Arc::new(Mutex::new(options.network_port)),
            network_enabled: options.network_enabled,
            network_error: None,
            paired_clients,
            pending_network_actions: Arc::new(Mutex::new(Vec::new())),
            show_connect_window: false,
            mdns_browser: None,
            client_tofu_store,
            client_identity_error,
            client_session: None,
            client_transport: mictrace_engine::transport::Transport::new(),
            client_transport_last_tick: None,
            client_deny_toast: DenyToast::default(),
            connect_manual_text: Arc::new(Mutex::new(String::new())),
            connect_pairing_code_input: Arc::new(Mutex::new(String::new())),
            connect_error: Arc::new(Mutex::new(None)),
            pending_connect_actions: Arc::new(Mutex::new(Vec::new())),
            pending_cli_connect: options.connect.clone(),
            client_output_open: false,
            client_output_attempted: false,
            client_output_error: None,
            show_diagnostics: false,
            show_about: false,
            show_patch_editor: false,
            show_actor_library: false,
            actor_library_draft: Arc::new(Mutex::new(Default::default())),
            actor_library_photos: Arc::new(Mutex::new(Default::default())),
            show_settings: false,
            settings_section: Arc::new(Mutex::new(settings::SettingsSection::default())),
            audio_settings: Arc::new(Mutex::new(audio_settings)),
            network_listen: Arc::new(Mutex::new(network_listen)),
            network_osc: Arc::new(Mutex::new(network_osc)),
            network_osc_input: Arc::new(Mutex::new((String::new(), String::new()))),
            appearance_settings: Arc::new(Mutex::new(appearance_settings)),
            photo_textures: PhotoTextureCache::default(),
            wire_photos: WirePhotos::default(),
            client_photo_textures: ClientPhotoTextures::default(),
            diagnostics_stats: None,
            diagnostics_last_refresh: Instant::now(),
            occupancy_history: OccupancyHistory::default(),
            occupancy_peak_frac: 0.0,
            occupancy_last_refresh: Instant::now(),
            drift_passes_logged: 0,
            process_ram_bytes: None,
            process_ram_last_refresh: Instant::now(),
            process_start: Instant::now(),
            channels: Arc::new(Mutex::new(channels)),
            patch: Arc::new(Mutex::new(patch)),
            telemetry_sources: Arc::new(Mutex::new(telemetry_sources)),
            bindings: Arc::new(Mutex::new(bindings)),
            mic_inventory: Arc::new(Mutex::new(mic_inventory)),
            actor_library: Arc::new(Mutex::new(actor_library)),
            notebook: Arc::new(Mutex::new(notebook)),
            groups: Arc::new(Mutex::new(groups)),
            snapshots: Arc::new(Mutex::new(snapshots)),
            show_groups_panel: false,
            groups_panel_state: Arc::new(Mutex::new(GroupsPanelState::default())),
            pending_group_actions: Arc::new(Mutex::new(Vec::new())),
            show_notebook_panel: false,
            notebook_panel_state: Arc::new(Mutex::new(NotebookPanelState::default())),
            pending_notebook_actions: Arc::new(Mutex::new(Vec::new())),
            actor_edit_target: None,
            actor_edit_form: ActorEditForm::default(),
            telemetry_source_form: Arc::new(Mutex::new(TelemetrySourceForm::default())),
            telemetry_scan_panel: Arc::new(Mutex::new(telemetry_scan::ScanPanel::default())),
            pending_telemetry_actions: Arc::new(Mutex::new(Vec::new())),
            telemetry_history: HashMap::new(),
            telemetry_now: Vec::new(),
            current_show_path,
            show_file_error,
            save_as_rx: None,
            autosave: mictrace_core::project::Autosave::new(),
            autosave_baseline: None,
            autosave_last_check: Instant::now(),
            menu: Self::build_menu(cc),
            selection: ListenSelection::None,
            shared_selection: SharedSelection::default(),
            focused_index: 0,
            solo_mode_armed: false,
            solo_awaiting_first_click: false,
            pending_solo_click: None,
            mic_check_mode: false,
            mic_check_was_complete: false,
            audio: None,
            audio_error: None,
            audio_start: Arc::new(Mutex::new(AudioStartState::Idle)),
            pending_audio_start: None,
            last_latency: None,
            latency_error: None,
            latency_test: Arc::new(Mutex::new(LatencyTestState::Idle)),
            latency_test_requested: Arc::new(AtomicBool::new(false)),
            pending_command: None,
            pending_ui_commands: Arc::new(Mutex::new(Vec::new())),
            waveform_columns: Vec::with_capacity(CARD_WAVEFORM_COLUMNS),
            waveform_amps: Vec::new(),
            timeline_points: Vec::new(),
            fd_amps: Vec::new(),
            open_waveform_window: None,
            focus_pin: None,
            last_cue: None,
            osc_mirror_seen: (None, None),
            mic_history_open: None,
            export_status: Arc::new(Mutex::new(None)),
            pending_channel_export: Arc::new(Mutex::new(None)),
            timeline_drag: Arc::new(Mutex::new(HashMap::new())),
            pending_range_export: Arc::new(Mutex::new(None)),
            timeline_focus: Arc::new(Mutex::new(None)),
            timeline_prior_selection: None,
            frozen_lanes: None,
            pending_server_commands: Arc::new(Mutex::new(Vec::new())),
            pending_client_commands: Arc::new(Mutex::new(Vec::new())),
            pending_client_replay_export: Arc::new(Mutex::new(HashMap::new())),
            pending_patch_broadcast: Arc::new(Mutex::new(false)),
            window_sizes: Arc::new(Mutex::new(WindowSizes::default())),
            show_alerts_panel: false,
            contribute_dialog: Arc::new(Mutex::new(
                contribute_dialog::ContributeDialogState::default(),
            )),
            pending_contribute_actions: Arc::new(Mutex::new(Vec::new())),
            alert_sound_settings: Arc::new(Mutex::new(alert_sound_settings)),
            alert_thresholds: Arc::new(Mutex::new(alert_thresholds)),
            alert_group_overrides: Arc::new(Mutex::new(alert_group_overrides)),
            alert_ack_all_confirm: false,
            show_big_ltc: false,
            big_ltc_always_on_top: Arc::new(AtomicBool::new(false)),
            ltc_frame: None,
            setup_wizard: None,
        }
    }

    /// `muda` (macOS/Windows) requires the process main thread, which is
    /// exactly where `eframe::run_native`'s builder closure (and so `new`)
    /// runs in production. A `cargo test` harness thread isn't that main
    /// thread — every existing unit test constructs a `MictraceApp` directly
    /// (see `activate_first_run_wizard_if_needed`'s doc comment below) — so
    /// this switches to `AppMenu::new_in_window` under `cfg(test)`, the same
    /// role `install_native_menu`'s own `cfg(test)` branch used to play. See
    /// `egui_appmenu`'s crate docs on why that switch has to be the caller's
    /// choice rather than something the crate can detect itself.
    #[cfg(test)]
    fn build_menu(cc: &eframe::CreationContext<'_>) -> crate::app_menu::AppMenu {
        crate::app_menu::AppMenu::new_in_window(cc, crate::app_menu::definition())
    }

    #[cfg(not(test))]
    fn build_menu(cc: &eframe::CreationContext<'_>) -> crate::app_menu::AppMenu {
        crate::app_menu::AppMenu::new(cc, crate::app_menu::definition())
    }

    /// Activates the first-run setup wizard (spec/05 §5.13, TODO X.48) if
    /// this looks like a genuinely fresh install: `show_file::
    /// last_show_path()` returns `None` (no last-opened-show pointer at
    /// all — a missing/unloadable *file* it points at still counts as "had
    /// one", same as `new()`'s own reopen-attempt treats it), and the
    /// operator hasn't already chosen client mode via `--connect` (`cli.rs`'s
    /// `CliOptions::connect`, stashed in `pending_cli_connect` by `new()` —
    /// checking that field here instead of re-parsing CLI options keeps this
    /// method needing nothing `new()` didn't already compute).
    ///
    /// **Deliberately not called from `MictraceApp::new` itself.** Every
    /// existing unit test constructs an app via `MictraceApp::new(&test_creation_context(), vec![],
    /// LogRing::default(), CliOptions::default())` directly, and
    /// `show_file::last_show_path()`'s `cfg(test)` redirection to a
    /// per-process temp file (that method's own doc comment) means it
    /// returns `None` in literally every test process — so a naive
    /// activation check inside `new()` would have put every existing
    /// `render_root` test into the wizard and broken the suite. Splitting
    /// activation into its own method, called exactly once from `main.rs`
    /// right after construction, keeps the wizard inert for every test
    /// without either editing those tests or teaching `show_file` about a
    /// wizard it has no other reason to know exists.
    pub fn activate_first_run_wizard_if_needed(&mut self) {
        if self.pending_cli_connect.is_some() {
            return;
        }
        if show_file::last_show_path().is_some() {
            return;
        }
        self.setup_wizard = Some(setup_wizard::SetupWizardState::new());
    }

    /// Reopens the setup wizard at Welcome (its menu-bar "Setup wizard…"
    /// entry, Window section — spec/05 §5.1/§5.13, TODO X.48). Always
    /// starts fresh, regardless of whether the wizard was ever run before
    /// or how far an earlier run got.
    fn open_setup_wizard(&mut self) {
        self.setup_wizard = Some(setup_wizard::SetupWizardState::new());
    }

    /// The wizard's whole per-frame UI (spec/05 §5.13, TODO X.48) — shell
    /// (rail + footer, `setup_wizard`'s pure layout helpers) around
    /// whichever screen is active.
    ///
    /// **The take-then-put-back pattern.** `self.setup_wizard` is `take()`n
    /// into a local `wiz` for the whole call, rather than matched with
    /// `if let Some(wiz) = self.setup_wizard.as_mut() { .. }` — the latter
    /// would hold a mutable borrow of `self.setup_wizard` for the entire
    /// function, and every screen below needs `&mut self` at the same time
    /// (to lock `self.channels`/`self.patch`/etc. and call
    /// `self.start_audio()`/`self.write_show_to()`/etc. — this module's own
    /// doc comment on why the wizard can do that directly, unlike a
    /// deferred viewport). Taking the state out first turns `wiz` into an
    /// ordinary local variable with no borrow relationship to `self` at
    /// all, so the rest of this function (and everything it calls) can use
    /// `self` and `wiz` freely, in any order, without the borrow checker
    /// treating them as aliased. [`WizardExit`] is what tells this function
    /// what to put back when it's done.
    fn render_setup_wizard(&mut self, ui: &mut egui::Ui) {
        let Some(mut wiz) = self.setup_wizard.take() else {
            return;
        };
        let screen = wiz.screen;

        // The wizard's layout is designed down to `setup_wizard::
        // MIN_INNER_SIZE` and no further (that constant's doc comment), so
        // for as long as it's active the OS window enforces that floor —
        // and if the window is currently *smaller* (reopened from the menu
        // after the operator shrank the grid), grow it once to fit. Once
        // per wizard, not per frame (`window_sized`'s doc comment); the
        // constraint itself is released in the `WizardExit::Close` arm
        // below so the grid keeps its freedom to shrink.
        if !wiz.window_sized {
            wiz.window_sized = true;
            let ctx = ui.ctx();
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(
                setup_wizard::MIN_INNER_SIZE,
            ));
            // Same `viewport().inner_rect` read every window-size-
            // remembering viewport closure in this file uses; `None`
            // (headless test contexts) just skips the one-shot grow.
            let current = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size());
            if let Some(current) = current {
                if current.x < setup_wizard::MIN_INNER_SIZE.x
                    || current.y < setup_wizard::MIN_INNER_SIZE.y
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                        current.max(setup_wizard::MIN_INNER_SIZE),
                    ));
                }
            }
        }

        if setup_wizard::shows_rail(screen) {
            egui::Panel::left("wizard-rail")
                .exact_size(246.0)
                .resizable(false)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::BG_CHROME)
                        .inner_margin(egui::Margin::symmetric(10, 20)),
                )
                .show(ui, |ui| {
                    self.wizard_paint_rail(ui, &mut wiz);
                });
        }
        if setup_wizard::shows_footer(screen) {
            egui::Panel::bottom("wizard-footer")
                .exact_size(64.0)
                .resizable(false)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::BG_CHROME)
                        .stroke(egui::Stroke::new(1.0, theme::STROKE_SUBTLE))
                        .inner_margin(egui::Margin::symmetric(20, 0)),
                )
                .show(ui, |ui| {
                    self.wizard_paint_footer(ui, &mut wiz);
                });
        }

        let mut exit = WizardExit::Continue;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_APP)
                    .inner_margin(egui::Margin::symmetric(32, 28)),
            )
            .show(ui, |ui| {
                // The I/O screen alone gets a horizontal scrollbar: its
                // embedded Settings panels (Audio, Telemetry Scan, the
                // patch editor) have minimum widths sized for the Settings
                // window. `setup_wizard::MIN_INNER_SIZE` is chosen so they
                // fit without it — this is the safety net for the case
                // where the OS didn't honor the floor (some tiling window
                // managers ignore min-size hints), not a path a normal
                // resize can reach. Every other screen fits and stays
                // vertical-only. The screen is part of the salt so each
                // screen keeps its own scroll state — one shared offset
                // would carry the I/O screen's horizontal scroll position
                // into screens that can't scroll back.
                let scroll = if screen == WizardScreen::ServerIo {
                    egui::ScrollArea::both()
                } else {
                    egui::ScrollArea::vertical()
                };
                scroll
                    .id_salt(("wizard-content-scroll", screen))
                    .auto_shrink([false, false])
                    .show(ui, |ui| match screen {
                        WizardScreen::Welcome => self.wizard_show_welcome(ui, &mut wiz),
                        WizardScreen::Load => self.wizard_show_load(ui, &mut wiz),
                        WizardScreen::Mode => self.wizard_show_mode(ui, &mut wiz),
                        WizardScreen::ServerConnection => {
                            self.wizard_show_server_connection(ui, &mut wiz)
                        }
                        WizardScreen::ServerIo => self.wizard_show_server_io(ui, &mut wiz),
                        WizardScreen::Actors => self.wizard_show_actors(ui, &mut wiz),
                        WizardScreen::Save => self.wizard_show_save(ui, &mut wiz),
                        WizardScreen::ClientConnection => {
                            self.wizard_show_client_connection(ui, &mut wiz)
                        }
                        WizardScreen::ClientOutput => self.wizard_show_client_output(ui, &mut wiz),
                        WizardScreen::Ready => exit = self.wizard_show_ready(ui, &mut wiz),
                    });
            });

        match exit {
            WizardExit::Continue => self.setup_wizard = Some(wiz),
            WizardExit::Close => {
                self.setup_wizard = None;
                self.sync_network_after_wizard();
                // Release the wizard's minimum-size floor (set in the
                // `window_sized` block above) — zero means unconstrained,
                // the same state the window launches in.
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::Vec2::ZERO));
            }
            WizardExit::Restart => {
                // Deliberately keeps the fresh state's `window_sized:
                // false`: re-asserting the (already-satisfied) floor once
                // is harmless, and it means Restart and first activation
                // share one code path.
                self.setup_wizard = Some(setup_wizard::SetupWizardState::new());
            }
        }
    }

    /// The left rail's numbered/check step dots (spec/05 §5.13) — only
    /// painted for flow screens (`render_setup_wizard`'s `shows_rail`
    /// guard). Clicking a visited or current step jumps to it; future
    /// steps are inert (`setup_wizard::RailStepState`'s doc comment).
    fn wizard_paint_rail(&mut self, ui: &mut egui::Ui, wiz: &mut setup_wizard::SetupWizardState) {
        let steps = setup_wizard::rail_steps(wiz.screen, wiz.mode);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(match wiz.mode {
                    Some(WizardMode::Client) => "CLIENT SETUP",
                    _ => "SERVER SETUP",
                })
                .color(theme::TEXT_FAINT)
                .small(),
            );
        });
        ui.add_space(10.0);

        let mut clicked_target = None;
        for (i, step) in steps.iter().enumerate() {
            let is_current = step.state == setup_wizard::RailStepState::Current;
            let (mark, dot_color) = match step.state {
                setup_wizard::RailStepState::Done => ("✓".to_string(), theme::OK),
                setup_wizard::RailStepState::Current => ((i + 1).to_string(), theme::ACCENT),
                setup_wizard::RailStepState::Future => ((i + 1).to_string(), theme::TEXT_FAINT),
            };
            let text_color = if is_current {
                theme::TEXT
            } else if step.state == setup_wizard::RailStepState::Done {
                theme::TEXT_DIM
            } else {
                theme::TEXT_FAINT
            };
            let clickable = step.state != setup_wizard::RailStepState::Future;
            let mut clicked = false;
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.colored_label(dot_color, mark);
                ui.add_enabled_ui(clickable, |ui| {
                    if ui
                        .selectable_label(
                            is_current,
                            egui::RichText::new(step.label).color(text_color),
                        )
                        .clicked()
                    {
                        clicked = true;
                    }
                });
            });
            if clicked {
                clicked_target = Some(step.screen);
            }
        }
        if let Some(target) = clicked_target {
            wizard_go(wiz, target);
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(14.0);
            ui.separator();
            let show_file_label = wiz
                .loaded_show_name
                .clone()
                .unwrap_or_else(|| format!("{}.mictrace (new)", wiz.file_name));
            ui.label(
                egui::RichText::new(show_file_label)
                    .color(theme::TEXT_DIM)
                    .small(),
            );
            ui.label(
                egui::RichText::new("SHOW FILE")
                    .color(theme::TEXT_FAINT)
                    .small(),
            );
        });
    }

    /// The bottom footer bar: "← Back", the step counter, an optional
    /// "Skip" (Actors step only), and the primary Next button (spec/05
    /// §5.13). One handler for Skip and Next — the mock's own script wires
    /// both to `next()`, since Skip is just a lower-emphasis way to trigger
    /// the identical transition.
    fn wizard_paint_footer(&mut self, ui: &mut egui::Ui, wiz: &mut setup_wizard::SetupWizardState) {
        let screen = wiz.screen;
        let mode = wiz.mode;
        ui.horizontal(|ui| {
            let back_enabled = screen != WizardScreen::Welcome;
            ui.add_enabled_ui(back_enabled, |ui| {
                if md3::outlined_button(ui, "← Back").clicked() {
                    self.wizard_handle_back(wiz);
                }
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let has_recents = !wiz.recents.is_empty();
                let disabled = setup_wizard::next_disabled(screen, mode, has_recents);
                ui.add_enabled_ui(!disabled, |ui| {
                    if md3::filled_button(ui, setup_wizard::next_label(screen, mode)).clicked() {
                        self.wizard_handle_next(wiz);
                    }
                });
                if setup_wizard::can_skip(screen) && md3::text_button(ui, "Skip").clicked() {
                    self.wizard_handle_next(wiz);
                }
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(setup_wizard::counter_text(screen, mode))
                        .color(theme::TEXT_FAINT)
                        .small(),
                );
            });
        });
    }

    fn wizard_handle_back(&mut self, wiz: &mut setup_wizard::SetupWizardState) {
        let loaded = wiz.loaded_show_name.is_some();
        let target = setup_wizard::back_screen(wiz.screen, wiz.mode, loaded);
        wizard_go(wiz, target);
    }

    /// The one Next/Skip/Continue/"Open show"/"Finish" handler — most
    /// screens have no side effect beyond `setup_wizard::next_screen`, but
    /// Load (open the picked show) and Save (write the show file, then
    /// commit any pending actor-library edits) do, and only advance on
    /// success.
    fn wizard_handle_next(&mut self, wiz: &mut setup_wizard::SetupWizardState) {
        match wiz.screen {
            WizardScreen::Load => {
                if let Some(row) = wiz.recents.get(wiz.load_pick).cloned() {
                    if self.load_show_from_path(row.path) {
                        wiz.loaded_show_name = Some(row.name);
                        wizard_go(wiz, setup_wizard::next_screen(WizardScreen::Load, wiz.mode));
                    }
                }
            }
            WizardScreen::Save => self.wizard_commit_save(wiz),
            screen => wizard_go(wiz, setup_wizard::next_screen(screen, wiz.mode)),
        }
    }

    /// The Save screen's Next/"Finish" — turns the file-name/folder fields
    /// into a real bundle path (same `bundle_show_path`/`create_bundle_dirs`
    /// call pair `save_show_as` uses for its `rfd` save panel result, just
    /// fed from the wizard's own two text fields instead) and writes it via
    /// [`write_show_to`](Self::write_show_to) — the exact save path every
    /// other Save/Save As in the app uses, so a wizard-created show is in
    /// every way an ordinarily-saved one.
    ///
    /// The actor library draft is committed **here**, not on the Actors
    /// step, deliberately: a picked headshot can only be copied into a
    /// project directory once one exists (`actor_library_view`'s own doc
    /// comment on why headshots copy only on Save), and in this flow that
    /// directory is created by *this* method — committing any earlier would
    /// silently drop the very first headshot an operator ever picks in this
    /// app (spec/05 §5.13's own note on this ordering).
    fn wizard_commit_save(&mut self, wiz: &mut setup_wizard::SetupWizardState) {
        let file_name = wiz.file_name.trim().to_string();
        let folder = wiz.folder.trim().to_string();
        if file_name.is_empty() {
            wiz.save_error = Some("Enter a file name.".to_string());
            return;
        }
        if folder.is_empty() {
            wiz.save_error = Some("Choose a folder (Browse…).".to_string());
            return;
        }
        let picked = PathBuf::from(&folder).join(&file_name);
        let Some(path) = show_file::bundle_show_path(&picked) else {
            wiz.save_error = Some(format!(
                "Couldn't use that name for a show folder: {}",
                picked.display()
            ));
            return;
        };
        if let Err(e) = show_file::create_bundle_dirs(&path) {
            wiz.save_error = Some(format!("Failed to create the show folder: {e}"));
            return;
        }
        self.write_show_to(&path);
        if let Some(err) = self.show_file_error.clone() {
            wiz.save_error = Some(err);
            return;
        }
        let draft_dirty = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_dirty();
        if draft_dirty {
            // `save_actor_library` commits the draft into the *live*
            // library (and copies headshots — possible now that the write
            // above set `current_show_path`) but never writes the show
            // file itself, so without the second write the file saved a
            // moment ago would be missing the entire cast until autosave's
            // debounce caught up — a window where a crash loses the cast
            // the operator just watched get "saved".
            self.save_actor_library();
            self.write_show_to(&path);
            if let Some(err) = self.show_file_error.clone() {
                wiz.save_error = Some(err);
                return;
            }
        }
        wiz.save_error = None;
        let target = setup_wizard::next_screen(WizardScreen::Save, wiz.mode);
        wizard_go(wiz, target);
    }

    // --- Welcome / Load / Mode -----------------------------------------

    fn wizard_show_welcome(&mut self, ui: &mut egui::Ui, wiz: &mut setup_wizard::SetupWizardState) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.5 - 190.0).max(20.0));
            let (rect, _) = ui.allocate_exact_size(egui::vec2(76.0, 76.0), egui::Sense::hover());
            ui.painter().rect_stroke(
                rect,
                theme::RADIUS_CARD,
                egui::Stroke::new(2.0, theme::ACCENT),
                egui::StrokeKind::Inside,
            );
            ui.painter()
                .circle_filled(rect.center(), 13.0, theme::ACCENT);
            ui.add_space(26.0);
            ui.label(
                egui::RichText::new("MICTRACE")
                    .font(theme::mono(36.0))
                    .color(theme::TEXT),
            );
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(
                    "Wireless microphone monitoring for live theatre.\nNo show is loaded. \
                     Start a new one, or resume.",
                )
                .color(theme::TEXT_DIM),
            );
            ui.add_space(34.0);
            ui.horizontal(|ui| {
                // `vertical_centered` centers single widgets but starts a
                // `horizontal` row at the left edge; egui has no
                // centered-row primitive, so nudge by half the leftover
                // width (the pair measures ~230px at the default text
                // size — an estimate is fine, a few px off is invisible).
                ui.add_space(((ui.available_width() - 230.0) / 2.0).max(0.0));
                if md3::filled_button(ui, "New show").clicked() {
                    wiz.mode = None;
                    wiz.loaded_show_name = None;
                    wizard_go(wiz, WizardScreen::Mode);
                }
                if md3::outlined_button(ui, "Load show…").clicked() {
                    wizard_go(wiz, WizardScreen::Load);
                }
            });
            ui.add_space(44.0);
            ui.label(
                egui::RichText::new(
                    "Booth machine → run as Server. Wings / FOH / A2 tablet → run as Client.",
                )
                .color(theme::TEXT_FAINT)
                .small(),
            );
        });
    }

    fn wizard_show_load(&mut self, ui: &mut egui::Ui, wiz: &mut setup_wizard::SetupWizardState) {
        ui.label(
            egui::RichText::new("Load show")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new(
                "Recent show files on this machine. Loading restores channels, patch, \
                 telemetry map and actor library.",
            )
            .color(theme::TEXT_FAINT),
        );
        ui.add_space(22.0);

        if wiz.recents.is_empty() {
            ui.label(
                egui::RichText::new("No recent shows on this machine yet.").color(theme::TEXT_DIM),
            );
        } else {
            egui::Frame::new()
                .stroke(egui::Stroke::new(1.0, theme::STROKE_CARD))
                .corner_radius(theme::RADIUS_CARD)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (i, row) in wiz.recents.iter().enumerate() {
                        let selected = wiz.load_pick == i;
                        let resp = md3::list_item(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new(&row.name).color(theme::TEXT));
                                ui.label(
                                    egui::RichText::new(row.path.display().to_string())
                                        .color(theme::TEXT_FAINT)
                                        .small(),
                                );
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} ch · {}",
                                            row.channel_count, row.when
                                        ))
                                        .color(theme::TEXT_DIM)
                                        .small(),
                                    );
                                },
                            );
                        });
                        let region = ui.interact(
                            resp.response.rect,
                            ui.id().with(("wizard-load-row", i)),
                            egui::Sense::click(),
                        );
                        if selected {
                            ui.painter().rect_stroke(
                                region.rect,
                                theme::RADIUS_CARD,
                                egui::Stroke::new(1.0, theme::ACCENT),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if region.clicked() {
                            wiz.load_pick = i;
                        }
                    }
                });
        }

        ui.add_space(18.0);
        ui.horizontal(|ui| {
            if md3::outlined_button(ui, "Browse…").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Open Show")
                    .add_filter("mictrace show", &["mictrace"])
                    .pick_file()
                {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("show")
                        .to_string();
                    if self.load_show_from_path(path) {
                        wiz.loaded_show_name = Some(name);
                        wizard_go(wiz, WizardScreen::Mode);
                    }
                }
            }
            ui.label(
                egui::RichText::new(
                    "A loaded show still asks for mode and connection — hardware differs per \
                     machine.",
                )
                .color(theme::TEXT_FAINT)
                .small(),
            );
        });
        if let Some(err) = &self.show_file_error {
            ui.colored_label(theme::DANGER, err);
        }
    }

    fn wizard_show_mode(&mut self, ui: &mut egui::Ui, wiz: &mut setup_wizard::SetupWizardState) {
        ui.label(
            egui::RichText::new("Run this machine as")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new("One Server per show. Any number of Clients.")
                .color(theme::TEXT_FAINT),
        );
        ui.add_space(24.0);
        // `columns`, not a `horizontal` of `set_width` scopes: columns cap
        // each child's *max* width too, which is what makes the body text
        // wrap instead of one long line dragging its card past the
        // window's right edge (set_width alone only raises the minimum).
        ui.columns(2, |cols| {
            self.wizard_mode_card(
                &mut cols[0],
                wiz,
                WizardMode::Server,
                "Server",
                "Owns the audio hardware and receiver telemetry. Runs the channel grid, \
                 replay ring and fault detection. Booth machine, alongside the A1.",
                &[
                    "Input + output devices, patch editor",
                    "Receiver scan & channel mapping",
                    "Actor library, show file",
                ],
            );
            self.wizard_mode_card(
                &mut cols[1],
                wiz,
                WizardMode::Client,
                "Client",
                "Mirrors the server's grid over the network and monitors solo audio \
                 locally. For an A2 supervising and triaging mics during the run.",
                &[
                    "Discover or pair with a server",
                    "Local output device",
                    "No hardware ownership",
                ],
            );
        });
    }

    fn wizard_mode_card(
        &mut self,
        ui: &mut egui::Ui,
        wiz: &mut setup_wizard::SetupWizardState,
        mode: WizardMode,
        title: &str,
        body: &str,
        bullets: &[&str],
    ) {
        let selected = wiz.mode == Some(mode);
        let frame = egui::Frame::new()
            .fill(if selected {
                theme::BG_CARD_HOVER
            } else {
                theme::BG_CARD
            })
            .stroke(egui::Stroke::new(
                1.0,
                if selected {
                    theme::ACCENT
                } else {
                    theme::STROKE_CARD
                },
            ))
            .corner_radius(theme::RADIUS_CARD)
            .inner_margin(egui::Margin::same(20));
        let resp = frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let dot_color = if selected {
                    theme::ACCENT
                } else {
                    theme::STROKE_CARD
                };
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 6.0, dot_color);
                ui.label(
                    egui::RichText::new(title)
                        .font(theme::title_medium())
                        .color(theme::TEXT),
                );
            });
            ui.add_space(12.0);
            ui.label(egui::RichText::new(body).color(theme::TEXT_DIM).small());
            ui.add_space(14.0);
            for bullet in bullets {
                ui.label(
                    egui::RichText::new(format!("· {bullet}"))
                        .color(theme::TEXT_FAINT)
                        .small(),
                );
            }
        });
        let region = ui.interact(
            resp.response.rect,
            ui.id().with(("wizard-mode-card", title)),
            egui::Sense::click(),
        );
        if region.clicked() {
            wiz.mode = Some(mode);
        }
    }

    // --- Server flow -----------------------------------------------------

    /// Server Connection step: bind interfaces (the real `ListenSettings`
    /// editor, `network_settings::show_listen_settings`) and port, plus a
    /// short informational Pairing card — the mock's static/regeneratable
    /// pairing code and "require approval" toggle don't exist in the real
    /// protocol (spec/03 §3.1 generates a fresh six-digit code per unknown
    /// client, surfaced via Settings→Network's pending list), so this just
    /// says so rather than pretending to configure it.
    fn wizard_show_server_connection(
        &mut self,
        ui: &mut egui::Ui,
        _wiz: &mut setup_wizard::SetupWizardState,
    ) {
        ui.label(
            egui::RichText::new("Connection — Server")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(egui::RichText::new("Where clients reach this machine.").color(theme::TEXT_FAINT));
        ui.add_space(16.0);

        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            md3::section_heading(ui, "Bind interfaces");
            ui.add_space(6.0);
            let interfaces = mictrace_server::net::interfaces::enumerate_interfaces();
            let mut listen = self
                .network_listen
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            network_settings::show_listen_settings(ui, &mut listen, &interfaces);
            drop(listen);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Port");
                let mut port = self.network_port.lock().unwrap_or_else(|p| p.into_inner());
                ui.add(egui::DragValue::new(&mut *port).range(1..=65535));
            });
            ui.small(
                "`--port` at launch still overrides this. The server starts (or restarts) \
                 when setup closes.",
            );
        });

        ui.add_space(16.0);
        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            md3::section_heading(ui, "Pairing");
            ui.add_space(4.0);
            ui.small(
                "First-time clients trigger a six-digit code prompt on this machine. Approve \
                 or cancel it any time from Settings → Network.",
            );
        });
    }

    /// The Server I/O step's Devices card — the real Settings→Audio panel
    /// (`settings::show`), whose Apply resizes the grid the same way it
    /// does there.
    fn wizard_io_devices_card(&mut self, ui: &mut egui::Ui) {
        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            // No card heading of our own — `settings::show` paints its own
            // "Devices" section heading on its first row.
            let audio_running = self.audio.is_some();
            let devices = self.devices.clone();
            let mut audio_settings = self
                .audio_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let apply = settings::show(ui, &devices, &mut audio_settings, audio_running);
            drop(audio_settings);
            if let Some(count) = apply {
                self.apply_channel_resize(count);
            }
        });
    }

    /// The Server I/O step's Receiver-telemetry card — the real
    /// Settings→Telemetry Scan sub-panel (`telemetry_scan::show`), with the
    /// same per-frame `ScanPanel::poll` the Settings viewport gives it (a
    /// started scan's results land via `poll`, never via `show`) and a
    /// periodic repaint while a scan runs so those results appear without
    /// waiting for the next input event.
    fn wizard_io_telemetry_card(
        &mut self,
        ui: &mut egui::Ui,
        wiz: &mut setup_wizard::SetupWizardState,
    ) {
        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            md3::section_heading(ui, "Receiver telemetry");
            let configured = self
                .telemetry_sources
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let bindings = self
                .bindings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let channel_ids: Vec<u16> = self
                .channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .map(|c| c.id)
                .collect();
            wiz.scan_panel.poll(&configured);
            if wiz.scan_panel.is_scanning() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(200));
            }
            let actions = telemetry_scan::show(
                ui,
                &mut wiz.scan_panel,
                &configured,
                &channel_ids,
                &bindings,
            );
            for action in actions {
                self.apply_telemetry_action(action);
            }
        });
    }

    /// Server I/O & telemetry step: devices (`settings::show`'s Apply
    /// resizes the grid the same way Settings→Audio does), receiver scan
    /// (`telemetry_scan::show`), and the patch editor (`patch_editor::show`,
    /// paints its own Input/Output tabs).
    fn wizard_show_server_io(
        &mut self,
        ui: &mut egui::Ui,
        wiz: &mut setup_wizard::SetupWizardState,
    ) {
        ui.label(
            egui::RichText::new("I/O & telemetry")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new("Audio devices, patch, and receiver mapping.")
                .color(theme::TEXT_FAINT),
        );
        ui.add_space(16.0);

        // Side by side only when there's genuinely room for two of the
        // embedded Settings panels (the design mock's 1100px layout);
        // stacked below that — the app's initial window is 640px wide, and
        // a half-column of that is unusable for either panel. `columns`
        // rather than `set_width` scopes for the same wrap-vs-overflow
        // reason as `wizard_show_mode`.
        if ui.available_width() >= 900.0 {
            ui.columns(2, |cols| {
                self.wizard_io_devices_card(&mut cols[0]);
                self.wizard_io_telemetry_card(&mut cols[1], wiz);
            });
        } else {
            self.wizard_io_devices_card(ui);
            ui.add_space(16.0);
            self.wizard_io_telemetry_card(ui, wiz);
        }

        ui.add_space(16.0);
        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let device_input_count = self.patch_device_input_count();
            let device_output_count = self
                .audio
                .as_ref()
                .map(|a| a.capture.routing().len() as u16)
                .unwrap_or(0);
            let mut patch = self.patch.lock().unwrap_or_else(|p| p.into_inner());
            let mut output_patch = self.output_patch.lock().unwrap_or_else(|p| p.into_inner());
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let mut ltc_config = self.ltc_config.lock().unwrap_or_else(|p| p.into_inner());
            let patch_before = patch.clone();
            let output_before = output_patch.clone();
            let ltc_before = *ltc_config;
            let ltc_status = self.audio.as_ref().and_then(|a| a.ltc.snapshot());
            let renames = patch_editor::show(
                ui,
                &mut wiz.patch_tab,
                &mut patch,
                &mut output_patch,
                &mut channels,
                device_input_count,
                device_output_count,
                &mut ltc_config,
                ltc_status,
                self.audio.is_some(),
            );
            let patch_changed = *patch != patch_before;
            // Same mid-show-reopen rationale as the routing push below: a
            // designation edit must reach the live tick thread's decoder.
            if *ltc_config != ltc_before {
                if let Some(audio) = &self.audio {
                    audio
                        .ltc_control
                        .set(ltc_config.source_input, ltc_config.fps_override);
                }
            }
            drop(ltc_config);
            // On the first-run path audio isn't running yet and nothing
            // here matters beyond the mutated `Patch`/`OutputPatch` state
            // itself — but the wizard can be reopened mid-show (Window →
            // Setup wizard…), and then an edit in this embed must reach
            // the live callback's routing table and connected clients the
            // same way the Patch Editor window's identical edit would.
            if *output_patch != output_before {
                if let Some(audio) = &self.audio {
                    audio.capture.routing().apply(&output_patch);
                }
            }
            drop(patch);
            drop(output_patch);
            drop(channels);
            if patch_changed {
                // Flag set and drained in the same frame: the pump run
                // that normally drains it doesn't happen while the wizard
                // has taken over the frame (`render_root`'s early return),
                // so waiting on it would postpone the broadcast until the
                // wizard closed.
                *self
                    .pending_patch_broadcast
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = true;
                self.apply_pending_patch_broadcast();
            }
            for (channel, name) in renames {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::EditChannel {
                        channel,
                        patch: mictrace_proto::ChannelPatch::new(Some(name)),
                    },
                );
            }
        });
    }

    /// Actor library step: the real Actor Library panel
    /// (`actor_library_view::show`), sharing `self.actor_library_draft`
    /// with the real Actor Library window (so leaving the wizard open and
    /// editing via the menu, or vice versa, never diverges). Deliberately
    /// does **not** commit the draft — see
    /// [`wizard_commit_save`](Self::wizard_commit_save)'s doc comment on
    /// why headshot copies have to wait for the Save step.
    fn wizard_show_actors(&mut self, ui: &mut egui::Ui, _wiz: &mut setup_wizard::SetupWizardState) {
        ui.label(
            egui::RichText::new("Actor library")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new(
                "Optional now. Cast can be added or edited any time from the grid — this step \
                 just gets a list in place before the first cue-to-cue.",
            )
            .color(theme::TEXT_FAINT),
        );
        ui.add_space(16.0);

        let dirty = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_dirty();
        if !dirty {
            self.rebuild_actor_library_draft();
        }

        let choices = {
            let channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            actor_library_view::channel_choices(&channels)
        };
        let project_dir = self
            .current_show_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf());
        let mut draft = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut appearance = self
            .appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut photos = self
            .actor_library_photos
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let actions = actor_library_view::show(
            ui,
            &mut draft,
            &choices,
            &mut appearance.card_label,
            |ui, actor| {
                paint_actor_thumbnail(ui, &mut photos, project_dir.as_deref(), actor);
            },
        );
        drop(draft);
        drop(appearance);
        drop(photos);
        for action in actions {
            match action {
                actor_library_view::ActorAction::PickPhoto(index) => self.pick_actor_photo(index),
                actor_library_view::ActorAction::Revert => self.rebuild_actor_library_draft(),
                // Deliberately inert here — see this method's doc comment.
                // The panel's own "● unsaved" marker stays accurate either
                // way, since nothing here clears `dirty`.
                actor_library_view::ActorAction::Save => {}
            }
        }
    }

    fn wizard_show_save(&mut self, ui: &mut egui::Ui, wiz: &mut setup_wizard::SetupWizardState) {
        ui.label(
            egui::RichText::new("Save show")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new(
                "Everything above — patch, telemetry map, cast — is written to one file.",
            )
            .color(theme::TEXT_FAINT),
        );
        ui.add_space(16.0);

        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("wizard-save-fields")
                .num_columns(2)
                .show(ui, |ui| {
                    ui.label("File name");
                    ui.horizontal(|ui| {
                        ui.add(md3::text_field(&mut wiz.file_name));
                        ui.label(egui::RichText::new(".mictrace").color(theme::TEXT_FAINT));
                    });
                    ui.end_row();

                    ui.label("Folder");
                    ui.horizontal(|ui| {
                        ui.add(md3::text_field(&mut wiz.folder).desired_width(280.0));
                        if md3::outlined_button(ui, "Browse…").clicked() {
                            if let Some(folder) = rfd::FileDialog::new()
                                .set_title("Choose a folder")
                                .pick_folder()
                            {
                                wiz.folder = folder.display().to_string();
                            }
                        }
                    });
                    ui.end_row();
                });
        });

        ui.add_space(12.0);
        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("WRITTEN TO FILE")
                    .color(theme::TEXT_FAINT)
                    .small(),
            );
            ui.add_space(6.0);
            for line in [
                "Input / output patch",
                "Receiver → channel map",
                "Actor library + headshots",
                "Alert thresholds & sounds",
                "Audio device selection & buffer",
                "Network listen interfaces & appearance",
            ] {
                ui.label(
                    egui::RichText::new(format!("· {line}"))
                        .color(theme::TEXT_DIM)
                        .small(),
                );
            }
        });

        if let Some(err) = &wiz.save_error {
            ui.add_space(8.0);
            ui.colored_label(theme::DANGER, err);
        }
    }

    // --- Client flow -------------------------------------------------------

    /// Client Connection step: live mDNS browse (owned directly on `wiz`,
    /// polled from this ordinary `&mut self` context — never from inside a
    /// deferred-viewport closure, `connect_window::MdnsBrowser`'s own doc
    /// comment) plus manual `host:port` entry. Does **not** connect yet —
    /// only stores the target text; the actual connect attempt is the
    /// Ready screen's Launch action.
    fn wizard_show_client_connection(
        &mut self,
        ui: &mut egui::Ui,
        wiz: &mut setup_wizard::SetupWizardState,
    ) {
        ui.label(
            egui::RichText::new("Connection — Client")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new("Find the booth server, or type its address.")
                .color(theme::TEXT_FAINT),
        );
        ui.add_space(16.0);

        if wiz.mdns_browser.is_none() {
            match connect_window::MdnsBrowser::start() {
                Ok(browser) => wiz.mdns_browser = Some(browser),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "wizard: failed to start mDNS browser; manual host:port entry still works"
                    );
                }
            }
        }
        if let Some(browser) = wiz.mdns_browser.as_mut() {
            browser.poll();
        }
        // A browse row can arrive on its own timer, independent of any
        // input in this step — same "keep a passive-monitoring screen
        // live" rationale as the real Connect window's identical call.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(500));

        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            md3::section_heading(ui, "Servers on this network");
            let rows = wiz
                .mdns_browser
                .as_ref()
                .map(|b| b.rows())
                .unwrap_or_default();
            if rows.is_empty() {
                ui.small("No servers found yet — enter a host below if this network blocks mDNS.");
            } else {
                for row in &rows {
                    let label = match row.addr {
                        Some(addr) => format!("{} — {addr}", row.name),
                        None => format!("{} (no address)", row.name),
                    };
                    let text = if connect_window::row_has_version_mismatch(row) {
                        egui::RichText::new(format!("{label}  ⚠ version mismatch"))
                            .color(theme::WARN)
                    } else {
                        egui::RichText::new(label).color(theme::TEXT)
                    };
                    if ui.selectable_label(false, text).clicked() {
                        if let Some(addr) = row.addr {
                            wiz.manual_host = addr.to_string();
                        }
                    }
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label("Manual host:port");
                ui.add(md3::text_field(&mut wiz.manual_host).desired_width(220.0));
            });
            ui.small(
                "First-time connections show a six-digit code prompt to confirm on the booth.",
            );
            if let Some(err) = &wiz.connect_error {
                ui.colored_label(theme::DANGER, err);
            }
        });
    }

    /// Client Output step: an output-device picker only — codec/buffer/
    /// monitor-level/solo-routing aren't configurable (client output is a
    /// fixed pipeline, `mictrace-server/src/client_output.rs`).
    fn wizard_show_client_output(
        &mut self,
        ui: &mut egui::Ui,
        _wiz: &mut setup_wizard::SetupWizardState,
    ) {
        ui.label(
            egui::RichText::new("Output")
                .font(theme::title_large())
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new("Local monitoring only. Nothing here changes the booth's output.")
                .color(theme::TEXT_FAINT),
        );
        ui.add_space(16.0);

        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            md3::section_heading(ui, "Device");
            ui.add_space(6.0);
            let outputs: Vec<&DeviceInfo> = self
                .devices
                .iter()
                .filter(|d| d.kind == DeviceKind::Output)
                .collect();
            let mut audio_settings = self
                .audio_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            md3::select(
                ui,
                "wizard-client-output-device",
                settings::device_label(audio_settings.output_device.as_deref()),
            )
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(audio_settings.output_device.is_none(), "System default")
                    .clicked()
                {
                    audio_settings.output_device = None;
                }
                for d in &outputs {
                    let selected = audio_settings.output_device.as_deref() == Some(d.name.as_str());
                    if ui
                        .selectable_label(selected, settings::device_option_label(d))
                        .clicked()
                    {
                        audio_settings.output_device = Some(d.name.clone());
                    }
                }
            });
            drop(audio_settings);
            ui.add_space(6.0);
            ui.small("Solo audio streams as Opus, encoded at the server's sample rate.");
        });
    }

    // --- Finish ------------------------------------------------------------

    fn wizard_show_ready(
        &mut self,
        ui: &mut egui::Ui,
        wiz: &mut setup_wizard::SetupWizardState,
    ) -> WizardExit {
        let mut exit = WizardExit::Continue;
        let is_client = wiz.mode == Some(WizardMode::Client);

        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(34.0, 34.0), egui::Sense::hover());
            ui.painter()
                .circle_stroke(rect.center(), 15.0, egui::Stroke::new(2.0, theme::OK));
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "✓",
                theme::mono(16.0),
                theme::OK,
            );
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(if is_client {
                        "Client ready"
                    } else {
                        "Server ready"
                    })
                    .font(theme::title_large())
                    .color(theme::TEXT),
                );
                ui.label(
                    egui::RichText::new(if is_client {
                        "Connecting opens the mirrored grid. Solo audio streams to your local \
                         output."
                    } else {
                        "Opening the grid starts the audio engine and the replay ring."
                    })
                    .color(theme::TEXT_FAINT)
                    .small(),
                );
            });
        });
        ui.add_space(16.0);

        let rows = if is_client {
            self.wizard_client_summary(wiz).rows()
        } else {
            self.wizard_server_summary(wiz).rows()
        };
        let mut edit_target = None;
        md3::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for row in &rows {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(row.key)
                            .color(theme::TEXT_FAINT)
                            .small(),
                    );
                    // Right-to-left first so the edit link claims its spot
                    // at the row's right edge before the value — which
                    // then truncates into whatever is left, instead of a
                    // long value ("not scanned — …") shoving the link off
                    // the edge at narrow window widths.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.link("edit").clicked() {
                            edit_target = Some(row.edit_target);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&row.value).color(theme::TEXT),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
                ui.separator();
            }
        });
        if let Some(target) = edit_target {
            wizard_go(wiz, target);
        }

        ui.add_space(16.0);
        ui.horizontal(|ui| {
            let launch_label = if is_client {
                "Connect & open grid"
            } else {
                "Open channel grid"
            };
            if md3::filled_button(ui, launch_label).clicked() {
                exit = self.wizard_launch(wiz);
            }
            if md3::outlined_button(ui, "Run setup again").clicked() {
                exit = WizardExit::Restart;
            }
            ui.label(
                egui::RichText::new("Setup can be reopened from the Window menu at any time.")
                    .color(theme::TEXT_FAINT)
                    .small(),
            );
        });

        exit
    }

    fn wizard_server_summary(
        &mut self,
        wiz: &setup_wizard::SetupWizardState,
    ) -> setup_wizard::ServerSummary {
        let listen = self
            .network_listen
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let port = *self.network_port.lock().unwrap_or_else(|p| p.into_inner());
        let bind = if listen.all_interfaces {
            format!("All interfaces · :{port}")
        } else if listen.selected.is_empty() {
            format!("No interfaces selected · :{port}")
        } else {
            format!(
                "{} · :{}",
                listen
                    .selected
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                port
            )
        };
        drop(listen);

        let audio_settings = self
            .audio_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let devices = format!(
            "{} · {}",
            settings::device_label(audio_settings.input_device.as_deref()),
            audio_settings
                .buffer_frames
                .map(|f| format!("{f} buffer"))
                .unwrap_or_else(|| "auto buffer".to_string()),
        );
        drop(audio_settings);

        let receiver_count = self
            .telemetry_sources
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        let telemetry = if receiver_count > 0 {
            format!("{receiver_count} receiver(s) mapped")
        } else {
            "not scanned — grid will show no RF".to_string()
        };

        let cast_count = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .actors
            .iter()
            .filter(|a| !a.is_blank())
            .count();
        let cast = if cast_count > 0 {
            format!("{cast_count} actor(s)")
        } else {
            "skipped — add from the grid".to_string()
        };

        let show_file = self
            .current_show_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| {
                wiz.loaded_show_name
                    .clone()
                    .map(|name| format!("{name}.mictrace"))
            })
            .unwrap_or_else(|| format!("{}.mictrace", wiz.file_name));

        setup_wizard::ServerSummary {
            bind,
            devices,
            telemetry,
            cast,
            show_file,
        }
    }

    fn wizard_client_summary(
        &mut self,
        wiz: &setup_wizard::SetupWizardState,
    ) -> setup_wizard::ClientSummary {
        let server = if wiz.manual_host.trim().is_empty() {
            "not selected".to_string()
        } else {
            wiz.manual_host.clone()
        };
        let audio_settings = self
            .audio_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let output = settings::device_label(audio_settings.output_device.as_deref());
        drop(audio_settings);
        setup_wizard::ClientSummary { server, output }
    }

    /// The Finish screen's Launch button. Server: saves first if somehow
    /// still unsaved, then starts audio the same way the toolbar's "Start
    /// audio" does (`start_audio`/`poll_audio_start` — the latter already
    /// runs every frame from the normal `update()` pump once the wizard
    /// closes, so this doesn't need to poll it itself, per this module's
    /// own doc comment on "just close the wizard and let the normal UI
    /// show status"). Client: resolves/connects via the same path manual
    /// Connect-window entry uses, and opens the Connect window so
    /// pairing/status stays visible. Either way, if a session/connection is
    /// already live (the wizard was reopened mid-show), Launch just closes.
    fn wizard_launch(&mut self, wiz: &mut setup_wizard::SetupWizardState) -> WizardExit {
        match wiz.mode {
            Some(WizardMode::Client) => {
                if self.client_mode_active() {
                    return WizardExit::Close;
                }
                self.start_client_connect_from_manual_text(&wiz.manual_host);
                self.show_connect_window = true;
            }
            _ => {
                if self.audio.is_some() {
                    return WizardExit::Close;
                }
                if self.current_show_path.is_none() {
                    self.wizard_commit_save(wiz);
                    if self.current_show_path.is_none() {
                        // The save failed — `wiz.save_error`/
                        // `self.show_file_error` already carry why; stay on
                        // the Ready screen rather than starting audio with
                        // nowhere to persist to.
                        return WizardExit::Continue;
                    }
                }
                self.start_audio();
            }
        }
        WizardExit::Close
    }

    /// Snapshots current channel names/patch (spec/04 §4.1) plus the
    /// desktop-only settings an operator would otherwise re-enter every
    /// session. `marked_events` is left empty — it's session/replay-clock
    /// scoped (see `AudioSession::marked_events`'s doc comment) and has no
    /// stable meaning outside a running session yet. `telemetry_sources`/
    /// `bindings` (spec/04 §4.5/§4.6, TODO M5.4) persist like `channels`/
    /// `patch` — configured sources and the binding table are project-level
    /// config, not session-scoped state.
    fn build_show_file(&self) -> ShowFile {
        ShowFile {
            project: Project {
                output_patch: self
                    .output_patch
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                ltc: *self.ltc_config.lock().unwrap_or_else(|p| p.into_inner()),
                patch: self.patch.lock().unwrap_or_else(|p| p.into_inner()).clone(),
                channels: self
                    .channels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                marked_events: Vec::new(),
                telemetry_sources: self
                    .telemetry_sources
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                bindings: self
                    .bindings
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                mic_inventory: self
                    .mic_inventory
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                actor_library: self
                    .actor_library
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                notebook: self
                    .notebook
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                groups: self
                    .groups
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                snapshots: self
                    .snapshots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
            },
            audio_settings: self
                .audio_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            alert_thresholds: *self
                .alert_thresholds
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
            alert_group_overrides: self
                .alert_group_overrides
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            alert_sound_settings: *self
                .alert_sound_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
            network_listen: self
                .network_listen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            osc_bridge: self
                .network_osc
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            appearance_settings: *self
                .appearance_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        }
    }

    /// Applies a loaded show file back onto live state — same shared
    /// `Arc<Mutex<>>` fields the Patch Editor/Settings viewports already
    /// mutate, so an open Patch Editor picks up the new names/patch the very
    /// next frame. Audio device/buffer changes only take effect the next
    /// time audio is started (same caveat `settings::show`'s banner already
    /// documents).
    fn apply_show_file(&mut self, show: ShowFile) {
        *self.patch.lock().unwrap_or_else(|p| p.into_inner()) = show.project.patch;
        {
            let mut output_patch = self.output_patch.lock().unwrap_or_else(|p| p.into_inner());
            *output_patch = show.project.output_patch;
            // A running session's callback must route per the just-loaded
            // show, not the previous one's — same live-resync rationale as
            // the LTC/telemetry pushes below, same `apply` the Patch
            // Editor's own output edits use.
            if let Some(audio) = self.audio.as_ref() {
                audio.capture.routing().apply(&output_patch);
            }
        }
        *self.ltc_config.lock().unwrap_or_else(|p| p.into_inner()) = show.project.ltc;
        // A running session's decoder must follow the just-loaded show's
        // designation, not the previous one's — same live-resync rationale
        // as the telemetry poller push below.
        if let Some(session) = self.audio.as_ref() {
            session
                .ltc_control
                .set(show.project.ltc.source_input, show.project.ltc.fps_override);
        }
        let channel_count = {
            let mut channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            *channels_guard = show.project.channels;
            channels_guard.len()
        };
        self.focused_index = self.focused_index.min(channel_count.saturating_sub(1));
        *self
            .audio_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.audio_settings;
        *self
            .alert_thresholds
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.alert_thresholds;
        *self
            .alert_group_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.alert_group_overrides;
        *self
            .alert_sound_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.alert_sound_settings;
        *self
            .network_listen
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.network_listen;
        *self.network_osc.lock().unwrap_or_else(|p| p.into_inner()) = show.osc_bridge;
        *self
            .appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.appearance_settings;
        // A freshly loaded show's actor headshots live at different
        // absolute paths than whatever the previous show had cached here
        // (even a same-named `actors/anna.jpg` is a different file), so
        // stale pixels must never survive a File→Open the way
        // `telemetry_history.clear()` below already guards against for RF
        // history.
        self.photo_textures = PhotoTextureCache::default();
        self.wire_photos.clear();
        *self
            .telemetry_sources
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = show.project.telemetry_sources;
        *self.bindings.lock().unwrap_or_else(|p| p.into_inner()) = show.project.bindings;
        *self.mic_inventory.lock().unwrap_or_else(|p| p.into_inner()) = show.project.mic_inventory;
        *self.actor_library.lock().unwrap_or_else(|p| p.into_inner()) = show.project.actor_library;
        *self.notebook.lock().unwrap_or_else(|p| p.into_inner()) = show.project.notebook;
        *self.groups.lock().unwrap_or_else(|p| p.into_inner()) = show.project.groups;
        *self.snapshots.lock().unwrap_or_else(|p| p.into_inner()) = show.project.snapshots;
        // A running session's poller must rebuild its `ReceiverSource`s
        // against the just-loaded show's sources, not whatever the previous
        // one had configured (finding: File→Open didn't re-sync a running
        // poller) — a no-op when no session (and therefore no poller) is
        // running yet, same "only if a session/poller handle exists" guard
        // `dispatch_upsert_telemetry_source`'s own poller push uses.
        if let Some(poller) = self
            .audio
            .as_ref()
            .and_then(|s| s.telemetry_poller.as_ref())
        {
            let updated_sources = self
                .telemetry_sources
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            poller.set_sources(updated_sources);
        }
        // The in-app RF/quality history ring is keyed by channel id and
        // accumulates whatever the *previous* show's telemetry looked like —
        // a fresh show's channels/bindings mean entirely different receivers
        // (or none at all), so stale RF from the old show must never survive
        // into this one (spec/05 §5.2 "unbound... reads as silence").
        self.telemetry_history.clear();
        // A Timeline window from the old session must not restore its
        // parked selection into the new one (spec/05 §5.3).
        self.timeline_prior_selection = None;
        // The autosave baseline belonged to the *previous* show; `None`
        // makes the next `poll_autosave_at` seed from the state just
        // applied instead of seeing every field as an unsaved edit.
        self.autosave_baseline = None;
        self.autosave.clear();
    }

    /// File menu "New": discards the current show in memory (back to a
    /// fresh default grid, same as a first launch with nothing to reopen)
    /// without touching whatever's on disk — the remembered show path
    /// (`show_file::last_show_path`) is only updated by a successful Save/
    /// Save As/Open, so quitting right after New still reopens whatever was
    /// last actually saved next launch, not this discarded one.
    fn new_show(&mut self) {
        let (channels, patch) = default_channels_and_patch(&self.devices);
        *self.channels.lock().unwrap_or_else(|p| p.into_inner()) = channels;
        *self.patch.lock().unwrap_or_else(|p| p.into_inner()) = patch;
        {
            let mut output_patch = self.output_patch.lock().unwrap_or_else(|p| p.into_inner());
            *output_patch = OutputPatch::stereo_front();
            // Same live-resync as `apply_show_file`'s: back to the default
            // monitor routing, reaching a running callback immediately.
            if let Some(audio) = self.audio.as_ref() {
                audio.capture.routing().apply(&output_patch);
            }
        }
        *self.ltc_config.lock().unwrap_or_else(|p| p.into_inner()) = LtcConfig::default();
        if let Some(session) = self.audio.as_ref() {
            session.ltc_control.set(None, None);
        }
        self.focused_index = 0;
        *self
            .audio_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = AudioSettings::default();
        *self
            .alert_thresholds
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = AlertThresholds::default();
        self.alert_group_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self
            .alert_sound_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = AlertSoundSettings::default();
        *self
            .network_listen
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ListenSettings::default();
        *self
            .appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = AppearanceSettings::default();
        self.photo_textures = PhotoTextureCache::default();
        self.wire_photos.clear();
        *self
            .telemetry_sources
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Vec::new();
        *self.bindings.lock().unwrap_or_else(|p| p.into_inner()) = BindingTable::default();
        *self.mic_inventory.lock().unwrap_or_else(|p| p.into_inner()) = MicInventory::default();
        *self.actor_library.lock().unwrap_or_else(|p| p.into_inner()) =
            mictrace_core::actor::ActorLibrary::default();
        *self.notebook.lock().unwrap_or_else(|p| p.into_inner()) =
            mictrace_core::notebook::Notebook::default();
        *self.groups.lock().unwrap_or_else(|p| p.into_inner()) = Vec::new();
        *self.snapshots.lock().unwrap_or_else(|p| p.into_inner()) = Vec::new();
        // Same re-sync as `apply_show_file` (this method's sibling on the
        // File menu) — a running session's poller must drop back to no
        // configured sources rather than keep polling the discarded show's
        // receivers.
        if let Some(poller) = self
            .audio
            .as_ref()
            .and_then(|s| s.telemetry_poller.as_ref())
        {
            poller.set_sources(Vec::new());
        }
        // Same stale-RF-history guard as `apply_show_file`'s own doc comment.
        self.telemetry_history.clear();
        // A Timeline window from the old session must not restore its
        // parked selection into the new one (spec/05 §5.3).
        self.timeline_prior_selection = None;
        self.current_show_path = None;
        self.show_file_error = None;
        // Same baseline reset as `apply_show_file` — with no
        // `current_show_path` autosave is disarmed anyway, but a stale
        // baseline must not survive into whatever show is saved/opened
        // next.
        self.autosave_baseline = None;
        self.autosave.clear();
    }

    /// File menu "Save": reuses `current_show_path` once set, otherwise
    /// falls back to the same Save-As dialog `save_show_as` uses — so a
    /// fresh session's first Save still prompts exactly once.
    fn save_show(&mut self) {
        match self.current_show_path.clone() {
            Some(path) => self.write_show_to(&path),
            None => self.save_show_as(),
        }
    }

    /// File → "Save As…": the operator names the show in the macOS save
    /// panel and gets a **folder** of that name holding the `.mictrace`,
    /// its `.bak`, and `actors/` (`show_file::bundle_show_path`'s own doc
    /// comment on why a show is a bundle rather than a loose file).
    fn save_show_as(&mut self) {
        if self.save_as_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.save_as_rx = Some(rx);
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Save Show")
                // No extension in the suggested name: what the operator types
                // here becomes the folder's name, and "show.mictrace" would
                // invite a folder called that.
                .set_file_name("show")
                .add_filter("mictrace show", &["mictrace"])
                .save_file();
            let _ = tx.send(picked);
        });
    }

    /// Per-frame: finishes a Save As once its panel has returned.
    fn poll_save_as(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.save_as_rx else {
            return;
        };
        let picked = match rx.try_recv() {
            Ok(p) => p,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        self.save_as_rx = None;
        let Some(picked) = picked else {
            return;
        };
        let Some(path) = show_file::bundle_show_path(&picked) else {
            self.show_file_error = Some(format!(
                "Couldn't use that name for a show folder: {}",
                picked.display()
            ));
            return;
        };
        if let Err(e) = show_file::create_bundle_dirs(&path) {
            self.show_file_error = Some(format!("Failed to create the show folder: {e}"));
            return;
        }
        self.write_show_to(&path);
    }

    fn write_show_to(&mut self, path: &Path) {
        self.finalize_mic_fingerprints();
        let show = self.build_show_file();
        match show.save(path) {
            Ok(()) => {
                show_file::remember_last_show_path(path);
                show_file::remember_recent_show_path(path);
                self.current_show_path = Some(path.to_path_buf());
                self.show_file_error = None;
                // A manual save just persisted everything: the autosave
                // baseline moves here, and any debounce still pending is
                // moot.
                self.autosave_baseline = Some(show);
                self.autosave.clear();
            }
            Err(e) => self.show_file_error = Some(format!("Failed to save show: {e}")),
        }
    }

    /// Autosave (spec/01 §Persistence: "autosaves the project on change
    /// (debounced 2 s)"). Called every frame from `ui()`; internally
    /// throttled to [`AUTOSAVE_CHECK_INTERVAL`], at which point it rebuilds
    /// the `ShowFile` snapshot and compares against `autosave_baseline` —
    /// any difference arms the core debounce, and once that elapses the
    /// snapshot is written to `current_show_path` silently. Returns whether
    /// a change is still waiting out the debounce, so the caller can keep
    /// requesting frames — egui sleeps between input events, and a save
    /// must fire even with the operator's hands off the controls.
    ///
    /// Takes `now` explicitly so tests drive the debounce without sleeping,
    /// same rationale as `Autosave::should_save_at` itself.
    ///
    /// Deliberately *not* `write_show_to`: that path runs
    /// `finalize_mic_fingerprints` first, and finalizing every couple of
    /// seconds would shred a show's fingerprint accumulation into confetti
    /// (its own doc comment warns about fragmentation from mere repeated
    /// manual saves). Fingerprints keep accumulating in memory and finalize
    /// on the next explicit Save — autosave's job is only that an operator
    /// edit survives a crash.
    ///
    /// No-ops without a `current_show_path` (autosave must never pop a
    /// Save dialog; the wizard forces a first save before audio starts) and
    /// in client mode — a client's grid mirrors the *server's* show over
    /// the wire, and autosaving that into a locally-opened file would
    /// overwrite the local show with someone else's state.
    fn poll_autosave_at(&mut self, now: Instant) -> bool {
        if self.client_mode_active() {
            return false;
        }
        let Some(path) = self.current_show_path.clone() else {
            return false;
        };
        if now.duration_since(self.autosave_last_check) >= AUTOSAVE_CHECK_INTERVAL {
            self.autosave_last_check = now;
            let snapshot = self.build_show_file();
            match self.autosave_baseline.as_ref() {
                // First poll since a load/path change: seed from current
                // state. Nothing is dirty yet by definition.
                None => self.autosave_baseline = Some(snapshot),
                Some(baseline) if *baseline != snapshot => {
                    self.autosave.mark_dirty_at(now);
                    if self.autosave.should_save_at(now) {
                        match snapshot.save(&path) {
                            Ok(()) => {
                                self.autosave_baseline = Some(snapshot);
                                self.show_file_error = None;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, path = %path.display(), "autosave failed");
                                self.show_file_error = Some(format!("Autosave failed: {e}"));
                                // Re-arm so the retry cadence (and the
                                // caller's keep-awake frames) continue
                                // until a save lands or the operator
                                // intervenes.
                                self.autosave.mark_dirty_at(now);
                            }
                        }
                    }
                }
                // Snapshot matches the baseline again — either nothing
                // changed, or an edit was reverted inside the debounce
                // window. Either way there's nothing worth writing, and a
                // stale pending flag must not keep the event loop awake
                // forever.
                Some(_) => self.autosave.clear(),
            }
        }
        self.autosave.is_pending()
    }

    /// spec/04 §4.7: "Drift detection ... runs on the server at show end /
    /// project save". "Project save" here means the *explicit* kind only:
    /// autosave (`poll_autosave_at`) deliberately never calls this —
    /// finalizing on every debounced background write would shred a show
    /// into confetti-sized `ShowFingerprint` entries. With no separate
    /// "show ended" signal either, in this v1 wiring every explicit
    /// Save/Save As is treated as that trigger: a technician saving several
    /// times during one long show fragments it into several smaller
    /// `ShowFingerprint` entries rather than one. That's a known
    /// simplification (real per-show boundaries are an M5.8-or-later UI/
    /// host concern), not a data-model issue — `mictrace_core::mic_inventory`
    /// itself doesn't care how often `finalize` is called.
    ///
    /// No-op when no session is running (nothing has been accumulating) or
    /// no channel has accrued any qualified audio since the last finalize.
    /// `fingerprint_accs` is keyed by `(ChannelId, MicAssetId)` rather than
    /// just channel so a mid-show mic swap (`ChannelEntry::mic_link` edit)
    /// finalizes the *outgoing* mic's own partial accumulation on its own,
    /// instead of conflating two different physical mics' audio into one
    /// entry — every entry in the map (not just ones matching a channel's
    /// *current* `mic_link`) gets finalized and drained here.
    fn finalize_mic_fingerprints(&mut self) {
        let Some(session) = self.audio.as_mut() else {
            return;
        };
        if session.fingerprint_accs.is_empty() {
            return;
        }
        let today = Date::today();
        let raws: Vec<(MicAssetId, RawFingerprint)> = session
            .fingerprint_accs
            .drain()
            .filter_map(|((_channel, mic), acc)| acc.finalize(today).map(|raw| (mic, raw)))
            .collect();
        if raws.is_empty() {
            return;
        }
        let finalized = finalize_show_fingerprints(&raws);
        let mut inventory = self.mic_inventory.lock().unwrap_or_else(|p| p.into_inner());
        let mut touched = Vec::new();
        for (mic, fp) in finalized {
            if let Some(asset) = inventory.get_mut(mic) {
                asset.push_fingerprint(fp);
                touched.push(mic);
            }
        }
        // Collected rather than turned into Notebook entries inline: `self.
        // add_auto_note` needs `&mut self`, but `session` (borrowed from
        // `self.audio` above, still read from inside this loop) and
        // `inventory` (a live `MutexGuard`) are both still in scope here —
        // see `add_auto_note`'s own doc comment on why a caller can't hold
        // either across that call.
        let mut pending_advisories: Vec<(String, MicAssetId)> = Vec::new();
        for mic in touched {
            let Some(asset) = inventory.get(mic) else {
                continue;
            };
            // This session's own marked incidents, date-stamped `today` --
            // the only calendar anchor a session-relative `MarkedEvent::at`
            // can get in this v1 wiring, and (since marks aren't persisted
            // across shows yet either, `build_show_file`'s own doc comment)
            // the only incident data available at all. See
            // `mic_asset_view::resolve_incident_dates`'s doc comment.
            let marked_dates =
                mic_asset_view::resolve_incident_dates(&session.marked_events, mic, today);
            let advisories =
                evaluate_maintenance_advisories(asset, &marked_dates, IncidentRule::default());
            for advisory in advisories {
                tracing::warn!(mic = advisory.mic, "{}", advisory.message);
                pending_advisories.push((advisory.message, mic));
            }
        }
        drop(inventory);
        // Real auto Notebook entries (spec/04 §4.3/§4.7, spec/08 §8.4:
        // "lands in the alerts panel and as an auto Notebook entry only",
        // TODO M5.11) — `NoteTarget::Show` since an advisory is mic-asset-
        // scoped, not channel-scoped; `mic_asset` carries the actual asset
        // link (`MicAsset::notes`'s own back-reference).
        for (message, mic) in pending_advisories {
            self.add_auto_note(
                mictrace_core::notebook::AUTO_AUTHOR,
                message,
                Vec::new(),
                mictrace_core::notebook::NoteTarget::Show,
                Some(mic),
            );
        }
    }

    fn open_show(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Open Show")
            .add_filter("mictrace show", &["mictrace"])
            .pick_file()
        {
            self.load_show_from_path(path);
        }
    }

    /// Loads a show file at `path` into live app state — the reusable half
    /// of [`open_show`](Self::open_show)'s post-pick logic, factored out so
    /// the first-run setup wizard's Load screen (spec/05 §5.13, TODO
    /// X.48) can share it exactly rather than re-deriving the same
    /// `ShowFile::load`/`apply_show_file`/`remember_*_show_path` sequence
    /// for its Browse… button and its recents list. Returns whether the
    /// load succeeded, which the wizard needs (to decide whether to
    /// advance past the Load screen) and `open_show` doesn't (it always
    /// just falls through either way, `self.show_file_error` carrying the
    /// failure same as before this was split out).
    fn load_show_from_path(&mut self, path: PathBuf) -> bool {
        match ShowFile::load(&path) {
            Ok(show) => {
                self.apply_show_file(show);
                show_file::remember_last_show_path(&path);
                show_file::remember_recent_show_path(&path);
                self.current_show_path = Some(path);
                self.show_file_error = None;
                true
            }
            Err(e) => {
                self.show_file_error = Some(format!("Failed to open show: {e}"));
                false
            }
        }
    }

    /// Opens the devices and kicks off the background replay-ring build;
    /// does *not* itself finish starting the session — `poll_audio_start`
    /// does that once the build lands. Building `pending_audio_start`'s
    /// pieces here (device negotiation, the low-memory check) is cheap and
    /// stays synchronous; only `create_replay_rings` — the part that can't
    /// be made instant — moves to a thread, same pattern as
    /// `run_latency_test`/`LatencyTestState`.
    fn start_audio(&mut self) {
        self.audio_error = None;
        if self.audio.is_some() || self.pending_audio_start.is_some() {
            return;
        }
        // TODO M4.8's "one mode at a time" design decision (spec/01's
        // client mode being "the same picture minus capture" only holds if
        // the two never run concurrently): refuse to start a local
        // server-mode session while an outbound client connection is live
        // or in progress, with a clear reason rather than a silent no-op.
        if self.client_session.is_some() {
            self.audio_error = Some(
                "Cannot start a local server session while connected as a client — disconnect \
                 first (Connect window)."
                    .to_string(),
            );
            return;
        }
        let settings = self
            .audio_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        // A device chosen in Settings that's since vanished (unplugged,
        // renamed) falls back to the OS default rather than failing outright
        // — the same "just use whatever's there" behavior this had before
        // Settings existed, now scoped to just the one missing device
        // instead of resetting both.
        let Some(input) = settings
            .input_device
            .as_deref()
            .and_then(|name| device::device_by_name(DeviceKind::Input, name))
            .or_else(device::default_input_device)
        else {
            self.audio_error = Some("No audio input devices found — connect an interface.".into());
            return;
        };
        let Some(output) = settings
            .output_device
            .as_deref()
            .and_then(|name| device::device_by_name(DeviceKind::Output, name))
            .or_else(device::default_output_device)
        else {
            self.audio_error = Some("No output device available".into());
            return;
        };
        let output_patch = self
            .output_patch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        match capture::start(&input, &output, &output_patch, settings.buffer_frames) {
            Ok(host) => {
                let sample_rate = host.sample_rate();
                let block_len = (sample_rate as usize * TICK_BLOCK_MS / 1000).max(1);

                // The grid was sized from whichever device was active last
                // (or the fallback, at startup) — a device switched in
                // Settings can have a different channel count, so the grid
                // has to catch up to what actually got opened here rather
                // than staying stuck at the old size (`self.channels` was
                // otherwise never touched again after `new()`).
                let device_channel_count =
                    (host.input_rings().len() as u16).clamp(1, MAX_CHANNEL_COUNT);
                // Settings→Audio's active-channel cap, if the operator set
                // one — keeps unused Dante/interface inputs from ever
                // getting a patch slot (and so a Silence alert) in the
                // first place, rather than requiring them to be flipped to
                // "Unpatched" one by one in the Patch Editor.
                let capped_channel_count =
                    active_channel_count(device_channel_count, settings.active_input_channels);
                let channel_count = {
                    let mut channels_guard =
                        self.channels.lock().unwrap_or_else(|p| p.into_inner());
                    resize_channels_for_device(
                        &mut channels_guard,
                        &mut self.focused_index,
                        capped_channel_count,
                    );
                    channels_guard.len()
                };
                // `map_one_to_one` only ever runs once, at `new()`, sized to
                // whatever device was the OS default at app launch —
                // switching to a bigger device (or raising the Active Input
                // Channels cap) afterward left every newly-exposed channel
                // with no patch entry at all, so it read silence forever no
                // matter what got selected. Backfilling here, rather than a
                // full `map_one_to_one` reset, leaves any patch the operator
                // already hand-edited alone.
                self.patch
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .ensure_default_mapping(capped_channel_count);

                // Low-memory guard (spec/01 §memory budget, M2.8): warn —
                // advisory only, the session still starts — when the
                // window×channel-count ask exceeds what the machine
                // actually has free. A `None` report (query itself failed)
                // is treated as "don't know," not "fine."
                let needed_bytes =
                    needed_replay_ram_bytes(channel_count, sample_rate, self.replay_window_secs);
                let available_bytes = mictrace_server::memory::available_bytes();
                let replay_low_memory = match available_bytes {
                    Some(available) => needed_bytes > available,
                    None => false,
                };
                if replay_low_memory {
                    tracing::warn!(
                        needed_bytes,
                        available_bytes = available_bytes.unwrap_or(0),
                        "replay RAM need exceeds available system RAM; some channels may lose \
                         replay"
                    );
                }

                // engine_thread::spawn's window param is u32 (matching the
                // decimator's/LatestWaveforms' column-count math), while
                // replay_window_secs is u64 (matching the replay ring's own
                // capacity math, which can legitimately span more seconds
                // than fit in u32 for a pathological --replay-seconds) — a
                // saturating cast is fine here: nobody configures a window
                // anywhere near u32::MAX seconds (136 years), and a
                // clamped-down decimator window is still self-consistent
                // (just degrades to matching u32::MAX instead of panicking).
                let replay_window_secs_u32 =
                    u32::try_from(self.replay_window_secs).unwrap_or(u32::MAX);

                self.pending_audio_start = Some(PendingAudioStart {
                    host,
                    channel_count,
                    sample_rate,
                    block_len,
                    replay_window_secs_u32,
                    replay_low_memory,
                });

                let replay_window_secs = self.replay_window_secs;
                let slot = self.audio_start.clone();
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = AudioStartState::Starting;
                std::thread::spawn(move || {
                    // Replay write side (M2.1/M2.3): in-RAM rings come up
                    // with the session. One multi-million-element
                    // allocation per channel
                    // (`build_replay_rings_parallel`'s doc comment) — off
                    // the UI thread so the "Starting…" button stays
                    // paintable while this runs.
                    let (replay_writers, replay) =
                        create_replay_rings(channel_count, sample_rate, replay_window_secs);
                    let replay_ram_bytes = replay.total_ram_bytes();
                    *slot.lock().unwrap_or_else(|p| p.into_inner()) = AudioStartState::Done {
                        replay_writers,
                        replay,
                        replay_ram_bytes,
                    };
                });
            }
            Err(err) => self.audio_error = Some(err.to_string()),
        }
    }

    /// Polled every frame: once the background replay-ring build from
    /// `start_audio` lands, finishes the session — spawns the engine tick
    /// thread and only then plays the (already-open, still-silent) capture
    /// streams (see `capture::start`'s doc comment for why that ordering
    /// matters). Never blocks `update()` waiting for the build itself.
    fn poll_audio_start(&mut self) {
        let mut state = self.audio_start.lock().unwrap_or_else(|p| p.into_inner());
        if !matches!(*state, AudioStartState::Done { .. }) {
            return;
        }
        let AudioStartState::Done {
            replay_writers,
            replay,
            replay_ram_bytes,
        } = std::mem::replace(&mut *state, AudioStartState::Idle)
        else {
            unreachable!("checked Done above");
        };
        drop(state);

        let Some(PendingAudioStart {
            host,
            channel_count,
            sample_rate,
            block_len,
            replay_window_secs_u32,
            replay_low_memory,
        }) = self.pending_audio_start.take()
        else {
            return;
        };

        let transport = TransportControl::default();
        // Per-client audio taps (spec/01 §threads, TODO M4.6): one shared
        // handle, cloned into both the engine tick thread (mixes into it
        // every tick) and the QUIC server below (creates/destroys a tap per
        // connecting/disconnecting client) -- see `ClientAudioTaps::
        // mix_tick`'s doc comment for why a `--no-network`/client-less
        // session still creating this is cheap.
        let audio_taps = mictrace_server::audio_stream::ClientAudioTaps::new(block_len);
        // Seeded from the project's persisted designation before the first
        // tick, so a show with an LTC source starts decoding immediately —
        // no "touch the setting once to arm it" gap.
        let ltc_control = SharedLtcControl::default();
        {
            let ltc = self.ltc_config.lock().unwrap_or_else(|p| p.into_inner());
            ltc_control.set(ltc.source_input, ltc.fps_override);
        }
        // Starts thawed: a fresh session is listening live, and nothing is
        // frozen until a Timeline window's ⏸ takes a snapshot (spec/05 §5.3).
        let frozen_clip = engine_thread::SharedFrozenClip::default();
        let (
            engine,
            meters,
            tick_load,
            pending_impulse,
            transport_view,
            waveforms,
            fd,
            timeline,
            engine_clock,
            drift_stats,
            latest_ltc,
        ) = engine_thread::spawn(
            host.input_rings().to_vec(),
            self.patch.clone(),
            channel_count,
            host.output().clone(),
            sample_rate,
            block_len,
            replay_window_secs_u32,
            self.shared_selection.clone(),
            replay_writers,
            transport.clone(),
            audio_taps.clone(),
            ltc_control.clone(),
            frozen_clip.clone(),
        );

        // Only now — replay rings built, engine tick thread spawned and
        // already draining `host.input_rings()` — do the RT callbacks
        // actually start delivering audio (see `capture::start`'s doc
        // comment). Starting any earlier let the input rings overrun
        // continuously for however long setup took, which is what produced
        // the startup xrun burst this ordering exists to prevent.
        if let Err(err) = capture::play_all_on_this_thread() {
            engine.stop();
            capture::stop_all_on_this_thread();
            drop(host);
            drop(replay);
            self.audio_error = Some(err.to_string());
            return;
        }

        // Telemetry poller (spec/04 §4.5, TODO M5.4): rides the QUIC
        // server's runtime when there is one, so connected clients get
        // their `Event::Telemetry` broadcasts — otherwise its own
        // standalone runtime (`spawn_session_telemetry`).
        let (telemetry_poller, latest_telemetry, telemetry_runtime) =
            self.spawn_session_telemetry();

        self.audio = Some(AudioSession {
            capture: host,
            channel_count,
            engine,
            engine_clock,
            drift_stats,
            meters,
            tick_load,
            pending_impulse,
            transport,
            transport_view,
            waveforms,
            fd,
            timeline,
            ltc: latest_ltc,
            ltc_control,
            frozen_clip,
            replay,
            replay_ram_bytes,
            replay_low_memory,
            alert_engine: AlertEngine::new(sample_rate, AlertConfig::default()),
            fd_captures: crate::fd_capture_store::FdCaptureStore::default(),
            alert_last_eval: Instant::now(),
            marked_events: Vec::new(),
            fingerprint_accs: HashMap::new(),
            next_marked_event_id: 1,
            sample_rate,
            audio_taps,
            replay_window_secs: replay_window_secs_u32,
            telemetry_poller,
            telemetry_runtime,
            latest_telemetry,
        });
        // Attach this session to the app's running server (TODO M4.19/M4.20):
        // starts the meters/timeline/waveform datagram broadcast (spec/03
        // §3.2) and the per-client taps/encoders, and re-sends `Welcome`
        // with `audio_running: true` to clients that connected while audio
        // was stopped. No server (networking off, client mode, bind failure)
        // is not an error here.
        if let (Some(network), Some(session)) = (self.network.as_ref(), self.audio.as_ref()) {
            network.attach_session(Self::session_inputs(session), self.build_network_snapshot());
        }
    }

    /// The server-side view of a live audio session (TODO M4.19/M4.20): the
    /// shared latest-value handles the datagram broadcast reads, the
    /// per-client taps, and one replay reader per channel opened from the
    /// session's own rings (`ReplayStore::open_reader`; a channel whose ring
    /// failed to create simply has no replay for any client). Used by
    /// `poll_audio_start` and by `apply_network_settings` to re-attach a
    /// session that kept running while the server restarted.
    fn session_inputs(session: &AudioSession) -> mictrace_server::net::SessionInputs {
        // The real engine tick sample clock (spec/03 §3.5, TODO M4.7).
        let clock: Arc<dyn mictrace_server::net::ClockSource> =
            Arc::new(session.engine_clock.clone());
        let replay_readers: Vec<Option<ReplayReader>> = (0..session.channel_count)
            .map(|ch| session.replay.open_reader(ch as u32).ok())
            .collect();
        mictrace_server::net::SessionInputs {
            channel_count: session.channel_count as u16,
            sample_rate: session.sample_rate,
            clock,
            audio_taps: session.audio_taps.clone(),
            replay_readers,
            replay_window_secs: session.replay_window_secs,
            meters: session.meters.clone(),
            timeline: session.timeline.clone(),
            waveforms: session.waveforms.clone(),
            ltc: session.ltc.clone(),
        }
    }

    /// Starts a session's receiver-telemetry poller (spec/04 §4.5, TODO
    /// M5.4): on the app's QUIC server's runtime when there is one, so
    /// connected clients get their `Event::Telemetry` broadcasts — otherwise
    /// on its own standalone runtime. Receiver telemetry is this machine
    /// polling receivers over its own TCP/UDP and owes nothing to whether
    /// clients can connect (X.60), so a failed bind or `--no-network` must
    /// not kill it. Fed the project's *current* configured sources either
    /// way; bindings are the same shared `self.bindings` handle
    /// `dispatch_set_receiver_binding` edits live. Also called after a
    /// server restart (`apply_network_settings`), since the old server's
    /// runtime took its poller with it.
    fn spawn_session_telemetry(
        &self,
    ) -> (
        Option<TelemetryPollerHandle>,
        LatestTelemetry,
        Option<StandalonePollerRuntime>,
    ) {
        let initial_sources = self
            .telemetry_sources
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        match self.network.as_ref() {
            Some(server) => {
                let (poller_handle, latest) =
                    server.spawn_telemetry_poller(initial_sources, self.bindings.clone());
                (Some(poller_handle), latest, None)
            }
            None => {
                match telemetry_poller::spawn_standalone(initial_sources, self.bindings.clone()) {
                    Ok((poller_handle, latest, runtime)) => {
                        (Some(poller_handle), latest, Some(runtime))
                    }
                    Err(err) => {
                        // Building a one-worker runtime only fails when the OS
                        // can't spawn a thread — at which point telemetry is
                        // the least of this session's problems. Degrade to the
                        // old no-poller behavior rather than failing the
                        // session.
                        tracing::warn!(error = %err, "standalone telemetry runtime failed to build; session continues without receiver telemetry");
                        (None, LatestTelemetry::default(), None)
                    }
                }
            }
        }
    }

    /// The app's QUIC server, if one is running (TODO M4.20) — `None` when
    /// networking is disabled, the app is in client mode, or the bind failed
    /// (`network_error`). Independent of whether an audio session exists.
    fn network(&self) -> Option<&mictrace_server::net::NetworkServer> {
        self.network.as_ref()
    }

    /// Whether the server should be running (spec/03 §3.1 "Server lifetime"):
    /// networking enabled, a server identity loaded, and not in client mode.
    /// A pending `--connect` counts as client mode (`cli.rs`: client mode
    /// never starts a local server).
    fn network_eligible(&self) -> bool {
        self.network_enabled
            && self.network_identity.is_some()
            && !self.client_mode_active()
            && self.pending_cli_connect.is_none()
    }

    /// The Settings→Network values as currently edited (not necessarily
    /// what the running server was started with, `network_applied`).
    fn current_network_settings(&self) -> AppliedNetworkSettings {
        AppliedNetworkSettings {
            port: *self.network_port.lock().unwrap_or_else(|p| p.into_inner()),
            listen: self
                .network_listen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            osc: self
                .network_osc
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        }
    }

    /// Whether Settings→Network has edits the running server does not have
    /// yet (Apply enabled).
    fn network_settings_pending(&self) -> bool {
        self.network_applied.as_ref() != Some(&self.current_network_settings())
    }

    /// The configured channel-card count: the mDNS `chn` value (spec/03
    /// §3.1), the same count `StateSnapshot.channels` carries — never a
    /// running session's channel count.
    fn configured_card_count(&self) -> u16 {
        let count = self
            .channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        count.min(u16::MAX as usize) as u16
    }

    /// The server's repaint waker (TODO M4.20): the network runtime calls it
    /// when a command lands in the inbox, a pending pairing appears or goes
    /// away, or a client registers/unregisters, so an idle UI (audio
    /// stopped, no input) still services them. Repaints the root window and
    /// the Settings/Connect/Diagnostics viewports that show that state; a
    /// request for a viewport that is not open is ignored by egui.
    fn network_waker(&self) -> mictrace_server::net::Waker {
        let ctx = self.repaint_ctx.clone();
        mictrace_server::net::Waker::new(Arc::new(move || {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            ctx.request_repaint_of(egui::ViewportId::from_hash_of("settings"));
            ctx.request_repaint_of(egui::ViewportId::from_hash_of("diagnostics"));
        }))
    }

    /// Starts the server if it should be running and is not (TODO M4.20).
    /// Records what it was started with in `network_applied` even when the
    /// bind fails, so a failed start is a retryable Apply rather than a
    /// silent no-op. A bind failure sets `network_error` and nothing else;
    /// a success clears it. Does not touch audio: a running session is
    /// attached by the callers that need it (`poll_audio_start`,
    /// `apply_network_settings`).
    fn start_network_server(&mut self) {
        if self.network.is_some() || !self.network_eligible() {
            return;
        }
        let Some(identity) = self.network_identity.clone() else {
            return;
        };
        let settings = self.current_network_settings();
        self.network_applied = Some(settings.clone());
        // `all_interfaces` (the default) means an empty `listen_addrs`, i.e.
        // bind every interface (`network_settings::ListenSettings`'s doc
        // comment).
        let listen_addrs = if settings.listen.all_interfaces {
            Vec::new()
        } else {
            settings.listen.selected.clone()
        };
        // OSC bridge (spec/03 §3.8, TODO M5.15): `None` unless explicitly
        // enabled in Settings→Network — `NetworkServer::spawn` binds it (or
        // logs+continues on failure) alongside the QUIC endpoints, per the
        // same "Listen on" selection.
        let osc = settings
            .osc
            .enabled
            .then(|| mictrace_server::net::osc::OscConfig {
                port: settings.osc.port,
                allowlist: settings.osc.allowlist.clone(),
                alert_targets: settings.osc.alert_targets.clone(),
            });
        let config = mictrace_server::net::NetworkConfig {
            port: settings.port,
            listen_addrs,
            osc,
            waker: self.network_waker(),
            ..mictrace_server::net::NetworkConfig::default()
        };
        // No show/project-name concept exists yet (TODO M4.4's scope note) —
        // the mDNS `name` TXT record and instance name are the machine
        // hostname until one does.
        let server_name = mictrace_server::net::mdns::local_display_name();
        match mictrace_server::net::NetworkServer::spawn(
            config,
            &identity,
            &server_name,
            self.configured_card_count(),
            self.paired_clients.clone(),
        ) {
            Ok(server) => {
                // Seed the snapshot mailbox now: a client connecting before
                // the next frame's `publish_network_state` would otherwise
                // be `Welcome`d an empty snapshot and desync on the first
                // `StateHash`.
                server
                    .latest_snapshot()
                    .publish(self.build_network_snapshot());
                self.network = Some(server);
                self.network_error = None;
                self.last_hash_broadcast = Instant::now();
            }
            Err(err) => {
                tracing::warn!(error = %err, "QUIC server failed to start; continuing without networking");
                self.network_error = Some(err.to_string());
            }
        }
    }

    /// Stops the server, if any (TODO M4.20): detaches the audio session
    /// first when one is attached, then shuts down gracefully so every
    /// connected client sees a clean close (spec/03 §3.7). Blocking and
    /// bounded (`NetworkServer::shutdown`, `detach_session`) — called only on
    /// Apply, on connecting out as a client, and at exit, never per frame.
    /// The caller stops a session's telemetry poller first when the session
    /// stays alive (`apply_network_settings`).
    fn stop_network_server(&mut self) {
        let Some(server) = self.network.take() else {
            return;
        };
        if self.audio.is_some() {
            server.detach_session(self.build_network_snapshot());
        }
        server.shutdown();
    }

    /// Launch-time start (spec/03 §3.1): called once from `main.rs` right
    /// after construction, **not** from `new()` — same reason as
    /// `activate_first_run_wizard_if_needed`: every unit test builds an app
    /// through `new()` and must not bind a real port. Deferred while the
    /// first-run setup wizard is up (`sync_network_after_wizard` starts it
    /// when the wizard closes, with whatever port/interfaces it chose).
    pub fn start_network_at_launch(&mut self) {
        if self.setup_wizard.is_some() {
            return;
        }
        self.start_network_server();
    }

    /// Settings→Network **Apply** (spec/05 §5.9): restarts the server with
    /// the edited port/interfaces/OSC settings. If an audio session is
    /// running it is detached, the server shut down, a new one spawned and
    /// the session re-attached; the session's telemetry poller moves to the
    /// new server's runtime (or a standalone one if the bind failed). Audio
    /// is never interrupted, whatever the bind result. Connected clients
    /// drop and reconnect through their normal path. Also the retry for a
    /// failed bind.
    fn apply_network_settings(&mut self) {
        if !self.network_eligible() {
            return;
        }
        if let Some(poller) = self
            .audio
            .as_ref()
            .and_then(|session| session.telemetry_poller.as_ref())
        {
            poller.stop();
        }
        self.stop_network_server();
        self.start_network_server();
        if self.audio.is_some() {
            let (telemetry_poller, latest_telemetry, telemetry_runtime) =
                self.spawn_session_telemetry();
            if let Some(session) = self.audio.as_mut() {
                session.telemetry_poller = telemetry_poller;
                session.latest_telemetry = latest_telemetry;
                session.telemetry_runtime = telemetry_runtime;
            }
            if let (Some(network), Some(session)) = (self.network.as_ref(), self.audio.as_ref()) {
                network
                    .attach_session(Self::session_inputs(session), self.build_network_snapshot());
            }
        }
    }

    /// Called when the first-run/reopened setup wizard closes: the wizard's
    /// Connection step edits port/interfaces without an Apply of its own, so
    /// start the server (deferred at launch) or apply what it changed.
    fn sync_network_after_wizard(&mut self) {
        if self.network_eligible() && (self.network.is_none() || self.network_settings_pending()) {
            self.apply_network_settings();
        }
    }

    /// The operator connected out as a client (spec/03 §3.1): the local
    /// server stops for as long as client mode lasts.
    fn stop_network_for_client_mode(&mut self) {
        self.stop_network_server();
        self.network_error = None;
        self.network_applied = None;
    }

    /// What Settings→Network renders next to its Apply button this frame.
    fn network_apply_view(&self) -> network_settings::NetworkApplyView {
        let eligible = self.network_eligible();
        let note = if !self.network_enabled {
            Some("Networking is disabled for this run (--no-network).".to_string())
        } else if self.network_identity.is_none() {
            Some("No server identity is available — see Diagnostics.".to_string())
        } else if self.client_mode_active() || self.pending_cli_connect.is_some() {
            Some(
                "Client mode: the local server is stopped. It restarts when you disconnect."
                    .to_string(),
            )
        } else {
            None
        };
        network_settings::NetworkApplyView {
            enabled: eligible && (self.network.is_none() || self.network_settings_pending()),
            pending: eligible && self.network_settings_pending(),
            error: self.network_error.clone(),
            note,
        }
    }

    fn stop_audio(&mut self) {
        if let Some(session) = self.audio.take() {
            let AudioSession {
                capture,
                engine,
                replay,
                telemetry_poller,
                ..
            } = session;
            engine.stop();
            drop(capture);
            capture::stop_all_on_this_thread();
            // Receiver polling is session-scoped (spec/03 §3.3): stop it on
            // either runtime before the session detaches.
            if let Some(poller) = &telemetry_poller {
                poller.stop();
            }
            if let Some(network) = self.network.as_ref() {
                // Detach (TODO M4.19) stops the broadcast/encoder tasks and
                // tells connected clients audio stopped, with a snapshot
                // built now that no session exists (no alerts/marks). The
                // server itself keeps running (TODO M4.20, spec/03 §3.1
                // "Server lifetime") — clients stay connected.
                network.detach_session(self.build_network_snapshot());
            }
            // Replay is RAM-resident and transient (spec/02 §2.3): it just
            // frees when `replay` (and any in-flight export worker's clone)
            // drops — nothing to clean up on disk. At 128 channels that is
            // gigabytes of touched pages (28.8 MB/channel at the default
            // window) handed back to the OS one ring at a time, which
            // froze the UI for seconds when done inline. Nothing here needs
            // the memory back synchronously (a new session allocates its own
            // rings), so release it off the UI thread.
            if let Err(err) = std::thread::Builder::new()
                .name("mictrace-replay-free".into())
                .spawn(move || drop(replay))
            {
                tracing::warn!(error = %err, "could not spawn replay-free thread");
            }
        }
        // No live session means no live waveforms to plot — close whatever
        // per-channel scrub window was open rather than leaving it showing
        // a frozen last frame.
        self.open_waveform_window = None;
        // Any in-progress drag-select/mark-form state referenced absolute
        // sample times on the now-gone session's replay clock (spec/02
        // §2.3) — carrying it into a fresh session (whose clock restarts at
        // 0) would misplace a selection band or resurrect a stale mark form.
        self.timeline_drag
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.last_latency = None;
        self.latency_error = None;
        *self.latency_test.lock().unwrap_or_else(|p| p.into_inner()) = LatencyTestState::Idle;
        self.diagnostics_stats = None;
        // The alert engine itself is session-scoped (dropped with `session`
        // above); this just clears the panel's own leftover UI state so a
        // stale "Ack all open alerts?" confirm doesn't survive into the next
        // session.
        self.alert_ack_all_confirm = false;
        // The in-app RF/quality history ring is session-scoped like
        // `alert_engine`/`marked_events` above (this method's own doc
        // comments on those) — a fresh session's channels/bindings may
        // resolve against entirely different receivers, so the old
        // session's RF readings must never bleed into the next one's lanes.
        self.telemetry_history.clear();
        // A Timeline window from the old session must not restore its
        // parked selection into the new one (spec/05 §5.3).
        self.timeline_prior_selection = None;
    }

    /// Samples input-ring occupancy into `occupancy_history`/
    /// `occupancy_peak_frac` on its own `DIAGNOSTICS_REFRESH_INTERVAL`
    /// cadence (TODO X.38) — called unconditionally every frame from
    /// `render_root`, *not* only while the Diagnostics panel is open, unlike
    /// the rest of [`Self::refresh_diagnostics_stats`] below (which this
    /// method is deliberately kept separate from, rather than folding into
    /// it, since only this piece needs to run regardless of panel
    /// visibility).
    ///
    /// Before this existed, both the peak high-water mark and the
    /// ~20-minute sparkline history went dead whenever the panel was closed
    /// — `refresh_diagnostics_stats` owned both updates but was itself only
    /// ever called under `if self.show_diagnostics`. A real session's drift
    /// pass drove the input ring to its 75% watermark while the panel
    /// happened to be closed, and the diagnostics dump that session
    /// eventually produced still read `peak 58%` — see TODO.md's X.29(n).
    ///
    /// Keeps the patch-lock discipline exactly as
    /// `refresh_diagnostics_stats` does: `patch.lock()` is taken, read, and
    /// dropped before doing anything else, never held across a paint. This
    /// deliberately adds a ~4 Hz acquisition on the patch mutex even when
    /// the panel is closed — an accepted tradeoff (see the X.38 entry)
    /// rather than something to avoid by duplicating
    /// `patched_input_occupancy_frac`'s filtering logic here.
    fn refresh_occupancy_stats(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.occupancy_last_refresh) < DIAGNOSTICS_REFRESH_INTERVAL {
            return;
        }
        self.occupancy_last_refresh = now;
        let Some(session) = self.audio.as_ref() else {
            return;
        };
        let patch_guard = self.patch.lock().unwrap_or_else(|p| p.into_inner());
        let input_occupancy_frac = patched_input_occupancy_frac(
            session.capture.input_rings(),
            &patch_guard,
            session.channel_count,
        );
        drop(patch_guard);
        self.occupancy_history.push(input_occupancy_frac);
        self.occupancy_peak_frac = self.occupancy_peak_frac.max(input_occupancy_frac);
    }

    /// Recomputes Diagnostics' counters/tick-load at most once every
    /// `DIAGNOSTICS_REFRESH_INTERVAL`, regardless of how often the
    /// Diagnostics viewport itself repaints (see that const's doc comment).
    /// Transitions to/from "audio not running" happen immediately rather
    /// than waiting out the throttle, since that's a discrete state change
    /// worth reflecting right away, not a fluctuating counter.
    ///
    /// `process_ram_bytes` refreshes on the same cadence but independent of
    /// the audio-session early-return below — the app's own RSS is
    /// meaningful whether or not a session is running, unlike everything
    /// else here. The occupancy peak/history sampling that used to happen
    /// in this function's body has moved to
    /// [`Self::refresh_occupancy_stats`] (TODO X.38), called unconditionally
    /// from `render_root` rather than only from here — see that method's
    /// doc comment for why.
    fn refresh_diagnostics_stats(&mut self) {
        let now = Instant::now();
        if self.process_ram_bytes.is_none()
            || now.duration_since(self.process_ram_last_refresh) >= DIAGNOSTICS_REFRESH_INTERVAL
        {
            self.process_ram_bytes = mictrace_server::memory::process_ram_bytes();
            self.process_ram_last_refresh = now;
        }
        let Some(session) = self.audio.as_ref() else {
            self.diagnostics_stats = None;
            return;
        };
        if self.diagnostics_stats.is_some()
            && now.duration_since(self.diagnostics_last_refresh) < DIAGNOSTICS_REFRESH_INTERVAL
        {
            return;
        }
        let device_input_count = session.capture.input_rings().len() as u16;
        let patch_guard = self.patch.lock().unwrap_or_else(|p| p.into_inner());
        let spare_input = patch_guard.first_unpatched_input(device_input_count);
        let input_xruns = patched_input_xruns(
            session.capture.input_rings(),
            &patch_guard,
            session.channel_count,
        );
        // Current (non-historical) occupancy reading for the panel's live
        // figure — `occupancy_history`/`occupancy_peak_frac` are no longer
        // updated here; see `refresh_occupancy_stats`'s doc comment (TODO
        // X.38) for why that moved to its own unconditional cadence.
        let input_occupancy_frac = patched_input_occupancy_frac(
            session.capture.input_rings(),
            &patch_guard,
            session.channel_count,
        );
        drop(patch_guard);

        // Drift-correction pass logging (TODO X.22, fixed 2026-07-25 — see
        // TODO.md's X.22 entry). The tick thread runs at elevated priority
        // and must not log, so it only publishes atomics — noticing that a
        // pass completed, and writing the line that lands in the Diagnostics
        // log ring, is this thread's job. Edge-triggered on
        // `completed_passes` (passes that have *finished*, i.e. their
        // `last_pass_samples`/`last_pass_end` are valid to read), NOT on
        // `passes` (which moves at pass *start* and would read the
        // *previous* pass's stale completion data — that was the bug: the
        // first pass logged zeros/the `NO_PASS_YET` sentinel and the final
        // pass of a session never got a line at all). A pass that starts and
        // finishes between two 250ms refreshes still gets exactly one line.
        let drift = &session.drift_stats;
        // `passes()` (started-count, this refresh's panel figure — X.22's
        // original semantics, untouched by the X.22 fix-up) is distinct from
        // `completed_passes()` (finished-count, used only for the log-line
        // edge trigger just below) — see `DriftStats::completed_passes`'s
        // doc comment for why the two diverge.
        let drift_passes = drift.passes();
        let drift_completed = drift.completed_passes();
        if drift_completed > self.drift_passes_logged {
            let samples = drift.last_pass_samples();
            let rate = session.capture.sample_rate().max(1);
            tracing::info!(
                "input drift correction pass ended: {samples} samples \
                 ({:.1}s of latency recovered) at engine clock {}",
                samples as f32 / rate as f32,
                drift
                    .last_pass_end()
                    .map_or_else(|| "—".to_string(), |s| format_engine_clock(s, rate)),
            );
            self.drift_passes_logged = drift_completed;
        }

        self.diagnostics_stats = Some(DiagnosticsStats {
            input_xruns,
            output_slips: session.capture.output().slips(),
            output_drops: session.capture.output().drops(),
            output_duplicates: session.capture.output().duplicates(),
            output_underruns: session.capture.output().underruns(),
            input_buffer_frames: session.capture.input_buffer_frames(),
            output_buffer_frames: session.capture.output_buffer_frames(),
            tick_load_fraction: session.tick_load.load_fraction(),
            tick_load_last_duration: session.tick_load.last_duration(),
            tick_load_peak: session.tick_load.peak_duration(),
            tick_load_average: session.tick_load.average_duration(),
            tick_load_p50: session.tick_load.percentile_duration(0.50),
            tick_load_p99: session.tick_load.percentile_duration(0.99),
            tick_load_p999: session.tick_load.percentile_duration(0.999),
            tick_load_over_budget_count: session.tick_load.over_budget_count(),
            tick_load_tick_count: session.tick_load.tick_count(),
            tick_load_deficit_count: session.tick_load.deficit_count(),
            tick_load_deficit_cumulative: session.tick_load.deficit_cumulative(),
            tick_load_deficit_max: session.tick_load.deficit_max(),
            // TODO X.39: read straight off `ClientRegistry` (a plain
            // relaxed load, no lock) rather than anything sampled here —
            // see `ConnectedTime`'s doc comment (`net/registry.rs`) for why
            // the accumulation itself never touches this refresh cadence at
            // all, unlike TODO X.38's pre-fix occupancy peak.
            client_connected_seconds: self
                .network
                .as_ref()
                .map(|server| server.registry().connected_seconds())
                .unwrap_or(0.0),
            client_peak_concurrent: self
                .network
                .as_ref()
                .map(|server| server.registry().peak_concurrent_clients())
                .unwrap_or(0),
            replay_ram_bytes: session.replay_ram_bytes,
            replay_low_memory: session.replay_low_memory,
            spare_input,
            input_occupancy_frac,
            input_occupancy_peak_frac: self.occupancy_peak_frac,
            drift_passes,
            drift_samples_discarded: drift.samples_discarded(),
            drift_last_pass_samples: drift.last_pass_samples(),
            drift_last_pass_end: drift.last_pass_end(),
            drift_correcting: drift.is_correcting(),
            sample_rate: session.capture.sample_rate(),
            session_uptime_samples: session.engine_clock.samples(),
        });
        self.diagnostics_last_refresh = now;
    }

    /// Diagnostics' "Reset stats" button: zeroes the input-ring overrun
    /// counters, the output drop/duplicate/underrun counters, the tick-load
    /// peak/average/percentile-histogram/over-budget stats, and the
    /// occupancy history/peak, so a one-time startup burst (common while
    /// cpal negotiates buffer sizes) doesn't have to be explained away for
    /// the rest of the session — restarting audio isn't required. Note this
    /// only clears the *counters*; it can't drain an actual backlog sitting
    /// in an input ring (see `patched_input_occupancy_frac`'s doc comment) —
    /// only a stream restart does that. Forces an immediate recompute rather
    /// than waiting out `DIAGNOSTICS_REFRESH_INTERVAL`, so the zeroed
    /// counters show up the moment the button is clicked, not up to 250ms
    /// later.
    fn reset_diagnostics_counters(&mut self) {
        let Some(session) = &self.audio else {
            return;
        };
        for ring in session.capture.input_rings() {
            ring.reset_overruns();
        }
        session.capture.output().reset_counters();
        // Pass/sample tallies clear with everything else; `last_pass_end`
        // deliberately survives (see `DriftStats::reset`) because it's a
        // timestamp an operator may still be correlating an alert against,
        // not a running total.
        session.drift_stats.reset();
        // `DriftStats::reset` just zeroed `completed_passes` — this
        // high-water mark must follow it back to 0, or the next completed
        // pass won't log until the fresh count climbs back past whatever it
        // was before the reset (see `drift_passes_logged`'s own doc comment).
        self.drift_passes_logged = 0;
        // Peak/average/percentile histogram/over-budget count (TODO X.25) —
        // all "since reset" like everything else here, unlike
        // `DriftStats::last_pass_end`'s deliberate timestamp exception.
        session.tick_load.reset();
        // TODO X.39: cumulative/peak client-connected-time counters, same
        // "since reset" convention as everything else here — see
        // `ClientRegistry::reset_connected_time`'s doc comment for why a
        // currently-open span survives this rather than vanishing.
        if let Some(server) = self.network.as_ref() {
            server.registry().reset_connected_time();
        }
        self.occupancy_history.clear();
        self.occupancy_peak_frac = 0.0;
        self.diagnostics_stats = None;
        self.refresh_diagnostics_stats();
    }

    /// Kicks off the loopback test on a background thread — never inline on
    /// the UI thread, since the test blocks for ~300ms and an inline call
    /// would freeze the whole app for that long every click. Picks a spare
    /// (currently unpatched) device input for the loopback cable so the test
    /// doesn't race the engine tick thread's own drain of a live monitored
    /// channel; see `latency::run_loopback_test`'s doc comment for why that
    /// race matters (it's exactly what was causing the slip-count spike and
    /// UI freeze together — the tick thread and this test were both reading
    /// and writing the same rings at once).
    fn run_latency_test(&mut self) {
        let mut state = self.latency_test.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*state, LatencyTestState::Running) {
            return;
        }
        let Some(session) = &self.audio else { return };
        let device_input_count = session.capture.input_rings().len() as u16;
        let test_channel = self
            .patch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .first_unpatched_input(device_input_count);
        let Some(test_channel) = test_channel else {
            self.latency_error = Some(
                "Latency test needs one spare (unpatched) device input for the loopback cable — \
                 unpatch a channel in the Patch Editor first"
                    .to_string(),
            );
            return;
        };
        let Some(input_ring) = session
            .capture
            .input_rings()
            .get(test_channel as usize)
            .cloned()
        else {
            return;
        };
        let pending_impulse = session.pending_impulse.clone();
        let sample_rate = session.capture.sample_rate();

        self.latency_error = None;
        *state = LatencyTestState::Running;
        drop(state);

        let slot = self.latency_test.clone();
        std::thread::spawn(move || {
            let result = latency::run_loopback_test(&pending_impulse, &input_ring, sample_rate);
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = LatencyTestState::Done(result);
        });
    }

    /// Polled every frame: picks up the background loopback test's result
    /// once it lands, without ever blocking `update()` waiting for it.
    fn poll_latency_test(&mut self) {
        let mut state = self.latency_test.lock().unwrap_or_else(|p| p.into_inner());
        if let LatencyTestState::Done(result) = &*state {
            self.last_latency = *result;
            self.latency_error = if self.last_latency.is_none() {
                Some("No loopback signal detected".to_string())
            } else {
                None
            };
            *state = LatencyTestState::Idle;
        }
    }

    fn set_selection(&mut self, selection: ListenSelection) {
        self.selection = selection;
        self.shared_selection.set(self.selection.clone());
    }

    /// Whether client mode is the active presentation (TODO M4.8's design
    /// decision: "driven by whether an active `ClientSession` exists") —
    /// spans every state from the moment a connect attempt starts
    /// (`Connecting`) through `Reconnecting`, not just `Connected`, since
    /// server-mode affordances (Start audio, Patch Editor, Big LTC) must
    /// stay refused/hidden for the whole time an outbound connection could
    /// still succeed, not only once it has.
    fn client_mode_active(&self) -> bool {
        self.client_session.is_some()
    }

    /// Snapshots whichever telemetry holder is currently active — server
    /// mode's `AudioSession::latest_telemetry`, client mode's
    /// `ClientSession::network_telemetry` — matching the same mode branch
    /// every other per-frame telemetry consumer already switches on
    /// (`client_mode_active`'s own doc comment: the two modes never run at
    /// once, so this is never ambiguous). Called exactly once per frame,
    /// into `self.telemetry_now` (that field's own doc comment on why:
    /// spec/05 §5.10's snapshot-once discipline) rather than by each of the
    /// cards/history-feed/live-probe consumers separately.
    fn snapshot_active_telemetry(&self) -> Vec<mictrace_proto::TelemetryUpdate> {
        if self.client_mode_active() {
            self.client_session
                .as_ref()
                .map(|s| s.network_telemetry().snapshot())
                .unwrap_or_default()
        } else {
            self.audio
                .as_ref()
                .map(|a| a.latest_telemetry.snapshot())
                .unwrap_or_default()
        }
    }

    /// Client mode's grid-card listen click handler (TODO M4.8, spec/05
    /// §5.2's design decision: solo/multi-listen clicks send
    /// `Command::Listen` with the wire selection; the accent ring reflects
    /// the *locally*-chosen selection — "that part IS kept locally, it's
    /// the client's own selection, not shared state"). Reuses `self.
    /// selection` (the same field `set_selection` — server mode's
    /// identical-purpose method — writes) for the local ring: the two
    /// modes never run at once (`client_mode_active`'s doc comment), so
    /// sharing the field costs nothing and keeps `show_card`'s ring-drawing
    /// code path shared between both card renderers. No optimistic
    /// mutation of anything the mirror owns happens here (spec/04 §4.6's
    /// philosophy) — only the wire command goes out;
    /// `ClientSession::send_command`'s own doc comment covers the rest.
    fn set_client_selection(&mut self, selection: ListenSelection) {
        self.selection = selection.clone();
        if let Some(session) = &self.client_session {
            session.send_command(mictrace_proto::Command::Listen(
                crate::viewmodel::listen_selection_to_wire(&selection),
            ));
        }
    }

    /// **The** mode-aware chokepoint every selection mutation must flow
    /// through (spec/05 §5.2's "Client-mode interaction parity", TODO
    /// M4.13's root-cause fix): server mode writes `SharedSelection` (the
    /// engine-tick-thread path, [`set_selection`](Self::set_selection));
    /// client mode sends `Command::Listen` over the wire
    /// ([`set_client_selection`](Self::set_client_selection)) instead.
    /// Every selection-mutating call site in this file — both card-click
    /// paths (`handle_moded_card_click`), every selection-touching
    /// `UiCommand` handler (`ClearAllSolos`/`ClearSelection`/
    /// `ToggleSoloFocused`/`ToggleMultiFocused`/`SoloChannel`), and the
    /// scrub window's solo+seek pairing — must call this, never
    /// `set_selection`/`set_client_selection` directly. **There must be no
    /// path that mutates `self.selection` in client mode without
    /// transmitting it**: that exact gap (every keyboard selection command
    /// routing straight to `set_selection`/`SharedSelection` even in client
    /// mode, so `S`/`⇧S`/Space/Enter/⌘Space/Escape silently moved the local
    /// accent ring without ever telling the server) is TODO M4.13's
    /// documented root cause, and is the one failure mode this chokepoint
    /// exists to make structurally impossible.
    ///
    /// The mode branch itself is factored out as the pure
    /// [`selection_route_is_wire`] so it's unit-testable without a live
    /// `ClientSession` — this method isn't pure (it mutates `self.selection`
    /// and, in the wire case, sends over the network), so it's covered
    /// instead by loopback tests that exercise a real `ClientSession`.
    fn apply_selection(&mut self, selection: ListenSelection) {
        if selection_route_is_wire(self.client_mode_active()) {
            self.set_client_selection(selection);
        } else {
            self.set_selection(selection);
        }
    }

    /// Opens/closes the client-mode `cpal` output stream
    /// (`mictrace_server::client_output`) to track `self.client_session`'s
    /// live state (TODO M4.8, design decision #3: "Stream lifecycle tied
    /// to the session — open on Connected, close on disconnect/failure").
    /// Called every frame from `update()`, same polling convention as
    /// `poll_audio_start`/`poll_latency_test`. Reuses Settings→Audio's
    /// output-device choice (`AudioSettings::output_device`, falling back
    /// to the OS default) — the same device server mode's local monitor
    /// mix would play out of, so an operator doesn't have to pick a second
    /// output device just for client mode.
    fn poll_client_output(&mut self) {
        let should_be_open = matches!(
            self.client_session.as_ref().map(|s| s.state()),
            Some(
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
                    | mictrace_server::net::client_session::ClientSessionState::Reconnecting { .. }
            )
        );
        if should_be_open && !self.client_output_open && !self.client_output_attempted {
            self.client_output_attempted = true;
            let Some(session) = &self.client_session else {
                return;
            };
            let output_device_name = self
                .audio_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .output_device
                .clone();
            let output_device = output_device_name
                .as_deref()
                .and_then(|name| device::device_by_name(DeviceKind::Output, name))
                .or_else(device::default_output_device);
            match output_device {
                Some(device) => {
                    match mictrace_server::client_output::start(&device, session.audio_out()) {
                        Ok(_handle) => {
                            self.client_output_open = true;
                            self.client_output_error = None;
                        }
                        Err(err) => {
                            self.client_output_error = Some(err.to_string());
                        }
                    }
                }
                None => {
                    self.client_output_error = Some("No output device available".to_string());
                }
            }
        } else if !should_be_open && (self.client_output_open || self.client_output_attempted) {
            mictrace_server::client_output::stop_all_on_this_thread();
            self.client_output_open = false;
            self.client_output_attempted = false;
            self.client_output_error = None;
        }
    }

    /// The sample rate/live-edge context [`apply_transport`](Self::apply_transport)
    /// and [`advance_client_transport`](Self::advance_client_transport) both
    /// need, resolved once: `None` unless a client session exists and has
    /// reached `Connected` (nothing to drive a transport mirror against
    /// before then). `live_edge` is the `ClockEstimator`'s best current
    /// estimate of the server's sample clock (spec/03 §3.5), or `0` before
    /// the first `Pong` of this connection has landed — the same "reads as
    /// nothing yet" convention `ClockSync::server_clock_now_live` itself
    /// documents.
    fn client_transport_context(&self) -> Option<(u32, u64)> {
        let session = self.client_session.as_ref()?;
        let mictrace_server::net::client_session::ClientSessionState::Connected {
            sample_rate, ..
        } = session.state()
        else {
            return None;
        };
        let live_edge = session
            .clock_sync()
            .server_clock_now_live(sample_rate)
            .unwrap_or(0);
        Some((sample_rate, live_edge))
    }

    /// Ticks the client-mode replay-transport mirror (`client_transport`'s
    /// own doc comment) once per frame with however many samples elapsed in
    /// real time since the last tick, at the connection's actual sample
    /// rate — spec/03 §3.2's "cursor extrapolates at sample_rate while
    /// playing between frames." A no-op (and resets both the last-tick
    /// reference and `client_transport` itself back to fresh/`Live`)
    /// whenever there's no connected client session to extrapolate against.
    /// The mirror reset matters beyond a stale extrapolation reference
    /// (review-panel finding on the M4.14 diff): `ClientSession` can
    /// auto-reconnect *within* one `client_session` (Reconnecting ->
    /// Connected on a fresh `Welcome`), which resets `ClockSync`,
    /// `NetworkWaveforms`/`NetworkTimeline`, denial state, and the replay
    /// window on the new connection epoch, and the server always spawns a
    /// fresh per-connection `Transport` that starts at `Live` (only
    /// `last_listen_selection` is replayed onto the new connection, never
    /// transport commands) — so without also resetting `client_transport`
    /// here, a transient drop mid-replay would leave this mirror reporting
    /// stale `Replay`/paused state (wrong Timeline cursor/epoch, wrong
    /// play/pause enable-gating) against audio that the server has already
    /// snapped back to live. This `None` branch fires on every frame
    /// between "session gone/not yet Connected" and "session Connected
    /// again," so it's exactly the right place to apply that reset — any
    /// future connection's server-side `Transport` starts `Live`, so
    /// snapping the mirror to a fresh `Transport::new()` here always agrees
    /// with what's about to be true again.
    fn advance_client_transport(&mut self) {
        let Some((sample_rate, live_edge)) = self.client_transport_context() else {
            self.client_transport_last_tick = None;
            self.client_transport = mictrace_engine::transport::Transport::new();
            return;
        };
        let now = Instant::now();
        let elapsed_samples = match self.client_transport_last_tick {
            Some(last) => ((now - last).as_secs_f64() * f64::from(sample_rate)).round() as u64,
            None => 0,
        };
        self.client_transport_last_tick = Some(now);
        self.client_transport.tick(elapsed_samples, live_edge);
    }

    /// The mode-aware transport chokepoint (spec/03 §3.2 "Per-client replay
    /// transport", TODO M4.14) — the transport analog of
    /// [`apply_selection`](Self::apply_selection): server mode queues onto
    /// the local per-listener `TransportControl` the engine tick thread
    /// drains (unchanged since M2.3); client mode sends
    /// `Command::Transport` over the wire *and* applies the identical engine
    /// command to the local mirror (`client_transport`'s own doc comment) so
    /// the transport strip reflects the click immediately rather than
    /// waiting on a server round trip that spec/03 §3.2 explicitly says
    /// never comes back in v1. `cmd` must be one of the five
    /// `UiCommand::Transport*` variants — every other variant is a no-op
    /// (defensive; every call site already only reaches this for those
    /// five).
    fn apply_transport(&mut self, cmd: UiCommand) {
        if self.client_mode_active() {
            let Some((sample_rate, live_edge)) = self.client_transport_context() else {
                return;
            };
            let wire_cmd = match cmd {
                UiCommand::TransportLive => mictrace_proto::TransportCommand::Live,
                UiCommand::TransportTogglePlay => mictrace_proto::TransportCommand::TogglePlay,
                UiCommand::TransportSeek(sample) => mictrace_proto::TransportCommand::Seek(sample),
                UiCommand::TransportJumpForward10s => {
                    mictrace_proto::TransportCommand::JumpForward(u64::from(sample_rate) * 10)
                }
                UiCommand::TransportJumpBack10s => {
                    mictrace_proto::TransportCommand::JumpBack(u64::from(sample_rate) * 10)
                }
                _ => return,
            };
            if let Some(session) = &self.client_session {
                session.send_command(mictrace_proto::Command::Transport(wire_cmd));
            }
            let engine_cmd = mictrace_server::audio_stream::to_engine_transport_command(wire_cmd);
            self.client_transport.command(engine_cmd, live_edge);
        } else if let Some(session) = &self.audio {
            let sample_rate = session.capture.sample_rate();
            let transport_cmd = match cmd {
                UiCommand::TransportLive => TransportCommand::Live,
                UiCommand::TransportTogglePlay => TransportCommand::TogglePlay,
                UiCommand::TransportSeek(sample) => TransportCommand::Seek(sample),
                UiCommand::TransportJumpForward10s => {
                    TransportCommand::JumpForward(u64::from(sample_rate) * 10)
                }
                UiCommand::TransportJumpBack10s => {
                    TransportCommand::JumpBack(u64::from(sample_rate) * 10)
                }
                _ => return,
            };
            session.transport.send(transport_cmd);
        }
    }

    /// The display name attributed to a dispatched command's effect
    /// (`AlertStatus::Acked { by }`, `MarkedEvent::author`, ...) — spec/04
    /// §4.3/§4.8's `ClientName`. `Server` origin reuses
    /// `alerts_panel::LOCAL_OPERATOR` ("local") rather than a new literal:
    /// that's already what every pre-M4.5 local ack/dismiss/mark recorded,
    /// so this keeps existing alerts-panel/timeline display text and tests
    /// unchanged. `Client` origin looks the connected client's current
    /// display name up in the registry; if it's already gone (a race
    /// between the command being queued and this dispatch), falls back to
    /// a synthesized `client-<id>` label rather than failing the dispatch.
    /// A connected client's *live* `mark`/`edit` permission bits (spec/03
    /// §3.6, TODO M4.9) — resolved fresh on every call, deliberately never
    /// cached: `ClientId` -> live registry fingerprint ->
    /// `PairedClientsStore` lookup, done right here rather than at connect
    /// time, so an operator's Settings→Network permission edit takes effect
    /// on this client's very next command, not just its next reconnect.
    /// `None` — the fail-closed case `mictrace_server::net::permissions::
    /// check`'s own doc comment covers — when either lookup comes up empty:
    /// the registry no longer has this id (a race between the command being
    /// queued and this dispatch, e.g. the connection just ended), or its
    /// fingerprint is no longer in `paired_clients` at all (revoked
    /// mid-session, racing the proactive `close_by_fingerprint`).
    fn client_permissions(
        &self,
        id: mictrace_server::net::ClientId,
    ) -> Option<mictrace_server::net::pairing::Permissions> {
        let fingerprint = self
            .network()
            .map(|n| n.registry())
            .and_then(|registry| registry.fingerprint_of(id))?;
        self.paired_clients.get(&fingerprint).map(|c| c.permissions)
    }

    /// `dispatch_command`'s M4.9 permission-check failure path: sends
    /// `Event::Denied` back to just the offending client (never a close —
    /// this client keeps its connection and every other permission it does
    /// have) and logs the refusal. A send failure (the client already
    /// disconnected between the command being queued and this dispatch —
    /// the same benign race `client_permissions` already accounts for) is
    /// itself just logged, never escalated: there is nobody left to tell.
    fn deny_client_command(
        &mut self,
        id: mictrace_server::net::ClientId,
        permission: mictrace_proto::DeniedPermission,
        command: &mictrace_proto::Command,
    ) {
        tracing::info!(
            client = id,
            ?permission,
            ?command,
            "denied: client lacks the required permission"
        );
        let Some(network) = self.network() else {
            return;
        };
        let detail = denial_detail(permission).to_string();
        if let Err(err) = network
            .registry()
            .send_event(id, mictrace_proto::Event::Denied { permission, detail })
        {
            tracing::debug!(client = id, error = %err, "failed to deliver Denied event to the client");
        }
    }

    fn command_actor_name(&self, origin: CommandOrigin) -> String {
        match origin {
            CommandOrigin::Server => alerts_panel::LOCAL_OPERATOR.to_string(),
            CommandOrigin::Client(id) => self
                .network()
                .map(|n| n.registry())
                .and_then(|registry| registry.snapshot().into_iter().find(|c| c.id == id))
                .map(|c| c.name)
                .unwrap_or_else(|| format!("client-{id}")),
        }
    }

    /// The single chokepoint every mutating `Command` flows through
    /// (spec/04 §4.6: "client Command -> server validates permission ->
    /// applies -> broadcasts StateDelta. The server's own UI uses the
    /// identical command path", TODO M4.5) — called both for commands
    /// decoded off a connected client's control stream
    /// (`drain_inbound_commands`) and for the desktop app's own local UI
    /// actions (`apply_alert_action`, the Timeline "Create mark" button, the
    /// Patch Editor's channel rename field), tagged with which one via
    /// `origin`.
    ///
    /// **M4.9 permission enforcement** (spec/03 §3.6) lives right here, at
    /// the top, exactly where `CommandOrigin`'s doc comment marked the
    /// insertion point: a `Server` origin bypasses entirely (the operator
    /// owns the machine — never checked), a `Client` origin is checked
    /// against that client's *live* permission bits before anything below
    /// mutates state. Denied ⇒ `Event::Denied` goes back to just that
    /// client and the command is dropped without ever reaching a match arm.
    fn dispatch_command(&mut self, origin: CommandOrigin, command: mictrace_proto::Command) {
        use mictrace_proto::Command;
        if let CommandOrigin::Client(id) = origin {
            if let Err(permission) = mictrace_server::net::permissions::check(
                self.client_permissions(id).as_ref(),
                &command,
            ) {
                self.deny_client_command(id, permission, &command);
                return;
            }
        }
        match command {
            Command::AckAlert { alert, verdict } => self.dispatch_ack_alert(origin, alert, verdict),
            Command::MarkFault {
                channel,
                range,
                class,
                note,
            } => self.dispatch_mark_fault(origin, channel, range, class, note),
            Command::EditChannel { channel, patch } => {
                self.dispatch_edit_channel(origin, channel, patch)
            }
            Command::Listen(selection) => self.dispatch_listen(origin, selection),
            Command::Transport(cmd) => self.dispatch_transport(origin, cmd),
            Command::SetMicCheck { channel, state } => {
                self.dispatch_set_mic_check(origin, channel, state)
            }
            Command::ResetMicCheck { scope } => self.dispatch_reset_mic_check(origin, scope),
            Command::AddNote { target, text } => self.dispatch_add_note(origin, target, text),
            Command::RecallSnapshot { snapshot } => self.dispatch_recall_snapshot(origin, snapshot),
            Command::RequestReplay { channel, range } => {
                self.dispatch_request_replay(origin, channel, range)
            }
            Command::RequestActorPhoto { photo_id } => {
                self.dispatch_request_actor_photo(origin, photo_id)
            }
            Command::SetReceiverBinding { channel, binding } => {
                self.dispatch_set_receiver_binding(origin, channel, binding)
            }
            Command::UpsertTelemetrySource(entry) => {
                self.dispatch_upsert_telemetry_source(origin, entry)
            }
            Command::RemoveTelemetrySource { source_id } => {
                self.dispatch_remove_telemetry_source(origin, source_id)
            }
            Command::CreateGroup { name, color } => self.dispatch_create_group(origin, name, color),
            Command::UpdateGroup { group, name, color } => {
                self.dispatch_update_group(origin, group, name, color)
            }
            Command::RemoveGroup { group } => self.dispatch_remove_group(origin, group),
            Command::SetChannelGroup { channel, group } => {
                self.dispatch_set_channel_group(origin, channel, group)
            }
            Command::ReorderGroupMembers { group, members } => {
                self.dispatch_reorder_group_members(origin, group, members)
            }
            Command::SaveSnapshot { group, name } => {
                self.dispatch_save_snapshot(origin, group, name)
            }
            // `Hello`/`Ping`/`Pair` are handled earlier in the connection
            // lifecycle (handshake, pairing gate, clock ping) and should
            // never actually reach the inbox this drains from -- logged
            // rather than silently dropped in case that assumption is ever
            // wrong, but never treated as an error.
            Command::Hello { .. } | Command::Ping { .. } | Command::Pair { .. } => {
                tracing::debug!(
                    ?origin,
                    "command handled earlier in the connection lifecycle; ignoring here"
                );
            }
            // `Command` is `#[non_exhaustive]`; a future variant this build
            // predates is the same "decodes fine, nothing to apply yet"
            // shape as the not-yet-implemented arms above.
            _ => {
                tracing::debug!(?origin, "unrecognized command variant; ignoring");
            }
        }
    }

    /// `Command::AckAlert` (spec/03 §3.3, spec/04 §4.3's `Active ->
    /// Acked|Dismissed` lifecycle). Illegal transitions (unknown id,
    /// already resolved) are a no-op toward the network — logged, never a
    /// panic, no error reply (v1 has no `Command` failure-reply variant,
    /// design decision). `Dismiss` also frees any open FD capture for this
    /// alert (spec/08 §8.10: Dismiss is the "not a real fault" verdict),
    /// matching this codebase's pre-M4.5 local-only behavior.
    fn dispatch_ack_alert(
        &mut self,
        origin: CommandOrigin,
        alert: mictrace_proto::AlertId,
        verdict: mictrace_proto::AckVerdict,
    ) {
        let actor = self.command_actor_name(origin);
        let Some(session) = &mut self.audio else {
            tracing::debug!(
                ?origin,
                alert,
                "AckAlert: no running session; ignoring (spec/03 §3.3)"
            );
            return;
        };
        let Some(event) = apply_ack_alert(
            &mut session.alert_engine,
            &mut session.fd_captures,
            alert,
            verdict,
            &actor,
        ) else {
            tracing::debug!(
                alert,
                ?origin,
                ?verdict,
                "AckAlert: illegal transition, ignoring"
            );
            return;
        };
        broadcast_delta_via_network(
            self.network.as_ref(),
            mictrace_proto::DeltaPayload::AlertUpdated(mictrace_core::wire::alert_event_to_proto(
                &event,
            )),
        );
    }

    /// `Command::MarkFault` (spec/03 §3.3, spec/04 §4.8): creates a real
    /// `MarkedEvent` via the existing creation path (replay-ring feature
    /// sampling + mic resolution at mark time — against a fresh channel ->
    /// `MicAssetId` snapshot read off `self.channels` right here, M5.8;
    /// `apply_mark_fault`'s own doc comment on why this used to be an empty
    /// map), broadcasting `MarkedEventAdded`. `note`'s operator-typed text
    /// has nowhere to persist yet (spec/04 §4.8's `note:
    /// Option<NotebookEntryId>` — the `Notebook` entity itself lands M5.11)
    /// so it's dropped here, matching this command's own field being "there
    /// for M5" per the design note. A sampling failure (selection aged out
    /// of the replay window) drops the mark with a warning rather than
    /// creating an empty one; a `Server`-origin failure also surfaces in
    /// `export_status` so the operator sees why nothing appeared, mirroring
    /// this codebase's pre-M4.5 local-only error feedback.
    fn dispatch_mark_fault(
        &mut self,
        origin: CommandOrigin,
        channel: mictrace_proto::ChannelId,
        range: mictrace_proto::TimeRange,
        class: Option<mictrace_proto::FaultClass>,
        _note: Option<String>,
    ) {
        let actor = self.command_actor_name(origin);
        let core_class = class.and_then(mictrace_core::wire::fault_class_from_proto);
        let sample_range: Range<u64> = range.into();
        let mic_links: HashMap<mictrace_proto::ChannelId, MicAssetId> = self
            .channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|c| c.mic_link.map(|mic| (c.id, mic)))
            .collect();
        let Some(session) = &mut self.audio else {
            tracing::debug!(
                ?origin,
                channel,
                "MarkFault: no running session; ignoring (spec/03 §3.3)"
            );
            return;
        };
        let at = session.transport_view.snapshot().live_edge;
        // A mark created while this channel's ring is paused (spec/05 §5.3)
        // samples its embedded `FeatureSlice` from the snapshot — that clip
        // is what the tech is actually looking at, and it outlives the live
        // ring's window, which is the whole reason for pausing before
        // annotating.
        let frozen = session
            .frozen_clip
            .get()
            .filter(|(frozen_channel, _)| *frozen_channel == u32::from(channel))
            .map(|(_, clip)| clip);
        match apply_mark_fault(
            &session.replay,
            frozen.as_deref(),
            &mut session.marked_events,
            &mut session.next_marked_event_id,
            at,
            channel,
            sample_range,
            core_class,
            actor,
            &mic_links,
        ) {
            Ok(event) => {
                let total = session.marked_events.len();
                broadcast_delta_via_network(
                    self.network.as_ref(),
                    mictrace_proto::DeltaPayload::MarkedEventAdded(
                        mictrace_core::wire::marked_event_to_proto(&event),
                    ),
                );
                // Creating a mark used to be entirely silent — no toast, no
                // log, and (until the Marks section grew an empty state) no
                // visible list either, so a mark that *was* created and one
                // that failed looked identical. Both outcomes say so now.
                tracing::info!(
                    ?origin,
                    channel,
                    id = event.id,
                    class = ?event.class,
                    total,
                    "MarkFault: mark created"
                );
                if origin == CommandOrigin::Server {
                    *self.export_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!(
                        "Mark created on Ch {} ({total} this session) — see Alerts ▸ Marks",
                        channel + 1
                    ));
                }
            }
            Err(err) => {
                tracing::warn!(?origin, channel, error = %err, "MarkFault: could not sample features; mark dropped");
                if origin == CommandOrigin::Server {
                    *self.export_status.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(format!("Mark not created: {err}"));
                }
            }
        }
    }

    /// `Command::EditChannel` (spec/03 §3.3): applies a name change to the
    /// project's `ChannelEntry` and broadcasts `ChannelUpdated`. Every other
    /// `ChannelPatch` field is `None` in v1 (`ChannelPatch`'s own doc
    /// comment — only `name` is edit-able today), so a `None` name is a
    /// no-op; an unknown channel id is logged and ignored.
    fn dispatch_edit_channel(
        &mut self,
        origin: CommandOrigin,
        channel: mictrace_proto::ChannelId,
        patch: mictrace_proto::ChannelPatch,
    ) {
        let updated = {
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let mut library = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
            apply_edit_channel(&mut channels, &mut library, channel, patch)
        };
        match updated {
            Some(snapshot) => {
                let delta = self
                    .wire_photos
                    .channel_updated(self.project_dir().as_deref(), snapshot);
                let network = self.network();
                broadcast_delta_via_network(network, delta);
            }
            None => tracing::debug!(
                ?origin,
                channel,
                "EditChannel: unknown channel id or no name given; ignoring"
            ),
        }
    }

    /// `Command::SetMicCheck` (spec/03 §3.3, spec/04 §4.2, TODO M5.10):
    /// sets one channel's tri-state mic-check mark and broadcasts the
    /// resulting `ChannelUpdated` delta. The server re-stamps `Checked`'s
    /// `by`/`at` with the authenticated origin name and its own live sample
    /// clock (`net::mic_check_commands`'s own doc comment on why a
    /// client-claimed pair is never trusted). Works whether or not a
    /// session is running — project-level state, same shape as
    /// `dispatch_edit_channel` (`at` reads 0 without a session's clock;
    /// good enough for a state whose UI only shows `by`). Crossing into
    /// "every channel checked" fires spec/04 §4.2's auto Notebook entry
    /// ("Mic check complete 18/18 — 19:42:05") exactly once, via the
    /// tracing-hook-until-M5.11 precedent every other auto note here uses.
    fn dispatch_set_mic_check(
        &mut self,
        origin: CommandOrigin,
        channel: mictrace_proto::ChannelId,
        state: mictrace_proto::CheckState,
    ) {
        let actor = self.command_actor_name(origin);
        let at = self
            .audio
            .as_ref()
            .map(|s| s.transport_view.snapshot().live_edge)
            .unwrap_or(0);
        let (delta, complete_note) = {
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            // Resolved *before* the mutable borrow, and cloned out of the
            // library guard, so the broadcast snapshot keeps this channel's
            // actor instead of blanking it on every client's card
            // (`apply_set_mic_check`'s `bound_actor` doc comment).
            let bound_actor = self
                .actor_library
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .profile_for(
                    channels
                        .iter()
                        .find(|c| c.id == channel)
                        .and_then(|c| c.actor_link),
                )
                .cloned();
            let delta = mictrace_server::net::mic_check_commands::apply_set_mic_check(
                &mut channels,
                channel,
                &state,
                &actor,
                at,
                bound_actor.as_ref(),
            );
            let progress =
                mictrace_core::mic_check::progress(channels.iter().map(|c| &c.mic_check));
            let complete_note = if progress.is_complete() && !self.mic_check_was_complete {
                Some(mictrace_core::mic_check::mic_check_complete_note_text(
                    progress.done,
                    progress.total,
                    &wall_clock_hms(),
                ))
            } else {
                None
            };
            self.mic_check_was_complete = progress.is_complete();
            (delta, complete_note)
        };
        match delta {
            Some(delta) => {
                let delta = self
                    .wire_photos
                    .decorate_delta(self.project_dir().as_deref(), delta);
                let network = self.network();
                broadcast_delta_via_network(network, delta);
            }
            None => tracing::debug!(
                ?origin,
                channel,
                "SetMicCheck: unknown channel id or unrecognized state; ignoring"
            ),
        }
        if let Some(note) = complete_note {
            // Real auto Notebook entry (spec/04 §4.2, TODO M5.11).
            tracing::info!(?origin, "{note}");
            self.add_auto_note(
                mictrace_core::notebook::AUTO_AUTHOR,
                note,
                Vec::new(),
                mictrace_core::notebook::NoteTarget::Show,
                None,
            );
        }
    }

    /// `Command::ResetMicCheck` (spec/03 §3.3, spec/04 §4.2's "Start mic
    /// check", spec/05 §5.6's [Reset all]/[Reset group ▾], TODO M5.10):
    /// resets the scope's channels to `Unchecked` and broadcasts one
    /// `MicCheckReset` delta carrying the same scope — every mirror applies
    /// the identical bulk mutation via the shared scope-membership helper
    /// (`net::mic_check_commands::reset_channel_snapshots`). Also writes the
    /// session-start auto note (tracing hook until M5.11) and re-arms the
    /// completion-note edge detector.
    fn dispatch_reset_mic_check(
        &mut self,
        origin: CommandOrigin,
        scope: mictrace_proto::MicCheckResetScope,
    ) {
        let (delta, changed) = {
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let groups = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::mic_check_commands::apply_mic_check_reset(
                &mut channels,
                &groups,
                scope,
            )
        };
        self.mic_check_was_complete = false;
        tracing::info!(?origin, ?scope, changed, "Mic check started (reset)");
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::AddNote` (spec/03 §3.3, spec/04 §4.1, spec/05 §5.7's entry
    /// composer / §5.3's Timeline `[Add note]`, TODO M5.11): appends a
    /// manual (`auto: false`) entry to the live `Notebook` and broadcasts
    /// `NotebookEntryAdded`. `author` is the server-resolved origin name
    /// (`command_actor_name`), never a client-claimed field — same
    /// server-authoritative-`by` precedent `net::mic_check_commands::
    /// apply_set_mic_check`'s doc comment establishes for `SetMicCheck`.
    /// `at` reads 0 without a running session, same convention
    /// `dispatch_set_mic_check` already documents.
    fn dispatch_add_note(
        &mut self,
        origin: CommandOrigin,
        target: mictrace_proto::NoteTarget,
        text: String,
    ) {
        let Some(core_target) = mictrace_core::wire::note_target_from_proto(target) else {
            tracing::debug!(?origin, "AddNote: unrecognized target variant; ignoring");
            return;
        };
        let actor = self.command_actor_name(origin);
        let at = self
            .audio
            .as_ref()
            .map(|s| s.transport_view.snapshot().live_edge)
            .unwrap_or(0);
        let entry = {
            let mut notebook = self.notebook.lock().unwrap_or_else(|p| p.into_inner());
            let id = notebook.add_manual(at, actor, text, core_target, Vec::new());
            notebook
                .entries()
                .iter()
                .find(|e| e.id == id)
                .cloned()
                .expect("just-inserted entry is present")
        };
        let network = self.network();
        broadcast_delta_via_network(
            network,
            mictrace_proto::DeltaPayload::NotebookEntryAdded(
                mictrace_core::wire::notebook_entry_to_proto(&entry),
            ),
        );
    }

    /// Creates a real, `auto: true` Notebook entry and broadcasts it —
    /// [`dispatch_add_note`](Self::dispatch_add_note)'s auto-entry twin, the
    /// single place every auto-note call site (spec/04 §4.2's mic-check
    /// completion, §4.4's snapshot recall, §4.7's maintenance advisories,
    /// and TODO M5.15's OSC-bridge cue/note annotations —
    /// `mictrace_core::notebook`'s own doc comment lists a fifth,
    /// mic-swap, which mutates `self.notebook` directly instead from inside
    /// a deferred-viewport closure, see `notebook_for_chip`'s doc comment)
    /// funnels through. `author`/`tags` are caller-supplied (widened for
    /// M5.15: an OSC-originated entry is stamped with the sending peer's
    /// `source` string, or `"osc"`, and `/mictrace/cue`'s entries carry a
    /// `cue` tag) — every pre-existing call site simply passes
    /// [`mictrace_core::notebook::AUTO_AUTHOR`]/`Vec::new()`, unchanged in
    /// behavior. Callers must not hold a `self.audio` borrow (e.g. an
    /// `AudioSession` reference named `session`) or a `self.mic_inventory`
    /// lock across this call — it reads `self.audio` for the sample clock
    /// and the network broadcast, and (when `mic_asset` is `Some`) locks
    /// `self.mic_inventory` to append the new entry's id to that asset's
    /// `notes` (spec/04 §4.7's `MicAsset::notes: Vec<NotebookEntryId>`
    /// back-reference).
    fn add_auto_note(
        &mut self,
        author: impl Into<String>,
        text: impl Into<String>,
        tags: Vec<String>,
        target: mictrace_core::notebook::NoteTarget,
        mic_asset: Option<MicAssetId>,
    ) {
        let at = self
            .audio
            .as_ref()
            .map(|s| s.transport_view.snapshot().live_edge)
            .unwrap_or(0);
        let entry = {
            let mut notebook = self.notebook.lock().unwrap_or_else(|p| p.into_inner());
            let id = notebook.add_auto(at, author, text, tags, target, mic_asset);
            notebook
                .entries()
                .iter()
                .find(|e| e.id == id)
                .cloned()
                .expect("just-inserted entry is present")
        };
        if let Some(mic) = mic_asset {
            let mut inventory = self.mic_inventory.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(asset) = inventory.get_mut(mic) {
                asset.notes.push(entry.id);
            }
        }
        let network = self.network();
        broadcast_delta_via_network(
            network,
            mictrace_proto::DeltaPayload::NotebookEntryAdded(
                mictrace_core::wire::notebook_entry_to_proto(&entry),
            ),
        );
    }

    /// The generic mode-aware chokepoint every non-mic-check-specific
    /// project-level `Command` that also needs client-mode wire-send flows
    /// through (spec/04 §4.6) — identical body to
    /// [`send_mic_check_command`](Self::send_mic_check_command) (that
    /// method's own doc comment covers the rationale in full); kept as its
    /// own method rather than reused under that name so call sites read
    /// correctly regardless of which command they're actually sending.
    fn send_note_command(&mut self, command: mictrace_proto::Command) {
        if self.client_mode_active() {
            if let Some(session) = &self.client_session {
                session.send_command(command);
            }
        } else {
            self.dispatch_command(CommandOrigin::Server, command);
        }
    }

    /// `Command::SetReceiverBinding` (spec/03 §3.3, spec/04 §4.5's binding
    /// UI, TODO M5.4): applies to the project's live `BindingTable` and
    /// broadcasts the whole (small) telemetry config — see
    /// `net::telemetry_commands::apply_set_receiver_binding`'s "full-list-
    /// replace, not worth per-entry diffing" doc comment. Deliberately never
    /// touches `AudioSession::telemetry_poller` at all: the poller resolves
    /// every sample against the exact same `self.bindings` handle live, on
    /// its own poll tick (`net::telemetry_poller`'s own doc comment on
    /// `SharedBindingTable`) — only a *source-set* change
    /// (`dispatch_upsert_telemetry_source`/`dispatch_remove_telemetry_source`)
    /// needs a `TelemetryPollerHandle::set_sources` push, since the running
    /// `ReceiverSource` instances themselves have to be rebuilt for that.
    /// Works whether or not a session is running — same "project-level
    /// config edit, not session state" shape as `dispatch_edit_channel`.
    fn dispatch_set_receiver_binding(
        &mut self,
        origin: CommandOrigin,
        channel: mictrace_proto::ChannelId,
        binding: Option<(String, u16)>,
    ) {
        tracing::debug!(?origin, channel, ?binding, "SetReceiverBinding applied");
        let sources = self
            .telemetry_sources
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let delta = {
            let mut bindings = self.bindings.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::telemetry_commands::apply_set_receiver_binding(
                &mut bindings,
                &sources,
                channel,
                binding,
            )
        };
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::UpsertTelemetrySource` (spec/03 §3.3, spec/05 §5.9's
    /// "add/edit receiver sources"): adds a new source, or replaces the
    /// existing one with the same `source_id` in place
    /// (`net::telemetry_commands::apply_upsert_telemetry_source`'s doc
    /// comment). A source-*set* change, unlike a binding edit — pushes the
    /// updated list into a running session's `TelemetryPollerHandle` (if
    /// any) so the poller rebuilds its live `ReceiverSource` instances on
    /// the next config tick, instead of talking to a receiver this project
    /// no longer configures (or missing a newly-added one). `entry.kind` not
    /// decoding (a future proto variant this build predates) is a logged
    /// no-op — `apply_upsert_telemetry_source`'s own "skip rather than
    /// guess" doc comment.
    fn dispatch_upsert_telemetry_source(
        &mut self,
        origin: CommandOrigin,
        entry: mictrace_proto::TelemetrySourceEntry,
    ) {
        let bindings = self
            .bindings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let (delta, updated_sources) = {
            let mut sources = self
                .telemetry_sources
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(delta) =
                mictrace_server::net::telemetry_commands::apply_upsert_telemetry_source(
                    &mut sources,
                    &bindings,
                    entry,
                )
            else {
                tracing::debug!(
                    ?origin,
                    "UpsertTelemetrySource: entry kind didn't decode; ignoring"
                );
                return;
            };
            (delta, sources.clone())
        };
        if let Some(poller) = self
            .audio
            .as_ref()
            .and_then(|s| s.telemetry_poller.as_ref())
        {
            poller.set_sources(updated_sources);
        }
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::RemoveTelemetrySource` (spec/03 §3.3): removes the source
    /// and every binding-table entry referencing it
    /// (`net::telemetry_commands::apply_remove_telemetry_source`'s doc
    /// comment). Same source-set-change poller push as
    /// `dispatch_upsert_telemetry_source`; an unknown `source_id` is a
    /// harmless no-op (that function's own doc comment), still broadcast
    /// (the delta is the *current* full list either way, so a stray
    /// duplicate broadcast is indistinguishable from a real one downstream).
    fn dispatch_remove_telemetry_source(&mut self, origin: CommandOrigin, source_id: String) {
        let (delta, updated_sources) = {
            let mut sources = self
                .telemetry_sources
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut bindings = self.bindings.lock().unwrap_or_else(|p| p.into_inner());
            let delta = mictrace_server::net::telemetry_commands::apply_remove_telemetry_source(
                &mut sources,
                &mut bindings,
                &source_id,
            );
            (delta, sources.clone())
        };
        tracing::debug!(?origin, source_id, "RemoveTelemetrySource applied");
        if let Some(poller) = self
            .audio
            .as_ref()
            .and_then(|s| s.telemetry_poller.as_ref())
        {
            poller.set_sources(updated_sources);
        }
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::CreateGroup` (spec/03 §3.3, spec/04 §4.1, TODO M5.9):
    /// creates a new, empty group and broadcasts the full canonical group
    /// list (`net::group_commands::apply_create_group`'s own "not worth
    /// per-entry diffing" doc comment). Works whether or not a session is
    /// running -- project-level config, same shape as
    /// `dispatch_set_receiver_binding`.
    fn dispatch_create_group(
        &mut self,
        origin: CommandOrigin,
        name: String,
        color: mictrace_proto::GroupColor,
    ) {
        let core_color = mictrace_core::wire::group_color_from_proto(color);
        let delta = {
            let mut groups = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::group_commands::apply_create_group(&mut groups, name, core_color)
        };
        tracing::debug!(?origin, "CreateGroup applied");
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::UpdateGroup` (spec/03 §3.3, spec/04 §4.1): renames/recolors
    /// an existing group in place. An unknown `group` id is a harmless no-op
    /// (nothing changed, nothing to broadcast), same convention
    /// `dispatch_edit_channel` follows for an unknown channel id.
    fn dispatch_update_group(
        &mut self,
        origin: CommandOrigin,
        group: GroupId,
        name: Option<String>,
        color: Option<mictrace_proto::GroupColor>,
    ) {
        let core_color = color.map(mictrace_core::wire::group_color_from_proto);
        let delta = {
            let mut groups = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::group_commands::apply_update_group(
                &mut groups,
                group,
                name,
                core_color,
            )
        };
        match delta {
            Some(delta) => {
                let network = self.network();
                broadcast_delta_via_network(network, delta);
            }
            None => tracing::debug!(?origin, group, "UpdateGroup: unknown group id; ignoring"),
        }
    }

    /// `Command::RemoveGroup` (spec/03 §3.3, spec/04 §4.1): deletes the group
    /// and every snapshot scoped to it (`mictrace_core::groups::remove_group`'s
    /// own doc comment), plus its alert-threshold override — a recreated
    /// group with a recycled id must not silently inherit a dead group's
    /// thresholds.
    fn dispatch_remove_group(&mut self, origin: CommandOrigin, group: GroupId) {
        let delta = {
            let mut groups = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            let mut snapshots = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::group_commands::apply_remove_group(
                &mut groups,
                &mut snapshots,
                group,
            )
        };
        self.alert_group_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&group);
        tracing::debug!(?origin, group, "RemoveGroup applied");
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::SetChannelGroup` (spec/03 §3.3, spec/04 §4.1): assigns (or
    /// un-assigns, if `group` is `None`) `channel` to `group` — a channel
    /// belongs to at most one group at a time
    /// (`mictrace_core::groups::set_channel_group`'s own doc comment).
    fn dispatch_set_channel_group(
        &mut self,
        origin: CommandOrigin,
        channel: mictrace_proto::ChannelId,
        group: Option<GroupId>,
    ) {
        let delta = {
            let mut groups = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::group_commands::apply_set_channel_group(
                &mut groups,
                channel,
                group,
            )
        };
        tracing::debug!(?origin, channel, ?group, "SetChannelGroup applied");
        let network = self.network();
        broadcast_delta_via_network(network, delta);
    }

    /// `Command::ReorderGroupMembers` (spec/03 §3.3, spec/05 §5.2's "Drag to
    /// reorder within a group"): replaces `group`'s member order wholesale.
    /// Rejected silently (no broadcast) if `members` wasn't a genuine
    /// permutation of the group's current members
    /// (`mictrace_core::groups::reorder_group_members`'s own doc comment).
    fn dispatch_reorder_group_members(
        &mut self,
        origin: CommandOrigin,
        group: GroupId,
        members: Vec<mictrace_proto::ChannelId>,
    ) {
        let delta = {
            let mut groups = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_server::net::group_commands::apply_reorder_group_members(
                &mut groups,
                group,
                members,
            )
        };
        match delta {
            Some(delta) => {
                let network = self.network();
                broadcast_delta_via_network(network, delta);
            }
            None => tracing::debug!(
                ?origin,
                group,
                "ReorderGroupMembers: rejected (unknown group or not a genuine permutation); ignoring"
            ),
        }
    }

    /// `Command::SaveSnapshot` (spec/03 §3.3, spec/04 §4.4, TODO M5.9):
    /// captures `group`'s current member state (name + this running
    /// session's live per-channel `AlertThresholds` overrides —
    /// `mictrace_core::groups`'s own top-of-file doc comment covers exactly
    /// what's captured vs. deferred) into a new, named `Snapshot`. Requires
    /// a running session: alert overrides only exist inside the live
    /// `AlertEngine` today (never persisted outside one), same "nothing to
    /// read without a session" shape `dispatch_mark_fault` already follows
    /// for its own session-scoped read. Snapshots are project-only and never
    /// broadcast (`net::group_commands`'s own doc comment on why).
    fn dispatch_save_snapshot(&mut self, origin: CommandOrigin, group: GroupId, name: String) {
        let groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
        let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let mut snapshots_guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = &self.audio else {
            tracing::debug!(?origin, group, "SaveSnapshot: no running session; ignoring");
            return;
        };
        let id = groups::next_snapshot_id(&snapshots_guard);
        match groups::take_snapshot(
            id,
            &groups_guard,
            &channels_guard,
            session.alert_engine.config(),
            group,
            name,
            // spec/04 §4.4's per-member mic-check reset policy (TODO
            // M5.10): captured uniformly at its safe default
            // (`ResetToUnchecked`, that type's own doc comment on the
            // cast-swap rationale) — no per-snapshot picker in the panel
            // yet, `mictrace_core::groups`'s own top-of-file scope note.
            groups::MicCheckResetPolicy::default(),
        ) {
            Some(snapshot) => {
                tracing::info!(?origin, group, snapshot = id, "snapshot saved");
                snapshots_guard.push(snapshot);
            }
            None => tracing::debug!(?origin, group, "SaveSnapshot: unknown group id; ignoring"),
        }
    }

    /// `Command::RecallSnapshot` (spec/03 §3.3, spec/04 §4.4): atomically
    /// applies `snapshot`'s per-member state
    /// (`mictrace_core::groups::apply_snapshot`'s own atomicity doc
    /// comment), broadcasting a `ChannelUpdated` delta for every member
    /// whose name actually changed — alert-override changes stay local to
    /// this session's `AlertEngine` (not wire-synced, same scope
    /// `dispatch_save_snapshot` documents). Writes the auto Notebook note
    /// via the tracing-hook precedent (`mictrace_core::mic_inventory::
    /// mic_swap_note_text`'s identical M5.7 shape; `Notebook` itself lands
    /// M5.11). Requires a running session for the same reason
    /// `dispatch_save_snapshot` does.
    fn dispatch_recall_snapshot(&mut self, origin: CommandOrigin, snapshot_id: SnapshotId) {
        let project_dir = self.project_dir();
        let snapshot = {
            let snapshots_guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            snapshots_guard
                .iter()
                .find(|s| s.id == snapshot_id)
                .cloned()
        };
        let Some(snapshot) = snapshot else {
            tracing::debug!(
                ?origin,
                snapshot_id,
                "RecallSnapshot: unknown snapshot id; ignoring"
            );
            return;
        };
        let mut groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
        let mut channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = &mut self.audio else {
            tracing::debug!(
                ?origin,
                snapshot_id,
                "RecallSnapshot: no running session; ignoring"
            );
            return;
        };
        let Some(changes) = groups::apply_snapshot(
            &mut groups_guard,
            &mut channels_guard,
            session.alert_engine.config_mut(),
            &snapshot,
        ) else {
            tracing::warn!(
                ?origin,
                snapshot_id,
                "RecallSnapshot: a member channel no longer exists; recall aborted atomically"
            );
            return;
        };
        let group_name = groups_guard
            .iter()
            .find(|g| g.id == snapshot.group)
            .map(|g| g.name.clone())
            .unwrap_or_default();
        let library_guard = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
        for change in &changes {
            // `ChannelUpdated` carries the whole channel snapshot, so one
            // delta covers a name restore and/or a mic-check reset (spec/04
            // §4.4's per-member reset policy, TODO M5.10) — either change
            // alone must reach every mirror, since `state_hash` covers both.
            if change.name_changed || change.mic_check_reset {
                if let Some(entry) = channels_guard.iter().find(|c| c.id == change.channel) {
                    let channel_snapshot = mictrace_core::wire::channel_snapshot(
                        entry,
                        library_guard.profile_for(entry.actor_link),
                    );
                    broadcast_delta_via_network(
                        self.network.as_ref(),
                        self.wire_photos
                            .channel_updated(project_dir.as_deref(), channel_snapshot),
                    );
                }
            }
        }
        let note = groups::snapshot_recall_note_text(&snapshot.name, &group_name);
        tracing::info!(?origin, snapshot_id, changed = changes.len(), "{note}");
        // `groups_guard`/`channels_guard` must be dropped explicitly before
        // `add_auto_note` can borrow `self` again (`add_auto_note`'s own doc
        // comment on why a caller can't hold a live borrow across it) --
        // `session` (borrowed from `self.audio`) isn't used again after the
        // loop above, so NLL already lets that one go, but a `MutexGuard`'s
        // `Drop` impl keeps the borrow checker treating it as live through
        // the end of scope otherwise.
        drop(groups_guard);
        drop(channels_guard);
        drop(library_guard);
        // Real auto Notebook entry (spec/04 §4.4, TODO M5.11).
        self.add_auto_note(
            mictrace_core::notebook::AUTO_AUTHOR,
            note,
            Vec::new(),
            mictrace_core::notebook::NoteTarget::Show,
            None,
        );
    }

    /// `Command::Listen` (spec/03 §3.3): stored per-client on that client's
    /// audio tap (`ClientAudioTaps::set_listen`, TODO M4.6 — the engine tick
    /// thread reads it from there every tick for that client's per-listener
    /// encoding). No delta is ever broadcast for this — another client's
    /// listen selection isn't shared state (design decision, spec/03's
    /// `Command::Listen` has no corresponding `Event`). A `Server` origin is
    /// a no-op: the server's own listen selection is `self.selection`,
    /// driven directly by grid clicks, never by a `Command::Listen` round
    /// trip -- nothing actually produces one, but this stays a documented
    /// no-op rather than a panic if that ever changes.
    fn dispatch_listen(
        &mut self,
        origin: CommandOrigin,
        selection: mictrace_proto::ListenSelection,
    ) {
        let CommandOrigin::Client(id) = origin else {
            return;
        };
        // No taps without an attached session: dropped (spec/03 §3.3
        // "Commands with no audio session"; the client re-sends its
        // selection after every `Welcome`).
        match self.network().and_then(|n| n.audio_taps()) {
            Some(taps) => taps.set_listen(id, &selection),
            None => tracing::debug!(?origin, "Listen: no audio session; ignoring"),
        }
    }

    /// `Command::Transport` (spec/03 §3.2 "Per-client replay transport",
    /// TODO M4.14): queued onto that client's own audio tap
    /// (`ClientAudioTaps::queue_transport`), drained by its T3 encode task
    /// every 20 ms firing (`net::audio_encode::run`) — the engine tick
    /// thread is never involved, same "stored once, only on the tap" shape
    /// [`dispatch_listen`](Self::dispatch_listen) uses for
    /// `Command::Listen`. A `Server` origin is a documented no-op: the local
    /// operator's own replay transport is `self.transport`/
    /// `TransportControl` (spec/05 §5.4's strip), driven directly by the
    /// desktop UI's own transport buttons, never by a `Command::Transport`
    /// round trip — nothing today actually produces one, but this stays a
    /// harmless no-op rather than a panic if that ever changes, matching
    /// `dispatch_listen`'s own precedent.
    fn dispatch_transport(&mut self, origin: CommandOrigin, cmd: mictrace_proto::TransportCommand) {
        let CommandOrigin::Client(id) = origin else {
            return;
        };
        match self.network().and_then(|n| n.audio_taps()) {
            Some(taps) => taps.queue_transport(id, cmd),
            None => tracing::debug!(?origin, "Transport: no audio session; ignoring"),
        }
    }

    /// `Command::RequestReplay` (spec/03 §3.2 "Replay bulk transfer +
    /// history backfill", TODO M4.15): a `Client` origin gets a real,
    /// lossless export over a fresh `ReplayAudio` uni stream
    /// (`NetworkServer::request_replay`, spawned on this session's own T3
    /// runtime — never the tick thread). A `Server` origin is a documented
    /// no-op, same "nothing today actually produces one, but this stays
    /// harmless rather than a panic" precedent
    /// [`dispatch_transport`](Self::dispatch_transport) already establishes
    /// for its own `Server`-origin case: server mode already exports
    /// straight from its own local `ReplayReader`
    /// (`export_channel_to`/`export_channel_range_to`), never by sending
    /// itself a `Command::RequestReplay` round trip.
    /// The directory the current show lives in — where actor headshots are
    /// stored (spec/04 §4.6). `None` until the show has been saved once.
    fn project_dir(&self) -> Option<PathBuf> {
        self.current_show_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
    }

    /// `Command::RequestActorPhoto` (spec/03 §3.2 "Actor photo transfer"):
    /// queues the encode; [`Self::send_ready_actor_photos`] ships the result
    /// once the worker finishes.
    fn dispatch_request_actor_photo(&mut self, origin: CommandOrigin, photo_id: u64) {
        let CommandOrigin::Client(id) = origin else {
            return;
        };
        self.wire_photos.request(id, photo_id);
    }

    /// Sends every headshot the encoder finished since last frame to the
    /// client that asked for it.
    fn send_ready_actor_photos(&mut self) {
        let ready = self.wire_photos.take_ready();
        if ready.is_empty() {
            return;
        }
        let Some(network) = self.network() else {
            return;
        };
        for (client, photo_id, bytes) in ready {
            network.send_actor_photo(client, photo_id, bytes);
        }
    }

    fn dispatch_request_replay(
        &mut self,
        origin: CommandOrigin,
        channel: mictrace_proto::ChannelId,
        range: mictrace_proto::TimeRange,
    ) {
        let CommandOrigin::Client(id) = origin else {
            return;
        };
        match self.network() {
            Some(network) if network.is_audio_attached() => {
                network.request_replay(id, channel, range.into());
            }
            _ => tracing::debug!(
                ?origin,
                channel,
                "RequestReplay: no audio session; ignoring"
            ),
        }
    }

    /// Drains every `Command` a connected client sent this frame (spec/04
    /// §4.6, TODO M4.5) and dispatches each through the identical command
    /// path the desktop app's own local UI uses. Runs with or without an
    /// audio session (TODO M4.20); a no-op only when there is no server.
    fn drain_inbound_commands(&mut self) {
        let Some(inbox) = self.network().map(|n| n.command_inbox()) else {
            return;
        };
        for (client_id, command) in inbox.drain() {
            self.dispatch_command(CommandOrigin::Client(client_id), command);
        }
    }

    /// Drains every OSC event received this frame (spec/03 §3.8, TODO
    /// M5.15) — the OSC bridge's own analogue of
    /// [`drain_inbound_commands`](Self::drain_inbound_commands). A no-op
    /// when there is no server or the bridge isn't configured/bound; runs
    /// with or without an audio session.
    fn drain_inbound_osc_events(&mut self) {
        let Some(bridge) = self.network().and_then(|n| n.osc_bridge()) else {
            return;
        };
        for event in bridge.inbox().drain() {
            match event {
                mictrace_server::net::osc::OscEvent::Focus {
                    peer,
                    channel_raw,
                    source,
                } => self.dispatch_osc_focus(peer, channel_raw, source),
                mictrace_server::net::osc::OscEvent::Cue { peer, name, source } => {
                    self.dispatch_osc_annotation(peer, source, Some("cue"), name)
                }
                mictrace_server::net::osc::OscEvent::Note { peer, text, source } => {
                    self.dispatch_osc_annotation(peer, source, None, text)
                }
            }
        }
    }

    /// `/mictrace/focus` (spec/03 §3.8): validates the wire's 1-based
    /// channel (the OSC bridge's own recv loop only validates packet shape,
    /// not domain range — see `mictrace_server::net::osc`'s module doc
    /// comment), updates the focus-pin UI state (spec/05 §5.2) both server
    /// and client mode share via [`apply_focus_pin`](Self::apply_focus_pin),
    /// and broadcasts a `FocusChannel` delta to every connected client
    /// (server UI included, per spec).
    fn dispatch_osc_focus(
        &mut self,
        peer: std::net::SocketAddr,
        channel_raw: i32,
        source: Option<String>,
    ) {
        if channel_raw <= 0 {
            tracing::warn!(%peer, channel_raw, "OSC focus: invalid channel; dropping");
            return;
        }
        // The pin targets a channel card, so with no session the range is
        // the configured card count rather than dropping the event.
        let count = self
            .audio
            .as_ref()
            .map(|s| s.channel_count)
            .unwrap_or(self.configured_card_count() as usize);
        let channel = (channel_raw - 1) as mictrace_proto::ChannelId;
        if channel as usize >= count {
            tracing::warn!(%peer, channel_raw, "OSC focus: channel out of range; dropping");
            return;
        }
        let source = source.unwrap_or_default();
        self.apply_focus_pin(channel, source.clone());
        let network = self.network();
        broadcast_delta_via_network(
            network,
            mictrace_proto::DeltaPayload::FocusChannel { channel, source },
        );
    }

    /// `/mictrace/cue`/`/mictrace/note` (spec/03 §3.8): resolves the
    /// Notebook author from the OSC message's own `source` argument
    /// (falling back to `"osc"`, per spec) and, for `tag: Some("cue")`,
    /// tags the entry — both funnel through
    /// [`add_auto_note`](Self::add_auto_note), the identical write path
    /// every other auto-entry (mic-check completion, snapshot recall,
    /// maintenance advisories) already uses, so there is exactly one place
    /// that mutates the Notebook and broadcasts, matching spec's "no second
    /// write path."
    fn dispatch_osc_annotation(
        &mut self,
        peer: std::net::SocketAddr,
        source: Option<String>,
        tag: Option<&str>,
        text: String,
    ) {
        tracing::debug!(%peer, ?tag, "OSC annotation");
        let author = source.unwrap_or_else(|| "osc".to_string());
        let tags = tag.map(|t| vec![t.to_string()]).unwrap_or_default();
        self.add_auto_note(
            author,
            text,
            tags,
            mictrace_core::notebook::NoteTarget::Show,
            None,
        );
    }

    /// Sets the OSC focus pin (spec/05 §5.2) — shared by both producers:
    /// server mode calls this directly from
    /// [`dispatch_osc_focus`](Self::dispatch_osc_focus), client mode from
    /// the per-frame `ClientMirror::last_focus` diff in `update`. Always
    /// replaces whatever was pinned before (spec: "holds a pin until
    /// superseded by the next focus" — a single global pin, not
    /// per-channel).
    fn apply_focus_pin(&mut self, channel: mictrace_proto::ChannelId, source: String) {
        self.focus_pin = Some((channel, FocusPinState { source }));
    }

    /// Sets the transport strip's live-cue readout (spec/05 §5.4) — same
    /// dual-producer shape as [`apply_focus_pin`](Self::apply_focus_pin).
    fn apply_cue(&mut self, name: String, source: String, at: std::time::Instant) {
        self.last_cue = Some((name, source, at));
    }

    /// Client mode's half of the OSC focus-pin/live-cue dual-producer split
    /// (spec/03 §3.8, TODO M5.15): a client-mode desktop never opens an OSC
    /// socket (server-only, per spec), so it only ever learns of a focus/cue
    /// event via `ClientMirror::last_focus`/`last_cue`, polled once per frame
    /// alongside the mirror's other network-fed views. Compares each
    /// field's `Instant` against the last one this app already applied
    /// (`osc_mirror_seen`) to tell "a new delta arrived" apart from "still
    /// the same one as last frame" — neither field carries a wire sequence
    /// number (`ClientMirror`'s own doc comment on why). A no-op in server
    /// mode (`update`'s only call site is inside its client-mode branch).
    fn sync_osc_from_mirror(
        &mut self,
        mirror: Option<&mictrace_server::net::client_session::ClientMirror>,
    ) {
        let Some(mirror) = mirror else {
            return;
        };
        if let Some((channel, source, at)) = &mirror.last_focus {
            if self.osc_mirror_seen.0 != Some(*at) {
                self.osc_mirror_seen.0 = Some(*at);
                self.apply_focus_pin(*channel, source.clone());
            }
        }
        if let Some((name, source, at)) = &mirror.last_cue {
            if self.osc_mirror_seen.1 != Some(*at) {
                self.osc_mirror_seen.1 = Some(*at);
                self.apply_cue(name.clone(), source.clone(), *at);
            }
        }
    }

    /// Drains `pending_server_commands` (a deferred viewport's queued
    /// `Command`, see that field's doc comment) and dispatches each through
    /// the identical command path. Runs every frame regardless of whether
    /// the queue is empty or a session is running, same unconditional-drain
    /// shape every other `pending_*` apply in this file already has.
    fn apply_pending_server_commands(&mut self) {
        let commands: Vec<mictrace_proto::Command> = std::mem::take(
            &mut *self
                .pending_server_commands
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for command in commands {
            self.dispatch_command(CommandOrigin::Server, command);
        }
    }

    /// Drains `pending_client_commands` (a client-mode deferred viewport's
    /// queued wire `Command`, see that field's doc comment) into
    /// `ClientSession::send_command` — a no-op when no client session is
    /// running (the queue is simply dropped, same as every other pending-*
    /// apply in this file when its owning session doesn't exist). Same
    /// unconditional-drain-every-frame shape as
    /// [`apply_pending_server_commands`](Self::apply_pending_server_commands).
    fn apply_pending_client_commands(&mut self) {
        let commands: Vec<mictrace_proto::Command> = std::mem::take(
            &mut *self
                .pending_client_commands
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        let Some(session) = &self.client_session else {
            return;
        };
        for command in commands {
            session.send_command(command);
        }
    }

    /// Polls `ClientSession::replay_exports` for every channel this frame's
    /// `pending_client_replay_export` table (that field's own doc comment)
    /// is still awaiting a reply for (spec/05 §5.3, TODO M4.15) —
    /// non-blocking, run every frame regardless of whether anything's
    /// pending, same unconditional-poll shape
    /// [`poll_client_output`](Self::poll_client_output)/
    /// [`advance_client_transport`](Self::advance_client_transport) already
    /// use for other async client-mode state. A resolved channel's WAV
    /// write happens on a background thread (file I/O, same convention as
    /// `export_channel_to`/`export_channel_range_to`), reusing
    /// `export_status` for the result message.
    ///
    /// A pending entry left over once this attempt is no longer `Connected`
    /// (no session at all, or one that's `Reconnecting`/`PairingRequired`/
    /// `Closed`/`Failed`) can never resolve: `ClientSession`'s own
    /// `replay_exports` table is cleared on every fresh `Welcome` (TODO
    /// M4.8's epoch reset, `client_session::run_once`'s doc comment), so a
    /// request from a previous epoch — or one that never got sent because
    /// the connection dropped mid-flight — has no reply coming, ever. Left
    /// alone, that entry would sit forever (surviving a reconnect too,
    /// since only the session's *own* table resets, not this one) with
    /// `export_status` stuck at "Requesting export…" and no way for the
    /// operator to tell the export failed short of quitting the app.
    /// Clearing it here and surfacing a failure is the same "poll every
    /// frame regardless" shape as the rest of this method, just checking a
    /// different condition first.
    fn apply_pending_client_replay_exports(&mut self) {
        let connected = self.client_session.as_ref().is_some_and(|session| {
            matches!(
                session.state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )
        });
        if !connected {
            let stale = std::mem::take(
                &mut *self
                    .pending_client_replay_export
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            );
            if !stale.is_empty() {
                self.set_export_status("Export failed: disconnected before the server replied");
            }
            return;
        }
        let session = self
            .client_session
            .as_ref()
            .expect("connected implies a session exists");
        let pending: Vec<(u32, PathBuf)> = self
            .pending_client_replay_export
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(channel, path)| (*channel, path.clone()))
            .collect();
        let replay_exports = session.replay_exports();
        for (channel, path) in pending {
            let Ok(channel_id) = mictrace_proto::ChannelId::try_from(channel) else {
                continue;
            };
            let Some(result) = replay_exports.take(channel_id) else {
                continue;
            };
            self.pending_client_replay_export
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&channel);
            let status = self.export_status.clone();
            std::thread::spawn(move || {
                let message = write_replay_export_wav(&result, &path);
                *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
            });
        }
    }

    /// Broadcasts the whole patch table as `DeltaPayload::PatchChanged` if
    /// the Patch Editor's device-input <-> channel mapping changed this
    /// frame (`pending_patch_broadcast`'s doc comment: there's no `Command`
    /// for this, so it's applied directly and only the broadcast half goes
    /// through this method).
    fn apply_pending_patch_broadcast(&mut self) {
        let mut flag = self
            .pending_patch_broadcast
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !*flag {
            return;
        }
        *flag = false;
        drop(flag);
        let entries: Vec<mictrace_proto::PatchEntry> = self
            .patch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entries()
            .iter()
            .copied()
            .map(mictrace_core::wire::patch_entry_to_proto)
            .collect();
        let network = self.network();
        broadcast_delta_via_network(network, mictrace_proto::DeltaPayload::PatchChanged(entries));
    }

    /// Builds the canonical `StateSnapshot` the network layer publishes: what
    /// a connecting client's `Welcome` carries and what the periodic
    /// `StateHash` hashes. Also used for the snapshot handed to
    /// `NetworkServer::attach_session`/`detach_session`, so it works with no
    /// audio session: alerts and marked events are session-scoped, hence empty
    /// then (spec/03 §3.3 "Audio state rides `Welcome`").
    fn build_network_snapshot(&self) -> mictrace_proto::StateSnapshot {
        let project_dir = self.project_dir();
        let (alert_engine, marked_events) = match &self.audio {
            Some(session) => (
                Some(&session.alert_engine),
                session.marked_events.as_slice(),
            ),
            None => (None, &[][..]),
        };
        let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let patch_guard = self.patch.lock().unwrap_or_else(|p| p.into_inner());
        // `telemetry_sources`/`bindings` (TODO M5.4) — real live config, same
        // `Arc<Mutex<>>` fields `build_show_file`/`dispatch_*_telemetry_*`
        // read/write, so a fresh client's `Welcome.snapshot` and every
        // periodic `StateHash` both reflect the actual configured sources
        // and binding table rather than an always-empty placeholder.
        let telemetry_sources_guard = self
            .telemetry_sources
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let bindings_guard = self.bindings.lock().unwrap_or_else(|p| p.into_inner());
        // Groups (spec/04 §4.1, TODO M5.9) — real live state, same
        // `Arc<Mutex<>>` field the group-command dispatch handlers above
        // read/write, so a fresh client's `Welcome.snapshot` and every
        // periodic `StateHash` both reflect the actual configured groups.
        let groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
        // Notebook (spec/04 §4.1, TODO M5.11) — real live entries, same
        // `Arc<Mutex<>>` field `dispatch_add_note`/the four auto-note call
        // sites read/write, so a fresh client's `Welcome.snapshot` and every
        // periodic `StateHash` both reflect the actual notebook contents.
        let notebook_guard = self.notebook.lock().unwrap_or_else(|p| p.into_inner());
        // The library never rides the wire; it's here purely to resolve each
        // channel's `actor_link` into the profile the snapshot carries
        // (`wire::channel_snapshot`'s own doc comment, TODO X.31).
        let actor_library_guard = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
        let mut snapshot = mictrace_core::wire::build_state_snapshot(
            &channels_guard,
            &patch_guard,
            alert_engine.into_iter().flat_map(AlertEngine::open_events),
            marked_events,
            &telemetry_sources_guard,
            &bindings_guard,
            &groups_guard,
            notebook_guard.entries(),
            &actor_library_guard,
        );
        drop(channels_guard);
        drop(patch_guard);
        drop(telemetry_sources_guard);
        drop(bindings_guard);
        drop(groups_guard);
        drop(notebook_guard);
        drop(actor_library_guard);
        self.wire_photos
            .decorate_state(project_dir.as_deref(), &mut snapshot);
        snapshot
    }

    /// Publishes this frame's canonical `StateSnapshot` to the network layer
    /// (feeds a freshly-`Welcome`d client's `Welcome.snapshot`) and, every
    /// `HASH_BROADCAST_INTERVAL`, broadcasts a `DeltaPayload::StateHash`
    /// clients use to detect desync (spec/03's state-hash desync check,
    /// TODO M4.5). Runs whether or not audio is running (TODO M4.20: the
    /// server outlives sessions, so a stopped app still serves connected
    /// clients); a no-op when there is no server.
    ///
    /// The snapshot rebuild itself runs every frame regardless of the hash
    /// cadence — cheap at <=128 channels plus a realistic number of open
    /// alerts/marks (`mictrace_core::wire::build_state_snapshot`/
    /// `state_hash`'s own doc comment covers the cost reasoning in detail);
    /// there's no reason to gate republishing the snapshot itself on a
    /// timer the way the (heavier, SHA-256-hashing) hash broadcast is.
    ///
    /// Also keeps the mDNS `chn` TXT value equal to the configured card
    /// count (spec/03 §3.1) and, while clients are connected, asks egui for
    /// a repaint when the next hash is due: with audio stopped the UI
    /// otherwise sleeps and the hash would never go out. With no clients
    /// connected nothing is requested, so an idle stopped app does not wake.
    fn publish_network_state(&mut self) {
        if self.network.is_none() {
            return;
        }
        let snapshot = self.build_network_snapshot();
        let Some(network) = self.network.as_ref() else {
            return;
        };
        network.latest_snapshot().publish(snapshot.clone());
        let cards = snapshot.channels.len().min(u16::MAX as usize) as u16;
        if cards != network.announced_channel_count() {
            network.set_announced_channel_count(cards);
        }

        let now = Instant::now();
        if now.duration_since(self.last_hash_broadcast) >= HASH_BROADCAST_INTERVAL {
            self.last_hash_broadcast = now;
            let hash = mictrace_core::wire::state_hash(&snapshot);
            broadcast_delta_via_network(
                Some(network),
                mictrace_proto::DeltaPayload::StateHash(hash),
            );
        }
        if !network.registry().is_empty() {
            let due_in = HASH_BROADCAST_INTERVAL
                .saturating_sub(Instant::now().duration_since(self.last_hash_broadcast));
            self.repaint_ctx.request_repaint_after(due_in);
        }
    }

    /// Feeds one `ChannelReading` per channel per frame through the running
    /// session's `AlertEngine` (spec/04 §4.3, M3.9's core engine — M3.12
    /// wires it to a live source) and queues a local chime for any kind that
    /// newly fired this call and has a non-`Off` sound level configured.
    /// No-op when no session is running — there's nothing to evaluate and,
    /// per §5.8, sounds only play "locally" while this instance actually has
    /// an output device open.
    ///
    /// `fd_score` joins from `session.fd`'s live per-tick snapshot as of
    /// TODO M3.15 (FD fusion is now wired into the tick pipeline's per-
    /// channel loop, `mictrace_server::engine_thread::spawn`) — closing the
    /// M3.9/M3.12 "fully wired end-to-end ... for the moment something
    /// feeds it a score" cut; `AlertKind::Fd` can fire live now. `telemetry`
    /// joins the same way from `session.latest_telemetry`'s snapshot (spec/04
    /// §4.5, TODO M5.5) — matched by `t.channel == Some(ch.id)`, `None` for
    /// any channel with no bound receiver — closing `mictrace_core::alerts`'
    /// own former "Battery/LowRf need `TelemetrySample`, which doesn't land
    /// until M5.1" scope cut now that telemetry does exist; `AlertKind::
    /// Battery`/`AlertKind::LowRf` can fire live now too. `group` is resolved
    /// per channel via `mictrace_core::groups::group_for_channel` against the
    /// live `self.groups` (TODO M5.9) — closing `mictrace_core::alerts`' own
    /// former "always `None`, wiring it to actual channel/group membership is
    /// a later integration task" scope cut; `AlertConfig::group_overrides`
    /// can resolve live now too. Every alert transition (fire or, diffed
    /// against the open set before/after this
    /// call, clear) broadcasts `AlertUpdated` (spec/04 §4.6, TODO M4.5) —
    /// Ack/Dismiss transitions broadcast from `dispatch_ack_alert` instead,
    /// since they don't originate here.
    fn evaluate_alerts(&mut self) {
        let Some(session) = &mut self.audio else {
            return;
        };
        // Re-synced every call (cheap: one struct copy plus a
        // few-entries-at-most map clone) rather than only on change,
        // matching `sound_settings`'s snapshot-read-each-time pattern below
        // -- the settings viewport's closure can't call back into
        // `session.alert_engine.config_mut()` directly, so this is the one
        // place that relay actually lands. Global and the group map only:
        // `channel_overrides` stays engine-owned (alert-row threshold
        // suggestions + snapshot recall write it there) and must not be
        // clobbered from here.
        session.alert_engine.config_mut().global = *self
            .alert_thresholds
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        session
            .alert_engine
            .config_mut()
            .group_overrides
            .clone_from(
                &self
                    .alert_group_overrides
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            );
        let now = Instant::now();
        let dt_s = now.duration_since(session.alert_last_eval).as_secs_f32();
        session.alert_last_eval = now;

        let meters = session.meters.snapshot();
        let fd_scores = session.fd.snapshot();
        // Battery/LowRf (spec/04 §4.3, TODO M5.5): joined in below by
        // `ch.id` exactly like `meters`/`fd_scores` above -- same
        // once-per-frame snapshot-then-join shape, not a separate
        // evaluation path, so these two kinds flow through the identical
        // `AlertEngine::evaluate`/broadcast pipeline as Peak/Fd/Silence. A
        // channel with no bound receiver simply finds no matching entry
        // (`TelemetryUpdate::channel` is `None` for it) and gets
        // `telemetry: None`, so it never evaluates these kinds (spec/04
        // §4.5: "Unbound channels simply have no RF/battery/quality series
        // or alerts").
        let telemetry_now = session.latest_telemetry.snapshot();
        let live_edge = session.transport_view.snapshot().live_edge;
        let sample_rate = session.capture.sample_rate();

        // Snapshotted before/after this call's evaluation pass so a clear
        // (an id present in `open_before` but not `open_after`) can be
        // detected and broadcast too (TODO M4.5) -- `AlertEngine::evaluate`
        // only ever *returns* rising edges (`fired`, below), clears happen
        // silently inside it (spec/04 §4.6: "every transition (fire, ack,
        // dismiss, clear) reaches clients").
        let open_before: HashSet<u64> = session.alert_engine.open_events().map(|e| e.id).collect();

        let mut fired: Vec<AlertEvent> = Vec::new();
        let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
        for ch in channels_guard.iter() {
            let meter = meters
                .iter()
                .find(|m| m.channel == u32::from(ch.id))
                .copied();
            let fd_score = fd_scores
                .iter()
                .find(|s| s.channel == u32::from(ch.id))
                .map(|s| s.score);
            let telemetry = telemetry_reading_for_channel(&telemetry_now, ch.id);
            let reading = ChannelReading {
                channel: ch.id,
                group: groups::group_for_channel(&groups_guard, ch.id),
                at: live_edge,
                dt_s,
                meter,
                fd_score,
                telemetry,
            };
            fired.extend(session.alert_engine.evaluate(&reading));

            // Mic-asset fingerprint accumulation (spec/04 §4.7, spec/08
            // §8.4, TODO M5.7): only mic-linked channels accrue anything,
            // gated to qualified audio inside `FingerprintAccumulator`
            // itself. Reuses this same per-frame meter/telemetry snapshot
            // and the alert engine's own just-updated `Fd` state -- no
            // second evaluation pass. `hf_ratio`/`click_rate` are `None`:
            // raw per-tick `FdFeatures` aren't surfaced to this host loop
            // yet (`FingerprintTick`'s own doc comment), so this wiring
            // exercises the noise-floor/qualified-secs/cast-median half of
            // the pipeline live, while hf/click accumulation is proven by
            // `mictrace_core::mic_inventory`'s own unit tests instead.
            if let (Some(mic), Some(meter)) = (ch.mic_link, meter) {
                let noise_floor_gate_dbfs = session
                    .alert_engine
                    .config()
                    .thresholds_for(ch.id, None)
                    .silence_dbfs;
                let carrier = telemetry.map(|t| t.carrier).unwrap_or(false);
                let active_fd_event = session
                    .alert_engine
                    .open_events()
                    .any(|e| e.channel == ch.id && e.kind == AlertKind::Fd);
                session
                    .fingerprint_accs
                    .entry((ch.id, mic))
                    .or_insert_with(|| FingerprintAccumulator::new(noise_floor_gate_dbfs))
                    .push(&FingerprintTick {
                        rms_dbfs: meter.rms_db,
                        carrier,
                        active_fd_event,
                        hf_ratio: None,
                        click_rate: None,
                        dt_s,
                    });
            }
        }
        drop(channels_guard);
        drop(groups_guard);

        let open_after: HashSet<u64> = session.alert_engine.open_events().map(|e| e.id).collect();
        for event in &fired {
            broadcast_delta_via_network(
                self.network.as_ref(),
                mictrace_proto::DeltaPayload::AlertUpdated(
                    mictrace_core::wire::alert_event_to_proto(event),
                ),
            );
            // OSC bridge outbound tap (spec/03 §3.8, TODO M5.15): every
            // alert's Active transition, i.e. exactly this rising-edge
            // `fired` list -- `AlertEngine::evaluate` only ever returns
            // rising edges (this function's own comment above), so no
            // separate Active-status check is needed here. Never touches
            // the RT tick thread -- this whole function already runs on the
            // UI thread, once per frame.
            if let Some(bridge) = self.network.as_ref().and_then(|n| n.osc_bridge()) {
                bridge.send_alert(mictrace_server::net::osc::OutboundAlert {
                    kind: event.kind,
                    channel: event.channel,
                    at_secs: event.at as f32 / sample_rate as f32,
                    id: event.id,
                });
            }
        }
        for cleared_id in open_before.difference(&open_after) {
            if let Some(event) = session.alert_engine.event(*cleared_id) {
                broadcast_delta_via_network(
                    self.network.as_ref(),
                    mictrace_proto::DeltaPayload::AlertUpdated(
                        mictrace_core::wire::alert_event_to_proto(event),
                    ),
                );
            }
        }
        // RF-correlation fusion revisions (TODO M5.6, spec/08 §8.3): an Fd
        // event raised `Hardware`/`Unknown` from backward lookback alone can
        // still upgrade to `RfLink` if a dip lands within the forward half
        // of the ±2s window (`AlertEngine::advance_pending_fusion`, run
        // inside every `evaluate()` call above) — the revision reaches
        // clients the same way a fresh fire or a clear does.
        for event in session.alert_engine.drain_cause_revisions() {
            broadcast_delta_via_network(
                self.network.as_ref(),
                mictrace_proto::DeltaPayload::AlertUpdated(
                    mictrace_core::wire::alert_event_to_proto(&event),
                ),
            );
        }

        // FD event capture buffers (spec/08 §8.10 "FD event capture buffer", TODO
        // M3.17): a rising-edge Fd alert starts one from that channel's
        // replay ring (skipped, with a warning, when the channel has none —
        // low-memory mode, spec/02 §2.3/M2.8); every open capture then gets
        // polled (or frozen, once its alert clears) on this same
        // evaluate-alerts cadence, matching `alert_engine.evaluate` above.
        // This runs regardless of whether anything newly fired *this* call
        // -- captures already open still need polling on an otherwise-quiet
        // frame.
        for event in fired.iter().filter(|e| e.kind == AlertKind::Fd) {
            match session.replay.open_reader(u32::from(event.channel)) {
                Ok(reader) => session.fd_captures.begin(event.id, &reader, event.at),
                Err(err) => {
                    tracing::warn!(
                        "no FD capture for alert {} on channel {}: {err}",
                        event.id,
                        event.channel
                    );
                }
            }
        }
        session.fd_captures.advance(&session.alert_engine);

        if fired.is_empty() {
            return;
        }

        // `PendingImpulse` (originally the M1 latency-test impulse queue,
        // see its doc comment) holds exactly one in-flight signal — a fresh
        // `queue()` call replaces whatever's still playing. If several kinds
        // fired in the same frame, only the last one's chime is actually
        // heard; a rare simultaneous-multi-alert frame losing a chime to a
        // louder/later one is an acceptable simplification (every alert
        // still shows up in the panel and tints its card regardless of
        // whether its sound won the race).
        let sound_settings = *self
            .alert_sound_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let sounds = alerts_panel::sounds_for_newly_fired(fired.iter(), sound_settings);
        if let Some(&(kind, level)) = sounds.last() {
            let samples = alerts_panel::chime_samples(kind, level, sample_rate);
            if !samples.is_empty() {
                session.pending_impulse.queue(&samples);
            }
        }
    }

    /// Renders the Groups window (spec/05 §5.1, spec/04 §4.1/§4.4, TODO
    /// M5.9) when open — group create/rename/color/membership/reorder and
    /// per-group snapshot save/recall, server-mode-only (this call site's
    /// own doc comment covers why). A deferred viewport like the Actor
    /// Library/Diagnostics windows rather than a docked sidebar panel
    /// (TODO.md's "pop up as separate windows, not a sidebar" note): the
    /// `'static` closure can't call `&mut self` methods, so the view-model
    /// is snapshotted fresh into it every frame and whatever [`GroupAction`]s
    /// it produces are queued into `pending_group_actions` for
    /// `apply_pending_group_actions` to apply next.
    fn render_groups_panel(&mut self, ctx: &egui::Context) {
        if !self.show_groups_panel {
            return;
        }
        let vm = {
            let groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
            let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let snapshots_guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            groups_panel::build_groups_panel_vm(&groups_guard, &channels_guard, &snapshots_guard)
        };
        let state = self.groups_panel_state.clone();
        let pending_actions = self.pending_group_actions.clone();
        let pending_commands = self.pending_ui_commands.clone();
        let window_sizes = self.window_sizes.clone();
        let initial_size = window_sizes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .groups;
        ctx.show_viewport_deferred(
            egui::ViewportId::from_hash_of("groups-panel"),
            egui::ViewportBuilder::default()
                .with_title("Groups")
                .with_inner_size(initial_size),
            move |ui, _class| {
                let ctx = ui.ctx().clone();
                if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                    window_sizes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .groups = rect.size();
                }
                if ctx.input(|i| i.viewport().close_requested()) {
                    pending_commands
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(UiCommand::CloseGroupsPanel);
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
                egui::CentralPanel::default().show(ui, |ui| {
                    let mut state_guard = state.lock().unwrap_or_else(|p| p.into_inner());
                    let actions = groups_panel::show(ui, &vm, &mut state_guard);
                    drop(state_guard);
                    if !actions.is_empty() {
                        pending_actions
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .extend(actions);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                });
            },
        );
    }

    /// Drains [`pending_group_actions`](Self::pending_group_actions) and
    /// applies each through `apply_group_action` — same "closure can't call
    /// `&mut self`, so it queues instead" drain as
    /// `apply_pending_network_actions`.
    fn apply_pending_group_actions(&mut self) {
        let actions: Vec<GroupAction> = std::mem::take(
            &mut *self
                .pending_group_actions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for action in actions {
            self.apply_group_action(action);
        }
    }

    /// Applies one [`GroupAction`] the Groups panel produced this frame,
    /// through `dispatch_command` (spec/04 §4.6's single chokepoint) — same
    /// "server's own UI uses the identical command path" convention
    /// `apply_alert_action` already follows for the Alerts panel.
    fn apply_group_action(&mut self, action: GroupAction) {
        match action {
            GroupAction::Create { name, color } => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::CreateGroup {
                        name,
                        color: mictrace_core::wire::group_color_to_proto(color),
                    },
                );
            }
            GroupAction::Rename { group, name } => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::UpdateGroup {
                        group,
                        name: Some(name),
                        color: None,
                    },
                );
            }
            GroupAction::Recolor { group, color } => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::UpdateGroup {
                        group,
                        name: None,
                        color: Some(mictrace_core::wire::group_color_to_proto(color)),
                    },
                );
            }
            GroupAction::Remove(group) => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::RemoveGroup { group },
                );
            }
            GroupAction::AssignChannel { channel, group } => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::SetChannelGroup { channel, group },
                );
            }
            GroupAction::Reorder { group, members } => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::ReorderGroupMembers { group, members },
                );
            }
            GroupAction::SaveSnapshot { group, name } => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::SaveSnapshot { group, name },
                );
            }
            GroupAction::RecallSnapshot(snapshot) => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::RecallSnapshot { snapshot },
                );
            }
            GroupAction::Close => {
                self.show_groups_panel = false;
            }
        }
    }

    /// This frame's Notebook entries to render (spec/05 §5.7, TODO M5.11) —
    /// server mode's live `self.notebook`, or client mode's mirror
    /// (`ClientMirror::snapshot.notebook_entries`) converted back through
    /// `mictrace_core::wire::notebook_entry_from_proto`, same "one core type
    /// either mode's panel renders from" shape `mic_check_channels` already
    /// establishes for the Mic Check overlay. A wire entry whose `target`
    /// doesn't decode (a future variant this build predates) is dropped
    /// rather than guessed at, matching that conversion's own "skip rather
    /// than guess" doc comment.
    fn notebook_entries_for_panel(&self) -> Vec<mictrace_core::notebook::NotebookEntry> {
        if self.client_mode_active() {
            self.client_session
                .as_ref()
                .and_then(|s| s.mirror())
                .map(|m| {
                    m.snapshot
                        .notebook_entries
                        .iter()
                        .filter_map(mictrace_core::wire::notebook_entry_from_proto)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            self.notebook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entries()
                .to_vec()
        }
    }

    /// Renders the Notebook window (spec/05 §5.1/§5.7, TODO M5.11) when
    /// open — reverse-chronological entries, tag/auto/manual filters, live
    /// search, and the `[Add note]` composer. Available in both modes (this
    /// fn's own `notebook_entries_for_panel` call resolves either). A
    /// deferred viewport rather than a docked sidebar panel, same
    /// "TODO.md's separate-window note" reasoning as `render_groups_panel`.
    fn render_notebook_panel(&mut self, ctx: &egui::Context) {
        if !self.show_notebook_panel {
            return;
        }
        let entries = self.notebook_entries_for_panel();
        let state = self.notebook_panel_state.clone();
        let pending_actions = self.pending_notebook_actions.clone();
        let pending_commands = self.pending_ui_commands.clone();
        let window_sizes = self.window_sizes.clone();
        let initial_size = window_sizes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notebook;
        ctx.show_viewport_deferred(
            egui::ViewportId::from_hash_of("notebook-panel"),
            egui::ViewportBuilder::default()
                .with_title("Notebook")
                .with_inner_size(initial_size),
            move |ui, _class| {
                let ctx = ui.ctx().clone();
                if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                    window_sizes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .notebook = rect.size();
                }
                if ctx.input(|i| i.viewport().close_requested()) {
                    pending_commands
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(UiCommand::CloseNotebookPanel);
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
                egui::CentralPanel::default().show(ui, |ui| {
                    let mut state_guard = state.lock().unwrap_or_else(|p| p.into_inner());
                    let actions = notebook_panel::show(ui, &entries, &mut state_guard);
                    drop(state_guard);
                    if !actions.is_empty() {
                        pending_actions
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .extend(actions);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                });
            },
        );
    }

    /// Drains [`pending_notebook_actions`](Self::pending_notebook_actions)
    /// and applies each through `apply_notebook_action` — same drain shape
    /// as `apply_pending_group_actions`.
    fn apply_pending_notebook_actions(&mut self) {
        let actions: Vec<NotebookAction> = std::mem::take(
            &mut *self
                .pending_notebook_actions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for action in actions {
            self.apply_notebook_action(action);
        }
    }

    /// Applies one [`NotebookAction`] the panel produced this frame — the
    /// composer's `[Add note]` sends `Command::AddNote` through the mode-
    /// aware [`send_note_command`](Self::send_note_command) chokepoint
    /// (spec/04 §4.6), same "server's own UI uses the identical command
    /// path" convention `apply_group_action` already follows.
    fn apply_notebook_action(&mut self, action: NotebookAction) {
        match action {
            NotebookAction::AddNote { text } => {
                self.send_note_command(mictrace_proto::Command::AddNote {
                    target: mictrace_proto::NoteTarget::Show,
                    text,
                });
            }
            NotebookAction::ClearFilters => {
                let mut state = self
                    .notebook_panel_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                state.filter_tag = None;
                state.filter_auto = None;
                state.search_text.clear();
            }
        }
    }

    /// Rebuilds the Actor Library's draft from live project state — the
    /// window's Revert button, and what runs whenever it's opened fresh
    /// (spec/05 §5.11).
    fn rebuild_actor_library_draft(&mut self) {
        let channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let library = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
        *self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner()) =
            actor_library_view::build_draft(&library, &channels);
    }

    /// Opens the Actor Library window (spec/05 §5.11). A dirty draft is
    /// left alone — reopening after an accidental close must not throw the
    /// operator's typing away (`UiCommand::CloseActorLibrary`'s doc
    /// comment); only a clean draft is re-snapshotted, so the window can't
    /// open showing state that's since gone stale.
    ///
    /// `focus_channel` pre-casts a row for the channel a card context menu
    /// was opened from: if that channel already has an actor the window
    /// simply shows it, and if it doesn't, a fresh row is added already
    /// assigned to it, so "Edit actor…" on an empty card lands the operator
    /// exactly where they meant to type.
    fn open_actor_library(&mut self, focus_channel: Option<mictrace_proto::ChannelId>) {
        let dirty = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_dirty();
        if !dirty {
            self.rebuild_actor_library_draft();
        }
        if let Some(channel) = focus_channel {
            let mut draft = self
                .actor_library_draft
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if draft.index_for_channel(channel).is_none() {
                draft.add_actor(Some(channel));
            }
        }
        self.show_actor_library = true;
    }

    /// The Actor Library's "Choose photo…" (spec/05 §5.11): picks a source
    /// image into the draft row at `index`. Only records the path — the
    /// copy into the project directory happens at Save
    /// (`actor_library_view`'s "copied only on Save" doc comment), so
    /// cancelling leaves nothing behind.
    fn pick_actor_photo(&mut self, index: usize) {
        // Same `rfd::FileDialog` convention as `open_show`/`save_show_as`
        // and M5.11's own actor-edit modal.
        let Some(path) = rfd::FileDialog::new()
            .set_title("Choose headshot")
            .add_filter("Image", &["png", "jpg", "jpeg", "gif", "bmp"])
            .pick_file()
        else {
            return;
        };
        let mut draft = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(actor) = draft.actors.get_mut(index) {
            actor.pick_photo(path);
            draft.mark_dirty();
        }
    }

    /// The Actor Library's Save (spec/05 §5.11): copies any freshly picked
    /// headshots into the project directory, commits the draft into the
    /// live library + channel links, and broadcasts the resulting card
    /// changes to connected clients.
    ///
    /// Server-mode-only, like the window itself — a client never reaches
    /// here (the toolbar button is disabled in client mode), so this writes
    /// project state directly rather than going through `dispatch_command`,
    /// the same scope cut `mic_asset_view`'s own `mic_link`/`MicInventory`
    /// writes already document.
    fn save_actor_library(&mut self) {
        let draft = self
            .actor_library_draft
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let mut photos = actor_library_view::resolved_photos(&draft);
        let project_dir = self.current_show_path.as_ref().and_then(|p| p.parent());
        for (index, source) in actor_library_view::pending_photo_copies(&draft) {
            match project_dir {
                Some(dir) => match actor_photo::copy_into_project_dir(dir, &source) {
                    Ok(relative) => photos[index] = Some(relative),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to copy headshot into project directory");
                    }
                },
                // spec/04 §4.6: photos live beside the project *file*, so
                // with no saved show there is no directory to copy into.
                // Same documented v1 rough edge M5.11's `save_actor_edit`
                // already had — the rest of the actor (name/role/pronouns/
                // channel) still saves; only the image is dropped.
                None => {
                    self.show_file_error = Some(
                        "Save the show once before uploading headshots — actor photos are stored \
                         beside the show file."
                            .to_string(),
                    );
                    tracing::warn!(
                        "no saved show path; headshot upload dropped (save the show first)"
                    );
                }
            }
        }

        let project_dir = self.project_dir();
        let changed = {
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let mut library = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
            let channels_before = channels.clone();
            let library_before = library.clone();
            actor_library_view::apply_draft(&draft, &photos, &mut library, &mut channels);
            // Only channels whose rendered identity moved need a
            // `ChannelUpdated` (see `changed_channel_snapshots`).
            actor_library_view::changed_channel_snapshots(
                (&channels_before, &library_before),
                (&channels, &library),
            )
        };
        for snapshot in changed {
            let network = self.network();
            broadcast_delta_via_network(
                network,
                self.wire_photos
                    .channel_updated(project_dir.as_deref(), snapshot),
            );
        }

        // A committed headshot replaces whatever was cached for the same
        // relative path, and a removed one must stop rendering.
        *self
            .actor_library_photos
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = card_photo::PhotoTextureCache::default();
        self.photo_textures = PhotoTextureCache::default();

        self.rebuild_actor_library_draft();

        // Autosave would persist this commit within a few seconds, but the
        // operator just clicked something called "Save" — write immediately
        // so the click means what it says rather than "durable soonish".
        // With a show file open, persist it here; without one, the edits
        // are live and File→Save As will write them, which is the same
        // deal every other project edit in the app already has.
        if let Some(path) = self.current_show_path.clone() {
            self.write_show_to(&path);
        }
    }

    /// Opens the card context menu's "Edit actor…" modal (spec/05 §5.2,
    /// TODO M5.11) for `channel`, prefilling every field from that channel's
    /// current `ActorProfile` (server mode's live `self.channels`; client
    /// mode's mirror, same per-mode resolution `mic_check_channels` uses).
    ///
    /// **Client mode only** as of X.31: in server mode the card's menu
    /// opens the Actor Library window instead (`open_actor_library`), so
    /// there's exactly one place actors are created and edited. A connected
    /// client has no library of its own (spec/05 §5.11 is server-mode-only),
    /// so it keeps this modal, and the server folds the resulting
    /// `Command::EditChannel` into its library (`apply_edit_channel`).
    fn open_actor_edit(&mut self, channel: mictrace_proto::ChannelId) {
        let actor = if self.client_mode_active() {
            self.client_session
                .as_ref()
                .and_then(|s| s.mirror())
                .and_then(|m| {
                    m.snapshot
                        .channels
                        .iter()
                        .find(|c| c.id == channel)
                        .cloned()
                })
                .and_then(|c| c.actor)
                .map(|a| mictrace_core::wire::actor_profile_from_proto(&a))
        } else {
            let link = self
                .channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .find(|c| c.id == channel)
                .and_then(|c| c.actor_link);
            self.actor_library
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .profile_for(link)
                .cloned()
        };
        self.actor_edit_form = match actor {
            Some(actor) => ActorEditForm {
                name: actor.name,
                role: actor.role,
                pronouns: actor.pronouns.unwrap_or_default(),
                existing_photo: actor.photo,
                picked_photo: None,
                remove_photo: false,
            },
            None => ActorEditForm::default(),
        };
        self.actor_edit_target = Some(channel);
    }

    /// Renders the actor-edit modal (spec/05 §5.2's card context menu "Edit
    /// actor…" — name/role/headshot upload, TODO M5.11) when open. Save
    /// builds a whole-value `ActorProfileEntry` (or clears the actor
    /// entirely if every field is left blank) and sends it via
    /// `Command::EditChannel`'s `ChannelPatch::with_actor` through the
    /// mode-aware [`send_note_command`](Self::send_note_command) chokepoint
    /// (spec/04 §4.6) — reused here even though this isn't a note: its body
    /// is command-agnostic (that method's own doc comment).
    fn render_actor_edit_modal(&mut self, ctx: &egui::Context) {
        let Some(channel) = self.actor_edit_target else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new("Edit actor")
            .id(egui::Id::new("actor-edit-modal"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                egui::Grid::new("actor-edit-grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.add(md3::text_field(&mut self.actor_edit_form.name));
                        ui.end_row();
                        ui.label("Role");
                        ui.add(md3::text_field(&mut self.actor_edit_form.role));
                        ui.end_row();
                        ui.label("Pronouns");
                        ui.add(md3::text_field(&mut self.actor_edit_form.pronouns));
                        ui.end_row();
                        ui.label("Headshot");
                        ui.horizontal(|ui| {
                            let current = self
                                .actor_edit_form
                                .picked_photo
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .or_else(|| {
                                    if self.actor_edit_form.remove_photo {
                                        None
                                    } else {
                                        self.actor_edit_form.existing_photo.clone()
                                    }
                                })
                                .unwrap_or_else(|| "(none)".to_string());
                            ui.label(current);
                            // Same `rfd::FileDialog` convention every other
                            // file picker in this codebase already uses (e.g.
                            // `open_show`/`save_show_as`).
                            if ui.button("Choose photo…").clicked() {
                                if let Some(path) = rfd::FileDialog::new()
                                    .set_title("Choose headshot")
                                    .add_filter("Image", &["png", "jpg", "jpeg", "gif", "bmp"])
                                    .pick_file()
                                {
                                    self.actor_edit_form.picked_photo = Some(path);
                                    self.actor_edit_form.remove_photo = false;
                                }
                            }
                            if (self.actor_edit_form.existing_photo.is_some()
                                || self.actor_edit_form.picked_photo.is_some())
                                && ui.button("Remove photo").clicked()
                            {
                                self.actor_edit_form.picked_photo = None;
                                self.actor_edit_form.remove_photo = true;
                            }
                        });
                        ui.end_row();
                        ui.label("");
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(actor_photo::PHOTO_HINT).small().weak(),
                            )
                            .wrap(),
                        );
                        ui.end_row();
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if save {
            self.save_actor_edit(channel);
            self.actor_edit_target = None;
        } else if cancel || !open {
            self.actor_edit_target = None;
        }
    }

    /// The actor-edit modal's Save action: copies a freshly-picked headshot
    /// into the project directory (spec/04 §4.6) if one was chosen, builds
    /// the resulting `ActorProfileEntry` (or `None` to clear the actor
    /// entirely when every field is blank and no photo remains), and sends
    /// `Command::EditChannel`.
    fn save_actor_edit(&mut self, channel: mictrace_proto::ChannelId) {
        let form = self.actor_edit_form.clone();
        let photo = if let Some(source) = &form.picked_photo {
            match self.current_show_path.as_ref().and_then(|p| p.parent()) {
                Some(project_dir) => {
                    match actor_photo::copy_into_project_dir(project_dir, source) {
                        Ok(relative) => Some(relative),
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to copy headshot into project directory");
                            form.existing_photo.clone()
                        }
                    }
                }
                // spec/04 §4.6: photos live beside the project *file* --
                // with no saved show yet there is no directory to copy
                // into, so the newly-picked photo is dropped rather than
                // silently written somewhere outside the (not yet existing)
                // project folder. The operator sees this as "the photo
                // didn't take" until they save the show once and re-pick --
                // an acceptable v1 rough edge for a case the UI doesn't yet
                // warn about up front.
                None => {
                    tracing::warn!(
                        "no saved show path; headshot upload dropped (save the show first)"
                    );
                    form.existing_photo.clone()
                }
            }
        } else if form.remove_photo {
            None
        } else {
            form.existing_photo.clone()
        };
        let pronouns = if form.pronouns.trim().is_empty() {
            None
        } else {
            Some(form.pronouns.trim().to_string())
        };
        let actor = if form.name.trim().is_empty()
            && form.role.trim().is_empty()
            && pronouns.is_none()
            && photo.is_none()
        {
            None
        } else {
            Some(mictrace_proto::ActorProfileEntry::new(
                form.name.trim().to_string(),
                form.role.trim().to_string(),
                pronouns,
                photo,
            ))
        };
        self.send_note_command(mictrace_proto::Command::EditChannel {
            channel,
            patch: mictrace_proto::ChannelPatch::new(None).with_actor(actor),
        });
    }

    /// The channel list Mic Check mode reads/acts on (spec/05 §5.6, TODO
    /// M5.10), resolved per mode: server mode's live project channels, or
    /// client mode's mirror snapshot converted back to core entries
    /// (`mictrace_core::wire::channel_entry_from_proto` carries `mic_check`
    /// as of this task) — one list for both the overlay's cards and the
    /// keyboard actions' focused-channel resolution, so what the operator
    /// sees and what Space acts on can never be two different lists.
    fn mic_check_channels(&self) -> Vec<ChannelEntry> {
        if self.client_mode_active() {
            self.client_session
                .as_ref()
                .and_then(|s| s.mirror())
                .map(|m| {
                    m.snapshot
                        .channels
                        .iter()
                        .map(mictrace_core::wire::channel_entry_from_proto)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            self.channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    /// Each channel's assigned actor as `(name, role)`, resolved per mode
    /// like [`mic_check_channels`](Self::mic_check_channels): the live
    /// library in server mode, the snapshot's inlined profiles in client
    /// mode (the library itself never rides the wire).
    fn mic_check_actors(&self) -> HashMap<u16, (String, String)> {
        if self.client_mode_active() {
            self.client_session
                .as_ref()
                .and_then(|s| s.mirror())
                .map(|m| {
                    m.snapshot
                        .channels
                        .iter()
                        .filter_map(|c| {
                            c.actor
                                .as_ref()
                                .map(|a| (c.id, (a.name.clone(), a.role.clone())))
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            let library = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
            self.channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .filter_map(|ch| {
                    library
                        .profile_for(ch.actor_link)
                        .map(|a| (ch.id, (a.name.clone(), a.role.clone())))
                })
                .collect()
        }
    }

    /// The groups Mic Check mode's [Reset group ▾] menu lists, resolved per
    /// mode the same way [`mic_check_channels`](Self::mic_check_channels)
    /// resolves channels (groups are wire-synced since M5.9, so a client's
    /// mirror has them).
    fn mic_check_groups(&self) -> Vec<mictrace_core::groups::Group> {
        if self.client_mode_active() {
            self.client_session
                .as_ref()
                .and_then(|s| s.mirror())
                .map(|m| {
                    m.snapshot
                        .groups
                        .iter()
                        .map(mictrace_core::wire::group_from_proto)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            self.groups
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    /// **The** mode-aware chokepoint every mic-check mutation flows through
    /// (spec/04 §4.6, TODO M5.10) — the mic-check analog of
    /// [`apply_selection`](Self::apply_selection)'s TODO M4.13 rule: server
    /// mode dispatches locally through `dispatch_command` (spec/04 §4.6's
    /// "the server's own UI uses the identical command path"); client mode
    /// sends the same `Command` over the wire and mutates **nothing**
    /// locally — the tap only lands once the server's resulting
    /// `ChannelUpdated`/`MicCheckReset` broadcast comes back through the
    /// mirror (spec/04 §4.6's "local optimistic edits are dropped"
    /// philosophy). That server-side single apply order is what keeps two
    /// clients checking in parallel consistent (spec/05 §5.6, spec/07 §M5's
    /// acceptance).
    fn send_mic_check_command(&mut self, command: mictrace_proto::Command) {
        if self.client_mode_active() {
            if let Some(session) = &self.client_session {
                session.send_command(command);
            }
        } else {
            self.dispatch_command(CommandOrigin::Server, command);
        }
    }

    /// A mic-check card's primary tap (spec/05 §5.6's "space = check" /
    /// big-button click): computes the toggle target from the *currently
    /// visible* state via `mictrace_core::mic_check::toggle_checked` and
    /// sends `Command::SetMicCheck` carrying that target — a client-computed
    /// target, deliberately not a server-side toggle, so two simultaneous
    /// taps of the same card converge on "checked" instead of flipping it
    /// twice (`net::mic_check_commands`'s own doc comment). `by`/`at` in the
    /// sent state are placeholders — the server re-stamps both.
    fn mic_check_tap(&mut self, channel: mictrace_proto::ChannelId) {
        let channels = self.mic_check_channels();
        let Some(entry) = channels.iter().find(|c| c.id == channel) else {
            return;
        };
        let target = mictrace_core::mic_check::toggle_checked(&entry.mic_check, String::new(), 0);
        self.send_mic_check_command(mictrace_proto::Command::SetMicCheck {
            channel,
            state: mictrace_core::wire::mic_check_state_to_proto(&target),
        });
    }

    /// spec/05 §5.6's "`a` = attention" / a card's "!" corner button —
    /// always sets `Attention` outright (`mictrace_core::mic_check::
    /// attention`'s "flagging an issue is never a toggle" doc comment).
    fn mic_check_attention(&mut self, channel: mictrace_proto::ChannelId) {
        let target = mictrace_core::mic_check::attention();
        self.send_mic_check_command(mictrace_proto::Command::SetMicCheck {
            channel,
            state: mictrace_core::wire::mic_check_state_to_proto(&target),
        });
    }

    /// The focused channel Mic Check mode's keyboard actions act on
    /// (spec/05 §5.6's "arrows move focus, space = check") — resolved
    /// against [`mic_check_channels`](Self::mic_check_channels) with the
    /// shared `focused_index` wrapped into range, so a mode entered with a
    /// stale index (e.g. the mirror has fewer channels than the local
    /// project the grid was cycling) still lands on a real card.
    fn mic_check_focused_channel(&self) -> Option<mictrace_proto::ChannelId> {
        let channels = self.mic_check_channels();
        if channels.is_empty() {
            return None;
        }
        Some(channels[self.focused_index % channels.len()].id)
    }

    /// Applies one [`MicCheckAction`] the overlay produced this frame —
    /// every mutation routes through
    /// [`send_mic_check_command`](Self::send_mic_check_command)'s
    /// mode-aware chokepoint, same convention `apply_group_action` follows
    /// with `dispatch_command`.
    fn apply_mic_check_action(&mut self, action: MicCheckAction) {
        match action {
            MicCheckAction::Tap(channel) => self.mic_check_tap(channel),
            MicCheckAction::Attention(channel) => self.mic_check_attention(channel),
            MicCheckAction::ResetAll => {
                self.send_mic_check_command(mictrace_proto::Command::ResetMicCheck {
                    scope: mictrace_proto::MicCheckResetScope::All,
                });
            }
            MicCheckAction::ResetGroup(group) => {
                self.send_mic_check_command(mictrace_proto::Command::ResetMicCheck {
                    scope: mictrace_proto::MicCheckResetScope::Group(group),
                });
            }
            MicCheckAction::Done => {
                self.mic_check_mode = false;
            }
        }
    }

    /// Renders the alerts sidebar (spec/05 §5.1's "Sidebar: Groups / Alerts
    /// / Notebook", spec/05 §5.8) when open, and always returns this frame's
    /// alert events regardless of whether the panel is showing — the grid's
    /// card tinting (spec/05 §5.2) needs them whether or not the sidebar is
    /// open. Mostly `AlertEngine::open_events()` (non-`Cleared`) minus
    /// `Dismissed` (spec/05 §5.8 rev. 2026-08-03: dismiss = "acked and
    /// gone", `alerts_panel::listed_in_panel`'s own doc comment), plus any
    /// filtered-out FD event — `Cleared` (spec/08 §8.10: "the technician
    /// hasn't necessarily looked at it yet") or `Dismissed` alike — that
    /// still has an open capture; otherwise a frozen capture's row would
    /// vanish the instant its alert resolves, leaving it with no
    /// Export/Discard surface at all. The join is against
    /// `fd_captures.info()`, capped at `FdCaptureStore::FD_CAPTURE_MAX_EVENTS`
    /// (16), rather than `AlertEngine::all_events()` — cheap regardless of
    /// how many alerts a long show has raised. `card_tints`/`badge_count`
    /// both only count `Active` events anyway, so folding these extra
    /// `Cleared` rows in here doesn't change either of those. Called before
    /// the central grid panel so the docked panel claims its slice of `ui`
    /// first.
    fn render_alerts_panel(&mut self, ui: &mut egui::Ui) -> Vec<AlertEvent> {
        let events: Vec<AlertEvent> = self
            .audio
            .as_ref()
            .map(|session| {
                let mut events: Vec<AlertEvent> = session
                    .alert_engine
                    .open_events()
                    .filter(|e| alerts_panel::listed_in_panel(e))
                    .cloned()
                    .collect();
                for (id, ..) in session.fd_captures.info() {
                    if !events.iter().any(|e| e.id == id) {
                        if let Some(event) = session.alert_engine.event(id) {
                            events.push(event.clone());
                        }
                    }
                }
                events
            })
            .unwrap_or_default();
        if !self.show_alerts_panel {
            return events;
        }

        let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let rows = self.audio.as_ref().map_or_else(Vec::new, |session| {
            let fd_captures: HashMap<u64, alerts_panel::FdCaptureVm> = session
                .fd_captures
                .info()
                .map(|(id, duration_secs, truncated)| {
                    (
                        id,
                        alerts_panel::FdCaptureVm {
                            duration_secs,
                            truncated,
                        },
                    )
                })
                .collect();
            alerts_panel::build_alert_rows(
                events.iter(),
                &channels_guard,
                session.transport_view.snapshot().live_edge,
                session.capture.sample_rate(),
                &fd_captures,
                true, // spec/08 §8.6, TODO M5.14: server-mode-only [Contribute…]
            )
        });
        // spec/08 §8.6, spec/05 §5.3, TODO M5.14: the alerts panel's
        // "Marks" section — server-mode-only, same as `rows` above (marks
        // contribution needs the local `ReplayStore`/`marked_events`).
        let mark_rows = self.audio.as_ref().map_or_else(Vec::new, |session| {
            alerts_panel::build_mark_rows(
                &session.marked_events,
                &channels_guard,
                session.transport_view.snapshot().live_edge,
                session.capture.sample_rate(),
            )
        });
        drop(channels_guard);

        // TODO M5.13, spec/08 §8.5: server-mode-only local state (see
        // `apply_alert_action`'s `ApplySuggestion`/`DismissSuggestion` doc
        // comment) — `group_for_channel` resolves each suggestion's
        // channel's group the same way `evaluate_alerts` already does for
        // live evaluation, against the same `self.groups`.
        let groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
        let suggestions = self.audio.as_ref().map_or_else(Vec::new, |session| {
            session.alert_engine.threshold_suggestions(
                mictrace_core::alerts::SuggestionRule::default(),
                |channel| groups::group_for_channel(&groups_guard, channel),
            )
        });
        drop(groups_guard);

        let mut actions = Vec::new();
        egui::Panel::right("alerts-panel")
            .resizable(true)
            .default_size(340.0)
            .show(ui, |ui| {
                actions = alerts_panel::show(
                    ui,
                    &rows,
                    &mark_rows,
                    &suggestions,
                    &mut self.alert_ack_all_confirm,
                );
            });
        for action in actions {
            self.apply_alert_action(action);
        }
        events
    }

    /// Client mode's alerts panel (TODO M4.8, spec/05 §5.2's design
    /// decision: "Alerts panel from the mirror's alerts") — the
    /// network-fed analog of [`render_alerts_panel`]. Rows are built from
    /// the `ClientSession`'s mirror snapshot
    /// (`alerts_panel::build_network_alert_rows`, reusing
    /// [`render_alerts_panel`]'s exact same [`alerts_panel::show`] painting
    /// function — only the row source differs), and every click goes
    /// through [`apply_network_alert_action`](Self::apply_network_alert_action)
    /// instead of `dispatch_command`: Ack/Dismiss send `Command::AckAlert`
    /// over the wire and wait for the resulting `AlertUpdated` delta to
    /// come back through the mirror (spec/04 §4.6's "local optimistic
    /// edits are dropped" philosophy — no local mutation happens here at
    /// all, unlike server mode's `dispatch_command` chokepoint). Returns
    /// the mirror's current alert list (even when the panel itself is
    /// closed) so the caller can still derive the sidebar badge count and
    /// card tints from it, mirroring `render_alerts_panel`'s own return
    /// contract.
    fn render_network_alerts_panel(
        &mut self,
        ui: &mut egui::Ui,
    ) -> Vec<mictrace_proto::AlertEvent> {
        let alerts: Vec<mictrace_proto::AlertEvent> = self
            .client_session
            .as_ref()
            .and_then(|s| s.mirror())
            .map(|m| m.snapshot.alerts)
            .unwrap_or_default();
        if !self.show_alerts_panel {
            return alerts;
        }

        let channels: Vec<mictrace_proto::ChannelSnapshot> = self
            .client_session
            .as_ref()
            .and_then(|s| s.mirror())
            .map(|m| m.snapshot.channels)
            .unwrap_or_default();
        // Client mode has no local sample clock — age is computed against
        // the estimated *server* "now" (`ClockSync::server_clock_now_live`
        // — the outside-the-crate-friendly form, since this UI thread has
        // no access to the connection's own private reference instant;
        // see that method's doc comment) rather than a live tick-thread
        // edge; `0`/a 48 kHz fallback before the first `Pong` ever lands
        // (age then just reads as "just now" until a real estimate
        // exists, never a panic or a nonsensical negative).
        let (now, sample_rate) = self
            .client_session
            .as_ref()
            .map(|session| {
                let sample_rate = match session.state() {
                    mictrace_server::net::client_session::ClientSessionState::Connected {
                        sample_rate,
                        ..
                    } => sample_rate,
                    _ => 48_000,
                };
                let now = session
                    .clock_sync()
                    .server_clock_now_live(sample_rate)
                    .unwrap_or(0);
                (now, sample_rate)
            })
            .unwrap_or((0, 48_000));
        // TODO M4.9's affordance-gating heuristic (`DenialState::
        // mark_allowed`'s own doc comment): optimistic (`true`) until this
        // connection's first mark denial, or if there's no session at all
        // to have denial state.
        let mark_allowed = self
            .client_session
            .as_ref()
            .map(|s| s.denial_state().mark_allowed())
            .unwrap_or(true);
        let rows = alerts_panel::build_network_alert_rows(
            &alerts,
            &channels,
            now,
            sample_rate,
            mark_allowed,
        );

        let mut actions = Vec::new();
        egui::Panel::right("alerts-panel")
            .resizable(true)
            .default_size(340.0)
            .show(ui, |ui| {
                // TODO M5.13: no suggestions in client mode -- see
                // `apply_network_alert_action`'s `ApplySuggestion`/
                // `DismissSuggestion` doc comment. Likewise no "Marks"
                // section (TODO M5.14): contribution needs the local
                // `ReplayStore`, a server-mode-only concept (see
                // `build_mark_rows`'s own doc comment).
                actions = alerts_panel::show(ui, &rows, &[], &[], &mut self.alert_ack_all_confirm);
            });
        for action in actions {
            self.apply_network_alert_action(action);
        }
        alerts
    }

    /// Client mode's alert-panel click handler (TODO M4.8) —
    /// [`apply_alert_action`](Self::apply_alert_action)'s network-fed
    /// analog: Ack/Dismiss/"Ack all" send `Command::AckAlert` through the
    /// live `ClientSession` (queued if between connections — `ClientSession
    /// ::send_command`'s own doc comment) instead of `dispatch_command`.
    /// "▶ replay"/export/discard-capture are server-mode-only concepts
    /// (no local replay ring or FD capture buffer exists client-side,
    /// spec/03's replay-audio streaming isn't implemented yet) — a replay
    /// jump degrades to just soloing the channel locally (the one part of
    /// it that's still meaningful without a replay ring), and the two
    /// capture actions are unreachable in practice (`build_network_alert_
    /// rows` never sets `fd_capture`, so `alerts_panel::show` never emits
    /// those buttons) but handled as harmless no-ops for completeness.
    fn apply_network_alert_action(&mut self, action: alerts_panel::AlertAction) {
        let Some(session) = &self.client_session else {
            return;
        };
        match action {
            alerts_panel::AlertAction::Ack(id) => {
                session.send_command(mictrace_proto::Command::AckAlert {
                    alert: id,
                    verdict: mictrace_proto::AckVerdict::Ack,
                });
            }
            alerts_panel::AlertAction::Dismiss(id) => {
                session.send_command(mictrace_proto::Command::AckAlert {
                    alert: id,
                    verdict: mictrace_proto::AckVerdict::Dismiss,
                });
            }
            alerts_panel::AlertAction::AckAll(ids) => {
                for id in ids {
                    session.send_command(mictrace_proto::Command::AckAlert {
                        alert: id,
                        verdict: mictrace_proto::AckVerdict::Ack,
                    });
                }
            }
            alerts_panel::AlertAction::ReplayJump { channel, .. } => {
                // Routes through the mode-aware chokepoint (TODO M4.13)
                // like every other selection mutation in this file, even
                // though this handler only ever runs in client mode (the
                // `let Some(session) = ...` guard above) — see
                // `apply_selection`'s doc comment.
                self.apply_selection(ListenSelection::solo(channel));
            }
            alerts_panel::AlertAction::Close => {
                self.show_alerts_panel = false;
            }
            alerts_panel::AlertAction::ExportFdCapture(_)
            | alerts_panel::AlertAction::FreeCapture(_) => {}
            // TODO M5.13: client mode is never fed any suggestions (the
            // network alert panel below always passes an empty slice --
            // dismissal counts and `AlertConfig::channel_overrides` are
            // server-machine-local state, spec/08 §8.5's own "local"), so
            // `alerts_panel::show` never emits these two actions here in
            // practice -- handled as harmless no-ops for completeness, same
            // precedent as `ExportFdCapture`/`FreeCapture` just above.
            alerts_panel::AlertAction::ApplySuggestion(_)
            | alerts_panel::AlertAction::DismissSuggestion { .. } => {}
            // TODO M5.14, spec/08 §8.6: [Contribute…] is server-mode-only
            // (Stream A needs the local `ReplayStore`; keeping the whole
            // dialog server-only is the simplest reading of the same
            // precedent `ExportFdCapture`/`FreeCapture` set above) --
            // `alerts_panel::show` never emits these here in practice since
            // `build_network_alert_rows`/the empty `mark_rows` slice never
            // set `contribute_allowed`/populate marks, same structural-
            // gating precedent as those two.
            alerts_panel::AlertAction::Contribute(_)
            | alerts_panel::AlertAction::ContributeMark(_) => {}
        }
    }

    /// Applies one panel click (spec/05 §5.8: ack/dismiss, "Ack all", "▶
    /// replay"). Ack/Dismiss/"Ack all" now go through `dispatch_command`
    /// (spec/04 §4.6: "the server's own UI uses the identical command
    /// path", TODO M4.5) as `Command::AckAlert` — the exact same path a
    /// connected client's own AckAlert reaches. Illegal transitions (e.g. a
    /// double-click racing an already-Acked row) are silently no-ops there
    /// too — the panel already only shows those buttons on `Active` rows,
    /// so a failure here means a stale click from a row that changed status
    /// between frames, not something worth surfacing.
    fn apply_alert_action(&mut self, action: alerts_panel::AlertAction) {
        match action {
            alerts_panel::AlertAction::Ack(id) => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::AckAlert {
                        alert: id,
                        verdict: mictrace_proto::AckVerdict::Ack,
                    },
                );
            }
            alerts_panel::AlertAction::Dismiss(id) => {
                self.dispatch_command(
                    CommandOrigin::Server,
                    mictrace_proto::Command::AckAlert {
                        alert: id,
                        verdict: mictrace_proto::AckVerdict::Dismiss,
                    },
                );
            }
            alerts_panel::AlertAction::AckAll(ids) => {
                for id in ids {
                    self.dispatch_command(
                        CommandOrigin::Server,
                        mictrace_proto::Command::AckAlert {
                            alert: id,
                            verdict: mictrace_proto::AckVerdict::Ack,
                        },
                    );
                }
            }
            // Alert→replay jump (M3.12): solo the alert's channel and seek
            // to its auto-linked replay range's start, same
            // solo-then-seek pairing a waveform-window scrub click uses
            // (`UiCommand::SoloChannel`'s doc comment).
            alerts_panel::AlertAction::ReplayJump { channel, at } => {
                self.handle_command(UiCommand::SoloChannel(channel));
                self.handle_command(UiCommand::TransportSeek(at));
            }
            alerts_panel::AlertAction::Close => {
                self.show_alerts_panel = false;
            }
            alerts_panel::AlertAction::ExportFdCapture(id) => {
                self.export_fd_capture(id);
            }
            alerts_panel::AlertAction::FreeCapture(id) => {
                if let Some(session) = &mut self.audio {
                    session.fd_captures.remove(id);
                }
            }
            // TODO M5.13, spec/08 §8.5: applied/dismissed directly against
            // the live `AlertEngine` — unlike Ack/Dismiss above, this never
            // goes through `dispatch_command`/the wire (see
            // `ThresholdSuggestion`'s own "local" doc note: counts and
            // suggestions are server-machine-local, session-scoped state,
            // exactly like `session.alert_engine`'s own lifecycle). Both are
            // silent no-ops with no session running -- same "nothing to
            // apply this against" treatment `FreeCapture` above gets.
            alerts_panel::AlertAction::ApplySuggestion(suggestion) => {
                if let Some(session) = &mut self.audio {
                    session.alert_engine.apply_threshold_suggestion(&suggestion);
                }
            }
            alerts_panel::AlertAction::DismissSuggestion { channel, kind } => {
                if let Some(session) = &mut self.audio {
                    session.alert_engine.acknowledge_suggestion(channel, kind);
                }
            }
            alerts_panel::AlertAction::Contribute(id) => {
                self.open_contribute_for_alert(id);
            }
            alerts_panel::AlertAction::ContributeMark(id) => {
                self.open_contribute_for_mark(id);
            }
        }
    }

    /// The alerts panel's per-FD-row "Export WAV" button (spec/08 §"FD event
    /// capture buffer"): pops a native Save-As dialog (blocking, same
    /// click-handler-thread convention `export_channel_to`'s own callers
    /// use for the scrub window's Export button) and writes the exact bytes
    /// [`mictrace_engine::fd_capture::FdCapture::export_wav`] produces on a
    /// background thread, same as every other export path in this file.
    /// Silently does nothing if the capture was already freed (e.g. a
    /// double-click racing a Dismiss) — there is nothing left to export.
    fn export_fd_capture(&mut self, id: u64) {
        let Some(session) = &self.audio else {
            return;
        };
        let Some(capture) = session.fd_captures.get(id).cloned() else {
            self.set_export_status("No FD capture available for that alert");
            return;
        };
        let channel = session
            .alert_engine
            .event(id)
            .map(|e| u32::from(e.channel))
            .unwrap_or(0);
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export FD capture audio")
            .set_directory(export_output_dir())
            .set_file_name(format!("mictrace-fd-ch{:03}-alert{id}.wav", channel + 1))
            .add_filter("WAV audio", &["wav"])
            .save_file()
        else {
            return;
        };
        self.set_export_status("Exporting FD capture…");
        let status = self.export_status.clone();
        std::thread::spawn(move || {
            let message = match capture.export_wav(&path) {
                Ok(()) => format!("Exported to {}", path.display()),
                Err(err) => format!("Export failed: {err}"),
            };
            *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        });
    }

    /// PII-strips a channel's live session state down to just its mic model
    /// (spec/08 §8.6: "channel names, actor names/photos, and notebook text
    /// are stripped automatically") — the one place `[Contribute…]`'s
    /// prefill gathering is allowed to read a channel's name/actor before
    /// handing the result to `mictrace_core::mtfixture::sanitize_mic`.
    fn contribute_mic_for_channel(&self, channel: ChannelId) -> String {
        let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        let entry = channels_guard.iter().find(|c| c.id == channel).cloned();
        drop(channels_guard);
        let mic_model = entry.as_ref().and_then(|c| c.mic_link).and_then(|mic_id| {
            self.mic_inventory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(mic_id)
                .map(|asset| asset.kind.clone())
        });
        // Resolved through the library (TODO X.31) — the actor name still
        // has to reach the sanitizer, since scrubbing a performer's name out
        // of an exported fixture is exactly what `sanitize_mic` is for.
        let actor_name = self
            .actor_library
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile_for(entry.as_ref().and_then(|c| c.actor_link))
            .map(|a| a.name.clone());
        mictrace_core::mtfixture::sanitize_mic(&mictrace_core::mtfixture::ChannelContext {
            channel_name: entry.as_ref().map_or("", |c| c.name.as_str()),
            actor_name: actor_name.as_deref(),
            note_text: None,
            mic_model: mic_model.as_deref(),
        })
    }

    /// This channel's `telemetry.json` series for an exported clip (spec/08
    /// §8.6: "RF A/B, quality, battery, carrier **over the same window**").
    ///
    /// Reads `telemetry_history`'s per-channel ring — the same accumulation
    /// the Timeline's RF lane paints — rather than the single
    /// `telemetry_now` snapshot this used to emit at a hardcoded `t_s: 0.0`.
    /// That snapshot was enough to tag a bundle and useless for the
    /// wireless-artifact classes that need it most: an `rf-hits` fixture's
    /// whole point is the RF dip lining up with the audio artifact, which a
    /// one-point series cannot show.
    ///
    /// Empty for a channel with no bound telemetry source, and for a clip
    /// older than the ring's ~5 min of retention — never backfilled with a
    /// fake reading, same "unbound reads as silence" contract the RF lane
    /// itself follows.
    fn contribute_telemetry_for_channel(
        &self,
        channel: ChannelId,
        range: &Range<u64>,
        sample_rate: u32,
    ) -> Vec<mictrace_core::mtfixture::TelemetryEntry> {
        let Some(session) = &self.audio else {
            return Vec::new();
        };
        let history = match self.telemetry_history.get(&u32::from(channel)) {
            Some(history) => history.samples(),
            None => return Vec::new(),
        };
        telemetry_series_for_clip(
            history,
            Instant::now(),
            session.transport_view.snapshot().live_edge,
            range,
            sample_rate,
        )
    }

    /// Opens the `[Contribute…]` dialog for an alert row (spec/08 §8.6,
    /// spec/05 §5.8, TODO M5.14). An alert carries no embedded
    /// `FeatureSlice` of its own (unlike `MarkedEvent`, spec/04 §4.8) — its
    /// `features.json` is sampled fresh off the replay ring over the same
    /// `at-10s..at+5s` auto-linked range `export_fd_capture`/the "▶ replay"
    /// action already use, via the same `sample_feature_slice` helper the
    /// Timeline's own mark-creation flow uses. If that range has already
    /// aged out of the replay ring, there is nothing left to contribute for
    /// this alert (neither stream — nothing else preserves its feature
    /// series), so this reports why instead of opening an empty dialog.
    fn open_contribute_for_alert(&mut self, id: u64) {
        let Some(session) = &self.audio else {
            return;
        };
        let Some(event) = session.alert_engine.event(id).cloned() else {
            self.set_export_status("That alert is no longer open");
            return;
        };
        let channel = u32::from(event.channel);
        let range = event.replay_range.clone();
        let frozen = frozen_clip_of(session, channel);
        let features =
            match sample_feature_slice(&session.replay, frozen.as_deref(), channel, &range) {
                Ok(slice) => slice.samples,
                Err(err) => {
                    self.set_export_status(&format!(
                        "Nothing left to contribute for that alert: {err}"
                    ));
                    return;
                }
            };
        let sample_rate = session.capture.sample_rate();

        self.contribute_dialog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open(
                contribute_dialog::ContributeSubject::Alert(id),
                contribute_dialog::ContributePrefill {
                    channel,
                    channel_display: format!("Ch {}", channel + 1),
                    mic: self.contribute_mic_for_channel(event.channel),
                    fault_class: None,
                    source: mictrace_core::mtfixture::source_from_alert(event.kind, &event.status),
                    sample_rate,
                    features,
                    telemetry: self.contribute_telemetry_for_channel(
                        event.channel,
                        &range,
                        sample_rate,
                    ),
                    // Nothing bounds an alert's fault region on its own — FD
                    // fires on a rising edge, not a span — so the only
                    // annotation available is whatever marks the tech dropped
                    // inside the same stretch. None is the common case, and
                    // leaves `xtask fixture import`'s whole-clip fallback to
                    // fire exactly as before.
                    regions: regions_within_clip(
                        &session.marked_events,
                        event.channel,
                        &range,
                        sample_rate,
                    ),
                    range,
                },
            );
    }

    /// Opens the `[Contribute…]` dialog for a "Marks" section row.
    ///
    /// The exported clip is the mark's range **widened by
    /// [`CONTRIBUTE_LEAD_SECS`] of clean lead-in/lead-out** (spec/08 §8.9),
    /// with the mark itself carried through as the fault `region` inside it —
    /// so the corpus gets the tech's own annotation of where the fault
    /// actually happens instead of `xtask fixture import`'s "the whole clip
    /// is the fault" fallback. Any other mark overlapping the widened clip
    /// comes along as its own region (see [`regions_within_clip`]).
    ///
    /// Widening needs the replay ring, and a `MarkedEvent` outlives it
    /// (spec/04 §4.8: "replay rings are transient, marks are not"). So when
    /// the ring can still cover the padded range the features are resampled
    /// across it — keeping `features.json` and `audio.wav` describing the
    /// same span — and when it can't, this falls back to the mark's own
    /// embedded `FeatureSlice` over its exact range, unwidened. That
    /// fallback is what keeps an aged-out mark contributable as Stream B at
    /// all; it just contributes a clip with no clean context around it.
    fn open_contribute_for_mark(&mut self, id: mictrace_core::marked_events::MarkedEventId) {
        let Some(session) = &self.audio else {
            return;
        };
        let Some(mark) = session.marked_events.iter().find(|m| m.id == id).cloned() else {
            self.set_export_status("That mark no longer exists");
            return;
        };
        let channel = u32::from(mark.channel);
        let sample_rate = session.capture.sample_rate();

        // Try the widened clip first; fall back to the mark's own range and
        // embedded slice if the ring can't back it. A paused ring (spec/05
        // §5.3) bounds the widening instead — its range is fixed, so the
        // lead-in/lead-out can't be clamped away by the live ring aging
        // between the mark and this export.
        let frozen = frozen_clip_of(session, channel);
        let valid = match &frozen {
            Some(clip) => Some(clip.range()),
            None => session
                .replay
                .open_reader(channel)
                .ok()
                .map(|r| r.valid_range()),
        };
        let widened = valid
            .map(|valid| padded_clip_range(&valid, &mark.range, sample_rate))
            .filter(|padded| *padded != mark.range);
        let (range, features) = match widened.and_then(|padded| {
            Some((
                padded.clone(),
                sample_feature_slice(&session.replay, frozen.as_deref(), channel, &padded).ok()?,
            ))
        }) {
            Some((padded, slice)) => (padded, slice.samples),
            None => (mark.range.clone(), mark.features.samples.clone()),
        };
        let regions =
            regions_within_clip(&session.marked_events, mark.channel, &range, sample_rate);

        self.contribute_dialog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open(
                contribute_dialog::ContributeSubject::Mark(id),
                contribute_dialog::ContributePrefill {
                    channel,
                    channel_display: format!("Ch {}", channel + 1),
                    mic: self.contribute_mic_for_channel(mark.channel),
                    fault_class: mark.class.map(|c| c.slug().to_string()),
                    source: mictrace_core::mtfixture::source_from_mark(),
                    sample_rate,
                    features,
                    telemetry: self.contribute_telemetry_for_channel(
                        mark.channel,
                        &range,
                        sample_rate,
                    ),
                    regions,
                    range,
                },
            );
    }

    /// Makes the focused Timeline window's channel exclusively audible, and
    /// restores what was playing before once it loses focus (spec/05 §5.3).
    ///
    /// The Timeline is where a technician goes to listen to *one* channel
    /// closely — scrub it, hear the fault, snip it out for a fixture — and
    /// hearing three other soloed channels over the top defeats that. So
    /// focusing the window solos its channel, and returning to the main
    /// window (or any other) puts the previous selection back.
    ///
    /// `timeline_focus` is **sticky, not per-frame**, and this reads it
    /// without clearing it. A deferred viewport repaints on its own schedule,
    /// independently of the root's, so on most root frames the Timeline
    /// closure has not run at all. Treating "no report this frame" as
    /// "unfocused" made the root oscillate between soloing the Timeline's
    /// channel and restoring the previous selection every frame — visibly
    /// flickering the grid's solo state — and, worse, each oscillation
    /// re-parked the *hijacked* selection, so the operator's real "before"
    /// was destroyed after the first flip. The closure therefore reports both
    /// edges explicitly and this only ever reads.
    ///
    /// The root's own focus is the second, authoritative signal: if the main
    /// window is focused then the Timeline is not, which resolves "clicked
    /// back to the main window" on the frame it happens rather than waiting
    /// for the deferred viewport to repaint and notice it lost focus (it may
    /// not repaint promptly, or at all, once it's in the background).
    ///
    /// `timeline_prior_selection` is both the parked selection and the
    /// "currently hijacked" flag, so a Timeline that vanishes without ever
    /// reporting unfocus (window closed, app quit) still restores exactly
    /// once.
    ///
    /// Deliberately not routed through `handle_command`: this is a
    /// *consequence* of window focus, not an operator action, and pushing it
    /// through the command path would make it indistinguishable from a
    /// deliberate solo in anything replaying that path.
    fn apply_timeline_focus_exclusivity(&mut self, root_focused: bool) {
        let focused = *self
            .timeline_focus
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // A Timeline that's been closed can't be focused, whatever it last
        // reported — guards the case where the viewport's final focused frame
        // lands after the close request. Nor can one be focused while the
        // main window is.
        let focused = focused
            .filter(|_| !root_focused)
            .filter(|channel| self.open_waveform_window == Some(*channel));

        match (focused, self.timeline_prior_selection.clone()) {
            // Focus gained: park what's playing, solo this channel.
            (Some(channel), None) => {
                self.timeline_prior_selection = Some(self.selection.clone());
                self.apply_selection(ListenSelection::solo(channel));
            }
            // Still focused. Re-solo only if something else changed the
            // selection out from under us (an alert's "▶ replay", a card
            // click on the main window) — otherwise this would fight the
            // operator's own drag-select solo every frame.
            (Some(channel), Some(_)) => {
                let expected = ListenSelection::solo(channel);
                if self.selection != expected {
                    self.apply_selection(expected);
                }
            }
            // Focus lost: put back whatever was playing before.
            (None, Some(prior)) => {
                self.timeline_prior_selection = None;
                self.apply_selection(prior);
            }
            (None, None) => {}
        }
    }

    /// "Pause the ring" for `channel` (spec/05 §5.3, `UiCommand::FreezeRing`):
    /// copies its replay ring into an immutable snapshot and publishes it, so
    /// replay playback, the Timeline's lanes, drag-select and mark creation
    /// all read a range that can no longer age out while it's being
    /// annotated.
    ///
    /// The copy happens here, on the UI thread, not on the tick thread —
    /// ~28.8 MB at 48 kHz/300 s (`replay::ram_bytes_for`'s worked example),
    /// which is a visible hitch on a big ring but a one-off at the moment the
    /// operator asked for it. Only the tick thread's *pointer* to it is
    /// published.
    ///
    /// Freezing a second channel thaws the first (`SharedFrozenClip` holds
    /// one), so the memory cost is bounded at one snapshot regardless of how
    /// many Timeline windows are open.
    fn freeze_ring(&mut self, channel: u32) {
        let Some(session) = &self.audio else {
            return;
        };
        let Ok(reader) = session.replay.open_reader(channel) else {
            self.set_export_status("Nothing to pause: no replay ring for this channel");
            return;
        };
        let Some(clip) = reader.freeze() else {
            self.set_export_status("Nothing to pause: this channel's replay ring is empty");
            return;
        };
        let secs = clip.len() as f64 / f64::from(session.capture.sample_rate().max(1));
        let mib = clip.ram_bytes() as f64 / (1024.0 * 1024.0);
        // The lanes' own data has to be held still alongside the audio — see
        // `FrozenLanes`. Captured here, in the same operation, so the picture
        // and the audio always describe the same instant.
        let mut columns = Vec::new();
        session.waveforms.snapshot_channel(channel, &mut columns);
        let mut fd_points = Vec::new();
        session.timeline.snapshot_channel(channel, &mut fd_points);
        let rf_history = self
            .telemetry_history
            .get(&channel)
            .map(|h| h.samples().to_vec())
            .unwrap_or_default();
        self.frozen_lanes = Some(FrozenLanes {
            channel,
            columns,
            fd_points,
            rf_history,
            at: Instant::now(),
        });

        let Some(session) = &self.audio else {
            return;
        };
        session.frozen_clip.set(channel, Arc::new(clip));
        self.set_export_status(&format!(
            "Ring paused on Ch {}: {secs:.0}s held ({mib:.0} MB). Press ▶ or LIVE to resume.",
            channel + 1
        ));
    }

    /// Drops any frozen snapshot and returns to the live ring
    /// (`UiCommand::ThawRing`). Idempotent — every path that could end a
    /// freeze (▶, LIVE, closing the window, ending the session) calls this
    /// unconditionally rather than tracking whether it was the one that
    /// froze.
    fn thaw_ring(&mut self) {
        self.frozen_lanes = None;
        let Some(session) = &self.audio else {
            return;
        };
        if session.frozen_clip.get().is_some() {
            session.frozen_clip.clear();
            self.set_export_status("Ring resumed — back to live.");
        }
    }

    /// Hosts the `[Contribute…]` dialog's own deferred OS viewport (spec/05
    /// §5.1, spec/08 §8.6) and applies whatever it produced this frame —
    /// called once per frame from `ui()`, same shape every other deferred
    /// viewport in this file follows.
    ///
    /// Its own window rather than an inline modal: see `contribute_dialog::
    /// show`'s doc comment for why the Timeline entry point forced the move.
    fn render_contribute_dialog(&mut self, ctx: &egui::Context) {
        if !self
            .contribute_dialog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_open()
        {
            return;
        }

        let state = self.contribute_dialog.clone();
        let collected = self.pending_contribute_actions.clone();
        let window_sizes = self.window_sizes.clone();
        let initial_size = window_sizes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contribute;

        ctx.show_viewport_deferred(
            egui::ViewportId::from_hash_of("contribute-dialog"),
            egui::ViewportBuilder::default()
                .with_title("Contribute…")
                .with_inner_size(initial_size),
            move |ui, _class| {
                let ctx = ui.ctx().clone();
                if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                    window_sizes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .contribute = rect.size();
                }
                // The OS close button is a Cancel — a consent dialog must
                // never be dismissable into a state that still exports.
                if ctx.input(|i| i.viewport().close_requested()) {
                    collected
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(contribute_dialog::ContributeDialogAction::Cancel);
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
                egui::CentralPanel::default().show(ui, |ui| {
                    let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
                    let actions = contribute_dialog::show(ui, &mut state);
                    if !actions.is_empty() {
                        collected
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .extend(actions);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                });
            },
        );

        let actions: Vec<contribute_dialog::ContributeDialogAction> = std::mem::take(
            &mut *self
                .pending_contribute_actions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for action in actions {
            match action {
                contribute_dialog::ContributeDialogAction::PlayExactClip => {
                    let clip = self
                        .contribute_dialog
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .prefill
                        .as_ref()
                        .map(|prefill| (prefill.channel, prefill.range.start));
                    if let Some((channel, start)) = clip {
                        // Same solo-then-seek pairing the alerts panel's own
                        // "▶ replay" action uses — a seek away from Live
                        // starts playback immediately
                        // (`mictrace_engine::transport`'s documented
                        // behavior), which is what satisfies the
                        // listen-through gate here (see
                        // `contribute_dialog`'s own module doc comment).
                        self.handle_command(UiCommand::SoloChannel(channel));
                        self.handle_command(UiCommand::TransportSeek(start));
                    }
                    self.contribute_dialog
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .consent
                        .mark_listened();
                }
                contribute_dialog::ContributeDialogAction::Export => {
                    self.export_contribution();
                }
                contribute_dialog::ContributeDialogAction::Cancel => {
                    self.contribute_dialog
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .close();
                }
            }
        }
    }

    /// "Export…" in the `[Contribute…]` dialog: builds the `.mtfixture`
    /// bundle from the dialog's current prefill/consent state, pops a
    /// Save-As dialog, and writes it on a background thread — same shape
    /// `export_fd_capture` established. Re-checks `can_export()` (defense
    /// in depth: the button is already disabled otherwise) and pulls Stream
    /// A audio fresh off the replay ring only now, not at dialog-open time,
    /// so a ring that aged out between opening the dialog and clicking
    /// Export is caught here rather than silently exporting stale/short
    /// audio.
    fn export_contribution(&mut self) {
        // Everything this needs off the dialog, read once under a single
        // lock — the viewport's own closure can take that lock on any frame,
        // so a per-field re-lock could in principle straddle a state change
        // (a Cancel landing between the consent check and the read of what
        // to export). One consistent snapshot removes the question.
        let (prefill, stream, include_audio, license, contributor, fault_class) = {
            let dialog = self
                .contribute_dialog
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(prefill) = dialog.prefill.clone() else {
                return;
            };
            if !dialog.consent.can_export() {
                return;
            }
            (
                prefill,
                dialog.consent.stream(),
                dialog.consent.include_audio(),
                dialog.license.clone(),
                if dialog.contributor.trim().is_empty() {
                    None
                } else {
                    Some(dialog.contributor.trim().to_string())
                },
                // The dialog's picker, not the prefill's seed value — see
                // `ContributeDialogState::fault_class`'s doc comment (the
                // Selection path has no class to inherit, and a mark's can
                // be corrected here).
                dialog.fault_class.map(|class| class.slug().to_string()),
            )
        };

        let audio_i16 = if include_audio {
            let Some(session) = &self.audio else {
                self.set_export_status("Export failed: no session running");
                return;
            };
            let Ok(reader) = session.replay.open_reader(prefill.channel) else {
                self.set_export_status("Export failed: no replay ring for this channel");
                return;
            };
            let valid = reader.valid_range();
            let clamped = prefill.range.start.max(valid.start)..prefill.range.end.min(valid.end);
            if clamped.start >= clamped.end {
                self.set_export_status(
                    "Export failed: the exact clip has aged out of the replay window",
                );
                return;
            }
            let mut buf = vec![0i16; (clamped.end - clamped.start) as usize];
            let read = reader.read_at(clamped.start, &mut buf);
            buf.truncate(read);
            if buf.is_empty() {
                self.set_export_status("Export failed: nothing left to read for that range");
                return;
            }
            Some(buf)
        } else {
            None
        };

        let bundle =
            mictrace_core::mtfixture::Bundle::build(mictrace_core::mtfixture::BuildParams {
                stream,
                source: prefill.source,
                fault_class,
                mic: prefill.mic,
                sample_rate: prefill.sample_rate,
                license,
                contributor,
                app_ver: crate::version::VERSION.to_string(),
                features: prefill.features,
                telemetry: prefill.telemetry,
                regions: prefill.regions,
                audio_i16,
            });
        let bundle = match bundle {
            Ok(bundle) => bundle,
            Err(err) => {
                self.set_export_status(&format!("Export failed: {err}"));
                return;
            }
        };

        let default_name = format!(
            "mictrace-ch{:03}-{}.mtfixture",
            prefill.channel + 1,
            match stream {
                mictrace_core::mtfixture::Stream::A => "stream-a",
                mictrace_core::mtfixture::Stream::B => "stream-b",
            }
        );
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export fixture contribution")
            .set_directory(export_output_dir())
            .set_file_name(default_name)
            .add_filter("mictrace fixture", &["mtfixture"])
            .save_file()
        else {
            return;
        };
        self.contribute_dialog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .close();
        self.set_export_status("Exporting fixture…");
        let status = self.export_status.clone();
        std::thread::spawn(move || {
            let bytes = bundle.to_bytes();
            let message = match std::fs::write(&path, bytes) {
                Ok(()) => format!("Exported to {}", path.display()),
                Err(err) => format!("Export failed: {err}"),
            };
            *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        });
    }

    fn handle_command(&mut self, cmd: UiCommand) {
        // Transport commands go straight to the tick thread's queue (M2.3);
        // they need a running session but not any channels/focus state.
        match cmd {
            UiCommand::TransportLive
            | UiCommand::TransportJumpBack10s
            | UiCommand::TransportJumpForward10s
            | UiCommand::TransportTogglePlay
            | UiCommand::TransportSeek(_) => {
                self.apply_transport(cmd);
                return;
            }
            // "Pause the ring" (spec/05 §5.3) — see `UiCommand::FreezeRing`.
            UiCommand::FreezeRing(channel) => {
                self.freeze_ring(channel);
                return;
            }
            UiCommand::ThawRing => {
                self.thaw_ring();
                return;
            }
            // Deferred-viewport close requests (native red close button on
            // macOS, or the equivalent on other platforms): the viewport
            // closures that observe `close_requested` can't flip these
            // flags on `self` directly, so they queue these instead.
            UiCommand::ClosePatchEditor => {
                self.show_patch_editor = false;
                return;
            }
            UiCommand::CloseDiagnostics => {
                self.show_diagnostics = false;
                return;
            }
            UiCommand::CloseAbout => {
                self.show_about = false;
                return;
            }
            UiCommand::CloseSettings => {
                self.show_settings = false;
                return;
            }
            UiCommand::CloseActorLibrary => {
                self.show_actor_library = false;
                return;
            }
            UiCommand::CloseGroupsPanel => {
                self.show_groups_panel = false;
                return;
            }
            UiCommand::CloseNotebookPanel => {
                self.show_notebook_panel = false;
                return;
            }
            UiCommand::SaveActorLibrary => {
                self.save_actor_library();
                return;
            }
            UiCommand::RevertActorLibrary => {
                self.rebuild_actor_library_draft();
                return;
            }
            UiCommand::PickActorPhoto(index) => {
                self.pick_actor_photo(index);
                return;
            }
            UiCommand::CloseBigLtcWindow => {
                self.show_big_ltc = false;
                return;
            }
            UiCommand::CloseConnectWindow => {
                self.show_connect_window = false;
                return;
            }
            UiCommand::OpenMicHistory(asset) => {
                self.mic_history_open = Some(asset);
                return;
            }
            UiCommand::CloseMicHistory => {
                self.mic_history_open = None;
                return;
            }
            // Closing a scrub window leaves the shared transport wherever it
            // was mid-scrub (spec/05 §5.4: one replay cursor for every
            // listener) — without snapping back to LIVE here, audio would
            // keep playing from that stale replay point after the window
            // that was navigating it is gone.
            UiCommand::CloseWaveformWindow(channel) => {
                // Only clear if this close request is still for the
                // currently-open channel — a stale close queued by the old
                // window's OS chrome must not clobber a different channel's
                // window opened in the same frame it was superseded.
                if self.open_waveform_window == Some(channel) {
                    self.open_waveform_window = None;
                }
                // Closing the window that froze the ring releases the
                // snapshot (spec/05 §5.3) — otherwise ~28.8 MB stays pinned
                // with no UI left to thaw it. Unconditional and idempotent,
                // like the `TransportLive` beside it.
                self.handle_command(UiCommand::ThawRing);
                self.handle_command(UiCommand::TransportLive);
                return;
            }
            UiCommand::ResetDiagnosticsCounters => {
                self.reset_diagnostics_counters();
                return;
            }
            // Grid Solo mode's global arm toggle (spec/05 §5.2, M3.16):
            // independent of any channel/focus state, so it's handled here
            // alongside the other channel-count-independent commands rather
            // than falling through to the `channels.is_empty()` guard below.
            UiCommand::ToggleSoloMode => {
                self.set_solo_mode_armed(!self.solo_mode_armed);
                return;
            }
            // "⌥-click the toggle (or ⇧S) clears all solos" (spec/05 §5.2) —
            // clears the listen selection only, leaving armed state alone.
            // Routes through the mode-aware chokepoint (TODO M4.13): in
            // client mode this must reach the server as `Command::Listen`,
            // not just move the local accent ring.
            UiCommand::ClearAllSolos => {
                self.apply_selection(ListenSelection::None);
                return;
            }
            // Mic Check mode (spec/05 §5.6, TODO M5.10). The [Done] exit,
            // and the check/attention taps on the focused card — resolved
            // against `mic_check_channels()` (not the `self.channels` guard
            // below, which is server-mode-local and can be empty/differently
            // sized in client mode) and routed through the mode-aware
            // mic-check chokepoint.
            UiCommand::CloseMicCheckMode => {
                self.mic_check_mode = false;
                return;
            }
            UiCommand::MicCheckCheckFocused => {
                if let Some(channel) = self.mic_check_focused_channel() {
                    self.mic_check_tap(channel);
                }
                return;
            }
            UiCommand::MicCheckAttentionFocused => {
                if let Some(channel) = self.mic_check_focused_channel() {
                    self.mic_check_attention(channel);
                }
                return;
            }
            // spec/05 §5.6's "arrows move focus" must keep working over the
            // overlay's own channel list in client mode too — the generic
            // FocusNext/FocusPrev below cycles over the *local* project's
            // channels, which client mode may not have any of.
            UiCommand::FocusNext | UiCommand::FocusPrev if self.mic_check_mode => {
                let count = self.mic_check_channels().len();
                if count > 0 {
                    self.focused_index = match cmd {
                        UiCommand::FocusNext => (self.focused_index + 1) % count,
                        _ => (self.focused_index + count - 1) % count,
                    };
                }
                return;
            }
            _ => {}
        }
        let (count, focused_channel) = {
            let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            if channels_guard.is_empty() {
                return;
            }
            (channels_guard.len(), channels_guard[self.focused_index].id)
        };
        match cmd {
            UiCommand::FocusNext => self.focused_index = (self.focused_index + 1) % count,
            UiCommand::FocusPrev => self.focused_index = (self.focused_index + count - 1) % count,
            UiCommand::ToggleSoloFocused => {
                let channel = u32::from(focused_channel);
                let next = apply_card_click(&self.selection, channel, false);
                self.apply_selection(next);
            }
            UiCommand::ToggleMultiFocused => {
                let channel = u32::from(focused_channel);
                let next = apply_card_click(&self.selection, channel, true);
                self.apply_selection(next);
            }
            UiCommand::ClearSelection => self.apply_selection(ListenSelection::None),
            // A waveform window's scrub click (spec/05 §5.3): exclusive-
            // solos the channel that window belongs to. Unlike a card click
            // this never toggles off — every click in a channel's own scrub
            // window means "hear this channel", including a second click on
            // an already-soloed channel (a card click's toggle-to-None
            // would otherwise silence the very channel being scrubbed).
            UiCommand::SoloChannel(channel) => {
                self.apply_selection(ListenSelection::solo(channel));
            }
            // Already dispatched (and returned) above.
            UiCommand::TransportLive
            | UiCommand::TransportJumpBack10s
            | UiCommand::TransportJumpForward10s
            | UiCommand::TransportTogglePlay
            | UiCommand::TransportSeek(_)
            | UiCommand::ClosePatchEditor
            | UiCommand::CloseActorLibrary
            | UiCommand::CloseGroupsPanel
            | UiCommand::CloseNotebookPanel
            | UiCommand::SaveActorLibrary
            | UiCommand::RevertActorLibrary
            | UiCommand::PickActorPhoto(_)
            | UiCommand::CloseDiagnostics
            | UiCommand::CloseAbout
            | UiCommand::CloseSettings
            | UiCommand::CloseBigLtcWindow
            | UiCommand::CloseConnectWindow
            | UiCommand::CloseWaveformWindow(_)
            | UiCommand::ResetDiagnosticsCounters
            | UiCommand::ToggleSoloMode
            | UiCommand::ClearAllSolos
            | UiCommand::OpenMicHistory(_)
            | UiCommand::CloseMicHistory
            | UiCommand::MicCheckCheckFocused
            | UiCommand::MicCheckAttentionFocused
            | UiCommand::FreezeRing(_)
            | UiCommand::ThawRing
            | UiCommand::CloseMicCheckMode => {}
        }
    }

    /// Arms/disarms grid Solo mode (spec/05 §5.2, M3.16). Arming always
    /// starts a fresh "first click is exclusive" cycle
    /// (`solo_awaiting_first_click`), even if it was already armed a moment
    /// ago — re-arming (e.g. `S`, `S` twice) should behave the same as
    /// arming for the first time, not silently resume a stale cycle.
    /// Disarming never touches `selection` — the listen selection persists
    /// across mode changes (spec: "the mode changes what clicks do, never
    /// what you hear").
    ///
    /// Every arm/disarm transition also clears `pending_solo_click` (round-2
    /// review finding): once the mode changes, any outstanding double-click
    /// undo record can no longer be the pending half of a double-click still
    /// in flight on the card that wrote it — `resolve_double_click_revert`'s
    /// timestamp check would reject a genuinely stale record anyway, but
    /// dropping it here means there's nothing left to accidentally match at
    /// all.
    fn set_solo_mode_armed(&mut self, armed: bool) {
        self.solo_mode_armed = armed;
        self.solo_awaiting_first_click = armed;
        self.pending_solo_click = None;
    }

    fn set_export_status(&self, status: &str) {
        *self.export_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(status.to_string());
    }

    /// The scrub window's Export Save-As dialog result (spec/05 §5.3):
    /// exactly the one channel that window belongs to (`export_range`
    /// resolves the cursor→now-in-replay / whole-window-while-live rule),
    /// written to the exact path the user picked rather than an
    /// auto-generated name.
    fn export_channel_to(&mut self, channel: u32, path: PathBuf) {
        let Some(session) = &self.audio else {
            return;
        };
        let snapshot = session.transport_view.snapshot();
        let sample_rate = session.capture.sample_rate();
        let range = export_range(snapshot, sample_rate, self.replay_window_secs);
        if range.start >= range.end {
            self.set_export_status("Nothing to export yet");
            return;
        }
        let store = session.replay.clone();
        self.set_export_status("Exporting…");
        let status = self.export_status.clone();
        std::thread::spawn(move || {
            let message = run_export_to(&store, channel, &range, &path);
            *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        });
    }

    /// The Timeline window's drag-select "Export selection" Save-As dialog
    /// result (spec/05 §5.3: "drag-select = export range to WAV"): unlike
    /// `export_channel_to`, the range is exactly what the user dragged
    /// (`crate::viewmodel::drag_select_range`), not the cursor/whole-window
    /// rule `export_range` applies to the plain per-channel Export button.
    fn export_channel_range_to(&mut self, channel: u32, range: Range<u64>, path: PathBuf) {
        let Some(session) = &self.audio else {
            return;
        };
        if range.start >= range.end {
            self.set_export_status("Nothing to export — empty selection");
            return;
        }
        let store = session.replay.clone();
        self.set_export_status("Exporting selection…");
        let status = self.export_status.clone();
        std::thread::spawn(move || {
            let message = run_export_to(&store, channel, &range, &path);
            *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        });
    }

    /// Drains `pending_network_actions` (Settings→Network's Revoke/
    /// permission-edit/Cancel-pending clicks, `network_settings::show`'s
    /// doc comment) and applies each against `paired_clients` — and, for
    /// `Revoke`, also against the live session's registry if one is
    /// running, so a just-revoked client doesn't linger connected
    /// (`ClientRegistry::close_by_fingerprint`'s doc comment). Runs every
    /// frame regardless of whether Settings is even open, same
    /// unconditional-drain shape as `apply_pending_server_commands` — an
    /// action queued the instant before the operator closed the window must
    /// still land.
    fn apply_pending_network_actions(&mut self) {
        let actions: Vec<crate::network_settings::NetworkAction> = std::mem::take(
            &mut *self
                .pending_network_actions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        if actions.is_empty() {
            return;
        }
        for action in actions {
            match action {
                crate::network_settings::NetworkAction::Revoke(fingerprint_hex) => {
                    self.paired_clients.revoke(&fingerprint_hex);
                    if let Some(server) = self.network() {
                        server.registry().close_by_fingerprint(
                            &fingerprint_hex,
                            mictrace_server::net::connection::close_code::REVOKED,
                            b"revoked",
                        );
                    }
                }
                crate::network_settings::NetworkAction::SetPermissions {
                    fingerprint_hex,
                    mark,
                    edit,
                } => {
                    self.paired_clients
                        .set_permissions(&fingerprint_hex, mark, edit);
                }
                crate::network_settings::NetworkAction::CancelPending(id) => {
                    if let Some(server) = self.network() {
                        server.pending_pairings().cancel(id);
                    }
                }
                crate::network_settings::NetworkAction::Apply => {
                    self.apply_network_settings();
                }
            }
        }
    }

    /// Drains `pending_telemetry_actions` (Settings→Telemetry's add/edit/
    /// remove-source and set-binding clicks, `telemetry_settings::show`'s
    /// doc comment) and translates each 1:1 into the matching `Command`,
    /// dispatched through the identical command path (spec/04 §4.6) —
    /// unlike `apply_pending_network_actions` (which has no `Command` to
    /// route through and mutates `paired_clients` directly), every telemetry
    /// config mutation must go through `dispatch_command` so
    /// `net::telemetry_commands::apply_*`/the `TelemetryPollerHandle::
    /// set_sources` push happen exactly once, from exactly one place,
    /// whether the edit came from this operator's own Settings window or a
    /// remote client's identical `Command` (`dispatch_set_receiver_binding`'s
    /// own doc comment). Same unconditional-every-frame-regardless-of-queue-
    /// or-window-state shape as `apply_pending_network_actions`.
    /// Resizes the channel grid to a count Settings→Audio's **Apply** button
    /// asked for, without waiting for the next audio start.
    ///
    /// Deliberately does the same two steps `start_audio` does — resize, then
    /// backfill the patch — because a grown grid whose new channels have no
    /// patch entry reads as permanent silence, which looks like a bug rather
    /// than like "you have not patched those yet". Clamped to
    /// `MAX_CHANNEL_COUNT` here as well as in Settings, since this is the path
    /// that actually allocates.
    fn apply_pending_channel_resize(&mut self) {
        let Some(count) = self
            .pending_channel_resize
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        else {
            return;
        };
        self.apply_channel_resize(count);
    }

    /// The actual resize (the queue-drain half above, and the first-run
    /// setup wizard's Server I/O step — spec/05 §5.13, TODO X.48 — both
    /// call this; the wizard runs in ordinary `&mut self` context and has
    /// no reason to round-trip through `pending_channel_resize` the way a
    /// deferred viewport's closure must).
    fn apply_channel_resize(&mut self, count: u16) {
        let count = count.clamp(1, MAX_CHANNEL_COUNT);
        {
            let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            resize_channels_for_device(&mut channels, &mut self.focused_index, count);
        }
        self.patch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ensure_default_mapping(count);
        tracing::info!(channels = count, "resized channel grid from Settings→Audio");
    }

    /// How many physical inputs the Patch Editor offers per channel card:
    /// the open stream's real count while audio runs, otherwise the selected
    /// device's — never the card count, which `active_input_channels` caps.
    /// Falls back to the card count only when no device is enumerable.
    fn patch_device_input_count(&self) -> u16 {
        if let Some(a) = self.audio.as_ref() {
            return a.capture.input_rings().len() as u16;
        }
        let settings = self
            .audio_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        settings::selected_input_channels(&self.devices, &settings)
            .map(|n| n.clamp(1, MAX_CHANNEL_COUNT))
            .unwrap_or_else(|| {
                self.channels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .len() as u16
            })
    }

    fn apply_pending_telemetry_actions(&mut self) {
        let actions: Vec<TelemetryAction> = std::mem::take(
            &mut *self
                .pending_telemetry_actions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for action in actions {
            self.apply_telemetry_action(action);
        }
    }

    /// One `TelemetryAction` turned into its `Command` and dispatched — the
    /// queue-drain half above, and the first-run setup wizard's Server I/O
    /// step (spec/05 §5.13, TODO X.48), both call this directly: the
    /// wizard runs in ordinary `&mut self` context (not a deferred-viewport
    /// closure), so it applies each `telemetry_scan::show` result the
    /// instant it's returned rather than queueing through
    /// `pending_telemetry_actions` and waiting a frame.
    fn apply_telemetry_action(&mut self, action: TelemetryAction) {
        let command = match action {
            TelemetryAction::UpsertSource(entry) => {
                mictrace_proto::Command::UpsertTelemetrySource(entry)
            }
            TelemetryAction::RemoveSource(source_id) => {
                mictrace_proto::Command::RemoveTelemetrySource { source_id }
            }
            TelemetryAction::SetBinding { channel, binding } => {
                mictrace_proto::Command::SetReceiverBinding { channel, binding }
            }
        };
        self.dispatch_command(CommandOrigin::Server, command);
    }

    /// Drains the Connect window's queued Connect/SubmitPairingCode/
    /// Disconnect clicks (`connect_window::show`'s doc comment) and applies
    /// each — same unconditional-every-frame-regardless-of-window-open
    /// shape as `apply_pending_network_actions`.
    fn apply_pending_connect_actions(&mut self) {
        let actions: Vec<crate::connect_window::ConnectAction> = std::mem::take(
            &mut *self
                .pending_connect_actions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        if actions.is_empty() {
            return;
        }
        for action in actions {
            match action {
                crate::connect_window::ConnectAction::Connect {
                    addr,
                    name_hint,
                    advertised_fingerprint_hex,
                } => {
                    self.start_client_connect(addr, name_hint, advertised_fingerprint_hex);
                }
                crate::connect_window::ConnectAction::ConnectManualText(text) => {
                    self.start_client_connect_from_manual_text(&text);
                }
                crate::connect_window::ConnectAction::SubmitPairingCode(code) => {
                    if let Some(session) = &self.client_session {
                        session.submit_pairing_code(code);
                    }
                }
                crate::connect_window::ConnectAction::Disconnect => {
                    // Dropping the session is disconnecting (`ClientSession`'s
                    // own doc comment) — its `Drop` impl gracefully closes
                    // the connection and tears down its runtime.
                    self.client_session = None;
                    // Client mode ended: the local server comes back if it
                    // should be running (spec/03 §3.1).
                    self.start_network_server();
                    // Same stale-RF-history guard as `stop_audio`'s own doc
                    // comment — an operator-initiated disconnect is just as
                    // much an epoch boundary as a fresh reconnect (below in
                    // `start_client_connect`), so the old rig's RF readings
                    // must not linger into whatever connects next.
                    self.telemetry_history.clear();
                    // A Timeline window from the old session must not
                    // restore its parked selection into the new one
                    // (spec/05 §5.3).
                    self.timeline_prior_selection = None;
                }
            }
        }
    }

    /// Resolves manual `host:port` text (`connect_window::parse_manual_target`'s
    /// pure format validation) into a real `SocketAddr` via blocking DNS
    /// resolution, then hands off to `start_client_connect`. Blocking the
    /// UI thread briefly for a manual-entry DNS lookup is the same
    /// established tradeoff as `NetworkServer::shutdown`/`ClientSession`'s
    /// `Drop` impl blocking briefly elsewhere in this app — a technician
    /// clicking Connect expects a short pause, not a frozen window forever.
    fn start_client_connect_from_manual_text(&mut self, text: &str) {
        let set_error = |this: &mut Self, message: String| {
            *this.connect_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        };
        let (host, port) = match crate::connect_window::parse_manual_target(text) {
            Ok(parsed) => parsed,
            Err(err) => {
                set_error(self, err);
                return;
            }
        };
        use std::net::ToSocketAddrs;
        match (host.as_str(), port).to_socket_addrs() {
            Ok(mut addrs) => match addrs.next() {
                Some(addr) => self.start_client_connect(addr, None, None),
                None => set_error(self, format!("could not resolve \"{host}\" to an address")),
            },
            Err(err) => set_error(self, format!("could not resolve \"{host}\": {err}")),
        }
    }

    /// Applies `--connect=<host[:port]>` (TODO M4.8, `cli::CliOptions::
    /// connect`'s own doc comment) once, on the very first `update()`
    /// frame — CLI sugar for the exact same DNS-resolve-then-connect path
    /// `start_client_connect_from_manual_text` already drives from the
    /// Connect window's manual-entry field, just fed from `argv` instead
    /// of a text box. A resolution failure surfaces in `connect_error`
    /// (the Connect window shows it) the same way a bad manual entry would
    /// — the operator can see why it didn't connect without a terminal.
    fn apply_cli_connect(&mut self) {
        let Some((host, port)) = self.pending_cli_connect.take() else {
            return;
        };
        // Opens the Connect window so an unpaired server's pairing-code
        // prompt (or any connect error) is immediately visible — an
        // operator who launched with `--connect` already wants to be
        // looking at this, unlike a plain in-app Connect click where the
        // window is already open by the time anything happens.
        self.show_connect_window = true;
        self.start_client_connect_from_manual_text(&format!("{host}:{port}"));
    }

    /// Builds a fresh `ClientSession` for `addr`, replacing (and thereby
    /// dropping/disconnecting) whatever session was already there — spec/03
    /// §3.1's "one active ClientSession at a time." `advertised_fingerprint_hex`
    /// is `None` for a manual connection (always trust-on-first-use, TODO
    /// M4.4's doc-noted "manual connections have no advertised cert")
    /// or `Some` from an mDNS row's `cert` TXT value
    /// (`client_session::resolve_verifier` decides pinned-vs-first-use).
    fn start_client_connect(
        &mut self,
        addr: SocketAddr,
        name_hint: Option<String>,
        advertised_fingerprint_hex: Option<String>,
    ) {
        *self.connect_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
        // TODO M4.8's "one mode at a time" design decision — the mirror of
        // `start_audio`'s own guard just above it in this file.
        if self.audio.is_some() {
            *self.connect_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(
                "Cannot connect as a client while a local server session is running — stop \
                 audio first."
                    .to_string(),
            );
            return;
        }
        // Freshly loaded per attempt rather than cached on `self`: this
        // codebase's `ClientIdentity`/`TlsIdentity` deliberately don't
        // implement `Clone` (the private-key type they wrap doesn't, to
        // discourage careless copies of key material — `tls_identity.rs`'s
        // doc comment), and each new `ClientSession` needs to own its own
        // identity. Re-reading the persisted keypair is a cheap file read +
        // self-sign, not a meaningful cost per connect click.
        let identity = match mictrace_server::net::client::ClientIdentity::load_or_generate() {
            Ok(identity) => identity,
            Err(err) => {
                tracing::warn!(error = %err, "client TLS identity unavailable; cannot connect");
                *self.connect_error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(format!("client identity unavailable: {err}"));
                return;
            }
        };
        let verifier = Arc::new(mictrace_server::net::client_session::resolve_verifier(
            advertised_fingerprint_hex.as_deref(),
            &self.client_tofu_store,
        ));
        let display_name = mictrace_server::net::mdns::local_display_name();
        match mictrace_server::net::client_session::ClientSession::connect(
            addr,
            identity,
            verifier,
            Some(self.client_tofu_store.clone()),
            display_name,
            name_hint,
            mictrace_proto::PROTO_VER,
        ) {
            // Assigning over `self.client_session` drops whatever
            // `ClientSession` was already there (this method's doc
            // comment). `client_deny_toast` is reset alongside it — a fresh
            // `ClientSession` starts its own `DenialState` at `denial_count:
            // 0` too, and without this a coincidental count match against
            // whatever the previous connection last showed could suppress
            // this new connection's very first denial toast (`DenyToast`'s
            // own doc comment covers the harmless reconnect case this
            // guards against for an entirely new connection instead).
            Ok(session) => {
                self.client_session = Some(session);
                // Client mode never runs a local server (spec/03 §3.1
                // "Server lifetime"): shut it down now — bounded blocking,
                // the same tradeoff as the Disconnect arm's session drop.
                // No audio session is running here (guarded above).
                self.stop_network_for_client_mode();
                self.client_deny_toast = DenyToast::default();
                // A stale replay-transport mirror from a previous connection
                // attempt (a different server, or the same one after a
                // manual Disconnect/reconnect) must never linger — spec/03
                // §3.2's client-side mirror starts fresh at `Live` every
                // connection, same epoch-reset rationale `ClientSession`
                // itself applies to its own `ClockSync`/`NetworkWaveforms`/
                // etc. on every `Welcome` (TODO M4.14).
                self.client_transport = mictrace_engine::transport::Transport::new();
                self.client_transport_last_tick = None;
                // Same epoch-reset rationale for the in-app RF/quality
                // history ring — `ClientSession::network_telemetry` resets
                // on every `Welcome` (TODO M4.8's epoch handling), but this
                // ring lives here on `MictraceApp`, one level up, so it
                // needs its own clear: a fresh connect attempt may be a
                // completely different show/rig, and old RF history must
                // never render as this one's.
                self.telemetry_history.clear();
                // A Timeline window from the old session must not restore
                // its parked selection into the new one (spec/05 §5.3).
                self.timeline_prior_selection = None;
            }
            Err(err) => {
                *self.connect_error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(err.to_string());
            }
        }
    }

    /// Moded grid-card click handling (spec/05 §5.2's global-Solo-toggle
    /// semantics), shared verbatim between [`show_card`](Self::show_card)
    /// (server mode) and [`show_network_card`](Self::show_network_card)
    /// (client mode) as of TODO M4.13's "client-mode interaction parity":
    /// armed/disarmed, first-click-exclusive-then-additive, and the
    /// double-click-revert machinery all behave identically in both modes —
    /// only *where* the resulting selection lands differs, and that's
    /// [`apply_selection`](Self::apply_selection)'s job, not this one's.
    ///
    /// `channel` is the card that was interacted with; `is_double_click`/
    /// `is_click` are that card's response's own `double_clicked()`/
    /// `clicked()` for this frame (already gated by whichever caller-
    /// specific precondition applies — `show_card`'s `audio_running`,
    /// `show_network_card` has none); `now`/`max_double_click_delay` are
    /// `ui.input(|i| i.time)`/`ui.ctx().options(|o|
    /// o.input_options.max_double_click_delay)`. Taking these as plain
    /// values rather than `&egui::Ui`/`&egui::Response` (TODO M4.13) keeps
    /// this method's actual decision logic — the part worth regression-
    /// testing — free of any live `egui::Context`, so tests can drive it
    /// directly instead of fabricating UI input events.
    ///
    /// Disarmed-single-click and every double-click set
    /// `open_waveform_window`, which is inert in client mode until M4.14
    /// lands the client-mode Timeline Window (same PR per TODO.md's M4.13
    /// entry) — the state is still correct to set now.
    fn handle_moded_card_click(
        &mut self,
        channel: u32,
        is_double_click: bool,
        is_click: bool,
        now: f64,
        max_double_click_delay: f64,
    ) {
        if is_double_click {
            // Double-click always opens the Timeline Window, even while
            // Solo mode is armed (spec/05 §5.2: "an escape hatch so the
            // operator never has to disarm just to inspect a channel
            // mid-listen"). Never toggles it closed — closing is the
            // window's own job (OS chrome / `CloseWaveformWindow`), same
            // as the old Scrub button never closed on a second open
            // elsewhere while multiple windows were open.
            //
            // egui 0.35 has no click delay, so the double-click's first
            // raw click already ran through the `clicked()` branch below
            // on its own frame, one frame before `double_clicked()` fires
            // here — armed, that means this card's plain-click toggle
            // already mutated (or exclusively replaced) the listen
            // selection before the operator's actual intent ("just let
            // me look") is known. Undo that leftover mutation here: if
            // it was this same card's own *and still-fresh* click that
            // did it — see `pending_solo_click`'s doc comment for why
            // both the channel match and the timestamp check are
            // required — restore the selection and
            // `solo_awaiting_first_click` to what they were immediately
            // beforehand.
            let pending = self.pending_solo_click.take().map(|p| {
                (
                    p.channel,
                    p.prior_selection,
                    p.prior_awaiting_first_click,
                    p.clicked_at,
                )
            });
            if let Some((prior_selection, prior_awaiting_first_click)) =
                resolve_double_click_revert(pending, channel, now, max_double_click_delay)
            {
                self.apply_selection(prior_selection);
                self.solo_awaiting_first_click = prior_awaiting_first_click;
            }
            self.open_waveform_window = Some(channel);
        } else if is_click {
            if self.solo_mode_armed {
                // First click after arming replaces the selection
                // (exclusive); every click after that is an additive
                // toggle (spec/05 §5.2) — see `apply_solo_mode_click`.
                let first_click = self.solo_awaiting_first_click;
                let prior_selection = self.selection.clone();
                self.solo_awaiting_first_click = false;
                let next = apply_solo_mode_click(&self.selection, channel, first_click);
                self.apply_selection(next);
                // Remember what this click overwrote in case it turns
                // out to be the first half of a double-click — see
                // `pending_solo_click`'s doc comment.
                self.pending_solo_click = Some(PendingSoloClick {
                    channel,
                    prior_selection,
                    prior_awaiting_first_click: first_click,
                    clicked_at: now,
                });
            } else {
                self.open_waveform_window = Some(channel);
                // Disarmed clicks never write `pending_solo_click`, but
                // one could still be sitting there from before the mode
                // was disarmed if this frame raced the disarm somehow;
                // any card click that isn't itself the armed toggle
                // branch above should never leave a stale record behind
                // for a later double-click to (mis)match against — see
                // `pending_solo_click`'s doc comment.
                self.pending_solo_click = None;
            }
        }
    }

    /// Resolves + paints the card photo overlay (spec/05 §5.2, TODO
    /// M5.12) into `rect` — shared by [`Self::show_card`]/
    /// [`Self::show_network_card`], both of which call this at the very
    /// top of their `allocate_ui` closure, before the card's
    /// `egui::Frame` is built (`card_photo`'s own "Paint order" doc
    /// comment covers why that single ordering rule is what puts the
    /// existing alert tint — and, in full-bleed, the scrim — above the
    /// photo for free). `card.photo_relative` (server mode only — see
    /// `ChannelCardVm::photo_relative`'s doc comment for why it's always
    /// `None` in client mode) is resolved to an absolute path against the
    /// current show's directory here, the same `current_show_path.
    /// parent()` this app already uses the other direction in
    /// `save_actor_edit` (spec/04 §4.6: photos live beside the project
    /// file).
    fn paint_card_photo(&mut self, ui: &egui::Ui, rect: egui::Rect, card: &ChannelCardVm) {
        let texture = self.card_photo_texture(ui.ctx(), card);
        let settings = *self
            .appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        card_photo::paint(
            ui.painter(),
            rect,
            &settings,
            card.actor_name.as_deref(),
            &card.name,
            texture.as_ref(),
        );
    }

    /// The headshot texture for `card`, if one is available right now.
    ///
    /// Server mode reads the file named by `photo_relative` from the show's
    /// directory. Client mode looks `photo_id` up in the session's
    /// `ActorPhotos`; the first frame an id is seen and not yet downloaded
    /// it queues one `Command::RequestActorPhoto` (`mark_requested` makes
    /// that once per id per connection) and returns `None`, so the card
    /// shows its initials until the bytes land — the grid repaints every
    /// frame while connected, so no explicit wake-up is needed.
    fn card_photo_texture(
        &mut self,
        ctx: &egui::Context,
        card: &ChannelCardVm,
    ) -> Option<egui::TextureHandle> {
        if let Some(relative) = card.photo_relative.as_deref() {
            let path = self.project_dir()?.join(relative);
            return self.photo_textures.get_or_load(ctx, &path);
        }
        let photo_id = card.photo_id?;
        let photos = self.client_session.as_ref()?.actor_photos();
        match photos.get(photo_id) {
            Some(bytes) => self
                .client_photo_textures
                .get_or_load(ctx, photo_id, &bytes),
            None => {
                if photos.mark_requested(photo_id) {
                    self.pending_client_commands
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(mictrace_proto::Command::RequestActorPhoto { photo_id });
                }
                None
            }
        }
    }

    fn show_card(&mut self, ui: &mut egui::Ui, card: &ChannelCardVm) {
        // Server mode gates interaction on a running session — there is no
        // engine to listen to or replay buffer to inspect before Start
        // audio, so a click has nowhere to go (client mode has no such gate;
        // its cards are live the moment they exist).
        let interactive = self.audio.is_some();
        let response = self.draw_channel_card(ui, card, CardFeed::Local, interactive);
        let over_pip = ui
            .data(|d| d.get_temp::<bool>(egui::Id::new(("pip-hovered", card.channel))))
            .unwrap_or(false);
        if !interactive && !over_pip {
            response.on_hover_text("Start audio to listen or inspect this channel");
        }
    }

    /// Client mode's channel card (TODO M4.8/M4.12/M4.13, spec/05 §5.2's
    /// "client-mode card parity") — the network-fed analog of
    /// [`show_card`](Self::show_card).
    ///
    /// The two used to be ~300 lines each, painting the same rows from
    /// different sources, kept in step by hand and by a doc comment on each
    /// asserting they matched. They didn't, twice: the client card shipped
    /// with a 5× time-zoomed waveform and, separately, with unmoded clicks.
    /// Both now call [`draw_channel_card`](Self::draw_channel_card), so the
    /// parity rule is a property of the code rather than a promise about it,
    /// and [`CardFeed`] is the entire remaining difference.
    fn show_network_card(&mut self, ui: &mut egui::Ui, card: &ChannelCardVm) {
        self.draw_channel_card(ui, card, CardFeed::Network, true);
    }

    /// The grid's current zoom (spec/05 §5.2's "4 zoom levels"), from
    /// Settings→Appearance.
    fn card_zoom(&self) -> CardZoom {
        self.appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .card_zoom
    }

    /// Sets the grid's zoom. Per-machine like the rest of
    /// [`AppearanceSettings`](crate::card_photo::AppearanceSettings) — a
    /// client can run its own grid at its own density, since nothing about
    /// card size rides the wire.
    fn set_card_zoom(&mut self, zoom: CardZoom) {
        self.appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .card_zoom = zoom;
    }

    /// One channel card: allocate its square, paint it, wire up its clicks.
    ///
    /// The click behaviour is the moded solo/Timeline split
    /// ([`handle_moded_card_click`](Self::handle_moded_card_click)) in both
    /// modes; `interactive` only controls whether clicks are accepted at
    /// all, not what they mean.
    fn draw_channel_card(
        &mut self,
        ui: &mut egui::Ui,
        card: &ChannelCardVm,
        feed: CardFeed,
        interactive: bool,
    ) -> egui::Response {
        let zoom = self.card_zoom();
        let (rect, _) = ui.allocate_exact_size(zoom.size(), egui::Sense::hover());

        // A stable id keyed on the channel rather than on widget call order,
        // so it survives the grid reordering that spec/05 §5.2's "drag to
        // reorder" will eventually do. The two modes salt differently
        // because both grids can exist in one session's egui id space.
        let id_key = match feed {
            CardFeed::Local => "channel-card",
            CardFeed::Network => "network-channel-card",
        };
        let sense = if interactive {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let response = ui.interact(rect, ui.id().with((id_key, card.channel)), sense);

        // Culling. At 128 channels the grid is several screens tall, and
        // painting a card costs a headshot texture lookup plus a few hundred
        // shapes — none of which is worth spending on a card scrolled out of
        // view. The rect is still *allocated* above, so scroll extent and
        // widget ids are unaffected.
        if ui.is_rect_visible(rect) {
            self.paint_channel_card(ui, rect, card, zoom, feed, response.hovered());
        }

        // Card context menu → "Edit actor…" (spec/05 §5.2). The closure only
        // captures a plain local, never `self` — the same "a menu closure
        // can't hold `&mut self`" workaround every deferred-viewport closure
        // in this file uses; the real call happens once the closure (and its
        // borrow of `response`) has returned.
        let mut open_actor_edit = None;
        response.context_menu(|ui| {
            if ui.button("Edit actor…").clicked() {
                open_actor_edit = Some(card.channel as u16);
                ui.close();
            }
        });
        if let Some(channel) = open_actor_edit {
            match feed {
                // X.31: the server-mode grid jumps to the Actor Library
                // focused on this channel — one place actors are created,
                // edited and cast.
                CardFeed::Local => self.open_actor_library(Some(channel)),
                // A client holds no library to open (spec/05 §5.11 is
                // server-mode-only), so it edits the one channel in front of
                // it and lets the server fold that into its library.
                CardFeed::Network => self.open_actor_edit(channel),
            }
        }

        if interactive {
            let response = response
                .clone()
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let now = ui.input(|i| i.time);
            let max_double_click_delay =
                ui.ctx().options(|o| o.input_options.max_double_click_delay);
            self.handle_moded_card_click(
                card.channel,
                response.double_clicked(),
                response.clicked(),
                now,
                max_double_click_delay,
            );
        }

        response
    }

    /// Paints one card, in the order spec/05 §5.2's layering rules require:
    /// surface, then headshot, then alert tint (so "alert tints composite
    /// _above_ the photo" is a consequence of call order, per
    /// `card_photo`'s "Paint order" doc comment), then content, then the
    /// listen ring on top of everything.
    fn paint_channel_card(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        card: &ChannelCardVm,
        zoom: CardZoom,
        feed: CardFeed,
        hovered: bool,
    ) {
        let card_label = self
            .appearance_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .card_label;
        let layout = channel_card::CardLayout::new(rect, zoom);
        // Owned clone so painting can interleave with `&mut self` calls
        // (the photo cache) without fighting the borrow checker.
        let painter = ui.painter().clone();

        channel_card::paint_base(&painter, rect, hovered);
        if zoom.shows_photo() {
            self.paint_card_photo(ui, rect, card);
        }
        if let Some(tint) = card.alert_tint {
            // The peak alert's "flash" (spec/05 §5.2) rides the 30 Hz
            // repaint that's already running whenever audio is live
            // (§5.10) — no extra repaint request needed.
            let pulse = if tint == alerts_panel::AlertTint::Peak {
                let t = ui.input(|i| i.time) as f32;
                0.35 + 0.55 * (0.5 + 0.5 * (t * 5.0).sin())
            } else {
                0.55
            };
            channel_card::paint_alert_tint(&painter, rect, tint.rgb(), pulse);
        }
        channel_card::paint_group_edge(&painter, &layout, card.group_color);

        // `stale` is client-mode's "this batch is more than a second behind
        // the server clock" (always false in server mode). It dims the whole
        // card rather than adding a "⚠ stale (network)" row: a row that
        // appears and disappears reflows everything under it, and the point
        // of the flag is that the numbers you're looking at are old — which
        // dimming says without moving anything.
        let dimmed = card.stale;

        channel_card::paint_header(
            ui,
            &layout,
            zoom,
            &crate::viewmodel::card_lead_label(card, card_label),
            &card.name,
            card.channel + 1,
            card.spare,
            dimmed,
        );
        channel_card::paint_mic_check_pip(&painter, &layout, card.mic_check);
        let pip_response = ui.interact(
            layout.pip.expand(3.0),
            ui.id().with(("card-mic-check-pip", card.channel)),
            egui::Sense::hover(),
        );
        // Recorded for the caller: the card-wide tooltip yields to the pip's.
        let pip_hovered = pip_response.hovered();
        ui.data_mut(|d| d.insert_temp(egui::Id::new(("pip-hovered", card.channel)), pip_hovered));
        pip_response.on_hover_text(match card.mic_check {
            crate::viewmodel::CardMicCheck::Unchecked => "Mic check: not checked yet",
            crate::viewmodel::CardMicCheck::Checked => "Mic check: checked",
            crate::viewmodel::CardMicCheck::Attention => {
                "Mic check: checked, but flagged for attention"
            }
        });
        channel_card::paint_meter(&painter, layout.meter, card.rms_db, card.peak_db, card.clip);
        if let Some(rect) = layout.readout {
            channel_card::paint_readout(ui, rect, zoom, card.rms_db, dimmed);
        }

        if let Some(lane) = layout.waveform {
            let columns = lane.width().round().max(1.0) as usize;
            self.fill_card_waveform(card.channel, feed, columns);
            channel_card::paint_history_lane(
                &painter,
                lane,
                &self.waveform_amps,
                1.0,
                theme::WAVEFORM,
                channel_card::LaneStyle::Well,
                dimmed,
            );
        }
        if let Some(lane) = layout.fd {
            let columns = lane.width().round().max(1.0) as usize;
            self.fill_card_fd(card.channel, feed, columns);
            channel_card::paint_history_lane(
                &painter,
                lane,
                &self.fd_amps,
                100.0,
                theme::FD,
                channel_card::LaneStyle::Open,
                dimmed,
            );
        }
        if let Some(strip) = layout.telemetry {
            channel_card::paint_telemetry(&painter, ui, strip, card, dimmed);
        }

        channel_card::paint_border(&painter, &layout);
        channel_card::paint_listen_ring(&painter, &layout, card.listen);

        // OSC focus pin (spec/03 §3.8, spec/05 §5.2, TODO M5.15) — painted
        // last so it sits above the alert tint/listen ring just painted
        // above, per this function's own top-to-bottom layering order.
        // Display-only: clicking it only clears the pin, never touches the
        // listen selection `paint_listen_ring` just painted.
        if self
            .focus_pin
            .as_ref()
            .is_some_and(|(channel, _)| u32::from(*channel) == card.channel)
        {
            channel_card::paint_focus_pin(&painter, &layout);
            let pin_response = ui.interact(
                layout.focus_badge,
                ui.id().with(("focus-pin", card.channel)),
                egui::Sense::click(),
            );
            if pin_response.clicked() {
                self.focus_pin = None;
            }
        }

        // The header's tooltip carries the card's full identity — actor and
        // channel name joined, plus the index — which is what the Micro and
        // Small zooms drop from the card face itself.
        ui.interact(
            layout.name,
            ui.id().with(("card-title", card.channel)),
            egui::Sense::hover(),
        )
        .on_hover_text(format!(
            "{}  ·  Ch {}{}",
            crate::viewmodel::card_title(card, card_label),
            card.channel + 1,
            if card.spare { "  ·  spare" } else { "" }
        ));
    }

    /// Fills `self.waveform_amps` with `columns` columns of this channel's
    /// last ~60 s of audio, from whichever ring this mode feeds off.
    ///
    /// Both feeds slice through the shared `card_window` helper: both modes'
    /// rings hold the *full* replay window, not the card's 60 s view, and
    /// the two card paths slicing that independently is how the time-zoom
    /// parity bug shipped twice (see `card_window`'s own doc comment).
    /// Clears rather than leaving the previous card's data behind when there
    /// is no session — a stale buffer would paint one channel's audio onto
    /// every card.
    fn fill_card_waveform(&mut self, channel: u32, feed: CardFeed, columns: usize) {
        match feed {
            CardFeed::Local => {
                let Some(session) = &self.audio else {
                    self.waveform_amps.clear();
                    return;
                };
                session
                    .waveforms
                    .snapshot_channel(channel, &mut self.waveform_columns);
            }
            CardFeed::Network => {
                let Some(session) = &self.client_session else {
                    self.waveform_amps.clear();
                    return;
                };
                session
                    .network_waveforms()
                    .snapshot_channel(channel as u16, &mut self.waveform_columns);
            }
        }
        card_waveform_amplitudes(
            card_window(&self.waveform_columns),
            columns,
            &mut self.waveform_amps,
        );
    }

    /// Fills `self.fd_amps` with `columns` columns of this channel's fused
    /// FD score history (spec/05 §5.2's "FD ▁▁▂▁▆▁"), same shape as
    /// [`fill_card_waveform`](Self::fill_card_waveform).
    fn fill_card_fd(&mut self, channel: u32, feed: CardFeed, columns: usize) {
        match feed {
            CardFeed::Local => {
                let Some(session) = &self.audio else {
                    self.fd_amps.clear();
                    return;
                };
                session
                    .timeline
                    .snapshot_channel(channel, &mut self.timeline_points);
            }
            CardFeed::Network => {
                let Some(session) = &self.client_session else {
                    self.fd_amps.clear();
                    return;
                };
                let mut rows = Vec::new();
                session
                    .network_timeline()
                    .snapshot_channel(channel as u16, &mut rows);
                crate::viewmodel::timeline_points_from_network(&rows, &mut self.timeline_points);
            }
        }
        fd_amplitudes(&self.timeline_points, columns, &mut self.fd_amps);
    }

    /// Per-channel Timeline window (spec/05 §5.3): at most one deferred
    /// viewport, for the channel in `open_waveform_window`, plotting that
    /// channel's full replay buffer (spec/01 §memory budget's configurable
    /// window,
    /// M2.2 — `self.replay_window_secs`, not a hardcoded 60 s/5 min slice)
    /// as two stacked lanes:
    /// - **Level** (M2): mirrored min/max waveform, click/drag-to-scrub. A
    ///   plain click solos that channel and seeks there in one motion
    ///   (click-a-moment-to-hear-it — see `UiCommand::SoloChannel`'s doc comment);
    ///   hovering (not dragging) shows a crosshair with the time/level/FD
    ///   score at that instant (M3.13's level readout, FD score joined as
    ///   of TODO M3.15 — `crate::viewmodel::crosshair_at`) — spec/05 §5.3's
    ///   "hover = crosshair with values at that instant" over the *stacked*
    ///   lanes, so one label covers both rather than the FD lane growing
    ///   its own separate hover readout. Alert and marked-event markers pin
    ///   along its top/bottom edge (spec/05 §5.3: "alert markers pinned" /
    ///   "Marked events render as their own markers alongside alert
    ///   markers") — visual only; clicking near one scrubs to that instant
    ///   via the same click-anywhere path rather than a dedicated marker
    ///   hit-test (out of scope, see this fn's module).
    /// - **FD** (M3.13, area chart real as of TODO M3.15): a 0-100 lane
    ///   plotting the channel's live 1 Hz fused-score series
    ///   (`LatestTimeline`/`crate::viewmodel::fd_amplitudes`) with its
    ///   configured FD alert threshold drawn as a line; its value at the
    ///   hovered instant appears in the level lane's crosshair label above
    ///   rather than a second crosshair of its own.
    ///
    /// A drag-select on the level lane (M3.13, `crate::viewmodel::
    /// drag_select_range`) opens a small toolbar: **Export selection**
    /// (Save-As dialog, `pending_range_export`) or **Mark as fault** (class
    /// picker, queues a `Command::MarkFault` onto `pending_server_commands`
    /// — spec/04 §4.6/§4.8, TODO M4.5 — dispatched through the identical
    /// command path, which does the actual replay-ring feature sampling via
    /// `crate::timeline_window::feature_samples_from_pcm` for the embedded
    /// `FeatureSlice`).
    ///
    /// Play/Pause and LIVE act on the one shared per-listener transport
    /// (spec/05 §5.4's design — there is only one replay cursor, whichever
    /// channel(s) are currently selected), and the plain per-channel Export
    /// button is scoped to just this channel via a Save-As dialog
    /// (`pending_channel_export`).
    ///
    /// Each deferred viewport closure can't call `&mut self` methods (the
    /// same constraint the existing Diagnostics/Patch-editor viewports
    /// work around), so clicks here go through `pending_ui_commands`
    /// instead of `handle_command` directly — drained at the top of the
    /// next `update()`. `timeline_drag`'s per-channel state follows the same
    /// "lock briefly, work on an owned clone, lock briefly again to write
    /// back" discipline `window_sizes` already uses, rather than holding the
    /// mutex across the whole closure — a deferred viewport may repaint
    /// independently of the main window (spec/05 §5.10), so a long-held lock
    /// here could stall a different channel's Timeline window.
    fn show_waveform_windows(&mut self, ctx: &egui::Context) {
        let Some(session) = &self.audio else {
            // Client mode (spec/05 §5.3 "Client mode", TODO M4.14): the
            // Timeline Window opens and behaves the same way, just fed from
            // the network history rings instead of the local session's —
            // see `show_network_waveform_window`'s own doc comment for the
            // data-source seam.
            self.show_network_waveform_window(ctx);
            return;
        };
        let sample_rate = session.capture.sample_rate();
        let snapshot = session.transport_view.snapshot();
        // While a ring is frozen (spec/05 §5.3), every lane, crosshair and
        // drag-select in that channel's window measures against the clip's
        // fixed end instead of the advancing live edge. That one substitution
        // is what makes "pause" mean pause: `drag_select_range`/
        // `scrub_seek_sample`/`marker_fraction` all derive absolute sample
        // times by counting backwards from this value, so pinning it stops
        // the lanes scrolling *and* keeps a dragged range pointing at the
        // same audio a minute later. Other channels' windows are untouched —
        // `frozen_clip` names exactly one channel.
        let frozen = session.frozen_clip.get();
        let live_edge = snapshot.live_edge;
        let waveforms = session.waveforms.clone();
        let timeline = session.timeline.clone();
        let window_secs = self.replay_window_secs;
        let export_status = self.export_status.clone();
        let replay_store = session.replay.clone();
        // Feeds the Timeline RF lane's in-app history ring (spec/05 §5.3
        // item 3, TODO M5.4) once per frame regardless of which channel's
        // window (if any) is currently open — see `telemetry_history`'s
        // own module doc comment for why this can't just replay a
        // server-authoritative series the way the level/FD lanes do.
        // `self.telemetry_now` is this frame's already-snapshotted active
        // holder (`ui()`'s own snapshot-once-per-frame comment), not a fresh
        // `latest_telemetry.snapshot()` here.
        telemetry_history::update_telemetry_history(
            &mut self.telemetry_history,
            &self.telemetry_now,
            Instant::now(),
        );

        // LIVE/REPLAY readout (spec/05 §5.4): one shared transport, so this
        // is computed once and shown identically in every open per-channel
        // window rather than per-channel (there's only one replay cursor,
        // whichever channel(s) are currently selected).
        // The live-edge-relative baseline. A frozen window re-derives its own
        // copy from the pinned edge below; everything read off this one
        // (playhead position, LIVE/REPLAY label, which of ⏸/▶ is enabled)
        // has to come from whichever copy actually applies, so those are all
        // computed there rather than here.
        let transport_vm = build_transport_strip(snapshot, sample_rate, window_secs);
        let amber = theme::AMBER_ADVISORY;
        let live_green = theme::LIVE_GREEN;

        // A window's own closure queues insert/remove-adjacent commands (via
        // SoloChannel) but never mutates `open_waveform_window` directly, so
        // iterating a copy here isn't strictly required for
        // borrow-checking — done anyway so a future close-request handler
        // can safely clear the real field mid-loop without this needing to
        // change.
        if let Some(channel) = self.open_waveform_window {
            let Some((channel_id, name, mic_check_status)) = ({
                let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
                channels_guard
                    .iter()
                    .find(|ch| u32::from(ch.id) == channel)
                    .map(|ch| {
                        (
                            ch.id,
                            ch.name.clone(),
                            mic_check_status_label(&ch.mic_check),
                        )
                    })
            }) else {
                return;
            };
            // This window's own frozen clip, if it's the frozen channel — and
            // the pinned edge every measurement below uses in place of the
            // live one. See `frozen`'s own comment above.
            let frozen_clip = frozen
                .as_ref()
                .filter(|(frozen_channel, _)| *frozen_channel == channel)
                .map(|(_, clip)| clip.clone());
            let live_edge = frozen_clip
                .as_ref()
                .map_or(live_edge, |clip| clip.range().end);
            // The playhead is "how far behind the live edge the cursor is"
            // (`build_transport_strip`), so it has to be recomputed against
            // the pinned edge as well. Measured against the advancing live
            // edge it slid steadily leftward while frozen even though the
            // cursor sample never moved — which made it useless for
            // pinpointing the fault, the one job it has while paused. The
            // outer `transport_vm` stays correct for the live case and for
            // the main window's own strip; only this window's copy is
            // re-based.
            let transport_vm = match &frozen_clip {
                Some(_) => build_transport_strip(
                    TransportSnapshot {
                        live_edge,
                        ..snapshot
                    },
                    sample_rate,
                    window_secs,
                ),
                None => transport_vm.clone(),
            };
            let cursor_fraction = transport_vm.cursor_fraction;
            let advancing = !transport_vm.in_replay || transport_vm.playing;
            let readout_color = if transport_vm.in_replay {
                amber
            } else {
                live_green
            };
            let readout = if transport_vm.in_replay {
                format!(
                    "REPLAY {} ({})",
                    transport_vm.cursor_label,
                    if transport_vm.playing {
                        "playing"
                    } else {
                        "paused"
                    }
                )
            } else {
                transport_vm.cursor_label.clone()
            };
            let waveforms = waveforms.clone();
            let timeline = timeline.clone();
            // The lane data held still at freeze time, if this is the frozen
            // channel (see `FrozenLanes`) — pinning `live_edge` above freezes
            // the *coordinates*, this freezes what's plotted in them.
            let frozen_lanes = self
                .frozen_lanes
                .as_ref()
                .filter(|lanes| lanes.channel == channel);
            // This channel's RF/quality history ring (spec/05 §5.3 item 3,
            // TODO M5.4) — cloned out into an owned `Vec` before entering
            // the deferred viewport closure, same "closure can't hold a
            // `&mut self` reference" reason `waveforms`/`timeline` are
            // cloned rather than referenced.
            let rf_history: Vec<TelemetrySample> = match frozen_lanes {
                Some(lanes) => lanes.rf_history.clone(),
                None => self
                    .telemetry_history
                    .get(&channel)
                    .map(|h| h.samples().to_vec())
                    .unwrap_or_default(),
            };
            // The RF lane measures "elapsed behind now", so a frozen history
            // needs its clock pinned too or it walks off the lane.
            let rf_now = frozen_lanes.map_or_else(Instant::now, |lanes| lanes.at);
            // Level/FD lane snapshots, taken here rather than inside the
            // closure when frozen so the closure paints the held picture.
            let frozen_lane_data =
                frozen_lanes.map(|lanes| (lanes.columns.clone(), lanes.fd_points.clone()));
            let pending = self.pending_ui_commands.clone();
            let pending_channel_export = self.pending_channel_export.clone();
            let pending_range_export = self.pending_range_export.clone();
            let timeline_focus = self.timeline_focus.clone();
            let pending_server_commands = self.pending_server_commands.clone();
            let timeline_drag = self.timeline_drag.clone();
            // The Timeline header's mic-asset chip (spec/05 §5.3, M5.8) reads
            // and writes `mic_link`/`MicInventory` live from inside the
            // closure below, the same "clone the `Arc` in, lock fresh each
            // frame" shape `patch_editor.rs`'s viewport already uses for its
            // own direct (not-wire-synced) mutations — see
            // `crate::mic_asset_view`'s doc comment for why this is a direct
            // mutation rather than a queued `Command`.
            let channels_for_chip = self.channels.clone();
            let mic_inventory_for_chip = self.mic_inventory.clone();
            // The mic-swap auto-note (spec/04 §4.7, TODO M5.11) mutates
            // `Notebook` directly from inside the closure below, the exact
            // same "clone the `Arc` in, lock fresh each frame, direct
            // mutation rather than a queued `Command`" shape
            // `channels_for_chip`/`mic_inventory_for_chip` just above already
            // use for the mic-link edit it's a side effect of — it doesn't
            // broadcast a `NotebookEntryAdded` delta the way every other
            // auto-note call site does; the entry still lands in this
            // session's own Notebook (and reaches a *newly* connecting
            // client via the next full snapshot), a documented scope cut
            // that rides along with mic_link's own not-wire-synced-yet one.
            let notebook_for_chip = self.notebook.clone();
            // The Timeline header's "latest note" readout (spec/05 §5.3) +
            // `[Add note]` composer (TODO M5.11): the latest note's text is
            // resolved once here (same 15 Hz-rebuild-is-fresh-enough
            // precedent `mic_check_status` above already uses); `[Add note]`
            // itself queues a real `Command::AddNote` through
            // `pending_server_commands` (declared just above) exactly like
            // the Patch Editor's renames do — this module's own doc comment
            // on that field.
            let latest_note = {
                let notebook_guard = self.notebook.lock().unwrap_or_else(|p| p.into_inner());
                notebook_panel::latest_note_for_channel(notebook_guard.entries(), channel_id)
                    .map(str::to_string)
            };
            let replay_store = replay_store.clone();
            let export_status = export_status.clone();
            let title = name.clone();
            let readout = readout.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .waveform;
            // Precomputed here (not inside the closure): the closure can't
            // hold `session`/`self` across frames, only owned clones — same
            // reason `waveforms`/`readout` above are cloned rather than
            // referenced. `AlertEvent::channel`/`MarkedEvent::channel` are
            // `ChannelId` (`u16`); comparing via `u32::from(...)` matches
            // this codebase's established convention (e.g.
            // `viewmodel::build_channel_cards`'s meter join) rather than a
            // narrowing cast the other way.
            // One resolve for both lanes' threshold rules — `thresholds_for`
            // returns the whole `AlertThresholds` by value, so splitting it
            // into two lookups would only re-run the override walk.
            let thresholds = session
                .alert_engine
                .config()
                .thresholds_for(channel_id, None);
            let fd_threshold = thresholds.fd_score;
            let rf_min_dbm = thresholds.rf_min_dbm;
            // spec/08 §8.3, TODO M5.6: paired with each mark's fused
            // `likely_cause` so the Timeline window's marker can color/label
            // it (`paint_alert_markers`).
            let alert_marks: Vec<(u64, mictrace_core::alerts::LikelyCause)> = session
                .alert_engine
                .open_events()
                .filter(|e| u32::from(e.channel) == channel)
                .map(|e| (e.replay_range.start, e.likely_cause))
                .collect();
            let fault_marks: Vec<u64> = session
                .marked_events
                .iter()
                .filter(|e| u32::from(e.channel) == channel)
                .map(|e| e.range.start)
                .collect();
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of(("waveform-window", channel)),
                egui::ViewportBuilder::default()
                    .with_title(format!("{title} — waveform"))
                    .with_inner_size(initial_size),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    // Remember this window type's size (shared across every
                    // channel's waveform window, see `WindowSizes`) so the
                    // next one opened — same channel or a different one —
                    // starts at the last size the operator resized to
                    // instead of the hardcoded default.
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .waveform = rect.size();
                    }
                    // The OS close button only requests this viewport
                    // close; it doesn't touch `open_waveform_window`, so
                    // without this the viewport would just get recreated
                    // next frame. Queued like every other click here since
                    // the closure can't call `&mut self` methods directly.
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseWaveformWindow(channel));
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    // Relays this viewport's OS focus so `update()` can make
                    // the focused Timeline exclusively audible (spec/05 §5.3)
                    // — see `timeline_focus`'s doc comment. `focused` is
                    // `None` on platforms/frames that don't report it, which
                    // is treated as "not focused" rather than guessed at.
                    // Both edges are reported explicitly, and the value is
                    // sticky between repaints — see
                    // `apply_timeline_focus_exclusivity`'s doc comment for
                    // why "didn't report this frame" must not mean
                    // "unfocused". `None` means the platform didn't say, so
                    // the last known state stands rather than being guessed.
                    match ctx.input(|i| i.viewport().focused) {
                        Some(true) => {
                            let mut focus =
                                timeline_focus.lock().unwrap_or_else(|p| p.into_inner());
                            if *focus != Some(channel) {
                                *focus = Some(channel);
                                ctx.request_repaint_of(egui::ViewportId::ROOT);
                            }
                        }
                        Some(false) => {
                            let mut focus =
                                timeline_focus.lock().unwrap_or_else(|p| p.into_inner());
                            if *focus == Some(channel) {
                                *focus = None;
                                ctx.request_repaint_of(egui::ViewportId::ROOT);
                            }
                        }
                        None => {}
                    }
                    // A scrub view is for navigating recent history, not
                    // reading live meters — 15 Hz is plenty and cheaper
                    // than matching the 30 Hz meter cadence the main window
                    // uses.
                    ctx.request_repaint_after(Duration::from_millis(66));
                    egui::CentralPanel::default().show(ui, |ui| {
                        ui.heading(&title);
                        // Mic-check state in the Timeline header (spec/05
                        // §5.3's "actor photo, name, role, mic-check
                        // state...", TODO M5.10) — captured at window-build
                        // time like `title`; the 15 Hz rebuild keeps it
                        // fresh enough for a state that changes at
                        // human tap speed.
                        ui.weak(&mic_check_status);

                        // Timeline drag-select/mark-form state (M3.13),
                        // read once as an owned clone and released
                        // immediately — see this fn's doc comment on why
                        // the mutex isn't held across the rest of this
                        // closure. Loaded here (rather than right before
                        // the drag-select toolbar, M3.13's original spot)
                        // since the mic-asset chip below also needs its
                        // `mic_link_form` sub-state.
                        let mut state: TimelineDragState = {
                            let mut map = timeline_drag.lock().unwrap_or_else(|p| p.into_inner());
                            map.entry(channel).or_default().clone()
                        };

                        // Mic-asset chip (spec/05 §5.3, M5.8): reads
                        // `mic_link`/`MicInventory` fresh each frame (a mid-
                        // show swap from another operator's click, or this
                        // very click, must show up immediately) rather than
                        // a value captured before entering this closure.
                        {
                            let mic_link = channels_for_chip
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .iter()
                                .find(|c| c.id == channel_id)
                                .and_then(|c| c.mic_link);
                            let outcome = {
                                let inventory = mic_inventory_for_chip
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                mic_asset_view::show_chip(
                                    ui,
                                    &inventory,
                                    mic_link,
                                    &mut state.mic_link_form,
                                )
                            };
                            if let Some(asset) = outcome.open_history {
                                pending
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(UiCommand::OpenMicHistory(asset));
                            }
                            if let Some(action) = outcome.action {
                                let mut channels_guard = channels_for_chip
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                let mut inventory_guard = mic_inventory_for_chip
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                let new_mic_link = channels_guard
                                    .iter()
                                    .find(|c| c.id == channel_id)
                                    .and_then(|c| c.mic_link);
                                if let Some(note) = apply_mic_link_action(
                                    &mut channels_guard,
                                    &mut inventory_guard,
                                    channel_id,
                                    action,
                                ) {
                                    tracing::info!(
                                        channel = u32::from(channel_id),
                                        "{note}"
                                    );
                                    // Real auto Notebook entry (spec/04 §4.7:
                                    // "auto-notes it", TODO M5.11) — see
                                    // `notebook_for_chip`'s own doc comment
                                    // for why this mutates directly rather
                                    // than broadcasting a delta.
                                    notebook_for_chip
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .add_auto(
                                            live_edge,
                                            mictrace_core::notebook::AUTO_AUTHOR,
                                            note,
                                            Vec::new(),
                                            mictrace_core::notebook::NoteTarget::Channel(
                                                channel_id,
                                            ),
                                            new_mic_link,
                                        );
                                }
                                drop(channels_guard);
                                drop(inventory_guard);
                                ctx.request_repaint_of(egui::ViewportId::ROOT);
                            }
                        }

                        // Latest note + `[Add note]` composer (spec/05
                        // §5.3, TODO M5.11).
                        ui.horizontal(|ui| {
                            match &latest_note {
                                Some(text) => ui.weak(format!("Note: {text}")),
                                None => ui.weak("No notes yet"),
                            };
                        });
                        ui.horizontal(|ui| {
                            ui.add(md3::text_field(&mut state.note_draft));
                            if ui.button("Add note").clicked()
                                && !state.note_draft.trim().is_empty()
                            {
                                pending_server_commands.lock().unwrap_or_else(|p| p.into_inner()).push(
                                    mictrace_proto::Command::AddNote {
                                        target: mictrace_proto::NoteTarget::Channel(channel_id),
                                        text: state.note_draft.trim().to_string(),
                                    },
                                );
                                state.note_draft.clear();
                            }
                        });

                        ui.horizontal(|ui| {
                            ui.colored_label(readout_color, &readout);
                            // A frozen ring changes what every lane below
                            // means (spec/05 §5.3) — say so, rather than
                            // leaving the tech to infer it from lanes that
                            // stopped moving.
                            if let Some(clip) = &frozen_clip {
                                let held = clip.len() as f64 / f64::from(sample_rate.max(1));
                                ui.colored_label(
                                    amber,
                                    format!("⏸ RING PAUSED — {held:.0}s held"),
                                );
                            }
                            ui.small("keys: L = LIVE, R = back 10 s, P = play/pause");
                        });
                        ui.horizontal(|ui| {
                            // |< jump to the oldest point this window shows
                            // — the same target a click at the plot's left
                            // edge would seek to (`scrub_seek_sample(0.0,
                            // ..)`, spec/05 §5.3).
                            if ui.button("|<").clicked() {
                                pending.lock().unwrap_or_else(|p| p.into_inner()).push(
                                    UiCommand::TransportSeek(scrub_seek_sample(
                                        0.0,
                                        live_edge,
                                        sample_rate,
                                        window_secs,
                                    )),
                                );
                            }
                            if ui.button("<<").clicked() {
                                pending
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(UiCommand::TransportJumpBack10s);
                            }
                            // ⏸/▶ both drive the one `TogglePlay` command
                            // (spec/02 §2.3 models play/pause as a toggle,
                            // not independent states) — only the direction
                            // that would actually change something is
                            // enabled, so the visibly-live one is always the
                            // no-op-safe click.
                            // Pausing here also freezes this channel's ring
                            // (spec/05 §5.3) — the cursor stopping is only
                            // half of "pause" when the ring underneath keeps
                            // rolling; a range being annotated would age out
                            // of the 300 s window while the tech works on it.
                            // ▶ thaws again, so the pair stays symmetric.
                            if ui.add_enabled(advancing, egui::Button::new("||")).clicked() {
                                let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
                                pending.push(UiCommand::TransportTogglePlay);
                                pending.push(UiCommand::FreezeRing(channel));
                            }
                            if ui.add_enabled(!advancing, egui::Button::new(">")).clicked() {
                                let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
                                pending.push(UiCommand::TransportTogglePlay);
                                pending.push(UiCommand::ThawRing);
                            }
                            if ui.button(">>").clicked() {
                                pending
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(UiCommand::TransportJumpForward10s);
                            }
                            // >| snap to LIVE — the right edge of every
                            // scrub window.
                            if ui.button(">|").clicked() {
                                // LIVE means live: snapping back to the live
                                // edge with a frozen ring still pinned would
                                // play held audio labelled "LIVE" (spec/05
                                // §5.3).
                                let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
                                pending.push(UiCommand::TransportLive);
                                pending.push(UiCommand::ThawRing);
                            }
                            ui.separator();
                            // Unlike every other export path (auto-named
                            // into `export_output_dir()`), this one lets the
                            // user rename/relocate the file via a native
                            // Save-As dialog. Blocking is fine here — it's
                            // the same click-handler thread every other
                            // button here runs on, and the OS dialog is
                            // modal anyway.
                            if ui.button("Export").clicked() {
                                if let Some(path) = rfd::FileDialog::new()
                                    .set_title("Export channel audio")
                                    .set_directory(export_output_dir())
                                    .set_file_name(format!("mictrace-ch{:03}.wav", channel + 1))
                                    .add_filter("WAV audio", &["wav"])
                                    .save_file()
                                {
                                    *pending_channel_export
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner()) = Some((channel, path));
                                }
                            }
                            let status = export_status
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clone();
                            if let Some(status) = status {
                                ui.small(status);
                            }
                        });

                        // Drag-select toolbar (spec/05 §5.3: "export range
                        // to WAV or Mark as fault"), shown only once a
                        // drag-select has committed — rendered *before* the
                        // lanes below so it can reserve its own space ahead
                        // of them. `egui::Panel::bottom(..).show(..)`
                        // (nested inside this window's own `ui`, not shown
                        // at the top-level context) carves a strip off the
                        // bottom of `ui`'s remaining rect sized to its own
                        // content and shrinks what `ui.available_size()`
                        // reports for everything added to `ui` afterwards —
                        // previously the lanes were sized from
                        // `ui.available_size()` *before* this toolbar/the
                        // mark-as-fault form were placed, so the lanes
                        // always consumed the CentralPanel's entire
                        // remaining height and this toolbar/form landed
                        // below the viewport's visible/clickable area,
                        // completely unreachable (M3.13 review blocker).
                        // Self-sizing (persisted across frames) rather than
                        // a guessed pixel constant, so it stays correct as
                        // the form's contents change (e.g. the aged-out
                        // warning below appearing/disappearing).
                        if let Some(selection) = state.selection.clone() {
                            egui::Panel::bottom(egui::Id::new(("timeline-toolbar", channel)))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let secs = (selection.end - selection.start) as f64
                                            / f64::from(sample_rate.max(1));
                                        ui.small(format!("Selection: {secs:.1}s"));
                                        if ui.button("Export selection…").clicked() {
                                            if let Some(path) = rfd::FileDialog::new()
                                                .set_title("Export selection audio")
                                                .set_directory(export_output_dir())
                                                .set_file_name(format!(
                                                    "mictrace-ch{:03}-selection.wav",
                                                    channel + 1
                                                ))
                                                .add_filter("WAV audio", &["wav"])
                                                .save_file()
                                            {
                                                *pending_range_export
                                                    .lock()
                                                    .unwrap_or_else(|p| p.into_inner()) =
                                                    Some((channel, selection.clone(), path));
                                                state.selection = None;
                                            }
                                        }
                                        if ui.button("Mark as fault…").clicked() {
                                            state.mark_form.open = true;
                                        }
                                        // No `[Contribute…]` here: contributing
                                        // a fault FD never fired on goes
                                        // "Mark as fault…" above first, then
                                        // `[Contribute…]` on that mark's row in
                                        // the alerts panel (spec/08 §8.6) —
                                        // which also leaves the tech the local
                                        // labeled record this button never did.
                                        if ui.button("Clear selection").clicked() {
                                            state.selection = None;
                                            state.mark_form.reset();
                                        }
                                    });

                                    if state.mark_form.open {
                                        egui::Frame::group(ui.style()).show(ui, |ui| {
                                            ui.label(
                                                "Mark as fault (08 §8.1 taxonomy, or Unclassified):",
                                            );
                                            egui::ComboBox::from_id_salt((
                                                "mark-fault-class",
                                                channel,
                                            ))
                                            .selected_text(fault_class_label(state.mark_form.class))
                                            .show_ui(ui, |ui| {
                                                for option in fault_class_options() {
                                                    ui.selectable_value(
                                                        &mut state.mark_form.class,
                                                        option,
                                                        fault_class_label(option),
                                                    );
                                                }
                                            });
                                            // Whether the replay ring still
                                            // has any audio left to embed for
                                            // this exact selection (spec/04
                                            // §4.8: the mark's embedded
                                            // `FeatureSlice` is what keeps it
                                            // reviewable once the replay ring
                                            // itself is gone) — re-checked
                                            // every frame the form stays open
                                            // since the ring keeps aging
                                            // while the operator is still
                                            // picking a class, and the
                                            // oldest end of a just-dragged
                                            // selection (near the left edge)
                                            // is exactly the part that ages
                                            // out first (M3.13 review major
                                            // finding).
                                            // …unless the ring is paused, in
                                            // which case the held clip is what
                                            // will be read and nothing is
                                            // aging at all (spec/05 §5.3).
                                            let replayable = selection_still_replayable(
                                                &replay_store,
                                                frozen_clip.as_deref(),
                                                channel,
                                                &selection,
                                            );
                                            if !replayable {
                                                ui.colored_label(
                                                    theme::TIMELINE_STALE_SELECTION_WARNING,
                                                    "Selection has aged out of the replay \
                                                     window — creating a mark now would embed \
                                                     no audio.",
                                                );
                                            }
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        replayable,
                                                        egui::Button::new("Create mark"),
                                                    )
                                                    .clicked()
                                                {
                                                    // Queues a `Command::MarkFault` for
                                                    // `MictraceApp::dispatch_command` to
                                                    // apply next frame (spec/04 §4.6, TODO
                                                    // M4.5) rather than sampling/creating the
                                                    // `MarkedEvent` right here — this closure
                                                    // has no `&mut self` to dispatch through
                                                    // directly (`pending_server_commands`'s
                                                    // doc comment). The feature-sampling
                                                    // failure case (selection aged out between
                                                    // this click and the dispatch actually
                                                    // running, a frame later) is handled
                                                    // there now, including the
                                                    // `export_status` feedback this used to
                                                    // set inline.
                                                    let class = state
                                                        .mark_form
                                                        .class
                                                        .map(mictrace_core::wire::fault_class_to_proto);
                                                    pending_server_commands
                                                        .lock()
                                                        .unwrap_or_else(|p| p.into_inner())
                                                        .push(mictrace_proto::Command::MarkFault {
                                                            channel: channel_id,
                                                            range: selection.clone().into(),
                                                            class,
                                                            note: None,
                                                        });
                                                    state.selection = None;
                                                    state.mark_form.reset();
                                                }
                                                if ui.button("Cancel").clicked() {
                                                    state.mark_form.reset();
                                                }
                                            });
                                        });
                                    }
                                });
                        }

                        // Level lane (spec/05 §5.3 item 1): bipolar
                        // waveform, mirrored above/below a center baseline
                        // (unlike the card's collapsed-to-unipolar
                        // half-waveform, M2.6). Local scratch
                        // buffers rather than reusing `self`'s card scratch:
                        // this closure has no access to `self`, and a
                        // per-repaint allocation here is fine — this is UI
                        // paint work at ~15 Hz, not the audio tick path the
                        // crate's no-alloc guarantees actually cover.
                        // A frozen ring paints the snapshot taken at freeze
                        // time instead (spec/05 §5.3) — these two holders
                        // keep advancing regardless of the transport, so
                        // re-reading them here is what kept the lanes
                        // scrolling under a paused cursor.
                        let mut columns = Vec::new();
                        // Local scratch for the FD lane below (same
                        // rationale as `columns` above — this closure has no
                        // access to `self`). Snapshotted up front, not lazily
                        // right before the FD lane paints: the level lane's
                        // crosshair (below) reads the FD score at the
                        // hovered instant too (spec/05 §5.3's crosshair
                        // covers all the stacked lanes, not just level), so
                        // it needs `fd_points` before that point.
                        let mut fd_points = Vec::new();
                        match &frozen_lane_data {
                            Some((frozen_columns, frozen_fd)) => {
                                columns.clone_from(frozen_columns);
                                fd_points.clone_from(frozen_fd);
                            }
                            None => {
                                waveforms.snapshot_channel(channel, &mut columns);
                                timeline.snapshot_channel(channel, &mut fd_points);
                            }
                        }
                        let mut fd_amps = Vec::new();
                        let total_size = ui.available_size().max(egui::vec2(200.0, 160.0));
                        let fd_lane_height: f32 = 60.0;
                        let rf_lane_height: f32 = 50.0;
                        let lane_gap: f32 = 4.0;
                        let level_height = (total_size.y
                            - fd_lane_height
                            - rf_lane_height
                            - 2.0 * lane_gap)
                            .max(60.0);
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(total_size.x, level_height),
                            egui::Sense::click_and_drag(),
                        );
                        let painter = ui.painter();
                        painter.rect_filled(rect, 2.0, theme::TIMELINE_LEVEL_LANE_BG);
                        let width_px = rect.width().round().max(1.0) as usize;
                        let mut amps = Vec::new();
                        scrub_window_amplitudes(&columns, width_px, &mut amps);
                        let mid_y = rect.center().y;
                        let half_h = rect.height() / 2.0 - 1.0;
                        let stroke =
                            egui::Stroke::new(1.0_f32, theme::TIMELINE_WAVEFORM_TRACE);
                        for (i, &(lo, hi)) in amps.iter().enumerate() {
                            let x = rect.left() + i as f32 + 0.5;
                            let y_lo = mid_y - lo.clamp(-1.0, 1.0) * half_h;
                            let y_hi = mid_y - hi.clamp(-1.0, 1.0) * half_h;
                            painter
                                .line_segment([egui::pos2(x, y_lo), egui::pos2(x, y_hi)], stroke);
                        }
                        painter.line_segment(
                            [
                                egui::pos2(rect.left(), mid_y),
                                egui::pos2(rect.right(), mid_y),
                            ],
                            egui::Stroke::new(1.0_f32, theme::TIMELINE_MIDLINE),
                        );

                        // Playhead: where the shared replay cursor (or LIVE,
                        // pinned to the right edge) currently sits in this
                        // window — without this the scrub click/drag worked
                        // but gave no visual feedback of where playback
                        // actually is.
                        let cursor_x = rect.left() + cursor_fraction.clamp(0.0, 1.0) * rect.width();
                        painter.line_segment(
                            [
                                egui::pos2(cursor_x, rect.top()),
                                egui::pos2(cursor_x, rect.bottom()),
                            ],
                            egui::Stroke::new(2.0_f32, theme::TIMELINE_ON_DARK),
                        );

                        // Alert/marked-event marker pins (spec/05 §5.3:
                        // "alert markers pinned" / "Marked events render as
                        // their own markers alongside alert markers") — a
                        // tick at the lane's top edge for this channel's
                        // open alerts (`AlertEvent::replay_range.start`, the
                        // same instant the alerts panel's own ▶ replay
                        // jumps to), a tick at the bottom edge for this
                        // session's marks (`MarkedEvent::range.start`).
                        // Visual only — see this fn's doc comment for why a
                        // dedicated marker hit-test is out of scope; the
                        // level lane is already click-to-seek anywhere,
                        // including right at a marker's own position.
                        let marker_len = 8.0_f32;
                        paint_alert_markers(
                            ui,
                            painter,
                            rect,
                            &alert_marks,
                            live_edge,
                            sample_rate,
                            window_secs,
                            marker_len,
                            "alert-marker-server",
                        );
                        let fault_marker_stroke =
                            egui::Stroke::new(2.0_f32, theme::TIMELINE_FAULT_MARKER);
                        for &at in &fault_marks {
                            let x = rect.left()
                                + marker_fraction(at, live_edge, sample_rate, window_secs)
                                    * rect.width();
                            painter.line_segment(
                                [
                                    egui::pos2(x, rect.bottom() - marker_len),
                                    egui::pos2(x, rect.bottom()),
                                ],
                                fault_marker_stroke,
                            );
                        }

                        // A plain click = seek there and solo this channel
                        // in one motion (spec/02 §2.3: "scrubbing = seek +
                        // play"; the solo half is this window's own
                        // addition — see `UiCommand::SoloChannel`), exactly
                        // as before M3.13. A drag instead builds a
                        // drag-select range (spec/05 §5.3: "drag-select =
                        // export range to WAV or Mark as fault") — egui's
                        // `click_and_drag` sense makes these mutually
                        // exclusive on release (a gesture that never
                        // exceeded the drag threshold resolves as
                        // `clicked()`, never both).
                        if response.clicked() {
                            if let Some(pos) = response.interact_pointer_pos() {
                                let fraction =
                                    ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                let sample = scrub_seek_sample(
                                    fraction,
                                    live_edge,
                                    sample_rate,
                                    window_secs,
                                );
                                let mut queue = pending.lock().unwrap_or_else(|p| p.into_inner());
                                queue.push(UiCommand::SoloChannel(channel));
                                queue.push(UiCommand::TransportSeek(sample));
                            }
                        }
                        if response.drag_started() {
                            if let Some(pos) = response.interact_pointer_pos() {
                                let fraction =
                                    ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                state.drag_start_frac = Some(fraction);
                                state.drag_current_frac = Some(fraction);
                            }
                        } else if response.dragged() {
                            if let Some(pos) = response.interact_pointer_pos() {
                                state.drag_current_frac =
                                    Some(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
                            }
                        } else if response.drag_stopped() {
                            if let (Some(start), Some(end)) =
                                (state.drag_start_frac, state.drag_current_frac)
                            {
                                let select_range = drag_select_range(
                                    start,
                                    end,
                                    live_edge,
                                    sample_rate,
                                    window_secs,
                                );
                                if select_range.start < select_range.end {
                                    state.selection = Some(select_range);
                                }
                            }
                            state.drag_start_frac = None;
                            state.drag_current_frac = None;
                        }

                        // Live in-progress drag band, and the committed
                        // selection band once a drag has finished — painted
                        // over both lanes (the FD lane's own copy below)
                        // so it's visually clear the export/mark it feeds
                        // isn't a level-lane-only concept.
                        if let (Some(start), Some(current)) =
                            (state.drag_start_frac, state.drag_current_frac)
                        {
                            let x0 = rect.left() + start.min(current) * rect.width();
                            let x1 = rect.left() + start.max(current) * rect.width();
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(x0, rect.top()),
                                    egui::pos2(x1, rect.bottom()),
                                ),
                                0.0,
                                theme::with_alpha(
                                    theme::TIMELINE_SELECTION_RGB,
                                    theme::TIMELINE_SELECTION_DRAG_ALPHA,
                                ),
                            );
                        }
                        if let Some(selection) = &state.selection {
                            let f0 = marker_fraction(
                                selection.start,
                                live_edge,
                                sample_rate,
                                window_secs,
                            );
                            let f1 =
                                marker_fraction(selection.end, live_edge, sample_rate, window_secs);
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(rect.left() + f0 * rect.width(), rect.top()),
                                    egui::pos2(rect.left() + f1 * rect.width(), rect.bottom()),
                                ),
                                0.0,
                                theme::with_alpha(
                                    theme::TIMELINE_SELECTION_RGB,
                                    theme::TIMELINE_SELECTION_COMMITTED_ALPHA,
                                ),
                            );
                        }

                        // Crosshair (spec/05 §5.3: "hover = crosshair with
                        // values at that instant" — over the *stacked* lanes,
                        // so this one readout carries both the level lane's
                        // dBFS and the FD lane's score rather than the FD
                        // lane growing a second crosshair of its own),
                        // suppressed while a drag is in progress so it
                        // doesn't fight the selection band for the same
                        // pixels.
                        if state.drag_start_frac.is_none() {
                            if let Some(pos) = response.hover_pos() {
                                let fraction =
                                    ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                let cross_x = rect.left() + fraction * rect.width();
                                painter.line_segment(
                                    [
                                        egui::pos2(cross_x, rect.top()),
                                        egui::pos2(cross_x, rect.bottom()),
                                    ],
                                    egui::Stroke::new(1.0_f32, theme::TIMELINE_CROSSHAIR_LINE),
                                );
                                let readout = crosshair_at(
                                    fraction,
                                    &columns,
                                    &fd_points,
                                    live_edge,
                                    sample_rate,
                                    window_secs,
                                );
                                let mut label = readout.time_label;
                                if let Some(db) = readout.level_db {
                                    label = format!("{label}  {db:.1} dBFS");
                                }
                                if let Some(fd) = readout.fd_score {
                                    label = format!("{label}  FD {fd:.0}");
                                }
                                // Widened from the level-only box (98px) to
                                // fit the appended "  FD NNN" segment too.
                                let label_width = 160.0_f32;
                                let label_x = (cross_x + 6.0)
                                    .min(rect.right() - label_width)
                                    .max(rect.left());
                                let label_pos = egui::pos2(label_x, rect.top() + 4.0);
                                painter.rect_filled(
                                    egui::Rect::from_min_size(
                                        label_pos,
                                        egui::vec2(label_width, 14.0),
                                    ),
                                    2.0,
                                    theme::TIMELINE_CROSSHAIR_LABEL_BG,
                                );
                                painter.text(
                                    label_pos + egui::vec2(3.0, 1.0),
                                    egui::Align2::LEFT_TOP,
                                    label,
                                    theme::mono(10.0),
                                    theme::TIMELINE_ON_DARK,
                                );
                            }
                        }

                        ui.add_space(lane_gap);

                        // FD lane (spec/05 §5.3 item 2): 0-100 area chart —
                        // the channel's 1 Hz fused-score timeline series
                        // (TODO M3.15's `LatestTimeline`), re-decimated to
                        // lane pixel width (`crate::viewmodel::
                        // fd_amplitudes`, same bucket-max/reused-scratch
                        // convention the level lane's `columns`/`amps`
                        // already use just above) and drawn as per-pixel
                        // vertical bars from the baseline, the same
                        // filled-area approximation the level lane's own
                        // half-waveform-style rendering already uses
                        // elsewhere in this codebase — plus this channel's
                        // configured FD alert threshold drawn as a line.
                        let (fd_rect, _fd_response) = ui.allocate_exact_size(
                            egui::vec2(total_size.x, fd_lane_height),
                            egui::Sense::hover(),
                        );
                        let painter = ui.painter();
                        painter.rect_filled(fd_rect, 2.0, theme::TIMELINE_SUBLANE_BG);
                        // `fd_points` was already snapshotted above (before
                        // the level lane's crosshair, which reads it too).
                        let fd_width_px = fd_rect.width().round().max(1.0) as usize;
                        fd_amplitudes(&fd_points, fd_width_px, &mut fd_amps);
                        let fd_count = fd_amps.len().max(1) as f32;
                        let fd_stroke =
                            egui::Stroke::new(1.0_f32, theme::AMBER_ADVISORY);
                        for (i, &amp) in fd_amps.iter().enumerate() {
                            let height = (amp / 100.0).clamp(0.0, 1.0) * fd_rect.height();
                            if height <= 0.0 {
                                continue;
                            }
                            let x =
                                fd_rect.left() + (i as f32 + 0.5) * fd_rect.width() / fd_count;
                            painter.line_segment(
                                [
                                    egui::pos2(x, fd_rect.bottom()),
                                    egui::pos2(x, fd_rect.bottom() - height),
                                ],
                                fd_stroke,
                            );
                        }
                        let threshold_y = fd_rect.bottom()
                            - fd_score_fraction(fd_threshold) * fd_rect.height();
                        painter.line_segment(
                            [
                                egui::pos2(fd_rect.left(), threshold_y),
                                egui::pos2(fd_rect.right(), threshold_y),
                            ],
                            egui::Stroke::new(1.0_f32, theme::AMBER_ADVISORY),
                        );
                        painter.text(
                            egui::pos2(fd_rect.left() + 3.0, fd_rect.top() + 2.0),
                            egui::Align2::LEFT_TOP,
                            "100",
                            theme::mono(9.0),
                            theme::TIMELINE_LANE_LABEL,
                        );
                        painter.text(
                            egui::pos2(fd_rect.left() + 3.0, fd_rect.bottom() - 2.0),
                            egui::Align2::LEFT_BOTTOM,
                            "0",
                            theme::mono(9.0),
                            theme::TIMELINE_LANE_LABEL,
                        );
                        painter.text(
                            egui::pos2(fd_rect.right() - 3.0, threshold_y),
                            egui::Align2::RIGHT_BOTTOM,
                            format!("FD threshold {fd_threshold}"),
                            theme::mono(9.0),
                            theme::AMBER_ADVISORY,
                        );
                        if let (Some(start), Some(current)) =
                            (state.drag_start_frac, state.drag_current_frac)
                        {
                            let x0 = fd_rect.left() + start.min(current) * fd_rect.width();
                            let x1 = fd_rect.left() + start.max(current) * fd_rect.width();
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(x0, fd_rect.top()),
                                    egui::pos2(x1, fd_rect.bottom()),
                                ),
                                0.0,
                                theme::with_alpha(
                                    theme::TIMELINE_SELECTION_RGB,
                                    theme::TIMELINE_SELECTION_DRAG_ALPHA,
                                ),
                            );
                        }
                        if let Some(selection) = &state.selection {
                            let f0 = marker_fraction(
                                selection.start,
                                live_edge,
                                sample_rate,
                                window_secs,
                            );
                            let f1 =
                                marker_fraction(selection.end, live_edge, sample_rate, window_secs);
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(
                                        fd_rect.left() + f0 * fd_rect.width(),
                                        fd_rect.top(),
                                    ),
                                    egui::pos2(
                                        fd_rect.left() + f1 * fd_rect.width(),
                                        fd_rect.bottom(),
                                    ),
                                ),
                                0.0,
                                theme::with_alpha(
                                    theme::TIMELINE_SELECTION_RGB,
                                    theme::TIMELINE_SELECTION_COMMITTED_ALPHA,
                                ),
                            );
                        }

                        ui.add_space(lane_gap);

                        // RF lane (spec/05 §5.3 item 3, TODO M5.4) — see
                        // `paint_rf_lane`'s own doc comment.
                        let (rf_rect, _rf_response) = ui.allocate_exact_size(
                            egui::vec2(total_size.x, rf_lane_height),
                            egui::Sense::hover(),
                        );
                        paint_rf_lane(
                            ui.painter(),
                            rf_rect,
                            &rf_history,
                            window_secs,
                            rf_now,
                            Some(rf_min_dbm),
                        );

                        // Write this frame's state back — a brief re-lock,
                        // not held across everything above (see this fn's
                        // doc comment).
                        timeline_drag
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(channel, state);
                    });
                },
            );
        }
    }

    /// Client-mode Timeline Window (spec/05 §5.3 "Client mode", TODO
    /// M4.14): "the Timeline Window opens and behaves identically on a
    /// client. Data sources swap, behavior doesn't." Reuses the exact same
    /// pure geometry/paint helpers [`show_waveform_windows`](Self::show_waveform_windows)'s
    /// server-mode closure does (`build_transport_strip`,
    /// `scrub_window_amplitudes`, `crosshair_at`, `drag_select_range`,
    /// `marker_fraction`, `fd_amplitudes`) — those are already pure
    /// functions over plain slices/values, so the only real "data-source
    /// seam" this needs is *where the slices come from*: `NetworkWaveforms`/
    /// `NetworkTimeline` (this connection's received history rings) instead
    /// of the server session's `LatestWaveforms`/`LatestTimeline`, and the
    /// state mirror (`ClientSession::mirror`) instead of the local
    /// `AlertEngine`/`marked_events` for markers — skipped cleanly (no
    /// markers drawn, not a crash) while the mirror hasn't seeded yet or
    /// doesn't know a given channel. The scrub click/drag and transport
    /// buttons queue the identical `UiCommand`s server mode's window does
    /// (`pending_ui_commands`) — [`apply_selection`](Self::apply_selection)/
    /// [`apply_transport`](Self::apply_transport) are already the mode-aware
    /// chokepoints those commands flow through, so no client-mode-specific
    /// click handling is needed here at all. Drag-select **Mark as fault**
    /// sends `Command::MarkFault` over the wire (`pending_client_commands`,
    /// since there's no local state to mutate the way
    /// `pending_server_commands`' `dispatch_command` chokepoint would) —
    /// deny toasts on refusal are `client_deny_toast`'s job, unchanged.
    /// **Export is hidden in client mode** (spec/05 §5.3: pulled via
    /// `Command::RequestReplay` and written locally, TODO M4.15) — this is
    /// the doc-marked insertion point that button lands at. **The mic-asset
    /// chip is hidden in client mode too** (spec/05 §5.3, M5.8): `mic_link`/
    /// `MicInventory` aren't wire-synced (`crate::mic_asset_view`'s own doc
    /// comment), so a client has no way to know a channel's mic link at
    /// all — this function never calls into that module, same scope-cut
    /// shape as the Export button just above.
    fn show_network_waveform_window(&mut self, ctx: &egui::Context) {
        // Feeds the Timeline RF lane's in-app history ring every frame this
        // is called, regardless of whether a Timeline window is even open —
        // same "once per frame, independent of window-open state" lifecycle
        // point server mode's `show_waveform_windows` feeds it from (that
        // method's own doc comment), placed here (this whole method's own
        // per-frame entry point in client mode) rather than after the
        // `open_waveform_window`/`Connected`/`window_secs` early returns
        // below: gating it on those would mean a channel's history only
        // accumulates while its window happens to be open, so reopening it
        // later would show a lane that just started, not the RF history
        // that's actually been arriving in the background the whole time.
        // `self.telemetry_now` is this frame's already-snapshotted active
        // holder (`ui()`'s own snapshot-once-per-frame comment) — empty
        // (a harmless no-op below) whenever no client session is actually
        // connected yet, same "reads empty, never fake" contract every other
        // telemetry consumer here already follows.
        telemetry_history::update_telemetry_history(
            &mut self.telemetry_history,
            &self.telemetry_now,
            Instant::now(),
        );

        let Some(channel) = self.open_waveform_window else {
            return;
        };
        let Some(session) = &self.client_session else {
            return;
        };
        let mictrace_server::net::client_session::ClientSessionState::Connected {
            sample_rate, ..
        } = session.state()
        else {
            return;
        };
        let live_edge = session
            .clock_sync()
            .server_clock_now_live(sample_rate)
            .unwrap_or(0);
        // Wait for `Event::ReplayConfig` rather than falling back to a
        // guessed `window_secs` (review-panel finding on the M4.14 diff): a
        // single scalar can't stand in for *both* rings' differing
        // pre-config default spans at once —
        // `NetworkWaveforms`'s ring defaults to `WAVEFORM_RING_LEN /
        // WAVEFORM_COLUMNS_PER_SEC` = 60 s of columns while
        // `NetworkTimeline`'s defaults to `TIMELINE_RING_LEN` = 300 s of
        // rows — so whichever single fallback this picked, one of the two
        // lanes' scrub/cursor/marker geometry (driven by `window_secs`)
        // would disagree with what `scrub_window_amplitudes`/
        // `timeline_points_from_network_windowed` actually stretch across
        // the plot width. `ReplayConfig` arrives immediately after
        // `Welcome` in practice, so this is a same-frame skip, not a
        // lingering blank window.
        let Some(window_secs) = session.replay_window_secs() else {
            return;
        };
        let window_secs = u64::from(window_secs);

        let mirror = session.mirror();
        let (channel_id, title, mic_check_status): (mictrace_proto::ChannelId, String, String) =
            mirror
                .as_ref()
                .and_then(|m| {
                    m.snapshot
                        .channels
                        .iter()
                        .find(|c| u32::from(c.id) == channel)
                })
                .map(|c| {
                    (
                        c.id,
                        c.name.clone(),
                        // Same header line as server mode's (spec/05 §5.3's
                        // "mic-check state" — client parity), converted from
                        // the mirror's wire state.
                        mic_check_status_label(&mictrace_core::wire::mic_check_state_from_proto(
                            &c.mic_check,
                        )),
                    )
                })
                .unwrap_or_else(|| {
                    (
                        u16::try_from(channel).unwrap_or(u16::MAX),
                        format!("Channel {}", channel + 1),
                        mic_check_status_label(&mictrace_core::mic_check::CheckState::Unchecked),
                    )
                });
        // spec/08 §8.3, TODO M5.6: the mirror's alerts are wire
        // `proto::AlertEvent`s -- convert `likely_cause` back to the core
        // type via `mictrace_core::wire::likely_cause_from_proto` (never
        // fails; `Unknown` is already its own fallback) so
        // `paint_alert_markers` shares one type with server mode.
        let alert_marks: Vec<(u64, mictrace_core::alerts::LikelyCause)> = mirror
            .as_ref()
            .map(|m| {
                m.snapshot
                    .alerts
                    .iter()
                    .filter(|e| u32::from(e.channel) == channel)
                    .map(|e| {
                        (
                            e.replay_range.start,
                            mictrace_core::wire::likely_cause_from_proto(e.likely_cause),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let fault_marks: Vec<u64> = mirror
            .as_ref()
            .map(|m| {
                m.snapshot
                    .marked_events
                    .iter()
                    .filter(|e| u32::from(e.channel) == channel)
                    .map(|e| e.range.start)
                    .collect()
            })
            .unwrap_or_default();

        let transport_vm = build_transport_strip(
            TransportSnapshot {
                state: self.client_transport.state(),
                live_edge,
            },
            sample_rate,
            window_secs,
        );
        let cursor_fraction = transport_vm.cursor_fraction;
        let advancing = !transport_vm.in_replay || transport_vm.playing;
        let amber = theme::AMBER_ADVISORY;
        let live_green = theme::LIVE_GREEN;
        let readout_color = if transport_vm.in_replay {
            amber
        } else {
            live_green
        };
        let readout = if transport_vm.in_replay {
            format!(
                "REPLAY {} ({})",
                transport_vm.cursor_label,
                if transport_vm.playing {
                    "playing"
                } else {
                    "paused"
                }
            )
        } else {
            transport_vm.cursor_label.clone()
        };

        let waveforms = session.network_waveforms();
        let timeline = session.network_timeline();
        // The history ring itself was already fed once per frame at the top
        // of this method, regardless of whether this window-open branch is
        // even reached (this method's own doc comment) — this just reads
        // this channel's slice back out of it.
        let rf_history: Vec<TelemetrySample> = self
            .telemetry_history
            .get(&channel)
            .map(|h| h.samples().to_vec())
            .unwrap_or_default();
        let pending = self.pending_ui_commands.clone();
        let pending_client_commands = self.pending_client_commands.clone();
        let pending_client_replay_export = self.pending_client_replay_export.clone();
        let export_status = self.export_status.clone();
        let timeline_drag = self.timeline_drag.clone();
        let window_sizes = self.window_sizes.clone();
        let initial_size = window_sizes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .waveform;

        ctx.show_viewport_deferred(
            egui::ViewportId::from_hash_of(("waveform-window", channel)),
            egui::ViewportBuilder::default()
                .with_title(format!("{title} — waveform"))
                .with_inner_size(initial_size),
            move |ui, _class| {
                let ctx = ui.ctx().clone();
                if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                    window_sizes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .waveform = rect.size();
                }
                if ctx.input(|i| i.viewport().close_requested()) {
                    pending
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(UiCommand::CloseWaveformWindow(channel));
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
                ctx.request_repaint_after(Duration::from_millis(66));
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.heading(&title);
                    // Mic-check state in the Timeline header (spec/05 §5.3,
                    // TODO M5.10) — same line server mode's window shows.
                    ui.weak(&mic_check_status);
                    ui.horizontal(|ui| {
                        ui.colored_label(readout_color, &readout);
                        ui.small("keys: L = LIVE, R = back 10 s, P = play/pause");
                    });
                    ui.horizontal(|ui| {
                        if ui.button("|<").clicked() {
                            pending.lock().unwrap_or_else(|p| p.into_inner()).push(
                                UiCommand::TransportSeek(scrub_seek_sample(
                                    0.0,
                                    live_edge,
                                    sample_rate,
                                    window_secs,
                                )),
                            );
                        }
                        if ui.button("<<").clicked() {
                            pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(UiCommand::TransportJumpBack10s);
                        }
                        if ui.add_enabled(advancing, egui::Button::new("||")).clicked() {
                            pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(UiCommand::TransportTogglePlay);
                        }
                        if ui.add_enabled(!advancing, egui::Button::new(">")).clicked() {
                            pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(UiCommand::TransportTogglePlay);
                        }
                        if ui.button(">>").clicked() {
                            pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(UiCommand::TransportJumpForward10s);
                        }
                        if ui.button(">|").clicked() {
                            pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(UiCommand::TransportLive);
                        }
                        // No whole-window "Export" button here, unlike
                        // server mode's plain per-channel Export
                        // (`export_range()`-derived) — TODO M4.15 only
                        // specified the drag-select "Export selection…"
                        // flow below (spec/05 §5.3: "drag-select = export
                        // range to WAV"); a client-mode analog of the plain
                        // button remains a deliberate scope cut, not an
                        // oversight.
                        let status = export_status
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        if let Some(status) = status {
                            ui.small(status);
                        }
                    });

                    let mut state: TimelineDragState = {
                        let mut map = timeline_drag.lock().unwrap_or_else(|p| p.into_inner());
                        map.entry(channel).or_default().clone()
                    };

                    if let Some(selection) = state.selection.clone() {
                        egui::Panel::bottom(egui::Id::new(("timeline-toolbar", channel))).show(
                            ui,
                            |ui| {
                                ui.horizontal(|ui| {
                                    let secs = (selection.end - selection.start) as f64
                                        / f64::from(sample_rate.max(1));
                                    ui.small(format!("Selection: {secs:.1}s"));
                                    // spec/05 §5.3, TODO M4.15: pulls the
                                    // drag-selected range over the wire
                                    // (`Command::RequestReplay`) and writes
                                    // it locally once the reply lands —
                                    // same native Save-As flow server mode's
                                    // "Export selection…" button uses, just
                                    // polled asynchronously afterward
                                    // instead of a synchronous local ring
                                    // read (`pending_client_replay_export`'s
                                    // doc comment: there is no local replay
                                    // ring in client mode to read from
                                    // directly).
                                    if ui.button("Export selection…").clicked() {
                                        if let Some(path) = rfd::FileDialog::new()
                                            .set_title("Export selection audio")
                                            .set_directory(export_output_dir())
                                            .set_file_name(format!(
                                                "mictrace-ch{:03}-selection.wav",
                                                channel + 1
                                            ))
                                            .add_filter("WAV audio", &["wav"])
                                            .save_file()
                                        {
                                            pending_client_replay_export
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .insert(channel, path);
                                            pending_client_commands
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .push(mictrace_proto::Command::RequestReplay {
                                                    channel: channel_id,
                                                    range: selection.clone().into(),
                                                });
                                            *export_status
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner()) =
                                                Some("Requesting export…".to_string());
                                            state.selection = None;
                                        }
                                    }
                                    if ui.button("Mark as fault…").clicked() {
                                        state.mark_form.open = true;
                                    }
                                    if ui.button("Clear selection").clicked() {
                                        state.selection = None;
                                        state.mark_form.reset();
                                    }
                                });

                                if state.mark_form.open {
                                    egui::Frame::group(ui.style()).show(ui, |ui| {
                                        ui.label(
                                            "Mark as fault (08 §8.1 taxonomy, or Unclassified):",
                                        );
                                        egui::ComboBox::from_id_salt(("mark-fault-class", channel))
                                            .selected_text(fault_class_label(state.mark_form.class))
                                            .show_ui(ui, |ui| {
                                                for option in fault_class_options() {
                                                    ui.selectable_value(
                                                        &mut state.mark_form.class,
                                                        option,
                                                        fault_class_label(option),
                                                    );
                                                }
                                            });
                                        ui.horizontal(|ui| {
                                            if ui.button("Create mark").clicked() {
                                                // Sent over the wire (spec/03
                                                // §3.2, `mark` permission) —
                                                // there is no local state to
                                                // mutate in client mode; a
                                                // refusal surfaces as
                                                // `client_deny_toast`
                                                // (`Event::Denied`), same as
                                                // every other mark-gated
                                                // client-mode action.
                                                let class = state
                                                    .mark_form
                                                    .class
                                                    .map(mictrace_core::wire::fault_class_to_proto);
                                                pending_client_commands
                                                    .lock()
                                                    .unwrap_or_else(|p| p.into_inner())
                                                    .push(mictrace_proto::Command::MarkFault {
                                                        channel: channel_id,
                                                        range: selection.clone().into(),
                                                        class,
                                                        note: None,
                                                    });
                                                state.selection = None;
                                                state.mark_form.reset();
                                            }
                                            if ui.button("Cancel").clicked() {
                                                state.mark_form.reset();
                                            }
                                        });
                                    });
                                }
                            },
                        );
                    }

                    let mut columns = Vec::new();
                    waveforms.snapshot_channel(channel as u16, &mut columns);
                    let mut rows = Vec::new();
                    timeline.snapshot_channel(channel as u16, &mut rows);
                    let mut fd_points = Vec::new();
                    timeline_points_from_network_windowed(
                        &rows,
                        window_secs as usize,
                        &mut fd_points,
                    );
                    let mut fd_amps = Vec::new();
                    let total_size = ui.available_size().max(egui::vec2(200.0, 160.0));
                    let fd_lane_height: f32 = 60.0;
                    let rf_lane_height: f32 = 50.0;
                    let lane_gap: f32 = 4.0;
                    let level_height =
                        (total_size.y - fd_lane_height - rf_lane_height - 2.0 * lane_gap).max(60.0);
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(total_size.x, level_height),
                        egui::Sense::click_and_drag(),
                    );
                    let painter = ui.painter();
                    painter.rect_filled(rect, 2.0, theme::TIMELINE_LEVEL_LANE_BG);
                    let width_px = rect.width().round().max(1.0) as usize;
                    let mut amps = Vec::new();
                    scrub_window_amplitudes(&columns, width_px, &mut amps);
                    let mid_y = rect.center().y;
                    let half_h = rect.height() / 2.0 - 1.0;
                    let stroke = egui::Stroke::new(1.0_f32, theme::TIMELINE_WAVEFORM_TRACE);
                    for (i, &(lo, hi)) in amps.iter().enumerate() {
                        let x = rect.left() + i as f32 + 0.5;
                        let y_lo = mid_y - lo.clamp(-1.0, 1.0) * half_h;
                        let y_hi = mid_y - hi.clamp(-1.0, 1.0) * half_h;
                        painter.line_segment([egui::pos2(x, y_lo), egui::pos2(x, y_hi)], stroke);
                    }
                    painter.line_segment(
                        [
                            egui::pos2(rect.left(), mid_y),
                            egui::pos2(rect.right(), mid_y),
                        ],
                        egui::Stroke::new(1.0_f32, theme::TIMELINE_MIDLINE),
                    );

                    let cursor_x = rect.left() + cursor_fraction.clamp(0.0, 1.0) * rect.width();
                    painter.line_segment(
                        [
                            egui::pos2(cursor_x, rect.top()),
                            egui::pos2(cursor_x, rect.bottom()),
                        ],
                        egui::Stroke::new(2.0_f32, theme::TIMELINE_ON_DARK),
                    );

                    let marker_len = 8.0_f32;
                    paint_alert_markers(
                        ui,
                        painter,
                        rect,
                        &alert_marks,
                        live_edge,
                        sample_rate,
                        window_secs,
                        marker_len,
                        "alert-marker-client",
                    );
                    let fault_marker_stroke =
                        egui::Stroke::new(2.0_f32, theme::TIMELINE_FAULT_MARKER);
                    for &at in &fault_marks {
                        let x = rect.left()
                            + marker_fraction(at, live_edge, sample_rate, window_secs)
                                * rect.width();
                        painter.line_segment(
                            [
                                egui::pos2(x, rect.bottom() - marker_len),
                                egui::pos2(x, rect.bottom()),
                            ],
                            fault_marker_stroke,
                        );
                    }

                    // Scrub click = solo-then-seek pairing (spec/05 §5.3),
                    // drag = drag-select range — identical gesture split to
                    // server mode's window; `apply_selection`/
                    // `apply_transport` (both mode-aware, TODO M4.13/M4.14)
                    // route these onto the wire instead of local state.
                    if response.clicked() {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let fraction = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                            let sample =
                                scrub_seek_sample(fraction, live_edge, sample_rate, window_secs);
                            let mut queue = pending.lock().unwrap_or_else(|p| p.into_inner());
                            queue.push(UiCommand::SoloChannel(channel));
                            queue.push(UiCommand::TransportSeek(sample));
                        }
                    }
                    if response.drag_started() {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let fraction = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                            state.drag_start_frac = Some(fraction);
                            state.drag_current_frac = Some(fraction);
                        }
                    } else if response.dragged() {
                        if let Some(pos) = response.interact_pointer_pos() {
                            state.drag_current_frac =
                                Some(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
                        }
                    } else if response.drag_stopped() {
                        if let (Some(start), Some(end)) =
                            (state.drag_start_frac, state.drag_current_frac)
                        {
                            let select_range =
                                drag_select_range(start, end, live_edge, sample_rate, window_secs);
                            if select_range.start < select_range.end {
                                state.selection = Some(select_range);
                            }
                        }
                        state.drag_start_frac = None;
                        state.drag_current_frac = None;
                    }

                    if let (Some(start), Some(current)) =
                        (state.drag_start_frac, state.drag_current_frac)
                    {
                        let x0 = rect.left() + start.min(current) * rect.width();
                        let x1 = rect.left() + start.max(current) * rect.width();
                        painter.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(x0, rect.top()),
                                egui::pos2(x1, rect.bottom()),
                            ),
                            0.0,
                            theme::with_alpha(
                                theme::TIMELINE_SELECTION_RGB,
                                theme::TIMELINE_SELECTION_DRAG_ALPHA,
                            ),
                        );
                    }
                    if let Some(selection) = &state.selection {
                        let f0 =
                            marker_fraction(selection.start, live_edge, sample_rate, window_secs);
                        let f1 =
                            marker_fraction(selection.end, live_edge, sample_rate, window_secs);
                        painter.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(rect.left() + f0 * rect.width(), rect.top()),
                                egui::pos2(rect.left() + f1 * rect.width(), rect.bottom()),
                            ),
                            0.0,
                            theme::with_alpha(
                                theme::TIMELINE_SELECTION_RGB,
                                theme::TIMELINE_SELECTION_COMMITTED_ALPHA,
                            ),
                        );
                    }

                    if state.drag_start_frac.is_none() {
                        if let Some(pos) = response.hover_pos() {
                            let fraction = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                            let cross_x = rect.left() + fraction * rect.width();
                            painter.line_segment(
                                [
                                    egui::pos2(cross_x, rect.top()),
                                    egui::pos2(cross_x, rect.bottom()),
                                ],
                                egui::Stroke::new(1.0_f32, theme::TIMELINE_CROSSHAIR_LINE),
                            );
                            let crosshair = crosshair_at(
                                fraction,
                                &columns,
                                &fd_points,
                                live_edge,
                                sample_rate,
                                window_secs,
                            );
                            let mut label = crosshair.time_label;
                            if let Some(db) = crosshair.level_db {
                                label.push_str(&format!("  {db:.1} dB"));
                            }
                            if let Some(fd) = crosshair.fd_score {
                                label.push_str(&format!("  FD {fd:.0}"));
                            }
                            let label_width = 8.0 + label.len() as f32 * 6.0;
                            let label_x = (cross_x + 6.0)
                                .min(rect.right() - label_width)
                                .max(rect.left());
                            let label_pos = egui::pos2(label_x, rect.top() + 4.0);
                            painter.rect_filled(
                                egui::Rect::from_min_size(label_pos, egui::vec2(label_width, 14.0)),
                                2.0,
                                theme::TIMELINE_CROSSHAIR_LABEL_BG,
                            );
                            painter.text(
                                label_pos + egui::vec2(3.0, 1.0),
                                egui::Align2::LEFT_TOP,
                                label,
                                theme::mono(10.0),
                                theme::TIMELINE_ON_DARK,
                            );
                        }
                    }

                    ui.add_space(lane_gap);

                    // FD lane — no threshold line (client mode has no local
                    // `AlertThresholds`; the mirror doesn't carry per-channel
                    // config yet, spec/05 §5.3's "skip cleanly what the
                    // mirror lacks").
                    let (fd_rect, _fd_response) = ui.allocate_exact_size(
                        egui::vec2(total_size.x, fd_lane_height),
                        egui::Sense::hover(),
                    );
                    let painter = ui.painter();
                    painter.rect_filled(fd_rect, 2.0, theme::TIMELINE_SUBLANE_BG);
                    let fd_width_px = fd_rect.width().round().max(1.0) as usize;
                    fd_amplitudes(&fd_points, fd_width_px, &mut fd_amps);
                    let fd_count = fd_amps.len().max(1) as f32;
                    let fd_stroke = egui::Stroke::new(1.0_f32, theme::AMBER_ADVISORY);
                    for (i, &amp) in fd_amps.iter().enumerate() {
                        let height = (amp / 100.0).clamp(0.0, 1.0) * fd_rect.height();
                        if height <= 0.0 {
                            continue;
                        }
                        let x = fd_rect.left() + (i as f32 + 0.5) * fd_rect.width() / fd_count;
                        painter.line_segment(
                            [
                                egui::pos2(x, fd_rect.bottom()),
                                egui::pos2(x, fd_rect.bottom() - height),
                            ],
                            fd_stroke,
                        );
                    }
                    painter.text(
                        egui::pos2(fd_rect.left() + 3.0, fd_rect.top() + 2.0),
                        egui::Align2::LEFT_TOP,
                        "100",
                        theme::mono(9.0),
                        theme::TIMELINE_LANE_LABEL,
                    );
                    painter.text(
                        egui::pos2(fd_rect.left() + 3.0, fd_rect.bottom() - 2.0),
                        egui::Align2::LEFT_BOTTOM,
                        "0",
                        theme::mono(9.0),
                        theme::TIMELINE_LANE_LABEL,
                    );
                    if let (Some(start), Some(current)) =
                        (state.drag_start_frac, state.drag_current_frac)
                    {
                        let x0 = fd_rect.left() + start.min(current) * fd_rect.width();
                        let x1 = fd_rect.left() + start.max(current) * fd_rect.width();
                        painter.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(x0, fd_rect.top()),
                                egui::pos2(x1, fd_rect.bottom()),
                            ),
                            0.0,
                            theme::with_alpha(
                                theme::TIMELINE_SELECTION_RGB,
                                theme::TIMELINE_SELECTION_DRAG_ALPHA,
                            ),
                        );
                    }
                    if let Some(selection) = &state.selection {
                        let f0 =
                            marker_fraction(selection.start, live_edge, sample_rate, window_secs);
                        let f1 =
                            marker_fraction(selection.end, live_edge, sample_rate, window_secs);
                        painter.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(fd_rect.left() + f0 * fd_rect.width(), fd_rect.top()),
                                egui::pos2(fd_rect.left() + f1 * fd_rect.width(), fd_rect.bottom()),
                            ),
                            0.0,
                            theme::with_alpha(
                                theme::TIMELINE_SELECTION_RGB,
                                theme::TIMELINE_SELECTION_COMMITTED_ALPHA,
                            ),
                        );
                    }

                    ui.add_space(lane_gap);

                    // RF lane (TODO M5.4) — identical painting to server
                    // mode's own, fed from `rf_history` (already sourced
                    // from `ClientSession::network_telemetry` above,
                    // spec/05 §5.2's client-mode parity).
                    let (rf_rect, _rf_response) = ui.allocate_exact_size(
                        egui::vec2(total_size.x, rf_lane_height),
                        egui::Sense::hover(),
                    );
                    // Live clock: "pause the ring" is server-mode only (it
                    // needs the local `ReplayStore`), so a client's RF lane
                    // never has a frozen history to pin.
                    //
                    // No threshold rule: a client has no resolved
                    // `AlertThresholds` (the FD lane in this same window
                    // omits its own threshold line for the same reason), and
                    // drawing the local defaults would state the *server's*
                    // alert boundary wrongly.
                    paint_rf_lane(
                        ui.painter(),
                        rf_rect,
                        &rf_history,
                        window_secs,
                        Instant::now(),
                        None,
                    );

                    timeline_drag
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(channel, state);
                });
            },
        );
    }
}

/// Closing the app window with audio still running is a clean exit too, so
/// spec/02 §2.3's delete-unless-pinned must apply there just like the Stop
/// button — without this, quitting mid-session stranded ring files in the
/// temp dir regardless of pinning. `stop_audio` is a no-op when nothing is
/// running, and drop happens on the UI thread (the same thread every other
/// `stop_audio` call runs on).
impl Drop for MictraceApp {
    fn drop(&mut self) {
        // Detach the audio session (if any), then shut the server down
        // (TODO M4.20: the server outlives sessions, so `stop_audio` no
        // longer does it).
        self.stop_audio();
        self.stop_network_server();
        // Client-mode output stream (TODO M4.8) — `self.client_session`'s
        // own `Drop` impl tears the connection down on the very next line
        // (a field drop, automatic), but the `cpal` stream itself lives in
        // `client_output`'s thread-local, not on `self`, so it needs its
        // own explicit teardown call the same way `stop_audio` above
        // explicitly tears down `capture`'s.
        if self.client_output_open {
            mictrace_server::client_output::stop_all_on_this_thread();
        }
    }
}

/// Paints the Big LTC Window's contents (spec/05 §5.5): a thin control row
/// (close, always-on-top, fps/DF badge, lock/freewheel readout) over a
/// giant seven-segment `HH:MM:SS:FF` that fills whatever's left of the
/// viewport. Free function (not a `MictraceApp` method) since the deferred
/// viewport's closure only has owned clones to work with, same reason
/// `show_waveform_windows`'s own per-window painting stays inline in its
/// closure rather than calling back into `&mut self`.
fn paint_big_ltc(
    ui: &mut egui::Ui,
    vm: crate::ltc_window::LtcReadoutVm,
    pending: &Arc<Mutex<Vec<UiCommand>>>,
    always_on_top: &Arc<AtomicBool>,
) {
    ui.horizontal(|ui| {
        if ui.small_button("✕").on_hover_text("Close").clicked() {
            pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(UiCommand::CloseBigLtcWindow);
            ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
        }
        let mut on_top = always_on_top.load(Ordering::Relaxed);
        if ui.checkbox(&mut on_top, "Always on top").changed() {
            always_on_top.store(on_top, Ordering::Relaxed);
        }
        ui.add_space(12.0);
        ui.colored_label(
            theme::LTC_FPS_LABEL,
            format!(
                "{} fps{}",
                vm.fps_label,
                if vm.drop_frame { " DF" } else { "" }
            ),
        );
        match &vm.state {
            LtcReadoutState::NoSignal => {
                ui.colored_label(theme::LTC_NO_SIGNAL_LABEL, "NO LTC SIGNAL");
            }
            LtcReadoutState::Locked => {
                ui.colored_label(theme::LIVE_GREEN, "LOCK");
            }
            LtcReadoutState::Freewheel { age_label } => {
                ui.colored_label(theme::AMBER_ADVISORY, format!("FREE {age_label}"));
            }
        }
        // The rest of the header strip — i.e. exactly where an operator
        // reaches for a titlebar that isn't there. Allocated *after* the
        // controls above so it only ever covers the leftover space and
        // can't contend with them for the pointer.
        start_drag_on(ui, ui.available_rect_before_wrap());
    });

    // spec/05 §5.5: "freewheel shows dimmed digits" — same digit glyphs,
    // just a dimmer on-color (and a dimmer off-color, so unlit segments
    // don't suddenly read brighter than the lit ones).
    let (on_color, off_color) = match &vm.state {
        LtcReadoutState::NoSignal => (theme::LTC_SEG_NO_SIGNAL_ON, theme::LTC_SEG_NO_SIGNAL_OFF),
        LtcReadoutState::Locked => (theme::LTC_SEG_LOCKED_ON, theme::LTC_SEG_LOCKED_OFF),
        LtcReadoutState::Freewheel { .. } => {
            (theme::LTC_SEG_FREEWHEEL_ON, theme::LTC_SEG_FREEWHEEL_OFF)
        }
    };

    let rect = ui.available_rect_before_wrap();
    // The clock face is the window's own drag handle (X.52). This viewport
    // is deliberately undecorated (spec/05 §5.5, see the `with_decorations`
    // note at its `show_viewport_deferred`), which leaves nothing for the
    // OS to move it by — so before this it opened wherever the window
    // manager first put it and stayed there for good, which is useless for
    // a window whose whole job is to be dragged onto the projector display.
    start_drag_on(ui, rect);
    paint_seven_segment_clock(ui.painter(), rect, &vm.digits, on_color, off_color);
}

/// Claims `rect` as a window-drag handle: dragging it moves the whole
/// undecorated viewport, and hovering it says so with a grab cursor.
///
/// `ViewportCommand::StartDrag` hands the drag to the window manager, which
/// then owns it until the button is released — so there's no per-frame
/// delta to apply here, and no way for our idea of the position to drift
/// from the real one. egui's own contract is that the button "should be
/// pressed immediately before", which `drag_started_by` satisfies.
fn start_drag_on(ui: &mut egui::Ui, rect: egui::Rect) -> egui::Response {
    let response = ui
        .allocate_rect(rect, egui::Sense::click_and_drag())
        .on_hover_cursor(egui::CursorIcon::Grab);
    if response.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    response
}

/// Draws `text` (digits, `:` separators, `-` placeholders — anything
/// `crate::ltc_window::digit_segments` recognizes) as scaling seven-segment
/// glyphs centered in `rect`, sized to fill whichever of `rect`'s width or
/// height is the tighter constraint (spec/05 §5.5: "font scales to
/// window"). Unlit segments still paint in `off_color` rather than being
/// skipped, so digits read as a real seven-segment display (all-segments
/// visible, only some lit) instead of bare line strokes.
fn paint_seven_segment_clock(
    painter: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    on_color: egui::Color32,
    off_color: egui::Color32,
) {
    const DIGIT_W_FRAC: f32 = 0.62;
    const COLON_W_FRAC: f32 = 0.34;
    const GAP_FRAC: f32 = 0.22;
    // Leaves a little top/bottom margin instead of touching the rect edges.
    const HEIGHT_MARGIN_FRAC: f32 = 0.86;

    let n_chars = text.chars().count();
    if n_chars == 0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let content_units: f32 = text
        .chars()
        .map(|c| if c == ':' { COLON_W_FRAC } else { DIGIT_W_FRAC })
        .sum::<f32>()
        + GAP_FRAC * (n_chars.saturating_sub(1)) as f32;

    let h_by_height = rect.height() * HEIGHT_MARGIN_FRAC;
    let h_by_width = if content_units > 0.0 {
        rect.width() / content_units
    } else {
        h_by_height
    };
    let h = h_by_height.min(h_by_width).max(1.0);
    let total_w = content_units * h;

    let mut x = rect.center().x - total_w / 2.0;
    let top = rect.center().y - h / 2.0;

    for c in text.chars() {
        if c == ':' {
            let w = COLON_W_FRAC * h;
            let cx = x + w / 2.0;
            let r = h * 0.05;
            painter.circle_filled(egui::pos2(cx, top + h * 0.30), r, on_color);
            painter.circle_filled(egui::pos2(cx, top + h * 0.70), r, on_color);
            x += w + GAP_FRAC * h;
            continue;
        }
        let w = DIGIT_W_FRAC * h;
        if let Some(active) = digit_segments(c) {
            let stroke_w = h * 0.09;
            let origin = egui::pos2(x, top);
            for (i, &(x1, y1, x2, y2)) in SEGMENT_ENDPOINTS.iter().enumerate() {
                let color = if active[i] { on_color } else { off_color };
                let p1 = origin + egui::vec2(x1 * w, y1 * h);
                let p2 = origin + egui::vec2(x2 * w, y2 * h);
                painter.line_segment([p1, p2], egui::Stroke::new(stroke_w, color));
            }
        }
        x += w + GAP_FRAC * h;
    }
}

impl eframe::App for MictraceApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_root(ui);
    }
}

impl MictraceApp {
    /// Dispatches one menu click (`app_menu.rs`), the same actions whether it
    /// came from a native `muda` click (macOS/Windows, via
    /// [`Self::render_root`]'s `poll()` loop) or an in-window button
    /// (everywhere else, via its `ui()` call) — one match instead of the
    /// native/fallback pair this module used to carry.
    fn handle_menu_action(&mut self, action: crate::app_menu::MenuAction) {
        use crate::app_menu::MenuAction;
        match action {
            MenuAction::New => self.new_show(),
            MenuAction::Open => self.open_show(),
            MenuAction::Save => self.save_show(),
            MenuAction::SaveAs => self.save_show_as(),
            MenuAction::About => self.show_about = true,
            // Opens, never toggles — see the item's own comment in
            // `app_menu.rs`. Assigning `true` when it's already open is a
            // deliberate no-op rather than a close: the toolbar's ⚙ cog and
            // the window's own close button are what close it.
            MenuAction::Settings => self.show_settings = true,
            // Server-mode-only, same as the old toolbar's "Patch" button —
            // `sync_menu_state` (below) disables this item in client mode,
            // so this arm is a cheap belt-and-braces check rather than the
            // only thing standing between a client and a window with
            // nothing behind it.
            MenuAction::PatchEditor => {
                if !self.client_mode_active() {
                    self.show_patch_editor = !self.show_patch_editor;
                }
            }
            // Not a plain toggle: today's `open_actor_library` also
            // populates the window's draft state from the actor library, so
            // opening and closing aren't symmetric the way every other item
            // here is — preserved exactly from the old toolbar button.
            // Server-mode-only, same belt-and-braces reasoning as
            // `PatchEditor` above; `sync_menu_state` is what actually keeps
            // a client from reaching this in the first place.
            MenuAction::ActorLibrary => {
                if !self.client_mode_active() {
                    if self.show_actor_library {
                        self.show_actor_library = false;
                    } else {
                        self.open_actor_library(None);
                    }
                }
            }
            MenuAction::Groups => {
                if !self.client_mode_active() {
                    self.show_groups_panel = !self.show_groups_panel;
                }
            }
            MenuAction::Notebook => {
                self.show_notebook_panel = !self.show_notebook_panel;
            }
            MenuAction::Connect => {
                self.show_connect_window = !self.show_connect_window;
            }
            MenuAction::Diagnostics => {
                self.show_diagnostics = !self.show_diagnostics;
            }
            MenuAction::SetupWizard => {
                self.open_setup_wizard();
            }
        }
    }

    /// Reflects this frame's `show_*` state onto the menu's check marks and
    /// Patch Editor/Actors/Groups' enabled state — see
    /// `egui_appmenu::AppMenu::set_checked`/`set_enabled`'s doc comments.
    /// Called every frame, unconditionally, right after handling this
    /// frame's clicks: cheap (six `set_checked` calls plus three
    /// `set_enabled`s), and simpler than trying to call it only on the
    /// frames something actually changed. On the native backends this
    /// updates the check marks immediately; on the in-window fallback
    /// backend it's what the *next* frame's `ui()` draws from.
    fn sync_menu_state(&mut self) {
        use crate::app_menu::MenuAction;
        let client_mode = self.client_mode_active();
        self.menu
            .set_checked(&MenuAction::PatchEditor, self.show_patch_editor);
        self.menu
            .set_checked(&MenuAction::ActorLibrary, self.show_actor_library);
        self.menu
            .set_checked(&MenuAction::Groups, self.show_groups_panel);
        self.menu
            .set_checked(&MenuAction::Notebook, self.show_notebook_panel);
        self.menu
            .set_checked(&MenuAction::Connect, self.show_connect_window);
        self.menu
            .set_checked(&MenuAction::Diagnostics, self.show_diagnostics);
        self.menu
            .set_enabled(&MenuAction::PatchEditor, !client_mode);
        self.menu
            .set_enabled(&MenuAction::ActorLibrary, !client_mode);
        self.menu.set_enabled(&MenuAction::Groups, !client_mode);
    }

    /// The whole per-frame UI, split off [`eframe::App::ui`] so tests can
    /// drive it against a bare `egui::Context` (`Context::run_ui`) — the
    /// `eframe::Frame` that trait method also takes is unused here and can't
    /// be constructed outside `eframe`.
    fn render_root(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        // First-run setup wizard (spec/05 §5.13, TODO X.48): a full-window
        // takeover, so when it's active this is the *entire* frame — no
        // menu bar, toolbar, grid, or any of the deferred-viewport blocks
        // below get a chance to run. Kept to a single, obvious early
        // return right at the top of this function rather than threading
        // an `if !wizard_active` guard through everything below it.
        //
        // That also means the per-frame pump run below (inbound client
        // commands, alert evaluation, network state publishing, …) pauses
        // for as long as the wizard is up. On the first-run path there is
        // nothing live to pump; on the reopened-mid-show path (Window →
        // Setup wizard…) the session's own threads (capture, engine, QUIC)
        // keep running and everything UI-applied simply resumes on the
        // first frame after the wizard closes — a documented spec/05 §5.13
        // trade-off, chosen over teaching the wizard which subset of the
        // pumps is safe to run without the grid's own frame machinery.
        // The two edits the wizard *can* make that a live session must see
        // immediately (patch and output-routing changes in its embedded
        // patch editor) apply/broadcast themselves inline instead of
        // waiting on the paused pump — see `wizard_show_server_io`.
        //
        // `egui_appmenu`'s native backends (macOS/Windows) still drain (and
        // discard) menu events while the wizard is up, rather than skipping
        // `poll()` entirely: `muda` queues clicks on its own dispatch thread
        // regardless of whether this function is reading them, so a stray
        // click on a now-invisible menu item must not sit in that queue and
        // fire the moment the wizard closes. There is nothing to *act on*
        // here either way — the app menu's Quit never reaches `MenuAction`
        // at all (`MenuAction`'s own doc comment), and every other item just
        // opens a window the wizard is already covering. On the in-window
        // fallback backend `poll()` never yields anything (see
        // `egui_appmenu::AppMenu::poll`'s doc comment) since this function
        // returns before ever calling `ui()`, so the loop below is a no-op
        // there.
        if self.setup_wizard.is_some() {
            while self.menu.poll().is_some() {}
            self.render_setup_wizard(ui);
            return;
        }

        // The app menu (`app_menu.rs`) — native via `muda` on macOS/Windows
        // (drawn by the OS, nothing to render here), an in-window
        // `egui::MenuBar` everywhere else. Same three steps regardless of
        // which: draw (fallback backend only) and collect this frame's
        // clicks, dispatch them, then push this frame's `show_*` state back
        // onto the menu's check marks/enabled state for the next click (or,
        // on the native backends, right now).
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let menu_actions = egui::Panel::top("menu_bar")
            .show(ui, |ui| self.menu.ui(ui))
            .inner;
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        for action in menu_actions {
            self.handle_menu_action(action);
        }
        // Same actions, dispatched from the native menu bar's click events
        // instead of in-window buttons. Drained to empty rather than
        // one-per-frame: the queue is fed by `muda`'s dispatch, which can
        // land several clicks between two frames (the frame that services
        // them is one this same handler requested), and leaving the rest
        // for later frames would reinstate a smaller version of the lag
        // this queue exists to remove. No `Quit` action ever arrives here:
        // the app menu's native Quit item terminates the process directly,
        // without ever reaching this event loop.
        while let Some(action) = self.menu.poll() {
            self.handle_menu_action(action);
        }
        self.poll_save_as(&ctx);
        self.sync_menu_state();
        // `mic_check_mode` remaps Space/`a`/Escape while the Mic Check
        // overlay is up (spec/05 §5.6's keyboard, TODO M5.10) — read before
        // the `ctx.input` closure since `self` can't be borrowed inside it.
        let mic_check_mode = self.mic_check_mode;
        ctx.input(|i| {
            for event in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                {
                    if let Some(cmd) = command_for_key(*key, *modifiers, mic_check_mode) {
                        // Deferred: mutating self inside `ctx.input` would double-borrow.
                        self.pending_command = Some(cmd);
                    }
                }
            }
        });
        if let Some(cmd) = self.pending_command.take() {
            self.handle_command(cmd);
        }
        // Commands queued by a waveform window's closure (scrub clicks,
        // its Play/Pause/LIVE/Export buttons) — see `pending_ui_commands`'s
        // doc comment. Drained in FIFO order, same as a scrub click's
        // solo-then-seek pair needs to land in that order.
        let queued_commands: Vec<UiCommand> = std::mem::take(
            &mut *self
                .pending_ui_commands
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for cmd in queued_commands {
            self.handle_command(cmd);
        }
        // The scrub window's Export Save-As dialog result (see
        // `pending_channel_export`'s doc comment) — a plain `Option` slot
        // rather than a queued command since at most one dialog can be open
        // at a time.
        let channel_export = self
            .pending_channel_export
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some((channel, path)) = channel_export {
            self.export_channel_to(channel, path);
        }
        // The Timeline window's drag-select "Export selection" Save-As
        // dialog result (see `pending_range_export`'s doc comment) — same
        // single-slot shape as `pending_channel_export`, just carrying an
        // explicit range.
        let range_export = self
            .pending_range_export
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some((channel, range, path)) = range_export {
            self.export_channel_range_to(channel, range, path);
        }
        // Commands a deferred viewport (Timeline "Create mark", Patch Editor
        // channel rename) queued this frame (see `pending_server_commands`'s
        // doc comment) — dispatched through the identical command path
        // (spec/04 §4.6, TODO M4.5).
        self.apply_pending_server_commands();
        // The client-mode Timeline window's "Mark as fault" button (spec/03
        // §3.2, TODO M4.14) — see `pending_client_commands`'s doc comment.
        self.apply_pending_client_commands();
        // The client-mode Timeline window's "Export selection…" button
        // (spec/05 §5.3, TODO M4.15) — polls for replies to whatever
        // `Command::RequestReplay`s that button's queued this session, see
        // `pending_client_replay_export`'s doc comment.
        self.apply_pending_client_replay_exports();
        self.send_ready_actor_photos();
        // The Patch Editor's device-input <-> channel mapping edits (no
        // `Command` exists for those — `pending_patch_broadcast`'s doc
        // comment) broadcast directly.
        self.apply_pending_patch_broadcast();
        // Commands a connected client sent this frame (spec/04 §4.6, TODO
        // M4.5) — dispatched through the identical command path.
        self.drain_inbound_commands();
        self.drain_inbound_osc_events();
        // Settings→Network's Revoke/permission-edit/Cancel-pending clicks
        // (see `pending_network_actions`'s doc comment).
        self.apply_pending_network_actions();
        // Settings→Telemetry's add/edit/remove-source and set-binding
        // clicks (see `pending_telemetry_actions`'s doc comment).
        self.apply_pending_telemetry_actions();
        // Settings→Audio's "Active input channels" Apply click (see
        // `pending_channel_resize`'s doc comment).
        self.apply_pending_channel_resize();
        // The Connect window's Connect/SubmitPairingCode/Disconnect clicks
        // (see `pending_connect_actions`'s doc comment).
        self.apply_pending_connect_actions();
        // The Groups/Notebook windows' create/rename/recolor/… and
        // add-note/clear-filters clicks (see `pending_group_actions`/
        // `pending_notebook_actions`'s doc comments).
        self.apply_pending_group_actions();
        self.apply_pending_notebook_actions();
        // `--connect=<host[:port]>` (TODO M4.8) -- a no-op after the first
        // frame it ever runs on (`pending_cli_connect` is `take()`n).
        self.apply_cli_connect();
        // Opens/closes the client-mode cpal output stream to track
        // `self.client_session`'s live state (TODO M4.8).
        self.poll_client_output();
        // Extrapolates the client-mode replay-transport mirror's cursor
        // between wire commands (spec/03 §3.2, TODO M4.14) — see
        // `advance_client_transport`'s doc comment.
        self.advance_client_transport();
        self.poll_latency_test();
        if self.latency_test_requested.swap(false, Ordering::Relaxed) {
            self.run_latency_test();
        }
        self.poll_audio_start();
        // Occupancy peak/sparkline sampling (TODO X.38): must run every
        // frame regardless of whether the Diagnostics panel is open, same
        // reasoning as `evaluate_alerts` just below — otherwise the peak
        // high-water mark and the ~20-minute history both go dead for the
        // entire time the panel happens to be closed. Internally throttled
        // to `DIAGNOSTICS_REFRESH_INTERVAL`, so calling this every frame is
        // cheap.
        self.refresh_occupancy_stats();
        // Alert evaluation (spec/04 §4.3, M3.9's engine wired to a live
        // source by M3.12): must run every frame regardless of whether the
        // alerts sidebar is even open — card tinting (§5.2) and the local
        // sound cue both depend on it.
        self.evaluate_alerts();
        // Live LTC reading (spec/02 §2.6): latest-wins snapshot like the
        // meters, feeding the transport-strip readout + Big LTC window —
        // server mode from the tick thread's decoder, client mode from the
        // control stream's `Event::Ltc` mirror (spec/03 §3.3), same mode
        // branch as `snapshot_active_telemetry`.
        self.ltc_frame = if self.client_mode_active() {
            self.client_session
                .as_ref()
                .and_then(|s| s.network_ltc().snapshot())
                .and_then(ltc_frame_from_proto)
        } else {
            self.audio.as_ref().and_then(|a| a.ltc.snapshot())
        };
        // Publishes this frame's canonical state to the network layer and,
        // on its own cadence, the state-hash desync check (spec/03, TODO
        // M4.5).
        self.publish_network_state();
        // Autosave (spec/01 §Persistence): internally throttled like
        // `refresh_occupancy_stats` above. While a change is waiting out
        // the 2 s debounce, keep frames coming — with no session running
        // egui otherwise sleeps after the last input event, and the save
        // would sit unfired until the operator next touched something.
        if self.poll_autosave_at(Instant::now()) {
            ui.ctx().request_repaint_after(AUTOSAVE_CHECK_INTERVAL / 2);
        }

        // TODO M4.8: client mode ("driven by whether an active
        // `ClientSession` exists," `client_mode_active`'s doc comment)
        // renders every engine-fed view from the network stores instead of
        // the local `AudioSession` — the sidebar alerts panel and the
        // channel-grid cards below both branch on it; everything else in
        // this function (Settings/Diagnostics/Connect-window viewports,
        // keyboard handling) stays shared between both modes.
        let client_mode = self.client_mode_active();
        // Snapshotted exactly once per frame here (`telemetry_now`'s own
        // field doc comment on the snapshot-once discipline this restores)
        // — the cards below, the Timeline RF history feed
        // (`show_waveform_windows`/`show_network_waveform_window`), and
        // Settings→Telemetry's live probe all read this same frame's value
        // instead of each locking+cloning the active holder separately.
        self.telemetry_now = self.snapshot_active_telemetry();
        // spec/08 §8.6, spec/05 §5.1/§5.8: the `[Contribute…]` dialog is
        // its own deferred OS viewport, so (like Groups/Notebook below) it
        // doesn't need docking into `ui` — ordering here is irrelevant.
        // Rendered once per frame regardless of client/server mode
        // (`render_contribute_dialog` is a no-op unless a session actually
        // opened it, and opening it is server-mode-only, see
        // `alerts_panel::AlertRowVm::contribute_allowed`'s doc comment).
        let contribute_dialog_ctx = ui.ctx().clone();
        self.render_contribute_dialog(&contribute_dialog_ctx);
        // Groups/Notebook windows (spec/05 §5.1, TODO M5.9/M5.11) — deferred
        // viewports like the Actor Library/Diagnostics windows, so (unlike
        // the alerts sidebar below) they don't need to be docked into `ui`
        // before the central panel; ordering here is irrelevant. Notebook
        // works in both modes (`render_notebook_panel`'s own doc comment);
        // Groups is server-mode-only (`render_groups_panel`'s own doc
        // comment).
        self.render_notebook_panel(&ctx);
        if !client_mode {
            self.render_groups_panel(&ctx);
        }
        // Docked before the central panel so it claims its slice of `ui`
        // first (spec/05 §5.1's sidebar is part of the Main Window, not a
        // separate viewport — see `render_alerts_panel`'s doc comment).
        let (alert_badge, cards) = if client_mode {
            let network_alerts = self.render_network_alerts_panel(ui);
            let alert_badge = network_alerts
                .iter()
                .filter(|e| matches!(e.status, mictrace_proto::AlertStatus::Active))
                .count();
            let alert_tints = alerts_panel::network_card_tints(&network_alerts);
            let mirror = self.client_session.as_ref().and_then(|s| s.mirror());
            self.sync_osc_from_mirror(mirror.as_ref());
            let channels = mirror
                .as_ref()
                .map(|m| m.snapshot.channels.clone())
                .unwrap_or_default();
            let meters = self
                .client_session
                .as_ref()
                .and_then(|s| s.network_meters().snapshot());
            let (estimated_now, sample_rate) = self
                .client_session
                .as_ref()
                .map(|session| {
                    let sample_rate = match session.state() {
                        mictrace_server::net::client_session::ClientSessionState::Connected {
                            sample_rate,
                            ..
                        } => sample_rate,
                        _ => 48_000,
                    };
                    (
                        session.clock_sync().server_clock_now_live(sample_rate),
                        sample_rate,
                    )
                })
                .unwrap_or((None, 48_000));
            // Server mode's card telemetry rows come off `LatestTelemetry`
            // (`AudioSession`'s own field); client mode joins the same wire
            // `TelemetryUpdate` shape from `ClientSession::network_telemetry`
            // (spec/05 §5.2's client-mode card parity, extended to
            // telemetry — `viewmodel::join_channel_telemetry`'s doc
            // comment). Both read `self.telemetry_now`, this frame's
            // already-snapshotted active holder, rather than re-snapshotting
            // it themselves.
            // Groups (spec/04 §4.1, TODO M5.9) are wire-synced (unlike
            // Snapshots), so a client's own mirror already has them — group
            // colors render identically in both modes.
            let network_groups = mirror
                .as_ref()
                .map(|m| m.snapshot.groups.clone())
                .unwrap_or_default();
            // Which telemetry layout each card uses (spec/05 §5.2) comes off
            // the mirror's own source list, the same wire-synced state group
            // colours above come from — so a card's strip is identical in
            // both modes without the client needing its own config.
            let telemetry_profiles = mirror
                .as_ref()
                .map(|m| crate::viewmodel::profiles_from_entries(&m.snapshot.telemetry_sources))
                .unwrap_or_default();
            let cards = build_network_channel_cards(
                &channels,
                meters.as_ref(),
                estimated_now,
                sample_rate,
                &self.selection,
                &alert_tints,
                &self.telemetry_now,
                &telemetry_profiles,
                &network_groups,
            );
            (alert_badge, cards)
        } else {
            let meters = self
                .audio
                .as_ref()
                .map(|a| a.meters.snapshot())
                .unwrap_or_default();
            // Actor-edit modal (spec/05 §5.2's card context menu "Edit
            // actor…", TODO M5.11) — renders as an ordinary `egui::Window`
            // over the main viewport, not a deferred viewport, so it can
            // call `&mut self` methods directly on Save/Cancel.
            self.render_actor_edit_modal(&ctx);
            let open_alerts = self.render_alerts_panel(ui);
            let alert_badge = alerts_panel::badge_count(open_alerts.iter());
            let alert_tints = alerts_panel::card_tints(open_alerts.iter());
            let cards = {
                let channels_guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
                let groups_guard = self.groups.lock().unwrap_or_else(|p| p.into_inner());
                let library_guard = self.actor_library.lock().unwrap_or_else(|p| p.into_inner());
                let telemetry_profiles = crate::viewmodel::profiles_from_configs(
                    &self
                        .telemetry_sources
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()),
                );
                build_channel_cards(
                    &channels_guard,
                    &meters,
                    &self.selection,
                    &alert_tints,
                    &self.telemetry_now,
                    &telemetry_profiles,
                    &groups_guard,
                    &library_guard,
                )
            };
            (alert_badge, cards)
        };

        // The main content goes into a child `Ui` carrying an *explicit* id,
        // rather than straight into `ui` (see
        // `opening_a_sidebar_does_not_renumber_widget_ids`).
        //
        // egui seeds every auto-generated widget id under a `Ui` from that
        // `Ui`'s *unique* id, and a child's unique id is
        // `parent_id.with(salt).with(parent's auto-id counter)` — so it moves
        // whenever the parent hands out a different number of child ids
        // first. The sidebars above (Groups/Notebook/Alerts) dock into this
        // same `ui` and each takes one when — and only when — it's open, so a
        // `CentralPanel` docked plainly here would renumber every widget
        // inside it (each toolbar button, the channel grid's `ScrollArea`,
        // every text field) on every sidebar toggle. That drops the egui
        // state keyed on those ids — grid scroll offset, in-progress text
        // edits, the press you're in the middle of — and, in debug builds,
        // paints a 2 px red rect over every widget that kept its position
        // across the change (`Style::debug.warn_if_rect_changes_id`, on by
        // default under `debug_assertions`): the red flash the toolbar used
        // to give when Alerts or Notebook was pressed. `UiBuilder::id` sets
        // both halves of the child's id outright, so nothing about it depends
        // on what docked before it. A salt (`id_salt`) is *not* enough here —
        // that only fixes the stable half, and the auto-id seed comes off the
        // unique one.
        let mut central =
            ui.new_child(egui::UiBuilder::new().id(egui::Id::new("mictrace-main-central")));
        egui::CentralPanel::default().show(&mut central, |ui| {
            // ---- Toolbar (spec/05 §5.1's transport strip, in the row that
            // survived M2.7's "the always-visible strip crowded the channel
            // grid" revision).
            //
            // This used to be a single flat run of eleven identically-styled
            // buttons — Start audio beside Notebook beside Big LTC — plus an
            // `ui.heading("mictrace")` above it and an `ui.label("Channel
            // grid")` below it. Three rows of window chrome, none of which
            // told an operator anything: the window is already titled
            // "mictrace", and the grid filling the screen is self-evidently
            // the channel grid.
            //
            // The row is now ordered by *how often a hand lands on it*, in
            // three groups separated by rules:
            //   1. transport — the session itself, and Solo, which changes
            //      what every click in the grid does
            //   2. view      — mic check, grid density
            //   3. status    — Alerts, the ⚙ Settings cog, and the LTC
            //      readout, pushed to the right edge
            // Only stateful controls carry colour (armed Solo, active Mic
            // check, non-zero Alerts), so the one lit thing in the row is
            // always the thing that is currently true.
            //
            // Group 3 used to be six buttons wider — Groups, Notebook,
            // Actors, Patch, Connect and Diagnostics all lived here, on the
            // reasoning that they're "opened once at setup and then left
            // alone" (still true) and so belong furthest from the hand.
            // TODO X.46 moved all six into the menu bar instead (Show/Window
            // — `app_menu.rs`, native via `muda` on macOS/Windows, an
            // in-window egui bar on other platforms): the menu bar *is* "furthest
            // from the hand", more so than a toolbar corner, and unlike a row
            // of text buttons it can show which of the six are currently open
            // with a check mark instead of relying on the operator's memory.
            // Settings alone stays in the toolbar, because "furthest from the
            // hand" was never really true of it — device swaps and alert
            // threshold tweaks happen mid-show too — but a text button next
            // to Alerts read as one more thing crowding the strip, so it
            // shrank to the ⚙ cog (`settings_button`) instead of moving.
            ui.horizontal(|ui| {
                // -- Group 1: transport ------------------------------------
                if client_mode {
                    // TODO M4.8's "one mode at a time": Start/Stop is
                    // server-mode-only while a client connection is live —
                    // disabled (not hidden) with a reason, the convention
                    // `start_audio`'s own refusal uses.
                    ui.add_enabled(false, egui::Button::new("Start audio"))
                        .on_disabled_hover_text(
                            "Disconnect the client session first (Connect window) — one mode at \
                             a time.",
                        );
                } else if self.audio.is_some() {
                    if start_stop_button(ui, "Stop audio", theme::DANGER).clicked() {
                        self.stop_audio();
                    }
                } else if self.pending_audio_start.is_some() {
                    // Replay-ring build in flight (`AudioStartState`) — a
                    // disabled label rather than a live button, so a
                    // double-click can't race `start_audio`'s own guard.
                    ui.add_enabled(false, egui::Button::new("Starting…"));
                } else if start_stop_button(ui, "Start audio", theme::OK).clicked() {
                    self.start_audio();
                }

                // Grid Solo mode toggle (spec/05 §5.2 rev. 2026-07-17, §5.4):
                // arms whether a plain card click toggles listen or opens the
                // Timeline Window. Renders in both modes as of TODO M4.13 —
                // `show_network_card` has the same armed/disarmed
                // distinction to arm, so hiding it on a client would leave no
                // way to reach "disarmed click opens the Timeline Window".
                //
                // Armed state must be unmistakable (spec/05 §5.2: "in a
                // live-show context, an armed mode changes what a stray click
                // does to the operator's ears") — `solo_button` fills with
                // the same amber the solo rings use, and takes a dark label,
                // since amber-on-white is unreadable.
                {
                    let solo_count = match &self.selection {
                        ListenSelection::Solo(_) => 1,
                        ListenSelection::Multi(trims) => trims.len(),
                        ListenSelection::None => 0,
                    };
                    let solo_response = solo_button(ui, self.solo_mode_armed, solo_count)
                        .on_hover_text(
                            "Arm grid Solo mode (S) — card clicks toggle listen instead of \
                             opening Timeline. ⌥-click or ⇧S clears all solos.",
                        );
                    if solo_response.clicked() {
                        // ⌥-click clears the listen selection without
                        // touching whether Solo mode is armed (spec/05 §5.2:
                        // a distinct action from arming). Routes through the
                        // mode-aware chokepoint (TODO M4.13) so it reaches
                        // the server as `Command::Listen` in client mode.
                        if ui.input(|i| i.modifiers.alt) {
                            self.apply_selection(ListenSelection::None);
                        } else {
                            self.set_solo_mode_armed(!self.solo_mode_armed);
                        }
                    }
                }

                ui.separator();

                // -- Group 2: view -----------------------------------------
                // Mic Check mode (spec/05 §5.6) — available in **both** modes
                // (spec/04 §4.2: "Any client with `mark` permission can
                // check"; §5.6's "two people can split the stage" is exactly
                // a client doing this).
                {
                    if mic_check_button(ui, self.mic_check_mode)
                        .on_hover_text(
                            "Mic check mode (spec 5.6): cards become tri-state check buttons. \
                             Arrows move focus, Space = check, A = attention, Esc = done.",
                        )
                        .clicked()
                    {
                        self.mic_check_mode = !self.mic_check_mode;
                    }
                }

                // Grid density (spec/05 §5.2's four zoom levels). A stepper
                // rather than a dropdown: changing density is a "try it and
                // look" action, and a menu that has to be reopened between
                // each try makes comparing two densities cost four clicks.
                {
                    let zoom = self.card_zoom();
                    ui.add_space(4.0);
                    if ui
                        .add_enabled(
                            zoom.next_smaller().is_some(),
                            egui::Button::new("−").min_size(egui::vec2(28.0, 0.0)),
                        )
                        .on_hover_text("Smaller cards — more channels per screen")
                        .clicked()
                    {
                        if let Some(next) = zoom.next_smaller() {
                            self.set_card_zoom(next);
                        }
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(zoom.label())
                                .color(theme::TEXT_DIM)
                                .size(11.0),
                        )
                        .selectable(false),
                    );
                    if ui
                        .add_enabled(
                            zoom.next_larger().is_some(),
                            egui::Button::new("+").min_size(egui::vec2(28.0, 0.0)),
                        )
                        .on_hover_text("Larger cards")
                        .clicked()
                    {
                        if let Some(next) = zoom.next_larger() {
                            self.set_card_zoom(next);
                        }
                    }
                }

                // -- Group 3: status, right-aligned -------------------------
                // Right-to-left so this group hugs the window's right edge
                // regardless of how wide the transport group ends up. Note
                // that this reverses paint order, so the items below read
                // right-to-left on screen: Big LTC → LTC readout → ⚙
                // Settings → Alerts painted, reading as Alerts · ⚙ │ LTC
                // readout · Big LTC on screen. The LTC readout keeps the
                // far-right position it's had since M2.7 (spec §5.5: read at
                // a glance across a booth) — the six buttons that used to
                // sit between it and Alerts (Groups/Notebook/Actors/Patch/
                // Connect/Diagnostics) moved to the menu bar (TODO X.46, see
                // this function's toolbar comment above), and ⚙ Settings
                // lands exactly where the old text "Settings" button was.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Big LTC").clicked() {
                        self.show_big_ltc = !self.show_big_ltc;
                    }
                    // Transport-strip mini LTC (spec/05 §5.5). Monospace and
                    // sized up: it is read at a glance from across a booth,
                    // and was previously body-sized dim grey.
                    let ltc_vm = build_ltc_readout(self.ltc_frame);
                    let (ltc_color, ltc_text) = match &ltc_vm.state {
                        LtcReadoutState::NoSignal => (theme::TEXT_FAINT, ltc_vm.digits.clone()),
                        LtcReadoutState::Locked => {
                            let df = if ltc_vm.drop_frame { " DF" } else { "" };
                            (
                                theme::OK,
                                format!("{} {}{df}", ltc_vm.digits, ltc_vm.fps_label),
                            )
                        }
                        LtcReadoutState::Freewheel { age_label } => {
                            (theme::WARN, format!("{} FREE {age_label}", ltc_vm.digits))
                        }
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(ltc_text)
                                .monospace()
                                .size(13.0)
                                .color(ltc_color),
                        )
                        .selectable(false),
                    )
                    .on_hover_text("LTC timecode (spec 5.5)");

                    // Live-cue readout (spec/05 §5.4, spec/03 §3.8, TODO
                    // M5.15) — beside the LTC readout, per spec. Painted
                    // only once a cue has ever fired this session (unlike
                    // LTC, there's no "no signal" dash state for a feature
                    // that's simply never been used).
                    let cue_vm =
                        cue_readout::build_cue_readout(self.last_cue.as_ref(), Instant::now());
                    if cue_vm.state != cue_readout::CueReadoutState::None {
                        let cue_color = if cue_vm.state == cue_readout::CueReadoutState::Stale {
                            theme::TEXT_FAINT
                        } else {
                            theme::TEXT
                        };
                        ui.separator();
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("cue {}", cue_vm.text))
                                    .size(13.0)
                                    .color(cue_color),
                            )
                            .selectable(false),
                        )
                        .on_hover_text("Most recent OSC cue (spec 5.4)");
                    }

                    ui.separator();

                    if settings_button(ui, self.show_settings)
                        .on_hover_text("Settings")
                        .clicked()
                    {
                        self.show_settings = !self.show_settings;
                    }
                    // Alerts carries its badge count as fill (spec/05 §5.8).
                    if alerts_button(ui, alert_badge).clicked() {
                        self.show_alerts_panel = !self.show_alerts_panel;
                    }
                });
            });
            if let Some(err) = &self.audio_error {
                ui.colored_label(theme::FATAL_ERROR, err);
            }
            if let Some(err) = &self.show_file_error {
                ui.colored_label(theme::FATAL_ERROR, err);
            }
            // M2.8's low-memory guard: advisory, so it's a warning banner
            // here (not routed through `audio_error`, which is red/fatal)
            // rather than blocking session start. Full RAM/channel
            // breakdown lives in Diagnostics.
            if self.audio.as_ref().is_some_and(|a| a.replay_low_memory) {
                ui.colored_label(
                    theme::AMBER_ADVISORY,
                    "⚠ Replay RAM need exceeds available system RAM — some channels may lose \
                     replay (see Diagnostics)",
                );
            }
            // TODO M4.8: client-mode connection status banner — the
            // Connect window has the full picture (pairing code entry,
            // Disconnect/Cancel), this is just enough to explain why the
            // grid below is empty/stale without opening it.
            if client_mode {
                let state = self.client_session.as_ref().map(|s| s.state());
                ui.colored_label(
                    match &state {
                        Some(
                            mictrace_server::net::client_session::ClientSessionState::Connected {
                                ..
                            },
                        ) => ui.visuals().weak_text_color(),
                        Some(
                            mictrace_server::net::client_session::ClientSessionState::Reconnecting {
                                ..
                            },
                        ) => theme::AMBER_ADVISORY,
                        _ => theme::FATAL_ERROR,
                    },
                    crate::connect_window::status_line(state.as_ref()),
                );
                if let Some(err) = &self.client_output_error {
                    ui.colored_label(theme::AMBER_ADVISORY, format!("⚠ no audio output: {err}"));
                }
                // "You were denied" toast (spec/03 §3.6, TODO M4.9's design
                // decision: non-modal, auto-expiring, ~5 s) — observed every
                // frame against the live session's `denial_state()` so a
                // rapid run of denials is never missed (`DenyToast`'s own
                // doc comment covers the monotonic-count contract this
                // relies on). Owned `denial` (not a borrow of
                // `self.client_session`) so this can mutate
                // `self.client_deny_toast` right after without a
                // borrow-checker conflict.
                let denial = self.client_session.as_ref().map(|s| s.denial_state());
                if let Some(denial) = denial {
                    let now = Instant::now();
                    self.client_deny_toast.observe(denial.denial_count, now);
                    if self.client_deny_toast.is_visible(now) {
                        if let Some(message) = &denial.last_message {
                            // Non-modal, auto-expiring (spec/03 §3.6) — a
                            // bottom-anchored `md3::snackbar`, not an inline
                            // `colored_label` reflowing the toolbar column
                            // beneath it every time a denial arrives/expires
                            // (X.39).
                            md3::snackbar(&ctx, "client-deny-toast", &format!("⚠ {message}"));
                        }
                    }
                }
            }

            ui.separator();

            // Mic Check mode (spec/05 §5.6, TODO M5.10): the modal overlay
            // over the grid (spec/05 §5.1's "Mic Check Overlay") — while
            // active, the grid area renders the big tri-state buttons +
            // progress header instead of the channel cards ("dims
            // non-essential chrome and turns every card into a big
            // tri-state button"). Identical in both modes: the VM builds
            // from `mic_check_channels()`/`mic_check_groups()`'s per-mode
            // resolution, and every action routes through the mode-aware
            // mic-check chokepoint.
            if self.mic_check_mode {
                let vm = {
                    let channels = self.mic_check_channels();
                    let groups = self.mic_check_groups();
                    let focused = if channels.is_empty() {
                        0
                    } else {
                        self.focused_index % channels.len()
                    };
                    let actors = self.mic_check_actors();
                    let label = self
                        .appearance_settings
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .card_label;
                    mic_check_view::build_mic_check_vm(&channels, &groups, &actors, label, focused)
                };
                let actions = mic_check_view::show(ui, &vm);
                for action in actions {
                    self.apply_mic_check_action(action);
                }
            } else {
                // No "Channel grid" heading: the grid fills the window and
                // is the app's launch view (spec/05 §5.2, "the heart of the
                // app"), so a label naming it only cost a row of chrome.
                egui::ScrollArea::vertical()
                    .id_salt("channel-grid")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Flex-wrap layout (CSS-grid-style "auto-fill"): as many
                        // square cards as fit the panel's width per row, with
                        // overflow spilling to the next row — instead of a
                        // fixed column count that ran cards off the right edge
                        // of the panel with no horizontal scroll to recover them.
                        // `ScrollArea` defaults to shrinking its width to fit
                        // its content on the non-scrolling axis, which left
                        // `horizontal_wrapped` with no bounded width to wrap
                        // against (it just grew to fit however wide the
                        // unwrapped row of cards wanted to be) — pinning the
                        // width to the panel's available width here is what
                        // actually makes wrapping kick in.
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing = egui::Vec2::splat(CARD_GAP);
                        ui.horizontal_wrapped(|ui| {
                            for card in cards.iter() {
                                if client_mode {
                                    self.show_network_card(ui, card);
                                } else {
                                    self.show_card(ui, card);
                                }
                            }
                        });
                    });
            }
        });
        let central_rect = central.min_rect();
        ui.advance_cursor_after_rect(central_rect);

        if self.show_patch_editor {
            let patch = self.patch.clone();
            let output_patch = self.output_patch.clone();
            let patch_tab = self.patch_tab.clone();
            // Applied straight to the live callback's routing table, which is
            // lock-free and safe to write from here — no command round-trip,
            // no stream rebuild, no dropout.
            let output_routing = self.audio.as_ref().map(|a| Arc::clone(a.capture.routing()));
            // The output device's real channel count — a 64-channel Dante
            // card must offer 64 rows, not the 2 the callback used to assume.
            let device_output_count = self
                .audio
                .as_ref()
                .map(|a| a.capture.routing().len() as u16)
                .unwrap_or(0);
            let channels = self.channels.clone();
            let device_input_count = self.patch_device_input_count();
            // LTC designation (spec/02 §2.6): edits apply straight to the
            // tick thread's lock-free control handle, same "no command
            // round-trip" rationale as `output_routing` above; the status
            // readout snapshots the latest decode each frame this viewport
            // paints.
            let ltc_config = self.ltc_config.clone();
            let ltc_latest = self.audio.as_ref().map(|a| a.ltc.clone());
            let ltc_control = self.audio.as_ref().map(|a| a.ltc_control.clone());
            let pending = self.pending_ui_commands.clone();
            let pending_server_commands = self.pending_server_commands.clone();
            let pending_patch_broadcast = self.pending_patch_broadcast.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .patch_editor;
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("patch-editor"),
                egui::ViewportBuilder::default()
                    .with_title("Patch Editor")
                    .with_inner_size(initial_size)
                    // The LTC strip is reserved out of the bottom of this
                    // window (`patch_editor::show`), so shrinking past this
                    // clips it rather than scrolling it — same floor-the-
                    // window rationale as the Settings viewport. Both this
                    // and the default size above are covered by
                    // `patch_editor`'s `the_ltc_strip_fits_the_windows_it
                    // _opens_at`.
                    .with_min_inner_size(egui::vec2(440.0, 500.0)),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    // Remember this window type's size (see `WindowSizes`)
                    // so the next time it's opened it starts at the last
                    // size the operator resized to, not the hardcoded
                    // default.
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .patch_editor = rect.size();
                    }
                    // The OS close button (e.g. macOS's red traffic light)
                    // only requests this viewport close; it doesn't touch
                    // `show_patch_editor`, so without this the viewport
                    // would just get recreated next frame. Queued like every
                    // other click here since the closure can't call
                    // `&mut self` methods directly.
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::ClosePatchEditor);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    egui::CentralPanel::default().show(ui, |ui| {
                        let mut patch_guard = patch.lock().unwrap_or_else(|p| p.into_inner());
                        let mut channels_guard = channels.lock().unwrap_or_else(|p| p.into_inner());
                        let mut output_patch_guard =
                            output_patch.lock().unwrap_or_else(|p| p.into_inner());
                        let mut tab_guard = patch_tab.lock().unwrap_or_else(|p| p.into_inner());
                        let mut ltc_guard = ltc_config.lock().unwrap_or_else(|p| p.into_inner());
                        let patch_before = patch_guard.clone();
                        let output_before = output_patch_guard.clone();
                        let ltc_before = *ltc_guard;
                        let ltc_status = ltc_latest.as_ref().and_then(|l| l.snapshot());
                        // The status readout advances on its own while a
                        // session decodes — poll it at a relaxed cadence
                        // rather than only on interaction (same rationale,
                        // and a lazier rate, than the Big LTC window's own
                        // repaint timer).
                        if ltc_latest.is_some() {
                            ctx.request_repaint_after(Duration::from_millis(200));
                        }
                        let renames = patch_editor::show(
                            ui,
                            &mut tab_guard,
                            &mut patch_guard,
                            &mut output_patch_guard,
                            &mut channels_guard,
                            device_input_count,
                            device_output_count,
                            &mut ltc_guard,
                            ltc_status,
                            ltc_latest.is_some(),
                        );
                        let patch_changed = *patch_guard != patch_before;
                        let output_patch_changed = *output_patch_guard != output_before;
                        let ltc_changed = *ltc_guard != ltc_before;
                        if ltc_changed {
                            if let Some(control) = &ltc_control {
                                control.set(ltc_guard.source_input, ltc_guard.fps_override);
                            }
                        }
                        drop(ltc_guard);
                        drop(tab_guard);
                        drop(output_patch_guard);
                        drop(patch_guard);
                        drop(channels_guard);
                        if output_patch_changed {
                            if let Some(routing) = &output_routing {
                                // Picked up by the next callback block — see
                                // `capture::OutputRouting`.
                                routing
                                    .apply(&output_patch.lock().unwrap_or_else(|p| p.into_inner()));
                            }
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                        }
                        if !renames.is_empty() {
                            let mut queue = pending_server_commands
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            for (channel, name) in renames {
                                queue.push(mictrace_proto::Command::EditChannel {
                                    channel,
                                    patch: mictrace_proto::ChannelPatch::new(Some(name)),
                                });
                            }
                        }
                        if patch_changed {
                            *pending_patch_broadcast
                                .lock()
                                .unwrap_or_else(|p| p.into_inner()) = true;
                        }
                        if patch_changed {
                            // Applied next `ui()` pass, same
                            // deferred-viewport-can't-call-`&mut self`
                            // convention as every other queued action here —
                            // a root repaint gets that pass running promptly.
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                        }
                    });
                },
            );
        }

        // Actor Library (spec/05 §5.11, TODO X.31) — same deferred-viewport
        // shape as the Patch Editor above: `Arc<Mutex<..>>` handles cloned
        // into a `'static` closure, every click that needs `&mut self`
        // queued as a `UiCommand`.
        if self.show_actor_library {
            let draft = self.actor_library_draft.clone();
            let channels = self.channels.clone();
            let photos = self.actor_library_photos.clone();
            let appearance = self.appearance_settings.clone();
            let pending = self.pending_ui_commands.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .actor_library;
            // Headshots are stored relative to the project directory
            // (spec/04 §4.6), so rendering a thumbnail needs that directory
            // to resolve against — `None` before the show has ever been
            // saved, in which case rows fall back to the initials
            // placeholder exactly like a card does.
            let project_dir = self
                .current_show_path
                .as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf());
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("actor-library"),
                egui::ViewportBuilder::default()
                    .with_title("Actor Library")
                    .with_inner_size(initial_size),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .actor_library = rect.size();
                    }
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseActorLibrary);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    egui::CentralPanel::default().show(ui, |ui| {
                        let mut draft_guard = draft.lock().unwrap_or_else(|p| p.into_inner());
                        let choices = {
                            let channels_guard = channels.lock().unwrap_or_else(|p| p.into_inner());
                            actor_library_view::channel_choices(&channels_guard)
                        };
                        let mut photos_guard = photos.lock().unwrap_or_else(|p| p.into_inner());
                        let mut appearance_guard =
                            appearance.lock().unwrap_or_else(|p| p.into_inner());
                        let project_dir = project_dir.clone();
                        let actions = actor_library_view::show(
                            ui,
                            &mut draft_guard,
                            &choices,
                            &mut appearance_guard.card_label,
                            |ui, actor| {
                                paint_actor_thumbnail(
                                    ui,
                                    &mut photos_guard,
                                    project_dir.as_deref(),
                                    actor,
                                );
                            },
                        );
                        drop(draft_guard);
                        drop(appearance_guard);
                        if !actions.is_empty() {
                            let mut queue = pending.lock().unwrap_or_else(|p| p.into_inner());
                            for action in actions {
                                queue.push(match action {
                                    actor_library_view::ActorAction::Save => {
                                        UiCommand::SaveActorLibrary
                                    }
                                    actor_library_view::ActorAction::Revert => {
                                        UiCommand::RevertActorLibrary
                                    }
                                    actor_library_view::ActorAction::PickPhoto(index) => {
                                        UiCommand::PickActorPhoto(index)
                                    }
                                });
                            }
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                        }
                    });
                },
            );
        }

        if self.show_settings {
            let devices = self.devices.clone();
            let audio_settings = self.audio_settings.clone();
            let alert_sound_settings = self.alert_sound_settings.clone();
            let alert_thresholds = self.alert_thresholds.clone();
            // Read for the Alerts section's per-group override matrix
            // (rows come from the live group list) and its override map —
            // same shared-`Arc` relay as `alert_thresholds` just above.
            let settings_groups = self.groups.clone();
            let alert_group_overrides = self.alert_group_overrides.clone();
            let appearance_settings = self.appearance_settings.clone();
            let audio_running = self.audio.is_some();
            let pending = self.pending_ui_commands.clone();
            // Settings→Network's three data sources (spec/05 §5.9,
            // TODO M4.3): the durable paired list is always available;
            // pending pairing requests only exist while the app's
            // `NetworkServer` is actually running (an empty list otherwise,
            // not an error — there's nothing to be pending without a
            // listening server).
            let network_paired = self.paired_clients.snapshot();
            let network_pending = self
                .network()
                .map(|server| server.pending_pairings().snapshot())
                .unwrap_or_default();
            let network_port = self.network_port.clone();
            let network_apply = self.network_apply_view();
            let network_server_fingerprint = self
                .network_identity
                .as_ref()
                .map(|identity| identity.fingerprint_hex());
            let network_listen = self.network_listen.clone();
            let network_osc = self.network_osc.clone();
            let network_osc_input = self.network_osc_input.clone();
            // Re-enumerated every frame this window is open, same
            // fresh-every-frame convention `network_paired`'s `.snapshot()`
            // just above already follows — cheap (a syscall, no
            // allocation-heavy work), and picks up a NIC that comes up/down
            // while Settings is sitting open.
            let interfaces = mictrace_server::net::interfaces::enumerate_interfaces();
            let pending_network_actions = self.pending_network_actions.clone();
            // Settings→Telemetry's data sources (spec/05 §5.9, TODO M5.4):
            // sources/bindings/channels are project config, always
            // available; the live probe reads `self.telemetry_now` — this
            // frame's already-snapshotted active holder (server mode's
            // `AudioSession::latest_telemetry`, client mode's
            // `ClientSession::network_telemetry`, `snapshot_active_
            // telemetry`'s own doc comment), same source the channel-grid
            // cards and Timeline RF history feed read this frame — rather
            // than only ever reading server mode's holder (which read empty
            // — never fake data — in client mode, `LatestTelemetry::
            // default()`'s own "reads empty" contract, just never the
            // *right* holder there).
            let telemetry_sources = self
                .telemetry_sources
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let telemetry_bindings = self
                .bindings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let telemetry_channels = self
                .channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let telemetry_probe = self.telemetry_now.clone();
            let telemetry_source_form = self.telemetry_source_form.clone();
            let telemetry_scan_panel = self.telemetry_scan_panel.clone();
            let pending_channel_resize = self.pending_channel_resize.clone();
            // Scanning enumerates this machine's NICs and talks straight to
            // receivers, so it's meaningless from a remote client (spec/04
            // §4.5.1) — hidden in client mode, per the M5.8 precedent.
            let telemetry_scan_visible = !self.client_mode_active();
            let pending_telemetry_actions = self.pending_telemetry_actions.clone();
            let settings_section = self.settings_section.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .settings;
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("settings"),
                egui::ViewportBuilder::default()
                    .with_title("Settings")
                    .with_inner_size(initial_size)
                    // The rail plus one section body at its fixed width
                    // (`settings::CONTENT_WIDTH`) plus the panel margins
                    // between them: the floor below which a section body
                    // would start being clipped rather than merely
                    // scrolled. Enforced by the OS on the drag, so the
                    // horizontal scrollbar the content pane carries as a
                    // backstop only ever appears for a genuinely wide
                    // *row* (a paired-client/live-probe grid), never
                    // because the window itself was dragged too narrow.
                    .with_min_inner_size(egui::vec2(
                        settings::NAV_WIDTH + settings::CONTENT_WIDTH + 40.0,
                        320.0,
                    )),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    // Remember this window type's size (see `WindowSizes`)
                    // so the next time it's opened it starts at the last
                    // size the operator resized to, not the hardcoded
                    // default.
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .settings = rect.size();
                    }
                    // The OS close button only requests this viewport
                    // close; it doesn't touch `show_settings`, so without
                    // this the viewport would just get recreated next
                    // frame. Queued like every other click here since the
                    // closure can't call `&mut self` methods directly.
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseSettings);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    // Section rail on the left, the selected section's body
                    // on the right — one section at a time, rather than the
                    // single scroll of all five stacked this window used to
                    // be (`settings.rs`'s module doc comment). Fixed width,
                    // not resizable: it's a fixed list of five names, so
                    // there's nothing for a drag handle to reveal.
                    egui::Panel::left("settings-nav")
                        .exact_size(settings::NAV_WIDTH)
                        .resizable(false)
                        .frame(
                            egui::Frame::NONE
                                .fill(patchbay_ui::theme::surface_container(ui.visuals()))
                                .inner_margin(egui::Margin::same(8)),
                        )
                        .show(ui, |ui| {
                            // Per-`Ui`, not per-`Context` — see
                            // `theme::settings_type_scale`'s doc comment for
                            // why a deferred viewport can't set this globally.
                            theme::settings_type_scale(ui.style_mut());
                            let mut section_guard =
                                settings_section.lock().unwrap_or_else(|p| p.into_inner());
                            settings::show_nav(ui, &mut section_guard);
                        });
                    let section = *settings_section.lock().unwrap_or_else(|p| p.into_inner());
                    egui::CentralPanel::default().show(ui, |ui| {
                        // Per-section id_salt: each section keeps its own
                        // scroll offset, so switching away from a
                        // scrolled-down Telemetry and back doesn't land the
                        // operator at the top of a section they were part
                        // way through.
                        //
                        // `both`, not `vertical`: the fixed content width
                        // below is what the *prose* wraps to, but a paired
                        // client's or live probe's grid row is as wide as
                        // its widest cell (a name, an address, a
                        // fingerprint) and can exceed it. Horizontal scroll
                        // means such a row is reachable rather than clipped.
                        // A solid, always-there bar rather than egui's
                        // default floating one that only materialises under
                        // the pointer: several of these sections are taller
                        // than the window, and "is there more below this?"
                        // should be answerable without hunting for the
                        // answer with the mouse.
                        ui.style_mut().spacing.scroll.floating = false;
                        // Heading / body / comment, and nothing else —
                        // same per-`Ui` application as the rail's.
                        theme::settings_type_scale(ui.style_mut());
                        egui::ScrollArea::both()
                            .id_salt(("settings-scroll", section.label()))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_min_width(settings::CONTENT_WIDTH);
                                ui.set_max_width(settings::CONTENT_WIDTH);
                                match section {
                                    settings::SettingsSection::Appearance => {
                                        let mut appearance_guard = appearance_settings
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        settings::show_appearance(ui, &mut appearance_guard);
                                    }
                                    settings::SettingsSection::Audio => {
                                        let mut guard = audio_settings
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        if let Some(count) =
                                            settings::show(ui, &devices, &mut guard, audio_running)
                                        {
                                            *pending_channel_resize
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner()) = Some(count);
                                            // Applied next `ui()` pass
                                            // (`apply_pending_channel_resize`),
                                            // same convention as the other
                                            // deferred-viewport clicks queued
                                            // here.
                                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                                        }
                                    }
                                    settings::SettingsSection::Alerts => {
                                        let mut sound_guard = alert_sound_settings
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        let mut thresholds_guard = alert_thresholds
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        let groups_guard = settings_groups
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        let mut overrides_guard = alert_group_overrides
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        settings::show_alerts(
                                            ui,
                                            &mut sound_guard,
                                            &mut thresholds_guard,
                                            &groups_guard,
                                            &mut overrides_guard,
                                        );
                                    }
                                    settings::SettingsSection::Network => {
                                        let now_unix_s = std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_secs())
                                            .unwrap_or(0);
                                        let mut port_guard =
                                            network_port.lock().unwrap_or_else(|p| p.into_inner());
                                        let mut listen_guard = network_listen
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        let mut osc_guard =
                                            network_osc.lock().unwrap_or_else(|p| p.into_inner());
                                        let mut osc_input_guard = network_osc_input
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        let (osc_allowlist_input, osc_alert_target_input) =
                                            &mut *osc_input_guard;
                                        let actions = network_settings::show(
                                            ui,
                                            &network_pending,
                                            &network_paired,
                                            network_server_fingerprint.as_deref(),
                                            now_unix_s,
                                            &mut port_guard,
                                            &mut listen_guard,
                                            &interfaces,
                                            &mut osc_guard,
                                            osc_allowlist_input,
                                            osc_alert_target_input,
                                            &network_apply,
                                        );
                                        drop(port_guard);
                                        drop(listen_guard);
                                        drop(osc_guard);
                                        drop(osc_input_guard);
                                        if !actions.is_empty() {
                                            pending_network_actions
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .extend(actions);
                                            // Applied next `ui()` pass
                                            // (`apply_pending_network_actions`)
                                            // — a root repaint gets that pass
                                            // running promptly instead of
                                            // waiting on whatever unrelated
                                            // input next wakes the main
                                            // window, same convention as
                                            // every other deferred-viewport
                                            // click queued here.
                                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                                        }
                                    }
                                    settings::SettingsSection::Telemetry => {
                                        let mut form_guard = telemetry_source_form
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        let mut telemetry_actions = telemetry_settings::show(
                                            ui,
                                            &telemetry_sources,
                                            &telemetry_bindings,
                                            &telemetry_channels,
                                            &telemetry_probe,
                                            &mut form_guard,
                                        );
                                        drop(form_guard);
                                        if telemetry_scan_visible {
                                            ui.separator();
                                            let mut scan_guard = telemetry_scan_panel
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner());
                                            let channel_ids: Vec<u16> =
                                                telemetry_channels.iter().map(|c| c.id).collect();
                                            telemetry_actions.extend(telemetry_scan::show(
                                                ui,
                                                &mut scan_guard,
                                                &telemetry_sources,
                                                &channel_ids,
                                                &telemetry_bindings,
                                            ));
                                        }
                                        if !telemetry_actions.is_empty() {
                                            pending_telemetry_actions
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .extend(telemetry_actions);
                                            // Applied next `ui()` pass
                                            // (`apply_pending_telemetry_actions`),
                                            // same convention as the network
                                            // actions above.
                                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                                        }
                                    }
                                }
                            });
                    });
                },
            );
        }

        // Connect window (spec/03 §3.1, TODO M4.4). The mDNS browser is a
        // real live handle (`connect_window::MdnsBrowser`'s own doc
        // comment) — owned and polled here in `&mut self` context, never
        // handed into the deferred viewport closure below; only its
        // `rows()` snapshot crosses that boundary, same convention as
        // `network_paired`/`network_pending` above.
        if self.show_connect_window {
            if self.mdns_browser.is_none() {
                match crate::connect_window::MdnsBrowser::start() {
                    Ok(browser) => self.mdns_browser = Some(browser),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to start mDNS browser; manual host:port entry still works");
                    }
                }
            }
            if let Some(browser) = self.mdns_browser.as_mut() {
                browser.poll();
            }
        } else if self.mdns_browser.is_some() {
            // Dropping stops browsing (`MdnsBrowser`'s `Drop` impl).
            self.mdns_browser = None;
        }

        if self.show_connect_window {
            let rows = self
                .mdns_browser
                .as_ref()
                .map(|b| b.rows())
                .unwrap_or_default();
            let session_state = self.client_session.as_ref().map(|s| s.state());
            let manual_text = self.connect_manual_text.clone();
            let pairing_code_input = self.connect_pairing_code_input.clone();
            // A live connect-attempt error takes priority; absent one, fall
            // back to the startup identity probe (`client_identity_error`'s
            // doc comment) so a technician sees *why* every attempt is
            // about to fail before they even click Connect once.
            let connect_error = self
                .connect_error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
                .or_else(|| {
                    self.client_identity_error
                        .as_ref()
                        .map(|err| format!("client identity unavailable: {err}"))
                });
            let pending_connect_actions = self.pending_connect_actions.clone();
            let pending = self.pending_ui_commands.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .connect;
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("connect"),
                egui::ViewportBuilder::default()
                    .with_title("Connect")
                    .with_inner_size(initial_size),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .connect = rect.size();
                    }
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseConnectWindow);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    // A browse row can arrive on its own timer, independent
                    // of any input in this window — same "keep a passive-
                    // monitoring window live" rationale as Diagnostics'
                    // own `request_repaint_after`.
                    ctx.request_repaint_after(Duration::from_millis(500));
                    egui::CentralPanel::default().show(ui, |ui| {
                        let mut manual_guard =
                            manual_text.lock().unwrap_or_else(|p| p.into_inner());
                        let mut code_guard =
                            pairing_code_input.lock().unwrap_or_else(|p| p.into_inner());
                        let actions = connect_window::show(
                            ui,
                            &rows,
                            &mut manual_guard,
                            session_state.as_ref(),
                            &mut code_guard,
                            connect_error.as_deref(),
                        );
                        if !actions.is_empty() {
                            pending_connect_actions
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .extend(actions);
                            // Applied next `ui()` pass
                            // (`apply_pending_connect_actions`) — same
                            // prompt-a-root-repaint convention as every
                            // other deferred-viewport click queued here.
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                        }
                    });
                },
            );
        }

        if self.show_big_ltc {
            let pending = self.pending_ui_commands.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .big_ltc;
            let always_on_top = self.big_ltc_always_on_top.clone();
            let ltc_frame = self.ltc_frame;
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("big-ltc"),
                egui::ViewportBuilder::default()
                    .with_title("Big LTC")
                    // spec/05 §5.5: "borderless" — no OS titlebar/frame, so
                    // it can be blown up projector-size with no chrome
                    // eating into the digits. That also means there's no OS
                    // close button to rely on: `paint_big_ltc` draws its own
                    // tiny "✕" overlay, and `close_requested()` is still
                    // honored below for whatever a given platform can still
                    // signal without decorations (e.g. Alt+F4 on Windows).
                    .with_decorations(false)
                    .with_resizable(true)
                    .with_inner_size(initial_size),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .big_ltc = rect.size();
                    }
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseBigLtcWindow);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    // "Optional always-on-top" (spec/05 §5.5): resent every
                    // frame this window is open rather than only when the
                    // checkbox is toggled — cheap/idempotent, and it means a
                    // freshly (re)created viewport (e.g. after being closed
                    // and reopened) honors whatever the operator last set
                    // without needing the checkbox re-clicked.
                    let on_top = always_on_top.load(Ordering::Relaxed);
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if on_top {
                        egui::WindowLevel::AlwaysOnTop
                    } else {
                        egui::WindowLevel::Normal
                    }));
                    // The freewheel age readout advances even when nothing
                    // else in this window changes, so it needs its own
                    // repaint timer rather than only reacting to input —
                    // a leisurely ~15 Hz, well under the main grid's 30 Hz
                    // (spec/05 §5.10), since a giant clock face has nothing
                    // that benefits from a tighter cadence.
                    ctx.request_repaint_after(Duration::from_millis(66));

                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE.fill(theme::LTC_WINDOW_BG))
                        .show(ui, |ui| {
                            paint_big_ltc(
                                ui,
                                build_ltc_readout(ltc_frame),
                                &pending,
                                &always_on_top,
                            );
                        });
                },
            );
        }

        // Per-channel waveform/scrub window (spec/05 §5.3, M2's UX
        // resolution) — at most one deferred viewport, for
        // `open_waveform_window`, opened by a card click/double-click
        // (spec/05 §5.2, M3.16 — see `show_card`); opening a different
        // channel's window replaces it rather than stacking another one.
        self.show_waveform_windows(&ctx);
        // The root's own focus is read here, in the root's `update` — inside
        // a deferred viewport's closure `i.viewport()` describes *that*
        // viewport, not this one (spec/05 §5.3).
        let root_focused = ctx.input(|i| i.viewport().focused.unwrap_or(false));
        self.apply_timeline_focus_exclusivity(root_focused);

        // Mic-asset history view (spec/05 §5.3, M5.8) — opened by clicking
        // the Timeline header's chip (`mic_asset_view::show_chip`). Server-
        // mode only: nothing in client mode ever sets `mic_history_open`
        // (`show_network_waveform_window`'s own doc comment on why the chip
        // that opens this is hidden there).
        if let Some(asset_id) = self.mic_history_open {
            let asset: Option<MicAsset> = self
                .mic_inventory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(asset_id)
                .cloned();
            match asset {
                Some(asset) => {
                    let today = Date::today();
                    let incidents = self
                        .audio
                        .as_ref()
                        .map(|session| {
                            mic_asset_view::asset_incidents(&session.marked_events, asset_id)
                        })
                        .unwrap_or_default();
                    let marked_dates = self
                        .audio
                        .as_ref()
                        .map(|session| {
                            mic_asset_view::resolve_incident_dates(
                                &session.marked_events,
                                asset_id,
                                today,
                            )
                        })
                        .unwrap_or_default();
                    let advisories = evaluate_maintenance_advisories(
                        &asset,
                        &marked_dates,
                        IncidentRule::default(),
                    );
                    let channel_names: HashMap<u16, String> = self
                        .channels
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .iter()
                        .map(|c| (c.id, c.name.clone()))
                        .collect();
                    let pending = self.pending_ui_commands.clone();
                    let window_sizes = self.window_sizes.clone();
                    let initial_size = window_sizes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .mic_history;
                    ctx.show_viewport_deferred(
                        egui::ViewportId::from_hash_of(("mic-history", asset_id)),
                        egui::ViewportBuilder::default()
                            .with_title(format!("{} — mic history", asset.label))
                            .with_inner_size(initial_size),
                        move |ui, _class| {
                            let ctx = ui.ctx().clone();
                            if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                                window_sizes
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .mic_history = rect.size();
                            }
                            // The OS close button only requests this
                            // viewport close; it doesn't touch
                            // `mic_history_open`, so without this the
                            // viewport would just get recreated next frame.
                            // Queued like every other click here since the
                            // closure can't call `&mut self` methods
                            // directly.
                            if ctx.input(|i| i.viewport().close_requested()) {
                                pending
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(UiCommand::CloseMicHistory);
                                ctx.request_repaint_of(egui::ViewportId::ROOT);
                            }
                            egui::CentralPanel::default().show(ui, |ui| {
                                mic_asset_view::show_history(
                                    ui,
                                    &asset,
                                    &incidents,
                                    &advisories,
                                    |channel| {
                                        channel_names
                                            .get(&channel)
                                            .cloned()
                                            .unwrap_or_else(|| format!("Ch {}", channel + 1))
                                    },
                                );
                            });
                        },
                    );
                }
                None => {
                    // Deleted out from under an open view (no delete UI
                    // exists yet, but this stays total rather than
                    // assuming) — nothing to show; clear the flag so this
                    // doesn't retry every frame.
                    self.mic_history_open = None;
                }
            }
        }

        if self.show_about {
            let pending = self.pending_ui_commands.clone();
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("about"),
                egui::ViewportBuilder::default()
                    .with_title("About mictrace")
                    .with_inner_size([460.0, 340.0])
                    .with_resizable(false),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    // Same `close_requested` handling as Diagnostics: the OS
                    // close button only requests the viewport close, so queue
                    // a command to flip `show_about` back off rather than
                    // letting it be recreated next frame.
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseAbout);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    egui::CentralPanel::default().show(ui, |ui| {
                        crate::about_window::show(ui);
                    });
                },
            );
        }

        if self.show_diagnostics {
            self.refresh_diagnostics_stats();
            let log_ring = self.log_ring.clone();
            let process_ram_bytes = self.process_ram_bytes;
            // TODO X.28: process-lifetime denominator for `App RAM (RSS)`,
            // snapshotted here (not inside the deferred closure, which can't
            // call `&self` methods after the move) same as every other
            // Diagnostics field above/below it.
            let app_uptime = self.process_start.elapsed();
            let audio_stats = self.diagnostics_stats;
            // TODO X.4's leftover "client list" slot (spec/05 §5.1) — a
            // plain `Vec` snapshot off `ClientRegistry`, same
            // read-outside-the-runtime convention as every other
            // Diagnostics readout here (never holds a lock across a paint).
            let network_clients = self.network().map(|server| server.registry().snapshot());
            let network_status = if !self.network_enabled {
                Some("networking disabled (--no-network)".to_string())
            } else if let Some(err) = &self.network_identity_error {
                Some(format!("TLS identity unavailable: {err}"))
            } else {
                self.network_error
                    .as_ref()
                    .map(|err| format!("QUIC server failed to start: {err}"))
            };
            // mDNS announce status (spec/03 §3.1, TODO M4.4) — same
            // "no server running is an honest status, not an error"
            // convention as `network_clients` above. The server outlives
            // audio sessions (TODO M4.20), so both read whenever networking
            // is up.
            let mdns_status = self.network().map(|server| server.mdns_status());
            // Snapshot rather than hand over the live `OccupancyHistory`
            // handle: this closure may repaint on its own timer independent
            // of `update()`'s next `refresh_diagnostics_stats()` call, and a
            // `Vec` clone of ~4800 f32s (the whole ring) is cheap enough to
            // take unconditionally rather than throttle separately.
            let occupancy_history = self.occupancy_history.recent();
            let last_latency = self.last_latency;
            let latency_error = self.latency_error.clone();
            let test_running = matches!(
                *self.latency_test.lock().unwrap_or_else(|p| p.into_inner()),
                LatencyTestState::Running
            );
            // The deferred viewport closure can't call `&mut self` methods
            // (it may run independent of `update()`'s own borrow of `self`,
            // same reason keyboard commands go through `pending_command`),
            // so a click here just raises a flag `update()` picks up and
            // clears next frame, rather than calling `run_latency_test()`
            // directly.
            let latency_test_requested = self.latency_test_requested.clone();
            // TODO M4.8's client-mode Diagnostics section — `None` in
            // server mode (or before any connection attempt), same
            // session-scoped-optional convention as `network_clients`/
            // `mdns_status` above.
            let client_diagnostics = self.client_session.as_ref().map(|session| {
                client_diagnostics_snapshot(
                    session,
                    self.client_output_open,
                    self.client_output_error.clone(),
                )
            });
            let pending = self.pending_ui_commands.clone();
            let devices = self.devices.clone();
            let window_sizes = self.window_sizes.clone();
            let initial_size = window_sizes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .diagnostics;
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("diagnostics"),
                egui::ViewportBuilder::default()
                    .with_title("Diagnostics")
                    .with_inner_size(initial_size),
                move |ui, _class| {
                    let ctx = ui.ctx().clone();
                    // Remember this window type's size (see `WindowSizes`)
                    // so the next time it's opened it starts at the last
                    // size the operator resized to, not the hardcoded
                    // default.
                    if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                        window_sizes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .diagnostics = rect.size();
                    }
                    // The OS close button only requests this viewport
                    // close; it doesn't touch `show_diagnostics`, so
                    // without this the viewport would just get recreated
                    // next frame. Queued like every other click here since
                    // the closure can't call `&mut self` methods directly.
                    if ctx.input(|i| i.viewport().close_requested()) {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(UiCommand::CloseDiagnostics);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    // Deferred viewports only repaint reactively (on input
                    // delivered to that specific window) unless they ask for
                    // their own timer — without this, xruns/tick-load/slips
                    // would only ever show whatever value happened to be
                    // current the last time the mouse moved inside this
                    // window, frozen otherwise. Diagnostics is meant for
                    // passive monitoring during a show, so it needs to keep
                    // itself live independent of the main window and
                    // independent of mouse position. 250ms is plenty for a
                    // counters/log readout — no need to match the 30Hz meter
                    // cadence used for audio levels. While a test is running,
                    // repaint faster so the button/result update promptly.
                    ctx.request_repaint_after(if test_running {
                        Duration::from_millis(100)
                    } else {
                        DIAGNOSTICS_REFRESH_INTERVAL
                    });
                    egui::CentralPanel::default().show(ui, |ui| {
                        ui.heading("Diagnostics");
                        ui.label(format!(
                            "mictrace {} ({} build)",
                            crate::version::VERSION,
                            crate::version::BUILD_KIND
                        ));
                        // TODO M4.8's client-mode Diagnostics section
                        // (design decision: "connection state, server
                        // name/addr, RTT stats, estimated server clock,
                        // jitter-buffer stats, desync flag, mDNS N/A").
                        if let Some(vm) = &client_diagnostics {
                            ui.group(|ui| {
                                ui.label("Client mode");
                                ui.label(&vm.status_line);
                                match vm.rtt {
                                    Some(rtt) => ui.label(format!(
                                        "RTT: {:.1} ms (smoothed {:.1} ms)",
                                        rtt.last_rtt_micros as f64 / 1000.0,
                                        rtt.smoothed_rtt_micros as f64 / 1000.0,
                                    )),
                                    None => ui.label("RTT: — (no heartbeat reply yet)"),
                                };
                                match vm.estimated_server_clock {
                                    Some(clock) => {
                                        ui.label(format!("Estimated server clock: {clock} samples"))
                                    }
                                    None => ui.label("Estimated server clock: —"),
                                };
                                ui.label(format!(
                                    "Jitter buffer: depth {} · concealments {} · late drops {}",
                                    vm.jitter.depth, vm.jitter.concealments, vm.jitter.late_drops
                                ));
                                ui.small(
                                    "M4.10's acceptance: fewer than 1 concealment/min over a 30 \
                                     min soak.",
                                );
                                if vm.desynced {
                                    ui.colored_label(
                                        theme::AMBER_ADVISORY,
                                        "⚠ state desynced from the server — reconnecting for a \
                                         fresh snapshot",
                                    );
                                }
                                match (vm.output_open, &vm.output_error) {
                                    (true, _) => {
                                        ui.label("Audio output: playing");
                                    }
                                    (false, Some(err)) => {
                                        ui.colored_label(
                                            theme::AMBER_ADVISORY,
                                            format!("Audio output: failed — {err}"),
                                        );
                                    }
                                    (false, None) => {
                                        ui.label("Audio output: not open");
                                    }
                                }
                                ui.small("mDNS: n/a (client mode doesn't announce)");
                            });
                            ui.separator();
                        }
                        // The app's own footprint — meaningful whether or
                        // not an audio session is running, unlike the
                        // session-scoped "Replay RAM" figure below. App
                        // uptime sits right beside it (TODO X.28) so it's
                        // visually obvious this pair is process-lifetime,
                        // not session-lifetime like the "Audio session
                        // uptime" line the audio-running branch below
                        // labels its own counters with.
                        ui.horizontal(|ui| {
                            match process_ram_bytes {
                                Some(bytes) => {
                                    ui.label(format!(
                                        "App RAM (RSS): {:.1} MB",
                                        bytes as f64 / 1e6
                                    ));
                                }
                                None => {
                                    ui.label("App RAM (RSS): unavailable");
                                }
                            }
                            ui.label(format!(
                                "·  App uptime: {} (process lifetime)",
                                format_duration_hms(app_uptime)
                            ));
                        });
                        // Growth is expected, not a leak: each channel's replay
                        // ring lazily fills its 5-minute window from silence, so
                        // RSS climbs for roughly the first 5 minutes of a session
                        // (longer at high channel counts) until every channel's
                        // ring is full, then levels off.
                        ui.small(
                            "RSS climbs for the first ~5 minutes of a session as each \
                             channel's replay window fills, then levels off.",
                        );
                        match audio_stats {
                            Some(stats) => {
                                // Session-lifetime denominator, labelled
                                // explicitly so it's unmistakable that every
                                // counter below belongs to *this session*,
                                // not the app-lifetime pair above (TODO
                                // X.28's field-run gap: a 6h app run
                                // containing a ~2h show had no duration
                                // given for either span in its dump).
                                ui.label(format!(
                                    "{} (session lifetime)",
                                    session_uptime_line(&stats)
                                ));
                                ui.label(format!("Input xruns: {}", stats.input_xruns));
                                ui.label(format!(
                                    "Input ring occupancy: {:.0}% (peak {:.0}%)",
                                    stats.input_occupancy_frac * 100.0,
                                    stats.input_occupancy_peak_frac * 100.0,
                                ));
                                ui.small(
                                    "Rises when clock drift, or a stall (CPU/network contention \
                                     from other apps, e.g. video capture), outpaces the tick \
                                     loop's fixed per-tick drain. Past 75% the engine walks the \
                                     backlog back down to nominal on its own — see the drift \
                                     corrections line below for whether that has happened.",
                                );
                                draw_occupancy_sparkline(ui, &occupancy_history);
                                ui.label(format!(
                                    "I/O buffer size: in {} / out {} (Settings→Audio controls \
                                     what's requested)",
                                    buffer_frames_label(stats.input_buffer_frames),
                                    buffer_frames_label(stats.output_buffer_frames),
                                ));
                                ui.horizontal(|ui| {
                                    ui.label(format!(
                                        "Output clock slips: {} (drop {} / dup {})   underruns: {}",
                                        stats.output_slips,
                                        stats.output_drops,
                                        stats.output_duplicates,
                                        stats.output_underruns
                                    ));
                                    // Clears a one-time startup burst
                                    // (common while cpal negotiates buffer
                                    // sizes) without needing to restart
                                    // audio to get a clean baseline.
                                    // The realistic support path: a tech on
                                    // site pastes this into a message rather
                                    // than screenshotting a scrolling panel
                                    // (which would lose the log lines, where
                                    // the drift-pass history lives).
                                    if ui.small_button("Copy diagnostics").clicked() {
                                        ui.ctx().copy_text(diagnostics_report(
                                            Some(&stats),
                                            process_ram_bytes,
                                            app_uptime,
                                            &log_ring.recent(),
                                        ));
                                    }
                                    if ui.small_button("Reset stats").clicked() {
                                        pending
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .push(UiCommand::ResetDiagnosticsCounters);
                                    }
                                });
                                ui.label(format!(
                                    "Tick load: {:.0}% ({:.2} ms / 5 ms budget)",
                                    stats.tick_load_fraction * 100.0,
                                    stats.tick_load_last_duration.as_secs_f32() * 1000.0
                                ));
                                // Peak/average/percentiles/over-budget rate
                                // (TODO X.25) — the single instantaneous
                                // reading above can't catch a transient
                                // stall diluted across a long session; see
                                // `tick_load_percentiles_line`'s doc comment.
                                ui.small(tick_load_percentiles_line(&stats));
                                ui.small(tick_load_over_budget_line(&stats));
                                ui.small(tick_load_deficit_line(&stats));
                                // Session-cumulative client-connected time
                                // (TODO X.39) — sits right under the tick-load
                                // deficit line deliberately: X.29(p)/(q) tie
                                // this figure directly to whether the
                                // broadcast-lock contention path the deficit
                                // counter is watching for was even active.
                                ui.small(client_connected_line(&stats));
                                // Drift-correction activity (TODO X.22).
                                // Sits directly under the occupancy readout's
                                // subject matter: occupancy says where the
                                // ring is now, this says what the compensator
                                // had to throw away to get it there.
                                ui.label(drift_summary_line(&stats));
                                if let Some(detail) = drift_detail_line(&stats) {
                                    ui.small(detail);
                                }
                                if stats.drift_correcting {
                                    ui.colored_label(
                                        theme::AMBER_ADVISORY,
                                        "⟳ correcting now — input backlog is being \
                                         walked back down to nominal",
                                    );
                                }
                                ui.label(format!(
                                    "Replay RAM: {:.1} MB",
                                    stats.replay_ram_bytes as f64 / 1e6
                                ));
                                if stats.replay_low_memory {
                                    ui.colored_label(
                                        theme::AMBER_ADVISORY,
                                        "⚠ Replay RAM need exceeded available system RAM at \
                                         startup — some channels may have lost replay",
                                    );
                                }
                            }
                            None => {
                                ui.label("Audio not running.");
                            }
                        }
                        match &network_clients {
                            Some(clients) => {
                                ui.label(format!("Network clients: {}", clients.len()));
                                for client in clients {
                                    ui.small(format!(
                                        "  {} ({:?}) — {}",
                                        client.name, client.kind, client.remote_addr
                                    ));
                                }
                            }
                            None => {
                                ui.label("Network clients: — (server not running)");
                            }
                        }
                        if let Some(status) = &network_status {
                            ui.small(status);
                        }
                        match &mdns_status {
                            Some(mictrace_server::net::mdns::MdnsStatus::Announced {
                                name,
                                port,
                            }) => {
                                ui.small(format!("mDNS: announced as \"{name}\" on port {port}"));
                            }
                            Some(mictrace_server::net::mdns::MdnsStatus::Failed(err)) => {
                                ui.colored_label(
                                    theme::AMBER_ADVISORY,
                                    format!(
                                        "mDNS announce failed: {err} (manual host:port entry still \
                                         works)"
                                    ),
                                );
                            }
                            None => {
                                ui.small("mDNS: — (server not running)");
                            }
                        }
                        ui.separator();

                        ui.heading("Latency test");
                        let button_label = if test_running {
                            "Latency test (running…)"
                        } else {
                            "Latency test"
                        };
                        if ui
                            .add_enabled(
                                audio_stats.is_some() && !test_running,
                                egui::Button::new(button_label),
                            )
                            .clicked()
                        {
                            latency_test_requested.store(true, Ordering::Relaxed);
                        }
                        if let Some(stats) = audio_stats {
                            match stats.spare_input {
                                // 1-indexed for display, matching the Patch
                                // Editor's "Input N" labels.
                                Some(input) => ui.small(format!(
                                    "Will use spare Input {} — cable your loopback source into \
                                     that specific physical input, not just any input.",
                                    input + 1
                                )),
                                None => ui.small(
                                    "Every device input is currently patched — unpatch one in \
                                     the Patch Editor to free an input for the loopback cable.",
                                ),
                            };
                        }
                        if let Some(result) = last_latency {
                            ui.label(format!(
                                "Loopback round trip: {:.1} ms ({} samples)  •  Est. total \
                                 added latency: {:.1} ms (+{:.0} ms tick interval)",
                                result.round_trip_ms,
                                result.round_trip_samples,
                                result.estimated_total_ms,
                                engine_thread::TICK_INTERVAL.as_secs_f32() * 1000.0,
                            ));
                            ui.small(format!(
                                "Round trip includes up to {:.0} ms of test-delivery scheduling \
                                 overhead (the impulse waits for the tick thread's next wake \
                                 before it's sent). Real monitored audio never goes through that \
                                 path, so treat this as a conservative overestimate, not a \
                                 change in your actual monitoring latency.",
                                engine_thread::TICK_INTERVAL.as_secs_f32() * 1000.0,
                            ));
                        }
                        if let Some(err) = &latency_error {
                            ui.colored_label(theme::FATAL_ERROR, err);
                        }
                        ui.separator();

                        ui.label("Audio devices");
                        egui::ScrollArea::vertical()
                            .id_salt("device-list")
                            .max_height(80.0)
                            .show(ui, |ui| {
                                if devices.is_empty() {
                                    ui.label("No audio devices found.");
                                }
                                for device in &devices {
                                    let kind = match device.kind {
                                        DeviceKind::Input => "in",
                                        DeviceKind::Output => "out",
                                    };
                                    let default_marker =
                                        if device.is_default { " (default)" } else { "" };
                                    ui.label(format!(
                                        "[{kind}] {}{default_marker} — {} ch @ {} Hz",
                                        device.name, device.channels, device.sample_rate
                                    ));
                                }
                            });
                        ui.separator();

                        ui.label("Log");
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in log_ring.recent_n(100) {
                                    ui.monospace(line);
                                }
                            });
                    });
                },
            );
        }

        // 30 Hz repaint while audio is running (05 §5.10), a start is in
        // flight — the latter so `poll_audio_start` actually gets called
        // again promptly once the background replay-ring build lands,
        // rather than waiting on the next unrelated input event to redraw —
        // or a client connection is live, since the FD/level cards there are
        // fed by a background `tokio` task mutating shared state that egui
        // never learns about on its own (same reasoning as the Diagnostics
        // viewport's timer above). Fully event-driven (no repaint request)
        // once stopped/idle/disconnected.
        if self.audio.is_some() || self.pending_audio_start.is_some() || client_mode {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

#[cfg(test)]
mod tests {
    /// Every server-side `ChannelUpdated` must carry the actor's current
    /// `photo_id`, and the only way to guarantee that across this file's
    /// emit sites is for them all to go through `WirePhotos::channel_updated`/
    /// `decorate_delta`. Those handlers need a live `NetworkServer` to
    /// observe, so this scans the non-test source instead: a new raw
    /// `DeltaPayload::ChannelUpdated(..)` construction here would silently
    /// leave clients without a headshot, and fails this test.
    #[test]
    fn no_raw_channel_updated_broadcasts() {
        let source = include_str!("app.rs");
        let production = &source[..source.find("#[cfg(test)]").expect("test module")];
        let raw: Vec<_> = production
            .lines()
            .enumerate()
            .filter(|(_, line)| {
                let code = line.trim_start();
                !code.starts_with("//") && code.contains("DeltaPayload::ChannelUpdated(")
            })
            .map(|(n, _)| n + 1)
            .collect();
        assert!(
            raw.is_empty(),
            "raw ChannelUpdated at app.rs lines {raw:?}: use WirePhotos::channel_updated / \
             decorate_delta so the delta carries photo_id"
        );
    }

    use super::*;

    /// A `CreationContext` for `MictraceApp::new` to read `egui_ctx` from in
    /// tests — never a real window/HWND, and `egui_appmenu::AppMenu::new`
    /// never asks this one for either: under `cfg(test)` it always uses its
    /// in-window fallback backend regardless of target OS (`muda` needs the
    /// real process main thread, which `cargo test`'s harness threads
    /// aren't), so only the type needs to line up here, not real platform
    /// content.
    fn test_creation_context() -> eframe::CreationContext<'static> {
        eframe::CreationContext::_new_kittest(egui::Context::default())
    }

    // --- sidebar toggles must not renumber widget ids ----------------------

    /// Drives the whole UI headlessly for `passes` frames, clicking the
    /// toolbar button labelled `label` partway through, and returns every
    /// widget rect egui flagged as having changed id while staying put.
    ///
    /// egui paints those as a 2 px red stroke
    /// (`Style::debug.warn_if_rect_changes_id`, on by default under
    /// `debug_assertions`), which is what this scrapes: no other red-stroked
    /// rect exists in this UI (card alert tints stroke in the muted
    /// `AlertTint` colors, never `Color32::RED`).
    #[cfg(debug_assertions)]
    fn click_toolbar_button(label: &str) -> (bool, Vec<egui::Rect>) {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        ctx.all_styles_mut(|style| style.debug.warn_if_rect_changes_id = true);
        let input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        let click = |pos| {
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }]
        };
        let release = |pos| {
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }]
        };

        let mut target = egui::Pos2::ZERO;
        let mut flagged = Vec::new();
        for pass in 0..6 {
            let events = match pass {
                2 => vec![egui::Event::PointerMoved(target)],
                3 => click(target),
                4 => release(target),
                _ => Vec::new(),
            };
            let out = ctx.run_ui(input(events), |ui| app.render_root(ui));
            // The click lands on pass 4; only what follows it is interesting.
            if pass > 2 {
                flagged.extend(out.shapes.iter().filter_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Rect(r) if r.stroke.color == egui::Color32::RED => {
                        Some(r.rect)
                    }
                    _ => None,
                }));
            }
            if pass == 1 {
                // Locate the button by its own painted label.
                target = out
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                            Some(egui::Rect::from_min_size(t.pos, t.galley.size()).center())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("no `{label}` button painted in the toolbar"));
            }
        }
        let opened = match label {
            "Alerts" => app.show_alerts_panel,
            "Solo" => app.solo_mode_armed,
            "⚙" => app.show_settings,
            other => panic!("unhandled toolbar button {other}"),
        };
        (opened, flagged)
    }

    /// Sibling to `click_toolbar_button` for panels that no longer have a
    /// painted toolbar label to click — Notebook and Groups moved to the
    /// menu bar (Show, TODO X.46). Flips `set_open` directly between render
    /// passes instead of driving a synthetic click, then scrapes the same
    /// `Color32::RED` "id changed while staying put" rects
    /// `click_toolbar_button` does. The regression under test is the
    /// sidebar docking (`render_root`'s explicit central-panel id), not the
    /// toolbar click that used to trigger it, so setting the field directly
    /// is equivalent coverage — the docking code has no idea whether a
    /// button click or a menu checkbox is what flipped the bool.
    #[cfg(debug_assertions)]
    fn toggle_sidebar_field(set_open: fn(&mut MictraceApp)) -> Vec<egui::Rect> {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        ctx.all_styles_mut(|style| style.debug.warn_if_rect_changes_id = true);
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let mut flagged = Vec::new();
        for pass in 0..3 {
            if pass == 1 {
                set_open(&mut app);
            }
            let out = ctx.run_ui(input(), |ui| app.render_root(ui));
            if pass >= 1 {
                flagged.extend(out.shapes.iter().filter_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Rect(r) if r.stroke.color == egui::Color32::RED => {
                        Some(r.rect)
                    }
                    _ => None,
                }));
            }
        }
        flagged
    }

    /// Opening a sidebar must not renumber the ids of the widgets that stayed
    /// where they were.
    ///
    /// Every sidebar docks into the same parent `Ui` as the main content, and
    /// egui derives a child `Ui`'s *unique* id (the seed for every
    /// auto-generated widget id under it) from its parent's auto-id counter —
    /// so a `CentralPanel` docked after a conditionally-rendered sidebar gets
    /// a different id for every widget inside it depending on whether that
    /// sidebar rendered. `render_root` pins the main content's `Ui` to an
    /// explicit id to keep that from happening; without it, opening Alerts or
    /// Notebook renumbered the whole toolbar and channel grid, and debug
    /// builds flashed a red rect over every widget that hadn't moved.
    ///
    /// Alerts still has a painted toolbar label to drive through a real
    /// click (`click_toolbar_button`); Notebook and Groups don't any more
    /// The Big LTC window is undecorated (spec/05 §5.5), so the OS gives it
    /// no titlebar to move it by — dragging its own content is the only way
    /// it can be repositioned at all, and before X.52 it wasn't, leaving the
    /// window pinned wherever it first opened.
    ///
    /// Asserts the *command*, not a position: `StartDrag` hands the drag to
    /// the window manager, so there's no in-process movement to observe.
    #[test]
    fn dragging_the_big_ltc_clock_asks_the_window_manager_to_move_it() {
        let ctx = egui::Context::default();
        theme::apply(&ctx, theme::Options::default());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(560.0, 220.0));
        let press = egui::pos2(280.0, 150.0);
        let mut commands = Vec::new();
        // Press, then move past egui's drag threshold on the next frame —
        // `drag_started_by` only fires once the pointer has actually moved.
        let frames = [
            vec![egui::Event::PointerMoved(press)],
            vec![egui::Event::PointerButton {
                pos: press,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            vec![egui::Event::PointerMoved(press + egui::vec2(40.0, 25.0))],
        ];
        for events in frames {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    start_drag_on(ui, rect);
                });
            });
            if let Some(root) = output.viewport_output.get(&egui::ViewportId::ROOT) {
                commands.extend(root.commands.iter().cloned());
            }
        }
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::StartDrag)),
            "dragging the clock face sent no StartDrag: {commands:?}"
        );
    }

    /// (TODO X.46 moved them into the Show menu), so they go through
    /// `toggle_sidebar_field` instead — same assertion, different trigger.
    #[cfg(debug_assertions)]
    #[test]
    fn opening_a_sidebar_does_not_renumber_widget_ids() {
        let (opened, flagged) = click_toolbar_button("Alerts");
        assert!(opened, "clicking `Alerts` did not open its sidebar");
        assert!(
            flagged.is_empty(),
            "opening `Alerts` changed the id of {} widget(s) that stayed put, e.g. {:?}",
            flagged.len(),
            &flagged[..flagged.len().min(3)]
        );

        fn set_notebook_open(app: &mut MictraceApp) {
            app.show_notebook_panel = true;
        }
        fn set_groups_open(app: &mut MictraceApp) {
            app.show_groups_panel = true;
        }
        for (label, set_open) in [
            ("Notebook", set_notebook_open as fn(&mut MictraceApp)),
            ("Groups", set_groups_open),
        ] {
            let flagged = toggle_sidebar_field(set_open);
            assert!(
                flagged.is_empty(),
                "opening `{label}` changed the id of {} widget(s) that stayed put, e.g. {:?}",
                flagged.len(),
                &flagged[..flagged.len().min(3)]
            );
        }
    }

    /// Toggling Solo/Settings must not renumber either button's own id — the
    /// single-widget version of `opening_a_sidebar_does_not_renumber_widget_ids`
    /// (`plain_variant_button`'s doc comment). Unlike that test, the bug here
    /// was on the *widget itself* switching between a bare `ui.button()` and
    /// `md3::variant_button` across its own on/off toggle, so both directions
    /// matter — open *and* close each flashed the cog independently.
    #[cfg(debug_assertions)]
    #[test]
    fn toggling_solo_or_settings_does_not_renumber_the_button_itself() {
        let (armed, flagged) = click_toolbar_button("Solo");
        assert!(armed, "clicking Solo did not arm it");
        assert!(
            flagged.is_empty(),
            "arming Solo changed the id of {} widget(s) that stayed put, e.g. {:?}",
            flagged.len(),
            &flagged[..flagged.len().min(3)]
        );

        let (opened, flagged) = click_toolbar_button("⚙");
        assert!(opened, "clicking the cog did not open Settings");
        assert!(
            flagged.is_empty(),
            "opening Settings changed the id of {} widget(s) that stayed put, e.g. {:?}",
            flagged.len(),
            &flagged[..flagged.len().min(3)]
        );

        // Closing must be checked separately from opening: the bug was in
        // the button switching *back* to its plain state, which
        // `toggle_sidebar_field` can't drive since it always starts from a
        // fresh (closed) app.
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.show_settings = true;
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        ctx.all_styles_mut(|style| style.debug.warn_if_rect_changes_id = true);
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let mut flagged = Vec::new();
        for pass in 0..3 {
            if pass == 1 {
                app.show_settings = false;
            }
            let out = ctx.run_ui(input(), |ui| app.render_root(ui));
            if pass >= 1 {
                flagged.extend(out.shapes.iter().filter_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Rect(r) if r.stroke.color == egui::Color32::RED => {
                        Some(r.rect)
                    }
                    _ => None,
                }));
            }
        }
        assert!(
            flagged.is_empty(),
            "closing Settings changed the id of {} widget(s) that stayed put, e.g. {:?}",
            flagged.len(),
            &flagged[..flagged.len().min(3)]
        );
    }

    // --- the card's fixed square footprint -----------------------------

    /// Both card paths must land *exactly* on the square the grid reserved
    /// for them, at every zoom — that square is what the flex-wrap layout
    /// spaces cards by and what the photo/initials overlay paints into, so a
    /// card that overshoots it draws over its neighbour and one that
    /// undershoots leaves a ragged gap in the row.
    ///
    /// `channel_card`'s own tests check that nothing *inside* the card
    /// escapes the square; this checks that the square the card claims from
    /// egui is the one `CardZoom::size` promised.
    #[test]
    fn cards_land_exactly_on_their_zoom_footprint_in_both_modes() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let channels = app
            .channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut cards = build_channel_cards(
            &channels,
            &[],
            &ListenSelection::None,
            &HashMap::new(),
            &[],
            &HashMap::new(),
            &[],
            &mictrace_core::actor::ActorLibrary::default(),
        );
        let mut card = cards.remove(0);
        // A telemetry-less card paints a placeholder baseline; a
        // telemetry-bearing one paints RF bars, quality dots and a battery
        // pill. An alert tint additionally swaps the card's 1 px hairline
        // for a 1.5 px coloured border. None of it may move the footprint.
        for (rf, battery, tint) in [
            (None, None, None),
            (Some(-70_i16), Some(74_u8), None),
            (Some(-70), Some(74), Some(alerts_panel::AlertTint::Peak)),
        ] {
            card.rf_a_dbm = rf;
            card.rf_b_dbm = rf;
            card.quality = rf.map(|_| 4);
            card.battery = battery;
            card.alert_tint = tint;
            for zoom in CardZoom::ALL {
                app.set_card_zoom(zoom);
                for network in [false, true] {
                    let ctx = egui::Context::default();
                    crate::theme::apply(&ctx, crate::theme::Options::default());
                    let mut rect = egui::Rect::NOTHING;
                    let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            rect = ui
                                .scope(|ui| {
                                    if network {
                                        app.show_network_card(ui, &card);
                                    } else {
                                        app.show_card(ui, &card);
                                    }
                                })
                                .response
                                .rect;
                        });
                    });
                    assert_eq!(
                        rect.size(),
                        zoom.size(),
                        "zoom={zoom:?} network={network} rf={rf:?} battery={battery:?} \
                         tint={tint:?}"
                    );
                }
            }
        }
    }

    /// `solo_button`'s middle state (selection lives on, mode isn't armed)
    /// used to be built with `Button::stroke()` — the literal X.38 bug,
    /// not just an analogous one: an outline applied after egui had already
    /// computed the frame's margin from the *previous* state's stroke
    /// width. `solo_button` now goes through `md3::variant_button`'s scoped
    /// `Style` mutation instead (see that function's doc comment), so this
    /// pins down that all three of its states — plain, outlined, and
    /// solid-armed — hold their footprint under the pointer.
    ///
    /// This toolbar used to carry an identical guard for the Connect
    /// button, `connect_button_footprint_does_not_move_on_hover` — deleted
    /// along with `connect_button` itself (TODO X.46: Connect moved from a
    /// toolbar button to a Window-menu item, so there is no toolbar
    /// footprint left to pin). Solo is the button that actually had the
    /// bug in the first place, and it goes through the identical
    /// `md3::variant_button` path, so this test alone still covers the
    /// mechanism the deleted one existed for.
    #[test]
    fn solo_button_footprint_does_not_move_on_hover() {
        fn measure(armed: bool, solo_count: usize, hover: bool) -> (f32, bool) {
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx, crate::theme::Options::default());
            let mut rect = egui::Rect::NOTHING;
            let mut hovered = false;
            for _ in 0..3 {
                let mut input = egui::RawInput::default();
                if hover && rect.is_finite() {
                    input.events.push(egui::Event::PointerMoved(rect.center()));
                }
                let _ = ctx.run_ui(input, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let response = solo_button(ui, armed, solo_count);
                        rect = response.rect;
                        hovered = response.hovered();
                    });
                });
            }
            (rect.width(), hovered)
        }

        for (armed, solo_count) in [(false, 0), (false, 2), (true, 1)] {
            let (at_rest, _) = measure(armed, solo_count, false);
            let (under_pointer, hovered) = measure(armed, solo_count, true);
            assert!(
                hovered,
                "armed={armed} solo_count={solo_count}: pointer never hovered"
            );
            assert_eq!(
                at_rest, under_pointer,
                "armed={armed} solo_count={solo_count}: Solo resized on hover"
            );
        }
    }

    /// The zoom stepper has to actually change what the grid draws — a
    /// control that silently no-ops is worse than no control.
    #[test]
    fn the_zoom_setting_round_trips_through_the_grid() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        assert_eq!(app.card_zoom(), CardZoom::default());
        for zoom in CardZoom::ALL {
            app.set_card_zoom(zoom);
            assert_eq!(app.card_zoom(), zoom);
        }
    }

    #[test]
    fn buffer_frames_label_distinguishes_known_from_device_default() {
        assert_eq!(buffer_frames_label(Some(240)), "240 frames");
        assert_eq!(buffer_frames_label(None), "device default");
    }

    // --- paint_rf_lane's window-cull + gap-segmented polyline ---------------

    fn sample_at(at: Instant, rf_a_dbm: Option<i16>) -> TelemetrySample {
        TelemetrySample {
            at,
            rf_a_dbm,
            rf_b_dbm: None,
            quality: None,
            battery: None,
            carrier: true,
        }
    }

    #[test]
    fn rf_samples_in_window_culls_entries_older_than_the_window_entirely() {
        let t0 = Instant::now();
        let history = vec![
            sample_at(t0, Some(-50)),
            sample_at(t0 + Duration::from_secs(1), Some(-51)),
            sample_at(t0 + Duration::from_secs(2), Some(-52)),
            sample_at(t0 + Duration::from_secs(3), Some(-53)),
        ];
        // "now" lands exactly on the last sample; a 500 ms window keeps only
        // that one (the others are 1-3 s old).
        let now = t0 + Duration::from_secs(3);
        let visible = rf_samples_in_window(&history, now, Duration::from_millis(500));
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].rf_a_dbm, Some(-53));
    }

    #[test]
    fn rf_samples_in_window_keeps_everything_when_the_window_covers_all_of_it() {
        let t0 = Instant::now();
        let history = vec![sample_at(t0, Some(-50)), sample_at(t0, Some(-51))];
        let visible = rf_samples_in_window(&history, t0, Duration::from_secs(300));
        assert_eq!(visible.len(), 2);
    }

    // --- telemetry_series_for_clip (spec/08 §8.6's telemetry.json) --------

    const RATE: u32 = 48_000;

    /// Absolute sample-time `secs` seconds behind a `live_edge` of 600 s.
    fn samples_behind(secs: f64) -> u64 {
        (600.0 - secs) as u64 * u64::from(RATE)
    }

    #[test]
    fn telemetry_series_rebases_readings_onto_the_clips_own_timebase() {
        let now = Instant::now();
        // Readings 30 s, 20 s and 10 s behind now.
        let history = vec![
            sample_at(now - Duration::from_secs(30), Some(-50)),
            sample_at(now - Duration::from_secs(20), Some(-90)),
            sample_at(now - Duration::from_secs(10), Some(-55)),
        ];
        // A 15 s clip starting 30 s behind the live edge — so the first
        // reading lands at t_s 0, the second at 10, and the third (which
        // would land at 20) falls past its end.
        let live_edge = 600 * u64::from(RATE);
        let range = samples_behind(30.0)..samples_behind(15.0);

        let series = telemetry_series_for_clip(&history, now, live_edge, &range, RATE);

        assert_eq!(series.len(), 2);
        assert!((series[0].t_s - 0.0).abs() < 0.01, "{}", series[0].t_s);
        assert_eq!(series[0].rf_a_dbm, Some(-50));
        assert!((series[1].t_s - 10.0).abs() < 0.01, "{}", series[1].t_s);
        assert_eq!(series[1].rf_a_dbm, Some(-90));
    }

    /// The wireless-artifact case this whole change exists for: the RF dip
    /// has to survive into the bundle at the offset it actually happened,
    /// not collapse to a single `t_s: 0` snapshot.
    #[test]
    fn telemetry_series_preserves_an_rf_dip_at_its_offset_in_the_clip() {
        let now = Instant::now();
        let history: Vec<TelemetrySample> = (0..60)
            .map(|i| {
                let secs_behind = 60 - i;
                // A dip 40 s behind now, i.e. 20 s into a clip that starts
                // 60 s back.
                let rf = if secs_behind == 40 { -95 } else { -45 };
                sample_at(now - Duration::from_secs(secs_behind), Some(rf))
            })
            .collect();
        let live_edge = 600 * u64::from(RATE);
        let range = samples_behind(60.0)..samples_behind(0.0);

        let series = telemetry_series_for_clip(&history, now, live_edge, &range, RATE);

        let dip = series
            .iter()
            .find(|e| e.rf_a_dbm == Some(-95))
            .expect("the dip must survive into the exported series");
        assert!((dip.t_s - 20.0).abs() < 0.01, "{}", dip.t_s);
        assert!(
            series.len() > 1,
            "a real series, not the one-snapshot export this replaced"
        );
    }

    /// Never backfilled with a fake reading — a clip older than the ring's
    /// retention exports no telemetry rather than a misdated one.
    #[test]
    fn telemetry_series_is_empty_for_a_clip_the_ring_no_longer_covers() {
        let now = Instant::now();
        let history = vec![sample_at(now - Duration::from_secs(5), Some(-50))];
        let live_edge = 600 * u64::from(RATE);
        // A 10 s clip that ended 100 s ago; the only retained reading is 5 s
        // old and so sits well past its end.
        let range = samples_behind(110.0)..samples_behind(100.0);

        let series = telemetry_series_for_clip(&history, now, live_edge, &range, RATE);

        assert!(series.is_empty());
    }

    #[test]
    fn telemetry_series_carries_every_axis_through_to_the_bundle() {
        let now = Instant::now();
        let mut sample = sample_at(now, Some(-45));
        sample.rf_b_dbm = Some(-48);
        sample.quality = Some(3);
        sample.battery = Some(72);
        sample.carrier = false;
        let live_edge = 600 * u64::from(RATE);
        let range = samples_behind(1.0)..samples_behind(0.0);

        let series = telemetry_series_for_clip(&[sample], now, live_edge, &range, RATE);

        assert_eq!(series.len(), 1);
        assert_eq!(series[0].rf_a_dbm, Some(-45));
        assert_eq!(series[0].rf_b_dbm, Some(-48));
        assert_eq!(series[0].quality, Some(3));
        assert_eq!(series[0].battery, Some(72));
        assert!(!series[0].carrier);
    }

    // --- padded_clip_range / regions_within_clip (spec/08 §8.9) -----------

    fn mark_over(id: u64, channel: ChannelId, range: Range<u64>) -> MarkedEvent {
        MarkedEvent {
            id,
            channel,
            mic: None,
            range,
            class: None,
            features: mictrace_core::marked_events::FeatureSlice {
                samples: Vec::new(),
            },
            author: "tester".to_string(),
            at: 0,
            note: None,
        }
    }

    #[test]
    fn padded_clip_range_adds_lead_in_and_lead_out_around_the_fault() {
        let valid = 0..(600 * u64::from(RATE));
        let fault = 100 * u64::from(RATE)..102 * u64::from(RATE);
        let clip = padded_clip_range(&valid, &fault, RATE);
        assert_eq!(clip.start, 95 * u64::from(RATE));
        assert_eq!(clip.end, 107 * u64::from(RATE));
    }

    /// The ring is the hard limit — padding can't invent audio that aged out
    /// the back of it, or run past the live edge.
    #[test]
    fn padded_clip_range_clamps_to_what_the_replay_ring_still_holds() {
        let valid = 99 * u64::from(RATE)..103 * u64::from(RATE);
        let fault = 100 * u64::from(RATE)..102 * u64::from(RATE);
        let clip = padded_clip_range(&valid, &fault, RATE);
        assert_eq!(clip, valid);
    }

    /// A range the ring no longer intersects at all is handed back untouched
    /// so the caller's own aged-out path reports it, rather than being
    /// silently inverted into a backwards range here.
    #[test]
    fn padded_clip_range_leaves_a_fully_aged_out_range_alone() {
        let valid = 500 * u64::from(RATE)..600 * u64::from(RATE);
        let fault = 10 * u64::from(RATE)..12 * u64::from(RATE);
        assert_eq!(padded_clip_range(&valid, &fault, RATE), fault);
    }

    /// The point of the whole change: the tech's mark lands as a bounded
    /// region *inside* the clip, at the right offset, instead of the import
    /// falling back to "the whole clip is the fault".
    #[test]
    fn regions_within_clip_rebases_a_mark_onto_the_clips_timebase() {
        let clip = 95 * u64::from(RATE)..107 * u64::from(RATE);
        let marks = vec![mark_over(
            1,
            4,
            100 * u64::from(RATE)..102 * u64::from(RATE),
        )];
        let regions = regions_within_clip(&marks, 4, &clip, RATE);
        assert_eq!(regions.len(), 1);
        assert!((regions[0].start_s - 5.0).abs() < 0.001);
        assert!((regions[0].end_s - 7.0).abs() < 0.001);
    }

    #[test]
    fn regions_within_clip_keeps_every_overlapping_mark_in_order() {
        let clip = 0..20 * u64::from(RATE);
        let marks = vec![
            mark_over(1, 4, 12 * u64::from(RATE)..13 * u64::from(RATE)),
            mark_over(2, 4, 3 * u64::from(RATE)..4 * u64::from(RATE)),
        ];
        let regions = regions_within_clip(&marks, 4, &clip, RATE);
        assert_eq!(
            regions.len(),
            2,
            "a second marked crackle is not clean context"
        );
        assert!(regions[0].start_s < regions[1].start_s);
    }

    #[test]
    fn regions_within_clip_ignores_other_channels_and_non_overlapping_marks() {
        let clip = 0..20 * u64::from(RATE);
        let marks = vec![
            mark_over(1, 5, 3 * u64::from(RATE)..4 * u64::from(RATE)),
            mark_over(2, 4, 90 * u64::from(RATE)..91 * u64::from(RATE)),
        ];
        assert!(regions_within_clip(&marks, 4, &clip, RATE).is_empty());
    }

    /// A mark running past the clip edge contributes only its visible part —
    /// claiming fault past the end of `audio.wav` would score the fixture
    /// gate against a span that doesn't exist.
    #[test]
    fn regions_within_clip_clamps_a_mark_overhanging_the_clip() {
        let clip = 10 * u64::from(RATE)..20 * u64::from(RATE);
        let marks = vec![mark_over(1, 4, 5 * u64::from(RATE)..25 * u64::from(RATE))];
        let regions = regions_within_clip(&marks, 4, &clip, RATE);
        assert_eq!(regions.len(), 1);
        assert!((regions[0].start_s - 0.0).abs() < 0.001);
        assert!((regions[0].end_s - 10.0).abs() < 0.001);
    }

    #[test]
    fn rf_line_segments_joins_a_contiguous_run_into_one_segment() {
        let t0 = Instant::now();
        let history = vec![
            sample_at(t0, Some(-50)),
            sample_at(t0, Some(-51)),
            sample_at(t0, Some(-52)),
        ];
        let segments = rf_line_segments(&history, |s| s.rf_a_dbm, |_| 0.0, f32::from);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].len(), 3);
    }

    #[test]
    fn rf_line_segments_breaks_into_a_new_segment_across_a_missing_reading() {
        let t0 = Instant::now();
        let history = vec![
            sample_at(t0, Some(-50)),
            sample_at(t0, Some(-51)),
            sample_at(t0, None), // a real gap: the receiver reported nothing this tick
            sample_at(t0, Some(-52)),
            sample_at(t0, Some(-53)),
        ];
        let segments = rf_line_segments(&history, |s| s.rf_a_dbm, |_| 0.0, f32::from);
        assert_eq!(
            segments.len(),
            2,
            "a missing reading must never bridge into one connected line"
        );
        assert_eq!(segments[0].len(), 2);
        assert_eq!(segments[1].len(), 2);
    }

    #[test]
    fn rf_line_segments_drops_a_lone_point_stranded_by_gaps_on_both_sides() {
        let t0 = Instant::now();
        let history = vec![
            sample_at(t0, None),
            sample_at(t0, Some(-50)),
            sample_at(t0, None),
        ];
        let segments = rf_line_segments(&history, |s| s.rf_a_dbm, |_| 0.0, f32::from);
        assert!(
            segments.is_empty(),
            "a single isolated point has nothing to draw a line between"
        );
    }

    // --- paint_rf_lane's quality ribbon spans -------------------------------

    fn quality_sample_at(at: Instant, quality: Option<u8>) -> TelemetrySample {
        TelemetrySample {
            quality,
            ..sample_at(at, Some(-60))
        }
    }

    /// Each sample's span runs to the *next* sample's x, one span per
    /// distinct quality value — the contiguity that keeps the ribbon from
    /// crawling (see [`rf_quality_spans`]).
    #[test]
    fn rf_quality_spans_fill_the_gap_to_the_next_sample() {
        let t0 = Instant::now();
        let history = vec![
            quality_sample_at(t0, Some(5)),
            quality_sample_at(t0 + Duration::from_secs(1), Some(3)),
        ];
        // x = 10 px per elapsed second, live edge at 100.
        let spans = rf_quality_spans(
            &history,
            |at| at.saturating_duration_since(t0).as_secs_f32() * 10.0,
            100.0,
        );
        assert_eq!(spans, vec![(0.0, 10.0, 5), (10.0, 100.0, 3)]);
    }

    #[test]
    fn rf_quality_spans_merge_a_run_of_equal_readings_into_one() {
        let t0 = Instant::now();
        let history: Vec<_> = (0..4)
            .map(|i| quality_sample_at(t0 + Duration::from_secs(i), Some(5)))
            .collect();
        let spans = rf_quality_spans(
            &history,
            |at| at.saturating_duration_since(t0).as_secs_f32() * 10.0,
            100.0,
        );
        assert_eq!(
            spans,
            vec![(0.0, 100.0, 5)],
            "an unchanging reading is one band, not one tick per poll"
        );
    }

    #[test]
    fn rf_quality_spans_leave_a_hole_where_a_sample_has_no_quality() {
        let t0 = Instant::now();
        let history = vec![
            quality_sample_at(t0, Some(5)),
            quality_sample_at(t0 + Duration::from_secs(1), None),
            quality_sample_at(t0 + Duration::from_secs(2), Some(5)),
        ];
        let spans = rf_quality_spans(
            &history,
            |at| at.saturating_duration_since(t0).as_secs_f32() * 10.0,
            100.0,
        );
        assert_eq!(
            spans,
            vec![(0.0, 10.0, 5), (20.0, 100.0, 5)],
            "a missing reading stays a gap rather than being merged across"
        );
    }

    #[test]
    fn rf_quality_spans_are_empty_without_any_quality_readings() {
        let t0 = Instant::now();
        let history = vec![quality_sample_at(t0, None)];
        assert!(rf_quality_spans(&history, |_| 0.0, 100.0).is_empty());
    }

    // --- telemetry_reading_for_channel (evaluate_alerts' telemetry join,
    // spec/04 §4.5, TODO M5.5) -----------------------------------------

    fn telemetry_update(
        channel: Option<u16>,
        battery: Option<u8>,
    ) -> mictrace_proto::TelemetryUpdate {
        mictrace_proto::TelemetryUpdate::new(
            "mock:demo".into(),
            0,
            channel,
            battery,
            Some(-40),
            Some(-40),
            Some(5),
            true,
        )
    }

    #[test]
    fn telemetry_reading_for_channel_finds_the_bound_update() {
        let updates = vec![
            telemetry_update(Some(1), Some(80)),
            telemetry_update(Some(2), Some(15)),
        ];
        let reading = telemetry_reading_for_channel(&updates, 2).expect("channel 2 is bound");
        assert_eq!(reading.battery, Some(15));
        assert_eq!(reading.rf_a_dbm, Some(-40));
        assert!(reading.carrier);
    }

    #[test]
    fn telemetry_reading_for_channel_is_none_for_an_unbound_or_missing_channel() {
        let updates = vec![
            telemetry_update(None, Some(80)), // reported, but not bound to any channel
            telemetry_update(Some(1), Some(80)),
        ];
        // Channel 3 has no entry at all.
        assert!(telemetry_reading_for_channel(&updates, 3).is_none());
        // The one entry that IS present but unbound (`channel: None`) must
        // never be mistaken for channel 3's (or anyone's) reading.
        assert!(telemetry_reading_for_channel(&[telemetry_update(None, Some(80))], 3).is_none());
    }

    // --- telemetry_history must not survive a project/session swap ---------

    fn stub_telemetry_history() -> HashMap<u32, TelemetryHistory> {
        let mut history = HashMap::new();
        let mut ring = TelemetryHistory::default();
        ring.push_if_due(Instant::now(), &telemetry_update(Some(0), Some(80)));
        history.insert(0, ring);
        history
    }

    #[test]
    fn new_show_clears_the_telemetry_history_ring() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.telemetry_history = stub_telemetry_history();
        app.new_show();
        assert!(
            app.telemetry_history.is_empty(),
            "File > New must not let a previous show's RF history bleed into the new one"
        );
    }

    #[test]
    fn apply_show_file_clears_the_telemetry_history_ring() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.telemetry_history = stub_telemetry_history();
        app.apply_show_file(app.build_show_file());
        assert!(
            app.telemetry_history.is_empty(),
            "File > Open must not let the previously-loaded show's RF history bleed into the \
             newly-opened one"
        );
    }

    // --- show-file durability: output patch + autosave ---------------------

    fn custom_output_patch() -> OutputPatch {
        use mictrace_core::patch::MonitorBus;
        let mut patch = OutputPatch::new();
        patch.set(6, MonitorBus::Left);
        patch.set(7, MonitorBus::Right);
        patch
    }

    #[test]
    fn show_file_round_trips_the_output_patch() {
        let app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        *app.output_patch.lock().unwrap() = custom_output_patch();
        let show = app.build_show_file();
        assert_eq!(
            show.project.output_patch,
            custom_output_patch(),
            "Save must write the operator's actual monitor routing, not the stereo-front default"
        );

        let mut other = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        other.apply_show_file(show);
        assert_eq!(
            *other.output_patch.lock().unwrap(),
            custom_output_patch(),
            "File > Open must restore the saved monitor routing"
        );

        other.new_show();
        assert_eq!(
            *other.output_patch.lock().unwrap(),
            OutputPatch::stereo_front(),
            "File > New must drop back to the default monitor routing"
        );
    }

    #[test]
    fn show_file_round_trips_the_group_alert_overrides() {
        let app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let tuned = AlertThresholds {
            rf_min_dbm: -70,
            ..AlertThresholds::default()
        };
        app.alert_group_overrides.lock().unwrap().insert(5, tuned);
        let show = app.build_show_file();
        assert_eq!(show.alert_group_overrides.get(&5), Some(&tuned));

        // Through actual JSON, not just the struct: the map is keyed by
        // `GroupId` (u32), and serde_json stringifies integer keys — this
        // is the assertion that they come back.
        let json = serde_json::to_string(&show).expect("show file serializes");
        let loaded: ShowFile =
            serde_json::from_str(&json).expect("integer-keyed override map survives JSON");
        assert_eq!(loaded.alert_group_overrides.get(&5), Some(&tuned));

        let mut other = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        other.apply_show_file(loaded);
        assert_eq!(
            other.alert_group_overrides.lock().unwrap().get(&5),
            Some(&tuned),
            "File > Open must restore the saved group overrides"
        );

        other.new_show();
        assert!(
            other.alert_group_overrides.lock().unwrap().is_empty(),
            "File > New must drop the previous show's group overrides"
        );
    }

    #[test]
    fn removing_a_group_drops_its_alert_override() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.alert_group_overrides
            .lock()
            .unwrap()
            .insert(9, AlertThresholds::default());
        app.dispatch_remove_group(CommandOrigin::Server, 9);
        assert!(
            app.alert_group_overrides.lock().unwrap().is_empty(),
            "a recreated group with a recycled id must not inherit a dead group's thresholds"
        );
    }

    fn autosave_temp_show_path(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mictrace-autosave-test-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("show.mictrace")
    }

    #[test]
    fn autosave_writes_the_show_after_the_debounce_without_a_manual_save() {
        let path = autosave_temp_show_path("debounce");
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.current_show_path = Some(path.clone());

        // The constructor stamps `autosave_last_check` at real "now", so the
        // first past-the-throttle poll is one interval later.
        let t0 = Instant::now() + AUTOSAVE_CHECK_INTERVAL;
        assert!(
            !app.poll_autosave_at(t0),
            "first poll only seeds the baseline"
        );
        assert!(
            !path.exists(),
            "seeding the baseline must not write anything"
        );

        app.channels.lock().unwrap()[0].name = "Lead Vox".to_string();
        let t1 = t0 + AUTOSAVE_CHECK_INTERVAL;
        assert!(app.poll_autosave_at(t1), "a change arms the debounce");
        assert!(
            !path.exists(),
            "nothing is written before the debounce elapses"
        );

        let t2 = t1 + Duration::from_secs(3);
        assert!(
            !app.poll_autosave_at(t2),
            "once the debounce elapses the save fires and the pending flag clears"
        );
        let saved = ShowFile::load(&path).expect("the autosaved show loads back");
        assert_eq!(
            saved.project.channels[0].name, "Lead Vox",
            "the autosaved file carries the unsaved edit"
        );
    }

    #[test]
    fn autosave_ignores_an_edit_reverted_inside_the_debounce_window() {
        let path = autosave_temp_show_path("reverted");
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.current_show_path = Some(path.clone());

        let t0 = Instant::now() + AUTOSAVE_CHECK_INTERVAL;
        assert!(!app.poll_autosave_at(t0));
        let original = app.channels.lock().unwrap()[0].name.clone();

        app.channels.lock().unwrap()[0].name = "Oops".to_string();
        let t1 = t0 + AUTOSAVE_CHECK_INTERVAL;
        assert!(app.poll_autosave_at(t1), "the edit arms the debounce");

        app.channels.lock().unwrap()[0].name = original;
        let t2 = t1 + AUTOSAVE_CHECK_INTERVAL;
        assert!(
            !app.poll_autosave_at(t2),
            "a reverted edit disarms the debounce instead of keeping the event loop awake"
        );
        assert!(
            !path.exists(),
            "nothing to save means nothing written — no churned .bak either"
        );
    }

    #[test]
    fn disconnect_action_clears_the_telemetry_history_ring() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.telemetry_history = stub_telemetry_history();
        app.pending_connect_actions
            .lock()
            .unwrap()
            .push(crate::connect_window::ConnectAction::Disconnect);
        app.apply_pending_connect_actions();
        assert!(
            app.telemetry_history.is_empty(),
            "an operator disconnect must not let the old rig's RF history bleed into whatever \
             connects next"
        );
    }

    // --- TODO M4.15: client-mode replay-export WAV bytes -------------------

    #[test]
    fn wav_header_bytes_matches_the_canonical_44_byte_mono_16_bit_pcm_layout() {
        let header = wav_header_bytes(48_000, 96_000, 8);
        assert_eq!(header.len(), 44);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), 44);
        assert_eq!(&header[8..12], b"WAVE");
        assert_eq!(&header[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(header[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(header[20..22].try_into().unwrap()), 1);
        assert_eq!(
            u16::from_le_bytes(header[22..24].try_into().unwrap()),
            1,
            "mono"
        );
        assert_eq!(
            u32::from_le_bytes(header[24..28].try_into().unwrap()),
            48_000
        );
        assert_eq!(
            u32::from_le_bytes(header[28..32].try_into().unwrap()),
            96_000
        );
        assert_eq!(u16::from_le_bytes(header[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(header[34..36].try_into().unwrap()), 16);
        assert_eq!(&header[36..40], b"data");
        assert_eq!(u32::from_le_bytes(header[40..44].try_into().unwrap()), 8);
    }

    #[test]
    fn wav_bytes_from_i16_mono_round_trips_samples_verbatim_after_the_header() {
        let samples: Vec<i16> = vec![0, 1, -1, i16::MAX, i16::MIN, 12_345];
        let bytes = wav_bytes_from_i16_mono(44_100, &samples);
        assert_eq!(bytes.len(), 44 + samples.len() * 2);
        // byte_rate = sample_rate * 2 (mono, 16-bit).
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            88_200
        );
        let decoded: Vec<i16> = bytes[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(decoded, samples, "samples must survive byte-for-byte");
    }

    #[test]
    fn wav_bytes_from_i16_mono_of_an_empty_slice_is_just_the_header() {
        let bytes = wav_bytes_from_i16_mono(48_000, &[]);
        assert_eq!(bytes.len(), 44);
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 0);
    }

    #[test]
    fn write_replay_export_wav_rejects_an_empty_samples_result_without_touching_the_filesystem() {
        let path = std::env::temp_dir().join(format!(
            "mictrace-test-empty-replay-export-{}.wav",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let result = mictrace_server::net::client_audio::ReplayAudioResult {
            channel: 0,
            start: 0,
            sample_rate: 48_000,
            samples: vec![],
        };
        let message = write_replay_export_wav(&result, &path);
        assert!(message.contains("Export failed"));
        assert!(
            !path.exists(),
            "an empty-samples result must not write a file at all"
        );
    }

    #[test]
    fn write_replay_export_wav_writes_the_exact_wav_bytes_to_disk() {
        let path = std::env::temp_dir().join(format!(
            "mictrace-test-replay-export-{}.wav",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let samples = vec![100i16, -100, 200, -200];
        let result = mictrace_server::net::client_audio::ReplayAudioResult {
            channel: 3,
            start: 1_000,
            sample_rate: 48_000,
            samples: samples.clone(),
        };
        let message = write_replay_export_wav(&result, &path);
        assert!(message.starts_with("Exported to"));
        let bytes = std::fs::read(&path).expect("file must have been written");
        assert_eq!(bytes, wav_bytes_from_i16_mono(48_000, &samples));
        let _ = std::fs::remove_file(&path);
    }

    fn ring_with_overruns(capacity: usize, overruns: usize) -> Arc<SampleRing> {
        let ring = Arc::new(SampleRing::new(capacity));
        for i in 0..(capacity + overruns) {
            ring.push(i as f32);
        }
        ring
    }

    /// A ring holding exactly `len` unread samples (no pop), so
    /// `len() as f32 / capacity() as f32` lands at a known occupancy
    /// fraction. `capacity` is rounded up to a power of two by `SampleRing`
    /// itself, same as production.
    fn ring_with_len(capacity: usize, len: usize) -> Arc<SampleRing> {
        let ring = Arc::new(SampleRing::new(capacity));
        for i in 0..len {
            ring.push(i as f32);
        }
        ring
    }

    /// Builds a `DiagnosticsStats` with everything zeroed but the drift
    /// fields, which is all the helpers under test read.
    fn drift_stats_fixture(
        passes: u64,
        discarded: u64,
        last_pass: u64,
        last_end: Option<u64>,
        correcting: bool,
    ) -> DiagnosticsStats {
        DiagnosticsStats {
            input_xruns: 0,
            output_slips: 0,
            output_drops: 0,
            output_duplicates: 0,
            output_underruns: 0,
            input_buffer_frames: None,
            output_buffer_frames: None,
            tick_load_fraction: 0.0,
            tick_load_last_duration: Duration::ZERO,
            tick_load_peak: Duration::ZERO,
            tick_load_average: Duration::ZERO,
            tick_load_p50: None,
            tick_load_p99: None,
            tick_load_p999: None,
            tick_load_over_budget_count: 0,
            tick_load_tick_count: 0,
            tick_load_deficit_count: 0,
            tick_load_deficit_cumulative: Duration::ZERO,
            tick_load_deficit_max: Duration::ZERO,
            client_connected_seconds: 0.0,
            client_peak_concurrent: 0,
            replay_ram_bytes: 0,
            replay_low_memory: false,
            spare_input: None,
            input_occupancy_frac: 0.0,
            input_occupancy_peak_frac: 0.0,
            drift_passes: passes,
            drift_samples_discarded: discarded,
            drift_last_pass_samples: last_pass,
            drift_last_pass_end: last_end,
            drift_correcting: correcting,
            sample_rate: 48_000,
            // A session's uptime is always at least as long as its last
            // completed pass's end stamp -- reusing that here keeps this
            // fixture internally consistent without every call site needing
            // its own value.
            session_uptime_samples: last_end.unwrap_or(0),
        }
    }

    #[test]
    fn drift_summary_reads_as_prose_when_nothing_has_happened() {
        let stats = drift_stats_fixture(0, 0, 0, None, false);
        assert_eq!(
            drift_summary_line(&stats),
            "Input drift corrections: none this session",
            "three zeroes would make an operator work out that nothing happened"
        );
        assert!(
            drift_detail_line(&stats).is_none(),
            "no completed pass means no correlation line to show"
        );
    }

    #[test]
    fn drift_summary_reports_passes_samples_and_recovered_latency() {
        // 5424 samples at 48kHz = 0.113s -- one full 8192-ring recovery.
        let stats = drift_stats_fixture(2, 5424, 2712, None, false);
        let line = drift_summary_line(&stats);
        assert!(line.contains("2 passes"), "got {line}");
        assert!(line.contains("5424 samples"), "got {line}");
        assert!(line.contains("0.1s"), "recovered latency shown: {line}");

        // Singular, because "1 passes" reads like a bug report.
        let one = drift_summary_line(&drift_stats_fixture(1, 240, 240, None, false));
        assert!(one.contains("1 pass ·"), "got {one}");
    }

    #[test]
    fn drift_detail_line_carries_the_engine_clock_for_alert_correlation() {
        // 48000 * 3723.5s -> 01:02:03.500 on the engine clock.
        let stats = drift_stats_fixture(1, 5424, 5424, Some(178_728_000), false);
        let detail = drift_detail_line(&stats).expect("a completed pass has a detail line");
        assert!(
            detail.contains("01:02:03.500"),
            "must be lineable-up against alert times: {detail}"
        );
        assert!(detail.contains("5424 samples"), "got {detail}");
    }

    #[test]
    fn format_engine_clock_renders_hours_minutes_seconds_millis() {
        assert_eq!(format_engine_clock(0, 48_000), "00:00:00.000");
        assert_eq!(format_engine_clock(48_000, 48_000), "00:00:01.000");
        assert_eq!(format_engine_clock(178_728_000, 48_000), "01:02:03.500");
        // A three-hour show stays readable rather than rolling over.
        assert_eq!(format_engine_clock(48_000 * 10_800, 48_000), "03:00:00.000");
        // A bogus rate clamps to 1 Hz rather than dividing by zero. The
        // resulting timecode is meaningless (one sample reads as one second),
        // but it's a value rather than a panic on the UI thread.
        assert_eq!(format_engine_clock(1, 0), "00:00:01.000");
    }

    #[test]
    fn diagnostics_report_includes_drift_and_log_lines() {
        let stats = drift_stats_fixture(1, 5424, 5424, Some(178_728_000), false);
        let report = diagnostics_report(
            Some(&stats),
            Some(1_268_400_000),
            Duration::from_secs(3_723),
            &["INFO  something happened".to_string()],
        );
        assert!(report.contains("App RAM (RSS): 1268.4 MB"), "{report}");
        assert!(
            report.contains("Input drift corrections: 1 pass"),
            "{report}"
        );
        assert!(report.contains("01:02:03.500"), "{report}");
        assert!(report.contains("Sample rate: 48000 Hz"), "{report}");
        assert!(
            report.contains("INFO  something happened"),
            "log lines are the whole reason to copy rather than screenshot: {report}"
        );
        // TODO X.28: app uptime (process lifetime, 3723s -> 01:02:03) and
        // session uptime (engine clock, driven by the fixture's own
        // session_uptime_samples) must both be present and distinguishable.
        assert!(
            report.contains("App uptime: 01:02:03 (process lifetime)"),
            "{report}"
        );
        assert!(
            report.contains("Audio session uptime:") && report.contains("(session lifetime)"),
            "{report}"
        );
    }

    // --- TODO X.37: scheduling-deficit ("forgiveness branch") readout.

    #[test]
    fn tick_load_deficit_line_formats_count_cumulative_and_max() {
        let stats = DiagnosticsStats {
            tick_load_deficit_count: 3,
            tick_load_deficit_cumulative: Duration::from_millis(12),
            tick_load_deficit_max: Duration::from_millis(9),
            ..drift_stats_fixture(0, 0, 0, None, false)
        };
        let line = tick_load_deficit_line(&stats);
        assert!(line.contains("3 ticks"), "got {line}");
        assert!(line.contains("12.00 ms"), "cumulative discard: {line}");
        assert!(line.contains("max 9.00 ms"), "worst single discard: {line}");
    }

    #[test]
    fn tick_load_deficit_line_uses_singular_for_exactly_one() {
        let stats = DiagnosticsStats {
            tick_load_deficit_count: 1,
            tick_load_deficit_cumulative: Duration::from_millis(4),
            tick_load_deficit_max: Duration::from_millis(4),
            ..drift_stats_fixture(0, 0, 0, None, false)
        };
        let line = tick_load_deficit_line(&stats);
        assert!(
            line.contains("1 tick ·"),
            "singular \"1 tick\", not \"1 ticks\": {line}"
        );
    }

    #[test]
    fn tick_load_deficit_line_reads_as_zero_when_nothing_was_forgiven() {
        let stats = drift_stats_fixture(0, 0, 0, None, false);
        let line = tick_load_deficit_line(&stats);
        assert!(line.contains("0 ticks"), "got {line}");
        assert!(line.contains("0.00 ms"), "got {line}");
    }

    #[test]
    fn diagnostics_report_includes_the_scheduling_deficit_line() {
        let stats = DiagnosticsStats {
            tick_load_deficit_count: 2,
            tick_load_deficit_cumulative: Duration::from_millis(6),
            tick_load_deficit_max: Duration::from_millis(5),
            ..drift_stats_fixture(1, 5424, 5424, Some(178_728_000), false)
        };
        let report = diagnostics_report(Some(&stats), None, Duration::from_secs(1), &[]);
        assert!(
            report.contains("Scheduling deficit (forgiven): 2 ticks"),
            "the Copy-diagnostics dump must carry the same deficit line the panel shows: {report}"
        );
    }

    // --- TODO X.39: session-cumulative client-connected time.

    #[test]
    fn client_connected_line_reads_as_zero_when_no_client_ever_connected() {
        let stats = drift_stats_fixture(0, 0, 0, None, false);
        let line = client_connected_line(&stats);
        assert_eq!(line, "Client-connected time: 00:00:00 (peak 0 concurrent)");
    }

    #[test]
    fn client_connected_line_formats_duration_and_peak() {
        let stats = DiagnosticsStats {
            // 1h02m03s.
            client_connected_seconds: 3_723.0,
            client_peak_concurrent: 2,
            ..drift_stats_fixture(0, 0, 0, None, false)
        };
        let line = client_connected_line(&stats);
        assert_eq!(line, "Client-connected time: 01:02:03 (peak 2 concurrent)");
    }

    #[test]
    fn client_connected_line_truncates_sub_second_remainder() {
        // Whole-seconds formatting (`format_duration_hms`, TODO X.28) —
        // matches every other wall-clock-scale duration in this panel, not
        // `format_engine_clock`'s millisecond precision.
        let stats = DiagnosticsStats {
            client_connected_seconds: 59.9,
            client_peak_concurrent: 1,
            ..drift_stats_fixture(0, 0, 0, None, false)
        };
        let line = client_connected_line(&stats);
        assert_eq!(line, "Client-connected time: 00:00:59 (peak 1 concurrent)");
    }

    #[test]
    fn diagnostics_report_includes_the_client_connected_line() {
        let stats = DiagnosticsStats {
            client_connected_seconds: 125.0,
            client_peak_concurrent: 2,
            ..drift_stats_fixture(1, 5424, 5424, Some(178_728_000), false)
        };
        let report = diagnostics_report(Some(&stats), None, Duration::from_secs(1), &[]);
        assert!(
            report.contains("Client-connected time: 00:02:05 (peak 2 concurrent)"),
            "the Copy-diagnostics dump must carry the same client-connected line the panel \
             shows: {report}"
        );
    }

    #[test]
    fn diagnostics_report_still_useful_with_no_audio_session() {
        let report = diagnostics_report(
            None,
            None,
            Duration::from_secs(90),
            &["WARN  device vanished".to_string()],
        );
        assert!(report.contains("Audio not running."), "{report}");
        assert!(report.contains("App RAM (RSS): unavailable"), "{report}");
        assert!(report.contains("WARN  device vanished"), "{report}");
        // App uptime must still show even with no session -- it's a
        // process-lifetime figure, independent of whether audio is running
        // (TODO X.28, same convention as `App RAM (RSS)` itself).
        assert!(
            report.contains("App uptime: 00:01:30 (process lifetime)"),
            "{report}"
        );
    }

    #[test]
    fn patched_input_xruns_ignores_unpatched_inputs() {
        let rings = vec![
            ring_with_overruns(4, 5), // device input 0: patched below
            ring_with_overruns(4, 7), // device input 1: left unpatched
        ];
        let mut patch = Patch::new();
        patch.set(0, 0);
        assert_eq!(patched_input_xruns(&rings, &patch, 2), rings[0].overruns());
        assert!(
            rings[1].overruns() > 0,
            "sanity: input 1 really did overrun"
        );
    }

    #[test]
    fn patched_input_xruns_sums_across_multiple_patched_inputs() {
        let rings = vec![ring_with_overruns(4, 2), ring_with_overruns(4, 3)];
        let mut patch = Patch::new();
        patch.set(0, 0);
        patch.set(1, 1);
        assert_eq!(
            patched_input_xruns(&rings, &patch, 2),
            rings[0].overruns() + rings[1].overruns()
        );
    }

    /// Regression coverage for the field bug this bound fixes: a patch entry
    /// surviving a channel-count shrink (`Patch::ensure_default_mapping` is
    /// grow-only; `resize_channels_for_device` doesn't touch the patch) maps
    /// to a device ring the engine's `0..channel_count` fan-out never asks
    /// for — same "no consumer" situation as an outright unpatched input,
    /// and must be excluded the same way.
    #[test]
    fn patched_input_xruns_ignores_entries_above_channel_count() {
        let rings = vec![
            ring_with_overruns(4, 5), // device input 0 -> channel 0: still active
            ring_with_overruns(4, 9), // device input 1 -> channel 5: stale, above the cap
        ];
        let mut patch = Patch::new();
        patch.set(0, 0);
        patch.set(1, 5);
        // channel_count shrunk to 1: only channel 0 is drained by the engine.
        assert_eq!(patched_input_xruns(&rings, &patch, 1), rings[0].overruns());
        assert!(
            rings[1].overruns() > 0,
            "sanity: the stale ring really did overrun"
        );
    }

    #[test]
    fn patched_input_occupancy_frac_ignores_unpatched_inputs() {
        // Unpatched input 1 is deliberately left full (no consumer drains
        // it, by design — same premise as
        // `patched_input_xruns_ignores_unpatched_inputs`); it must not drag
        // the reported occupancy up to 100%.
        let rings = vec![
            ring_with_len(8, 2), // device input 0: patched below, 25% full
            ring_with_len(8, 8), // device input 1: left unpatched, 100% full
        ];
        let mut patch = Patch::new();
        patch.set(0, 0);
        assert_eq!(patched_input_occupancy_frac(&rings, &patch, 2), 0.25);
    }

    #[test]
    fn patched_input_occupancy_frac_takes_the_worst_case_across_patched_inputs() {
        let rings = vec![ring_with_len(8, 2), ring_with_len(8, 6)];
        let mut patch = Patch::new();
        patch.set(0, 0);
        patch.set(1, 1);
        assert_eq!(patched_input_occupancy_frac(&rings, &patch, 2), 0.75);
    }

    #[test]
    fn patched_input_occupancy_frac_is_zero_with_nothing_patched() {
        let rings = vec![ring_with_len(8, 8)];
        let patch = Patch::new();
        assert_eq!(patched_input_occupancy_frac(&rings, &patch, 1), 0.0);
    }

    /// Same regression as `patched_input_xruns_ignores_entries_above_
    /// channel_count`, for the occupancy readout — matters even more here
    /// since `fold(0.0, f32::max)` means a single stale, permanently-full
    /// ring would otherwise pin the whole readout at 100% regardless of how
    /// healthy the real channels are.
    #[test]
    fn patched_input_occupancy_frac_ignores_entries_above_channel_count() {
        let rings = vec![
            ring_with_len(8, 2), // device input 0 -> channel 0: active, 25% full
            ring_with_len(8, 8), // device input 1 -> channel 5: stale, 100% full
        ];
        let mut patch = Patch::new();
        patch.set(0, 0);
        patch.set(1, 5);
        assert_eq!(patched_input_occupancy_frac(&rings, &patch, 1), 0.25);
    }

    #[test]
    fn occupancy_history_drops_oldest_past_capacity() {
        let history = OccupancyHistory::default();
        for i in 0..(OCCUPANCY_HISTORY_CAPACITY + 10) {
            history.push(i as f32);
        }
        let recent = history.recent();
        assert_eq!(recent.len(), OCCUPANCY_HISTORY_CAPACITY);
        // Oldest-first: the first 10 pushed (0..10) should have fallen off.
        assert_eq!(recent.first(), Some(&10.0));
        assert_eq!(
            recent.last(),
            Some(&(OCCUPANCY_HISTORY_CAPACITY as f32 + 9.0))
        );
    }

    #[test]
    fn occupancy_history_clear_empties_it() {
        let history = OccupancyHistory::default();
        history.push(0.5);
        history.push(0.9);
        history.clear();
        assert!(history.recent().is_empty());
    }

    #[test]
    fn needed_replay_ram_bytes_matches_the_spec_arithmetic() {
        // spec/01 §memory budget: "× 128 channels = 3.7 GB" at the standard
        // 300 s window, 48 kHz.
        let needed = needed_replay_ram_bytes(128, 48_000, 300);
        assert_eq!(needed, 128 * 48_000 * 2 * 300);
        assert!(
            (3_600_000_000..3_700_000_000).contains(&needed),
            "128 ch @ 300 s should land right around 3.7 GB, got {needed}"
        );
    }

    #[test]
    fn needed_replay_ram_bytes_scales_with_window_length() {
        let short = needed_replay_ram_bytes(16, 48_000, 60);
        let long = needed_replay_ram_bytes(16, 48_000, 300);
        assert_eq!(long, short * 5, "5x the window should be 5x the RAM need");
    }

    #[test]
    fn replay_store_total_ram_bytes_sums_only_successful_channels() {
        let (_writer0, handle0) = ReplayWriter::create_with_capacity(48_000, 1_000).unwrap();
        let (_writer1, handle1) = ReplayWriter::create_with_capacity(48_000, 3_000).unwrap();
        // Channel 1's ring "failed to create" — must contribute nothing.
        let store = ReplayStore(vec![Some(handle0), None, Some(handle1)]);
        assert_eq!(store.total_ram_bytes(), (1_000 + 3_000) * 2);
    }

    #[test]
    fn replay_store_total_ram_bytes_is_zero_when_empty() {
        assert_eq!(ReplayStore::default().total_ram_bytes(), 0);
    }

    /// Self-cleaning output dir for export tests; unique per test so
    /// parallel runners never collide.
    struct TempOutDir(PathBuf);

    impl TempOutDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mictrace-app-{name}-{}-{}",
                std::process::id(),
                std::thread::current()
                    .name()
                    .unwrap_or("t")
                    .replace(':', "_")
            ));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for TempOutDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn run_export_to_writes_a_wav_through_the_m24_read_path() {
        let out_dir = TempOutDir::new("export-ok");
        std::fs::create_dir_all(&out_dir.0).unwrap_or_else(|e| panic!("mkdir: {e}"));
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 48_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.25_f32; 4_800]);

        // The live writer stays open: the scrub window's export runs
        // against a recording session, and `ReplayReader` coexists with it
        // by design.
        let store = ReplayStore(vec![Some(handle)]);
        let wav = out_dir.0.join("out.wav");
        let message = run_export_to(&store, 0, &(0..4_800), &wav);

        let bytes = std::fs::read(&wav).unwrap_or_else(|e| panic!("exported wav: {e}"));
        // 44-byte canonical header + 4800 i16 samples.
        assert_eq!(bytes.len(), 44 + 4_800 * 2);
        assert!(message.contains("Exported to"), "got: {message}");
    }

    #[test]
    fn run_export_to_clamps_to_what_the_ring_still_holds() {
        let out_dir = TempOutDir::new("export-clamp");
        std::fs::create_dir_all(&out_dir.0).unwrap_or_else(|e| panic!("mkdir: {e}"));
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        // 2500 samples through a 1000-sample ring: only 1500..2500 survive.
        writer.append(&[0.5_f32; 2_500]);

        let store = ReplayStore(vec![Some(handle)]);
        let wav = out_dir.0.join("out.wav");
        // The UI's stale snapshot wanted everything (0..2500).
        let message = run_export_to(&store, 0, &(0..2_500), &wav);
        let bytes = std::fs::read(&wav)
            .unwrap_or_else(|e| panic!("export should clamp and still write; got {message}: {e}"));
        assert_eq!(
            bytes.len(),
            44 + 1_000 * 2,
            "should only contain the 1000 surviving samples"
        );
    }

    #[test]
    fn run_export_to_rejects_a_fully_aged_out_range() {
        let out_dir = TempOutDir::new("export-aged");
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]); // valid range is now 4000..5000

        let store = ReplayStore(vec![Some(handle)]);
        let wav = out_dir.0.join("out.wav");
        let message = run_export_to(&store, 0, &(0..500), &wav);
        assert!(
            message.contains("range no longer in the replay window"),
            "a range with no overlap left must fail, not export silence; got: {message}"
        );
        assert!(
            !wav.exists(),
            "must not write a partial/silence file on rejection"
        );
    }

    /// The Apply button makes resizing something an operator does repeatedly
    /// while setting up, so a resize must not throw away the names, actors or
    /// mic links they just entered. Growing previously rebuilt the whole list.
    #[test]
    fn resize_channels_for_device_preserves_existing_channels_when_growing() {
        let mut channels = build_channel_entries(4);
        channels[0].name = "Anna".to_string();
        channels[2].name = "Lead Vox".to_string();
        let mut focused_index = 1;

        resize_channels_for_device(&mut channels, &mut focused_index, 16);

        assert_eq!(channels.len(), 16);
        assert_eq!(channels[0].name, "Anna", "operator's name survived");
        assert_eq!(channels[2].name, "Lead Vox");
        assert_eq!(channels[4].name, "Ch 5", "new channels get default names");
        assert_eq!(channels[15].id, 15, "ids stay contiguous and 0-based");
        assert_eq!(focused_index, 1, "focus is untouched when the grid grows");
    }

    #[test]
    fn resize_channels_for_device_shrinking_drops_only_the_tail() {
        let mut channels = build_channel_entries(16);
        channels[1].name = "Anna".to_string();
        let mut focused_index = 12;

        resize_channels_for_device(&mut channels, &mut focused_index, 4);

        assert_eq!(channels.len(), 4);
        assert_eq!(channels[1].name, "Anna");
        assert_eq!(
            focused_index, 3,
            "focus is pulled back inside the smaller grid"
        );
    }

    #[test]
    fn resize_channels_for_device_grows_the_grid_to_match_a_bigger_device() {
        let mut channels = build_channel_entries(1);
        let mut focused_index = 0;
        resize_channels_for_device(&mut channels, &mut focused_index, 16);
        assert_eq!(channels.len(), 16);
        assert_eq!(channels.last().unwrap().id, 15);
        assert_eq!(focused_index, 0);
    }

    #[test]
    fn resize_channels_for_device_shrinks_the_grid_and_clamps_focus() {
        let mut channels = build_channel_entries(16);
        let mut focused_index = 10;
        resize_channels_for_device(&mut channels, &mut focused_index, 2);
        assert_eq!(channels.len(), 2);
        assert_eq!(focused_index, 1, "focus must land inside the shrunk grid");
    }

    #[test]
    fn active_channel_count_passes_the_device_count_through_when_unset() {
        assert_eq!(active_channel_count(48, None), 48);
    }

    #[test]
    fn active_channel_count_caps_to_the_operator_chosen_limit() {
        assert_eq!(active_channel_count(48, Some(8)), 8);
    }

    #[test]
    fn active_channel_count_clamps_a_stale_cap_from_a_bigger_device() {
        // e.g. the operator set "8 of 48" on a Dante device, then switched to
        // a 2-channel interface — the cap must not ask for more channels
        // than are actually open.
        assert_eq!(active_channel_count(2, Some(8)), 2);
    }

    #[test]
    fn active_channel_count_never_caps_to_zero() {
        assert_eq!(active_channel_count(48, Some(0)), 1);
    }

    #[test]
    fn resize_channels_for_device_is_a_no_op_when_the_count_is_unchanged() {
        let mut channels = build_channel_entries(4);
        channels[2].name = "Renamed".to_string();
        let mut focused_index = 2;
        resize_channels_for_device(&mut channels, &mut focused_index, 4);
        assert_eq!(
            channels[2].name, "Renamed",
            "a same-count restart must not blow away the existing grid"
        );
        assert_eq!(focused_index, 2);
    }

    #[test]
    fn default_channels_and_patch_share_the_same_indexing() {
        let app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let patch = app.patch.lock().unwrap_or_else(|p| p.into_inner());
        let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!channels.is_empty());
        for ch in channels.iter() {
            assert_eq!(
                patch.input_for_channel(ch.id),
                Some(ch.id),
                "channel {} should be 1:1 patched to the same-numbered device input",
                ch.id
            );
        }
    }

    /// A waveform window's scrub click (`UiCommand::SoloChannel`) must solo
    /// that exact channel regardless of keyboard focus, and — unlike a
    /// plain card click — never toggle it back off: repeated clicks inside
    /// a channel's own scrub window (the normal scrub-to-a-new-position
    /// gesture) must keep that channel audible rather than silencing it on
    /// every other click.
    #[test]
    fn solo_channel_command_exclusively_solos_regardless_of_focus() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        assert!(
            app.focused_index != 3,
            "sanity: the test channel isn't already focus-adjacent"
        );
        app.handle_command(UiCommand::SoloChannel(3));
        assert_eq!(app.selection, ListenSelection::Solo(3));

        // Scrubbing a different channel's window replaces the solo, same as
        // clicking a different card.
        app.handle_command(UiCommand::SoloChannel(5));
        assert_eq!(app.selection, ListenSelection::Solo(5));

        // Scrubbing the already-soloed channel's window again (repeated
        // clicks while repositioning playback) must keep it soloed, not
        // release it.
        app.handle_command(UiCommand::SoloChannel(5));
        assert_eq!(app.selection, ListenSelection::Solo(5));
    }

    /// Closing a scrub window must both clear it and snap the shared
    /// transport back to LIVE — without a running session there's no
    /// transport queue to send to, so this only exercises the former, but
    /// it must not panic reaching for `session.transport` when `self.audio`
    /// is `None` (mirrors the other transport-command arms' `if let Some`
    /// guard).
    #[test]
    fn close_waveform_window_clears_the_open_field_and_does_not_panic_without_a_session() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(3);

        app.handle_command(UiCommand::CloseWaveformWindow(3));

        assert_eq!(app.open_waveform_window, None);
    }

    /// A stale close request (e.g. from a viewport that was already
    /// superseded this frame) must not clobber whatever channel's window is
    /// actually open now — only a close matching the currently-open channel
    /// may clear it. Covers the same race the field's doc comment calls out.
    #[test]
    fn close_waveform_window_ignores_a_stale_channel_that_is_no_longer_open() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(5);

        app.handle_command(UiCommand::CloseWaveformWindow(3));

        assert_eq!(app.open_waveform_window, Some(5));
    }

    #[test]
    fn export_channel_to_rejects_an_empty_range_without_a_running_session() {
        // No audio session running: `export_channel_to` must return early
        // (no session to read from) rather than panic on `session.audio`.
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.export_channel_to(7, PathBuf::from("/tmp/should-not-be-written.wav"));
        assert!(app.audio.is_none(), "sanity: still no session");
    }

    #[test]
    fn export_channel_range_to_rejects_an_empty_range_without_a_running_session() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.export_channel_range_to(
            3,
            50..50, // empty
            PathBuf::from("/tmp/should-not-be-written-range.wav"),
        );
        assert!(app.audio.is_none(), "sanity: still no session");
    }

    #[test]
    fn sample_feature_slice_reads_the_ring_and_reports_one_second_per_sample() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 96_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 96_000]);
        let store = ReplayStore(vec![Some(handle)]);

        let slice = sample_feature_slice(&store, None, 0, &(0..48_000))
            .unwrap_or_else(|e| panic!("sample_feature_slice: {e}"));

        assert_eq!(slice.samples.len(), 1);
        assert_eq!(slice.samples[0].at, 0);
        // 0.5 amplitude constant tone reads near -6 dBFS, both RMS and peak.
        assert!(
            (slice.samples[0].rms_db - (-6.0)).abs() < 1.0,
            "got {}",
            slice.samples[0].rms_db
        );
        assert!(
            (slice.samples[0].peak_db - (-6.0)).abs() < 1.0,
            "got {}",
            slice.samples[0].peak_db
        );
        // FD-derived fields are re-detected off the same buffer (X.56), and
        // a constant +0.5 signal is a textbook DC fault — so the point this
        // pins is that the detector actually ran, not that it stayed quiet.
        assert!(
            slice.samples[0].dc_offset > 0.0,
            "a constant +0.5 buffer must report a positive DC offset, got {}",
            slice.samples[0].dc_offset
        );
    }

    #[test]
    fn sample_feature_slice_reports_an_error_when_the_channel_has_no_ring() {
        let store = ReplayStore(vec![None]);
        let result = sample_feature_slice(&store, None, 0, &(0..1_000));
        assert!(
            result.is_err(),
            "a channel with no ring at all has nothing to embed and must not fabricate a slice"
        );
    }

    #[test]
    fn sample_feature_slice_clamps_to_what_the_ring_still_holds() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        // 2500 samples through a 1000-sample ring: only 1500..2500 survive.
        writer.append(&[0.5_f32; 2_500]);
        let store = ReplayStore(vec![Some(handle)]);

        let slice = sample_feature_slice(&store, None, 0, &(0..2_500))
            .unwrap_or_else(|e| panic!("sample_feature_slice: {e}"));

        // Only the 1000 surviving samples are read, starting at the clamped
        // range's own start rather than the caller's stale `0`.
        assert_eq!(slice.samples.len(), 1);
        assert_eq!(slice.samples[0].at, 1_500);
    }

    #[test]
    fn sample_feature_slice_rejects_a_fully_aged_out_range() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]); // valid range is now 4000..5000
        let store = ReplayStore(vec![Some(handle)]);

        let result = sample_feature_slice(&store, None, 0, &(0..500));

        assert!(
            result.is_err(),
            "a range with no overlap left must be rejected, not silently emptied \
             (M3.13 review major finding)"
        );
    }

    #[test]
    fn selection_still_replayable_rejects_a_fully_aged_out_range() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]); // valid range is now 4000..5000
        let store = ReplayStore(vec![Some(handle)]);

        assert!(!selection_still_replayable(&store, None, 0, &(0..500)));
    }

    /// "Pause the ring" (spec/05 §5.3) exists so a range being annotated
    /// survives the live ring rolling past it — so the frozen clip, not the
    /// live ring, has to be what answers here. Otherwise "Create mark" would
    /// grey out on exactly the selection the pause was taken to protect.
    #[test]
    fn a_frozen_clip_keeps_a_selection_markable_after_the_live_ring_aged_it_out() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]); // live valid range is now 4000..5000
        let store = ReplayStore(vec![Some(handle)]);
        let selection = 0..500;

        assert!(
            !selection_still_replayable(&store, None, 0, &selection),
            "precondition: the live ring really has aged this range out"
        );

        let frozen = FrozenClip::new(0, vec![0i16; 1_000]);
        assert!(selection_still_replayable(
            &store,
            Some(&frozen),
            0,
            &selection
        ));
    }

    /// The same substitution on the read path: sampling a mark's embedded
    /// slice must come out of the held clip, not fail against the live ring.
    #[test]
    fn sample_feature_slice_reads_the_frozen_clip_when_one_is_held() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]);
        let store = ReplayStore(vec![Some(handle)]);

        // Live valid range is 4000..5000, so this sits entirely behind it.
        let aged_out = 0..1_000;
        assert!(
            sample_feature_slice(&store, None, 0, &aged_out).is_err(),
            "precondition: aged out against the live ring"
        );

        let frozen = FrozenClip::new(0, vec![16_000i16; 48_000]);
        let slice = sample_feature_slice(&store, Some(&frozen), 0, &aged_out)
            .unwrap_or_else(|e| panic!("frozen read: {e}"));
        assert!(!slice.samples.is_empty());
    }

    /// A range outside the held clip is a genuine miss, not a fallback to the
    /// live ring — the clip is the source of truth while paused.
    #[test]
    fn sample_feature_slice_rejects_a_range_outside_the_frozen_clip() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]);
        let store = ReplayStore(vec![Some(handle)]);

        let frozen = FrozenClip::new(0, vec![16_000i16; 1_000]);
        assert!(sample_feature_slice(&store, Some(&frozen), 0, &(90_000..91_000)).is_err());
    }

    #[test]
    fn selection_still_replayable_accepts_a_range_still_partially_covered() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 2_500]); // valid range is now 1500..2500
        let store = ReplayStore(vec![Some(handle)]);

        // The caller's range (0..2500) only partly survives (1500..2500),
        // but that's still real audio to embed — not a rejection case.
        assert!(selection_still_replayable(&store, None, 0, &(0..2_500)));
    }

    #[test]
    fn selection_still_replayable_is_false_without_a_ring() {
        let store = ReplayStore(vec![None]);
        assert!(!selection_still_replayable(&store, None, 0, &(0..1_000)));
    }

    /// `apply_pending_server_commands` must drain the queue (so it never
    /// grows unbounded) even when there's no session for a `MarkFault` to
    /// land in — mirrors the "no session, nothing to do" guard every other
    /// session-scoped apply in this file already has, and must not panic.
    #[test]
    fn apply_pending_server_commands_drains_the_queue_without_a_running_session() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.pending_server_commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(mictrace_proto::Command::MarkFault {
                channel: 0,
                range: mictrace_proto::TimeRange::new(0, 1),
                class: None,
                note: None,
            });

        app.apply_pending_server_commands();

        assert!(app
            .pending_server_commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
    }

    #[test]
    fn apply_pending_server_commands_is_a_no_op_with_an_empty_queue() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        // Must not panic reaching for `self.audio` when there's nothing
        // queued either.
        app.apply_pending_server_commands();
        assert!(app.audio.is_none());
    }

    // --- Dispatcher unit tests (pure parts, spec/04 §4.6, TODO M4.5) -------
    //
    // `dispatch_command` itself needs a live `AudioSession` (a real `cpal`
    // device) for anything beyond the "no session" no-op path already
    // covered above -- these instead exercise the pure `apply_*` helpers
    // `dispatch_ack_alert`/`dispatch_mark_fault`/`dispatch_edit_channel`
    // delegate to, which is exactly where the actual mutation logic lives.

    fn fired_alert_engine() -> (AlertEngine, u64) {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let reading = ChannelReading {
            channel: 1,
            group: None,
            at: 0,
            dt_s: 0.1,
            meter: Some(mictrace_engine::meters::MeterFrame {
                channel: 1,
                rms_db: -10.0,
                peak_db: -0.5, // crosses the default -1.0 dBFS peak threshold
                clip: false,
            }),
            fd_score: None,
            telemetry: None,
        };
        let fired = engine.evaluate(&reading);
        assert_eq!(fired.len(), 1, "test setup must fire exactly one alert");
        (engine, fired[0].id)
    }

    #[test]
    fn apply_ack_alert_ack_transitions_the_engine_and_returns_the_event() {
        let (mut engine, id) = fired_alert_engine();
        let mut fd_captures = crate::fd_capture_store::FdCaptureStore::default();
        let event = apply_ack_alert(
            &mut engine,
            &mut fd_captures,
            id,
            mictrace_proto::AckVerdict::Ack,
            "tech1",
        )
        .expect("legal Ack transition must return the updated event");
        assert_eq!(
            event.status,
            mictrace_core::alerts::AlertStatus::Acked { by: "tech1".into() }
        );
        assert_eq!(
            engine.event(id).unwrap().status,
            mictrace_core::alerts::AlertStatus::Acked { by: "tech1".into() }
        );
    }

    #[test]
    fn apply_ack_alert_dismiss_transitions_the_engine_and_frees_any_fd_capture() {
        let (mut engine, id) = fired_alert_engine();
        let mut fd_captures = crate::fd_capture_store::FdCaptureStore::default();
        let event = apply_ack_alert(
            &mut engine,
            &mut fd_captures,
            id,
            mictrace_proto::AckVerdict::Dismiss,
            "tech1",
        )
        .expect("legal Dismiss transition must return the updated event");
        assert_eq!(
            event.status,
            mictrace_core::alerts::AlertStatus::Dismissed { by: "tech1".into() }
        );
        // No capture was actually open for this id -- `remove` on an absent
        // id must still be a harmless no-op (asserting mainly that this
        // doesn't panic).
        assert!(fd_captures.info().next().is_none());
    }

    #[test]
    fn apply_ack_alert_on_an_unknown_id_returns_none_without_panicking() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let mut fd_captures = crate::fd_capture_store::FdCaptureStore::default();
        assert!(apply_ack_alert(
            &mut engine,
            &mut fd_captures,
            999,
            mictrace_proto::AckVerdict::Ack,
            "tech1",
        )
        .is_none());
    }

    #[test]
    fn apply_ack_alert_on_an_already_acked_id_returns_none() {
        let (mut engine, id) = fired_alert_engine();
        let mut fd_captures = crate::fd_capture_store::FdCaptureStore::default();
        assert!(apply_ack_alert(
            &mut engine,
            &mut fd_captures,
            id,
            mictrace_proto::AckVerdict::Ack,
            "tech1",
        )
        .is_some());
        // Second Ack on the now-Acked alert is an illegal transition.
        assert!(apply_ack_alert(
            &mut engine,
            &mut fd_captures,
            id,
            mictrace_proto::AckVerdict::Ack,
            "tech2",
        )
        .is_none());
    }

    #[test]
    fn apply_edit_channel_renames_a_known_channel_and_returns_its_snapshot() {
        let mut channels = vec![
            ChannelEntry {
                id: 1,
                name: "Ch 1".into(),
                mic_link: None,
                mic_check: Default::default(),
                actor_link: None,
                spare: false,
            },
            ChannelEntry {
                id: 2,
                name: "Ch 2".into(),
                mic_link: None,
                mic_check: Default::default(),
                actor_link: None,
                spare: false,
            },
        ];
        let snapshot = apply_edit_channel(
            &mut channels,
            &mut Default::default(),
            2,
            mictrace_proto::ChannelPatch::new(Some("Lav 12".into())),
        )
        .expect("known channel with a name must return a snapshot");
        assert_eq!(snapshot.id, 2);
        assert_eq!(snapshot.name, "Lav 12");
        assert_eq!(channels[1].name, "Lav 12");
        assert_eq!(channels[0].name, "Ch 1", "must not touch the other channel");
    }

    #[test]
    fn apply_edit_channel_on_an_unknown_id_returns_none() {
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Ch 1".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }];
        assert!(apply_edit_channel(
            &mut channels,
            &mut Default::default(),
            99,
            mictrace_proto::ChannelPatch::new(Some("New name".into())),
        )
        .is_none());
    }

    #[test]
    fn apply_edit_channel_with_no_name_is_a_no_op() {
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Ch 1".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }];
        assert!(apply_edit_channel(
            &mut channels,
            &mut Default::default(),
            1,
            mictrace_proto::ChannelPatch::new(None)
        )
        .is_none());
        assert_eq!(channels[0].name, "Ch 1");
    }

    /// A client's `EditChannel` actor edit lands in the **library** (TODO
    /// X.31), linking the channel to a freshly created entry — this is the
    /// path that keeps client-mode "Edit actor…" working with no new wire
    /// messages (`apply_edit_channel`'s own doc comment).
    #[test]
    fn apply_edit_channel_adds_a_library_entry_for_an_unlinked_channels_actor() {
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Ch 1".into(),
            ..Default::default()
        }];
        let mut library = mictrace_core::actor::ActorLibrary::default();

        let snapshot = apply_edit_channel(
            &mut channels,
            &mut library,
            1,
            mictrace_proto::ChannelPatch::new(None).with_actor(Some(
                mictrace_proto::ActorProfileEntry::new(
                    "Anna".into(),
                    "Lead".into(),
                    Some("she/her".into()),
                    None,
                ),
            )),
        )
        .expect("known channel");

        assert_eq!(library.actors.len(), 1);
        assert_eq!(channels[0].actor_link, Some(0));
        assert_eq!(library.actors[0].profile.name, "Anna");
        assert_eq!(
            snapshot.actor.as_ref().map(|a| a.name.as_str()),
            Some("Anna")
        );
    }

    /// Editing an *already linked* channel's actor overwrites that library
    /// entry in place rather than adding a second one — so the edit follows
    /// the person to every channel they're on.
    #[test]
    fn apply_edit_channel_overwrites_the_linked_actor_across_every_channel() {
        let mut library = mictrace_core::actor::ActorLibrary::default();
        let anna = library.add(mictrace_core::actor::ActorProfile::new("Anna", "Lead"));
        let mut channels = vec![
            ChannelEntry {
                id: 1,
                actor_link: Some(anna),
                spare: false,
                ..Default::default()
            },
            ChannelEntry {
                id: 2,
                actor_link: Some(anna),
                spare: false,
                ..Default::default()
            },
        ];

        apply_edit_channel(
            &mut channels,
            &mut library,
            1,
            mictrace_proto::ChannelPatch::new(None).with_actor(Some(
                mictrace_proto::ActorProfileEntry::new(
                    "Anna Reyes".into(),
                    "Lead".into(),
                    None,
                    None,
                ),
            )),
        )
        .expect("known channel");

        assert_eq!(library.actors.len(), 1, "must not fork a second copy");
        assert_eq!(library.actors[0].profile.name, "Anna Reyes");
        assert_eq!(channels[0].actor_link, Some(anna));
        assert_eq!(
            channels[1].actor_link,
            Some(anna),
            "the other channel this actor is on must still resolve to them"
        );
    }

    /// Clearing a channel's actor unbinds the channel but leaves the person
    /// in the library — "nobody is on this channel" is not "delete this
    /// performer from the show" (`apply_edit_channel`'s doc comment).
    #[test]
    fn apply_edit_channel_clearing_an_actor_unlinks_without_deleting_them() {
        let mut library = mictrace_core::actor::ActorLibrary::default();
        let anna = library.add(mictrace_core::actor::ActorProfile::new("Anna", "Lead"));
        let mut channels = vec![ChannelEntry {
            id: 1,
            actor_link: Some(anna),
            spare: false,
            ..Default::default()
        }];

        let snapshot = apply_edit_channel(
            &mut channels,
            &mut library,
            1,
            mictrace_proto::ChannelPatch::new(None).with_actor(None),
        )
        .expect("known channel");

        assert_eq!(channels[0].actor_link, None);
        assert_eq!(library.actors.len(), 1, "the actor stays in the cast");
        assert_eq!(snapshot.actor, None);
    }

    #[test]
    fn apply_mark_fault_creates_a_marked_event_and_advances_the_id_counter() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 1_000]); // valid range is now 0..1000
        let store = ReplayStore(vec![Some(handle)]);
        let mut marked_events = Vec::new();
        let mut next_id = 5u64;

        let event = apply_mark_fault(
            &store,
            None,
            &mut marked_events,
            &mut next_id,
            500,
            0,
            0..1_000,
            Some(mictrace_core::marked_events::FaultClass::Moisture),
            "tech1".to_string(),
            &HashMap::new(),
        )
        .expect("a covered range must sample successfully");

        assert_eq!(event.id, 5);
        assert_eq!(next_id, 6, "the counter must advance past the assigned id");
        assert_eq!(marked_events.len(), 1);
        assert_eq!(marked_events[0].id, 5);
        assert_eq!(
            marked_events[0].class,
            Some(mictrace_core::marked_events::FaultClass::Moisture)
        );
        assert_eq!(marked_events[0].author, "tech1");
        assert!(!marked_events[0].features.samples.is_empty());
    }

    /// M5.8's fix: before this, `dispatch_mark_fault` always passed an empty
    /// map, so `MarkedEvent::mic` was silently `None` forever regardless of
    /// the channel's actual `mic_link` — which would have made the mic-asset
    /// history view's incident list (spec/05 §5.3) permanently empty. Pins
    /// that `apply_mark_fault` now actually resolves `mic` from whatever
    /// snapshot it's handed.
    #[test]
    fn apply_mark_fault_resolves_mic_from_the_supplied_link_snapshot() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1_000)
            .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 1_000]);
        let store = ReplayStore(vec![Some(handle)]);
        let mut marked_events = Vec::new();
        let mut next_id = 1u64;
        let mut mic_links = HashMap::new();
        mic_links.insert(0u16, 7u32);

        let event = apply_mark_fault(
            &store,
            None,
            &mut marked_events,
            &mut next_id,
            500,
            0,
            0..1_000,
            None,
            "tech1".to_string(),
            &mic_links,
        )
        .expect("a covered range must sample successfully");

        assert_eq!(event.mic, Some(7));
    }

    #[test]
    fn apply_mark_fault_on_an_aged_out_range_errs_and_appends_nothing() {
        let store = ReplayStore(vec![None]); // no ring at all for this channel
        let mut marked_events = Vec::new();
        let mut next_id = 1u64;

        let result = apply_mark_fault(
            &store,
            None,
            &mut marked_events,
            &mut next_id,
            0,
            0,
            0..100,
            None,
            "tech1".to_string(),
            &HashMap::new(),
        );

        assert!(result.is_err());
        assert!(marked_events.is_empty());
        assert_eq!(next_id, 1, "the counter must not advance on failure");
    }

    // --- apply_mic_link_action (spec/04 §4.7, spec/05 §5.3, M5.8) ---

    #[test]
    fn apply_mic_link_action_links_an_unlinked_channel_to_an_existing_asset() {
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }];
        let mut inventory = MicInventory::default();
        let id = inventory.add("H-14", "DPA 4061");

        let note = apply_mic_link_action(&mut channels, &mut inventory, 1, MicLinkAction::Link(id))
            .expect("channel 1 exists");

        assert_eq!(channels[0].mic_link, Some(id));
        assert!(note.contains("linked to H-14"), "note was: {note}");
    }

    #[test]
    fn apply_mic_link_action_unlink_clears_the_field_and_notes_it() {
        let mut inventory = MicInventory::default();
        let id = inventory.add("H-14", "DPA 4061");
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: Some(id),
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }];

        let note = apply_mic_link_action(&mut channels, &mut inventory, 1, MicLinkAction::Unlink)
            .expect("channel 1 exists");

        assert_eq!(channels[0].mic_link, None);
        assert!(note.contains("unlinked"), "note was: {note}");
    }

    #[test]
    fn apply_mic_link_action_create_and_link_adds_a_fresh_asset() {
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }];
        let mut inventory = MicInventory::default();

        let note = apply_mic_link_action(
            &mut channels,
            &mut inventory,
            1,
            MicLinkAction::CreateAndLink {
                label: "H-99".into(),
                kind: "Sanken COS-11".into(),
            },
        )
        .expect("channel 1 exists");

        let linked_id = channels[0]
            .mic_link
            .expect("must have linked the new asset");
        assert_eq!(inventory.get(linked_id).unwrap().label, "H-99");
        assert_eq!(inventory.get(linked_id).unwrap().kind, "Sanken COS-11");
        assert!(note.contains("linked to H-99"), "note was: {note}");
    }

    #[test]
    fn apply_mic_link_action_swap_notes_the_transition_between_two_linked_assets() {
        let mut inventory = MicInventory::default();
        let old_id = inventory.add("H-14", "DPA 4061");
        let new_id = inventory.add("H-15", "DPA 4061");
        let mut channels = vec![ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: Some(old_id),
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }];

        let note = apply_mic_link_action(
            &mut channels,
            &mut inventory,
            1,
            MicLinkAction::Link(new_id),
        )
        .expect("channel 1 exists");

        assert_eq!(channels[0].mic_link, Some(new_id));
        assert!(
            note.contains("swapped from H-14 to H-15"),
            "note was: {note}"
        );
    }

    #[test]
    fn apply_mic_link_action_returns_none_for_an_unknown_channel() {
        let mut channels: Vec<ChannelEntry> = Vec::new();
        let mut inventory = MicInventory::default();
        assert!(
            apply_mic_link_action(&mut channels, &mut inventory, 1, MicLinkAction::Unlink)
                .is_none()
        );
    }

    /// The alerts panel's Ack/Dismiss/"Ack all" click handlers construct
    /// `Command::AckAlert` and route it through `dispatch_command` (spec/04
    /// §4.6: "the server's own UI uses the identical command path", TODO
    /// M4.5) rather than mutating `AlertEngine` directly — this exercises
    /// that call path end to end (short of a live `AudioSession`, which
    /// `apply_ack_alert_*`'s tests above already cover for the actual
    /// mutation logic).
    #[test]
    fn apply_alert_action_ack_dismiss_and_ack_all_route_through_dispatch_command() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        // No session running -- these must reach `dispatch_ack_alert` (via
        // `dispatch_command`) and no-op there without panicking, the same
        // "no session, nothing to do" shape every dispatch handler has.
        app.apply_alert_action(alerts_panel::AlertAction::Ack(1));
        app.apply_alert_action(alerts_panel::AlertAction::Dismiss(2));
        app.apply_alert_action(alerts_panel::AlertAction::AckAll(vec![3, 4]));
        assert!(app.audio.is_none());
    }

    /// `Command::Listen` for a `Server` origin never touches the registry
    /// (`dispatch_listen`'s own doc comment: the server's own listen
    /// selection isn't `Command`-routed) -- with no session running this is
    /// trivially a no-op, exercised here mainly so `dispatch_command`'s full
    /// match arm set is covered and never panics reaching for `self.audio`.
    #[test]
    fn dispatch_command_listen_is_a_no_op_without_a_running_session() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::Listen(mictrace_proto::ListenSelection::solo(3)),
        );
        app.dispatch_command(
            CommandOrigin::Client(1),
            mictrace_proto::Command::Listen(mictrace_proto::ListenSelection::solo(3)),
        );
        assert!(app.audio.is_none());
    }

    /// Commands that decode fine but have no landing logic yet from a
    /// `Server` origin (spec/04 §4.6, TODO M4.5's design note:
    /// `AddNote`/`RecallSnapshot`, plus `RequestReplay`'s own
    /// documented `Server`-origin no-op, TODO M4.15's
    /// `dispatch_request_replay` doc comment) must be pure no-ops -- logged,
    /// never a panic, nothing queued or mutated. (`SetMicCheck` left this
    /// list at M5.10 — it applies for real now, covered by its own
    /// dispatch tests below.)
    #[test]
    fn dispatch_command_ignores_not_yet_implemented_commands_without_panicking() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::AddNote {
                target: mictrace_proto::NoteTarget::Show,
                text: "note".into(),
            },
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::RecallSnapshot { snapshot: 1 },
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::RequestReplay {
                channel: 1,
                range: mictrace_proto::TimeRange::new(0, 1),
            },
        );
        // Handshake/clock commands reaching dispatch_command (shouldn't in
        // practice) must also just be logged, never panic.
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::Ping { t: 0 },
        );
        assert!(app.audio.is_none());
    }

    /// M4.9's permission-gate resolution helper: without a running server
    /// (no `NetworkServer`, therefore no registry to resolve a `ClientId`'s
    /// fingerprint against) this must read `None` — the fail-closed input
    /// `mictrace_server::net::permissions::check` denies everything above
    /// listen-level for.
    #[test]
    fn client_permissions_is_none_without_a_running_session() {
        let app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        assert_eq!(app.client_permissions(1), None);
    }

    #[test]
    fn denial_detail_names_the_missing_permission() {
        assert!(denial_detail(mictrace_proto::DeniedPermission::Mark).contains("mark"));
        assert!(denial_detail(mictrace_proto::DeniedPermission::Edit).contains("edit"));
    }

    #[test]
    fn deny_client_command_without_a_session_is_a_harmless_no_op() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.deny_client_command(
            1,
            mictrace_proto::DeniedPermission::Mark,
            &mictrace_proto::Command::Ping { t: 0 },
        );
        assert!(app.audio.is_none());
    }

    /// `CommandOrigin::Server` must bypass the M4.9 permission gate
    /// entirely (`CommandOrigin`'s own doc comment: "the operator owns the
    /// machine") — proven here by actually mutating state through
    /// `dispatch_command`, not just "doesn't panic": `EditChannel` requires
    /// `edit`, and no session is running to resolve *any* client's
    /// permissions, yet a `Server`-origin call still renames the channel.
    #[test]
    fn dispatch_command_server_origin_bypasses_the_permission_gate() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::EditChannel {
                channel: 0,
                patch: mictrace_proto::ChannelPatch::new(Some("Renamed by operator".into())),
            },
        );
        let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(channels[0].name, "Renamed by operator");
    }

    /// `Command::SetMicCheck` from the server's own UI (spec/04 §4.2/§4.6,
    /// TODO M5.10): applies to the live project channels through the one
    /// dispatch chokepoint, re-stamping `Checked`'s `by` with the resolved
    /// origin name (the local operator here) rather than trusting the
    /// command's own claimed value.
    #[test]
    fn dispatch_set_mic_check_applies_and_stamps_the_resolved_actor() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::SetMicCheck {
                channel: 0,
                state: mictrace_proto::CheckState::Checked {
                    by: "Spoofed".into(),
                    at: 42,
                },
            },
        );
        let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
        match &channels[0].mic_check {
            mictrace_core::mic_check::CheckState::Checked { by, .. } => {
                assert_eq!(by, alerts_panel::LOCAL_OPERATOR);
            }
            other => panic!("expected Checked, got {other:?}"),
        }
    }

    /// `Command::ResetMicCheck` (spec/04 §4.2's "Start mic check", spec/05
    /// §5.6's [Reset all]): every channel back to `Unchecked`, and the
    /// completion-note edge detector re-armed.
    #[test]
    fn dispatch_reset_mic_check_all_resets_every_channel() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::SetMicCheck {
                channel: 0,
                state: mictrace_proto::CheckState::Attention,
            },
        );
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::ResetMicCheck {
                scope: mictrace_proto::MicCheckResetScope::All,
            },
        );
        let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
        assert!(channels
            .iter()
            .all(|c| c.mic_check == mictrace_core::mic_check::CheckState::Unchecked));
        assert!(!app.mic_check_was_complete);
    }

    /// spec/04 §4.2's "Mic check complete 18/18" edge detector: checking
    /// every channel flips `mic_check_was_complete` exactly at the
    /// crossing (the auto note fires once there), and a reset re-arms it.
    #[test]
    fn mic_check_completion_edge_fires_once_when_the_last_channel_is_checked() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let ids: Vec<u16> = {
            let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
            channels.iter().map(|c| c.id).collect()
        };
        assert!(!ids.is_empty(), "the default project must seed channels");
        for (i, id) in ids.iter().enumerate() {
            app.dispatch_command(
                CommandOrigin::Server,
                mictrace_proto::Command::SetMicCheck {
                    channel: *id,
                    state: mictrace_proto::CheckState::Checked {
                        by: String::new(),
                        at: 0,
                    },
                },
            );
            let expected_complete = i + 1 == ids.len();
            assert_eq!(
                app.mic_check_was_complete, expected_complete,
                "complete flag must flip only on the last channel"
            );
        }
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::ResetMicCheck {
                scope: mictrace_proto::MicCheckResetScope::All,
            },
        );
        assert!(
            !app.mic_check_was_complete,
            "a reset must re-arm the completion edge"
        );
    }

    /// The `Client`-origin fail-closed mirror for mic check (spec/03 §3.6,
    /// spec/04 §4.2's "any client with `mark` permission"): with no session
    /// running, a client's permissions can't be resolved, so `SetMicCheck`
    /// (mark-gated) must be denied before it ever mutates state.
    #[test]
    fn dispatch_command_client_origin_set_mic_check_is_denied_and_does_not_mutate_state() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.dispatch_command(
            CommandOrigin::Client(1),
            mictrace_proto::Command::SetMicCheck {
                channel: 0,
                state: mictrace_proto::CheckState::Attention,
            },
        );
        let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            channels[0].mic_check,
            mictrace_core::mic_check::CheckState::Unchecked
        );
    }

    /// The `Client`-origin mirror of the test above: with no session
    /// running, this client's permissions can't be resolved
    /// (`client_permissions_is_none_without_a_running_session`), so the
    /// M4.9 gate must deny `EditChannel` (it requires `edit`) *before*
    /// `dispatch_edit_channel` ever runs — proven by the channel name
    /// staying untouched, not just "no panic."
    #[test]
    fn dispatch_command_client_origin_edit_channel_is_denied_and_does_not_mutate_state() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        let original_name = app.channels.lock().unwrap_or_else(|p| p.into_inner())[0]
            .name
            .clone();
        app.dispatch_command(
            CommandOrigin::Client(1),
            mictrace_proto::Command::EditChannel {
                channel: 0,
                patch: mictrace_proto::ChannelPatch::new(Some("Should never apply".into())),
            },
        );
        let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            channels[0].name, original_name,
            "a denied EditChannel must not mutate channel state"
        );
    }

    /// `Command::Listen`/`Ping`/etc. (listen-level, `required_permission`
    /// returns `None`) must reach their match arm for a `Client` origin
    /// even with zero resolvable permissions — the gate only blocks
    /// `mark`/`edit`-gated commands, never listen-level ones.
    #[test]
    fn dispatch_command_client_origin_listen_level_commands_are_never_denied() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        // `dispatch_listen`'s own doc comment: a `Client` origin's `Listen`
        // reaches its no-registry-no-op branch, not the permission gate's
        // early return -- this at least proves it isn't rejected upstream
        // of that by asserting the app is otherwise untouched (no panic,
        // no session created).
        app.dispatch_command(
            CommandOrigin::Client(1),
            mictrace_proto::Command::Listen(mictrace_proto::ListenSelection::solo(0)),
        );
        assert!(app.audio.is_none());
    }

    // --- M4.13: client solo parity — mode-aware selection chokepoint ---

    // --- Timeline focus exclusivity (spec/05 §5.3) ------------------------

    /// Drives one frame of `apply_timeline_focus_exclusivity` with `focused`
    /// as the sticky state the viewport closure would have left behind. The
    /// main window is treated as unfocused unless a test says otherwise.
    fn tick_timeline_focus(app: &mut MictraceApp, focused: Option<u32>) {
        *app.timeline_focus.lock().unwrap_or_else(|p| p.into_inner()) = focused;
        app.apply_timeline_focus_exclusivity(false);
    }

    #[test]
    fn focusing_a_timeline_window_solos_its_channel_and_parks_the_previous() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        app.apply_selection(ListenSelection::solo(3));

        tick_timeline_focus(&mut app, Some(7));

        assert_eq!(app.selection, ListenSelection::solo(7));
        assert_eq!(
            app.timeline_prior_selection,
            Some(ListenSelection::solo(3)),
            "the previous selection must be parked, not discarded"
        );
    }

    #[test]
    fn unfocusing_a_timeline_window_restores_the_previous_selection() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        app.apply_selection(ListenSelection::solo(3));

        tick_timeline_focus(&mut app, Some(7));
        tick_timeline_focus(&mut app, None);

        assert_eq!(app.selection, ListenSelection::solo(3));
        assert_eq!(app.timeline_prior_selection, None);
    }

    /// Closing the window is a focus-lost edge too — the viewport's last
    /// focused frame can land after the close request, and restoring must
    /// still happen exactly once.
    #[test]
    fn closing_the_window_restores_even_if_a_focused_frame_arrives_late() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        app.apply_selection(ListenSelection::solo(3));
        tick_timeline_focus(&mut app, Some(7));

        app.open_waveform_window = None;
        tick_timeline_focus(&mut app, Some(7)); // stale focus for a closed window

        assert_eq!(app.selection, ListenSelection::solo(3));
        assert_eq!(app.timeline_prior_selection, None);
    }

    /// Something else stealing the selection while the Timeline is focused
    /// (an alert row's "▶ replay", a card click) is taken back — the focused
    /// Timeline is meant to be the only thing audible.
    #[test]
    fn a_focused_timeline_reclaims_the_selection_if_something_else_changes_it() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        tick_timeline_focus(&mut app, Some(7));

        app.apply_selection(ListenSelection::solo(2));
        tick_timeline_focus(&mut app, Some(7));

        assert_eq!(app.selection, ListenSelection::solo(7));
    }

    /// Regression: the playhead is positioned as "how far behind the live
    /// edge the cursor is", so while a ring was frozen it kept sliding
    /// leftward — the cursor sample was fixed, but the live edge it was
    /// measured against kept advancing. That made it useless for pinpointing
    /// a fault, which is the one job it has while paused. A frozen window
    /// measures against the clip's pinned end instead.
    #[test]
    fn a_frozen_windows_playhead_holds_still_while_the_live_edge_advances() {
        let cursor = 500 * u64::from(RATE);
        let pinned_edge = 600 * u64::from(RATE);
        let state = mictrace_engine::transport::TransportState::Replay {
            cursor,
            playing: false,
        };

        let at_freeze = build_transport_strip(
            TransportSnapshot {
                state,
                live_edge: pinned_edge,
            },
            RATE,
            300,
        );

        // 30 s of wall-clock later the engine's live edge has moved on.
        let live_edge_later = pinned_edge + 30 * u64::from(RATE);
        let against_live = build_transport_strip(
            TransportSnapshot {
                state,
                live_edge: live_edge_later,
            },
            RATE,
            300,
        );
        assert!(
            (against_live.cursor_fraction - at_freeze.cursor_fraction).abs() > 0.05,
            "precondition: measuring against the advancing live edge really does drift"
        );

        // Measured against the pinned edge, it hasn't moved at all.
        let against_pinned = build_transport_strip(
            TransportSnapshot {
                state,
                live_edge: pinned_edge,
            },
            RATE,
            300,
        );
        assert_eq!(against_pinned.cursor_fraction, at_freeze.cursor_fraction);
        assert_eq!(against_pinned.cursor_label, at_freeze.cursor_label);
    }

    /// Regression: a deferred viewport repaints on its own schedule, so on
    /// most root frames the Timeline closure hasn't run. When the focus
    /// signal was per-frame and consumed with `take()`, those frames read as
    /// "unfocused" and the root flipped between soloing the Timeline's
    /// channel and restoring the previous selection *every frame* — a
    /// visibly flickering solo state in the grid — while each flip re-parked
    /// the already-hijacked selection, destroying the real "before". The
    /// state is sticky now, so root frames with no fresh report change
    /// nothing.
    #[test]
    fn root_frames_without_a_fresh_focus_report_do_not_flicker_the_selection() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        app.apply_selection(ListenSelection::solo(3));

        // One focused report from the viewport closure...
        tick_timeline_focus(&mut app, Some(7));
        // ...then many root frames where it never repaints. The sticky value
        // stays `Some(7)`, so none of these may change anything.
        for _ in 0..20 {
            app.apply_timeline_focus_exclusivity(false);
            assert_eq!(
                app.selection,
                ListenSelection::solo(7),
                "the Timeline's channel must stay soloed between viewport repaints"
            );
            assert_eq!(
                app.timeline_prior_selection,
                Some(ListenSelection::solo(3)),
                "the parked selection must never be overwritten by the hijacked one"
            );
        }

        tick_timeline_focus(&mut app, None);
        assert_eq!(app.selection, ListenSelection::solo(3));
    }

    /// The main window being focused settles it immediately, without waiting
    /// for the background Timeline viewport to repaint and notice — it may
    /// not repaint promptly once backgrounded.
    #[test]
    fn a_focused_main_window_releases_the_selection_even_if_the_timeline_still_claims_focus() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        app.apply_selection(ListenSelection::solo(3));
        tick_timeline_focus(&mut app, Some(7));

        // Timeline still reports focus (stale), but the root has it.
        app.apply_timeline_focus_exclusivity(true);

        assert_eq!(app.selection, ListenSelection::solo(3));
        assert_eq!(app.timeline_prior_selection, None);
    }

    /// Repeated focused frames must not re-park the (already hijacked)
    /// selection — that would overwrite the parked value with `solo(7)` and
    /// lose the real "before" forever.
    #[test]
    fn staying_focused_does_not_overwrite_the_parked_selection() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.open_waveform_window = Some(7);
        app.apply_selection(ListenSelection::solo(3));

        for _ in 0..5 {
            tick_timeline_focus(&mut app, Some(7));
        }
        tick_timeline_focus(&mut app, None);

        assert_eq!(app.selection, ListenSelection::solo(3));
    }

    /// The pure mode-branch decision [`apply_selection`] delegates to
    /// (TODO M4.13) — server mode routes through `SharedSelection`, client
    /// mode routes over the wire. Unit-testable without a live
    /// `ClientSession` precisely because it's factored out as a plain
    /// `bool -> bool` function; `apply_selection` itself is covered by the
    /// loopback tests below instead, since it isn't pure.
    #[test]
    fn selection_route_is_wire_exactly_when_client_mode_is_active() {
        assert!(
            !selection_route_is_wire(false),
            "server mode must route through SharedSelection"
        );
        assert!(
            selection_route_is_wire(true),
            "client mode must route over the wire"
        );
    }

    /// `apply_selection` in server mode (no `client_session`) must still
    /// land in `self.selection`/`SharedSelection` exactly like the old
    /// direct `set_selection` call did — the chokepoint must not change
    /// server-mode behavior, only add the client-mode branch.
    #[test]
    fn apply_selection_in_server_mode_writes_the_shared_selection_path() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        assert!(!app.client_mode_active(), "sanity: no client session");

        app.apply_selection(ListenSelection::solo(4));

        assert_eq!(app.selection, ListenSelection::solo(4));
    }

    /// [`MictraceApp::handle_moded_card_click`] is the single implementation
    /// [`show_card`](MictraceApp::show_card) and
    /// [`show_network_card`](MictraceApp::show_network_card) both drive
    /// (TODO M4.13) — exercising it directly here covers the "moded
    /// network-card click sequence" spec/05 §5.2 requires of *both* card
    /// renderers at once: first click after arming is exclusive, every
    /// click after that is an additive toggle, and a double-click reverts
    /// whatever the plain-click half of it just did.
    #[test]
    fn handle_moded_card_click_first_click_exclusive_then_additive_toggle() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.set_solo_mode_armed(true);

        // First click after arming replaces the selection (exclusive),
        // discarding whatever was there before.
        app.handle_moded_card_click(3, false, true, 0.0, 0.3);
        assert_eq!(app.selection, ListenSelection::solo(3));

        // Every click after that is an additive toggle (multi-listen).
        app.handle_moded_card_click(5, false, true, 0.1, 0.3);
        match &app.selection {
            ListenSelection::Multi(trims) => {
                assert_eq!(trims.len(), 2, "channels 3 and 5 should both be listening");
                assert!(trims.contains_key(&3));
                assert!(trims.contains_key(&5));
            }
            other => panic!("expected a multi-listen selection, got {other:?}"),
        }

        // Toggling both members back off returns to no selection at all
        // (`apply_card_click`'s own toggle semantics — mirrors
        // `viewmodel::tests::cmd_click_builds_and_toggles_multi_listen`; a
        // single remaining member stays a one-entry `Multi`, it does not
        // collapse back to a `Solo` variant).
        app.handle_moded_card_click(3, false, true, 0.2, 0.3);
        app.handle_moded_card_click(5, false, true, 0.3, 0.3);
        assert_eq!(app.selection, ListenSelection::None);
    }

    /// A double-click on an armed card must undo the plain-click toggle
    /// egui's lack of click delay ran one frame earlier, then open the
    /// Timeline Window — spec/05 §5.2's "escape hatch" (`resolve_double_
    /// click_revert`'s own doc comment covers the timestamp/channel
    /// matching this leans on).
    #[test]
    fn handle_moded_card_click_double_click_reverts_the_plain_click_half() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        // A leftover selection from before arming — the spec: "the first
        // click after arming replaces the whole listen selection ...
        // discarding whatever the selection held before arming."
        app.apply_selection(ListenSelection::solo(1));
        app.set_solo_mode_armed(true);

        let max_delay = 0.3;
        // Plain-click half of the double-click: egui fires `clicked()` on
        // this same frame first — the *first* click after arming, so it
        // exclusively replaces the selection regardless of what was there.
        app.handle_moded_card_click(9, false, true, 10.0, max_delay);
        assert_eq!(app.selection, ListenSelection::solo(9));

        // `double_clicked()` fires a moment later, still within the
        // double-click window.
        app.handle_moded_card_click(9, true, false, 10.05, max_delay);

        assert_eq!(
            app.selection,
            ListenSelection::solo(1),
            "the plain-click toggle must be undone"
        );
        assert_eq!(app.open_waveform_window, Some(9));
        assert!(
            app.solo_awaiting_first_click,
            "the awaiting-first-click cycle must also be restored, not just the selection"
        );
    }

    /// Arming/disarming Grid Solo mode is a pure local flip (TODO M4.13
    /// item 4: "armed state is per-screen, not shared state") — it must
    /// behave identically regardless of client/server mode, since nothing
    /// about it depends on `client_mode_active()`.
    #[test]
    fn set_solo_mode_armed_resets_awaiting_first_click_the_same_way_every_time() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );

        app.set_solo_mode_armed(true);
        assert!(app.solo_mode_armed);
        assert!(app.solo_awaiting_first_click);

        app.solo_awaiting_first_click = false; // simulate a click having consumed it
        app.set_solo_mode_armed(false);
        assert!(!app.solo_mode_armed);

        // Re-arming always starts a fresh "first click is exclusive" cycle.
        app.set_solo_mode_armed(true);
        assert!(app.solo_awaiting_first_click);
    }

    /// A unique-per-call throwaway file path under the OS temp dir — used
    /// by the loopback tests below for `ServerIdentity`/`ClientIdentity`
    /// key material (`load_or_generate_at`'s test-friendly seam) so
    /// parallel `cargo test` runs never collide on the same key file.
    fn unique_test_identity_path(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "mictrace-m4-13-test-{}-{n}-{label}.pem",
            std::process::id()
        ))
    }

    /// Spins up a real loopback `NetworkServer` (ephemeral port) and a
    /// pre-paired `ClientIdentity` for it — TODO M4.13's client-mode
    /// transmit tests need a genuine `ClientSession`, not a fake, so a
    /// regression that silently stops sending `Command::Listen` (the exact
    /// bug M4.13 fixes) actually fails one of these tests rather than
    /// being invisible to a purely-local mock. Mirrors
    /// `mictrace-server/tests/network.rs`'s own loopback test setup.
    fn spawn_test_server_and_pair_client() -> (
        mictrace_server::net::NetworkServer,
        mictrace_server::net::client::ClientIdentity,
    ) {
        let server_identity = mictrace_server::net::ServerIdentity::load_or_generate_at(
            &unique_test_identity_path("server-identity"),
        )
        .expect("build test server identity");
        let paired = mictrace_server::net::pairing::PairedClientsStore::load_or_default_at(None);
        let audio_taps = mictrace_server::audio_stream::ClientAudioTaps::new(240);
        let clock: Arc<dyn mictrace_server::net::ClockSource> =
            Arc::new(mictrace_server::net::PlaceholderClock::default());
        let server = mictrace_server::net::NetworkServer::spawn(
            mictrace_server::net::NetworkConfig {
                port: 0,
                ..mictrace_server::net::NetworkConfig::default()
            },
            &server_identity,
            "M4.13 Test Server",
            16,
            paired.clone(),
        )
        .expect("server must bind on an OS-chosen ephemeral port");
        server.attach_session(
            mictrace_server::net::SessionInputs {
                channel_count: 16,
                sample_rate: 48_000,
                clock,
                audio_taps,
                replay_readers: Vec::new(),
                replay_window_secs: 300,
                meters: mictrace_server::engine_thread::LatestMeters::default(),
                timeline: mictrace_server::engine_thread::LatestTimeline::new(1, 1),
                waveforms: mictrace_server::engine_thread::LatestWaveforms::new(1, 1),
                ltc: mictrace_server::engine_thread::LatestLtc::default(),
            },
            mictrace_proto::StateSnapshot::default(),
        );

        let client_identity = mictrace_server::net::client::ClientIdentity::load_or_generate_at(
            &unique_test_identity_path("client-identity"),
        )
        .expect("build test client identity");
        paired.pair(
            client_identity.fingerprint_hex(),
            "M4.13 Test Client".to_string(),
            mictrace_proto::ClientKind::Desktop,
        );

        (server, client_identity)
    }

    /// Connects a real `ClientSession` to `server`, pre-paired
    /// trust-on-first-use (same shape `MictraceApp::start_client_connect`
    /// uses for a manual connection — `advertised_fingerprint_hex: None`).
    fn connect_test_client_session(
        server: &mictrace_server::net::NetworkServer,
        client_identity: mictrace_server::net::client::ClientIdentity,
    ) -> mictrace_server::net::client_session::ClientSession {
        let addr = SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            server.local_addr().port(),
        );
        let verifier = Arc::new(mictrace_server::net::client_session::resolve_verifier(
            None,
            &mictrace_server::net::tofu::TofuStore::load_or_default_at(None),
        ));
        mictrace_server::net::client_session::ClientSession::connect(
            addr,
            client_identity,
            verifier,
            None,
            "M4.13 Test Client".to_string(),
            None,
            mictrace_proto::PROTO_VER,
        )
        .expect("client session connects")
    }

    /// Drains `server`'s command inbox and applies any `Command::Listen`
    /// straight onto `server.audio_taps()` — the minimal stand-in for what
    /// a full `MictraceApp` server session's `drain_inbound_commands`/
    /// `dispatch_listen` do every UI frame in production
    /// (`dispatch_listen`'s own doc comment: `taps.set_listen(id,
    /// &selection)`). A bare `NetworkServer` on its own only ever *queues*
    /// an incoming `Command` onto `ConnectionContext::inbox`
    /// (`connection::control_loop`'s doc comment: "the network runtime
    /// never mutates application state itself ... hand this off to the UI
    /// thread's dispatcher") — these loopback tests have no local audio
    /// session/UI loop to do that dispatching for them, so they do the one
    /// line of it they need directly instead.
    fn drain_listen_commands_into_audio_taps(server: &mictrace_server::net::NetworkServer) {
        for (client_id, command) in server.command_inbox().drain() {
            if let mictrace_proto::Command::Listen(selection) = command {
                if let Some(taps) = server.audio_taps() {
                    taps.set_listen(client_id, &selection);
                }
            }
        }
    }

    /// Polls `cond` until it's true or `timeout` elapses, sleeping briefly
    /// between checks — the loopback connection/dispatch below happen on a
    /// background tokio runtime, so the test thread can't just read state
    /// once and expect it to already be there.
    fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// The M4.13 root-cause regression test: a keyboard-originated
    /// selection command (`UiCommand::SoloChannel`, standing in for the
    /// scrub-window solo+seek pairing / any other selection-mutating
    /// command) must reach the server as `Command::Listen` when a real
    /// `ClientSession` is active — not just move `self.selection` locally.
    /// Before M4.13, every keyboard handler called `set_selection`
    /// unconditionally, so this exact assertion would have failed (the
    /// server's audio tap would still show the default `None` selection).
    #[test]
    fn keyboard_command_in_client_mode_transmits_command_listen_to_the_server() {
        let (server, client_identity) = spawn_test_server_and_pair_client();
        let session = connect_test_client_session(&server, client_identity);

        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.client_session = Some(session);
        assert!(app.client_mode_active());

        assert!(
            wait_until(TEST_TIMEOUT, || matches!(
                app.client_session
                    .as_ref()
                    .expect("session set above")
                    .state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )),
            "client session must reach Connected"
        );
        let client_id = wait_until_client_registered(&server);
        assert_eq!(
            server
                .audio_taps()
                .and_then(|taps| taps.listen_selection(client_id)),
            Some(mictrace_proto::ListenSelection::None),
            "sanity: freshly connected client starts unselected"
        );

        app.handle_command(UiCommand::SoloChannel(5));

        assert!(
            wait_until(TEST_TIMEOUT, || {
                drain_listen_commands_into_audio_taps(&server);
                server
                    .audio_taps()
                    .and_then(|taps| taps.listen_selection(client_id))
                    == Some(mictrace_proto::ListenSelection::solo(5))
            }),
            "Command::Listen(Solo(5)) must reach the server's audio tap"
        );
        // The local accent ring updates too (`set_client_selection`'s doc
        // comment: "that part IS kept locally").
        assert_eq!(app.selection, ListenSelection::solo(5));

        server.shutdown();
    }

    /// [`MictraceApp::apply_selection`]'s chokepoint routing exercised
    /// end-to-end through a real `ClientSession`, covering `ClearAllSolos`
    /// too (spec/05 §5.2's "⌥-click the toggle (or ⇧S) clears all solos"
    /// must also transmit in client mode).
    #[test]
    fn clear_all_solos_in_client_mode_transmits_command_listen_none() {
        let (server, client_identity) = spawn_test_server_and_pair_client();
        let session = connect_test_client_session(&server, client_identity);

        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.client_session = Some(session);
        assert!(
            wait_until(TEST_TIMEOUT, || matches!(
                app.client_session
                    .as_ref()
                    .expect("session set above")
                    .state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )),
            "client session must reach Connected"
        );
        let client_id = wait_until_client_registered(&server);

        app.handle_command(UiCommand::SoloChannel(2));
        assert!(wait_until(TEST_TIMEOUT, || {
            drain_listen_commands_into_audio_taps(&server);
            server
                .audio_taps()
                .and_then(|taps| taps.listen_selection(client_id))
                == Some(mictrace_proto::ListenSelection::solo(2))
        }));

        app.handle_command(UiCommand::ClearAllSolos);

        assert!(
            wait_until(TEST_TIMEOUT, || {
                drain_listen_commands_into_audio_taps(&server);
                server
                    .audio_taps()
                    .and_then(|taps| taps.listen_selection(client_id))
                    == Some(mictrace_proto::ListenSelection::None)
            }),
            "ClearAllSolos must reach the server as Command::Listen(None)"
        );
        assert_eq!(app.selection, ListenSelection::None);

        server.shutdown();
    }

    /// The moded network-card click sequence (spec/05 §5.2) exercised
    /// against a real `ClientSession`: first click after arming solos
    /// exclusively over the wire, a second click on a different card is an
    /// additive toggle over the wire — `handle_moded_card_click` is the
    /// literal same method `show_network_card` calls, so this is that
    /// click path end to end, just without fabricating `egui::Response`s.
    #[test]
    fn moded_network_card_click_sequence_transmits_over_the_wire() {
        let (server, client_identity) = spawn_test_server_and_pair_client();
        let session = connect_test_client_session(&server, client_identity);

        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.client_session = Some(session);
        assert!(
            wait_until(TEST_TIMEOUT, || matches!(
                app.client_session
                    .as_ref()
                    .expect("session set above")
                    .state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )),
            "client session must reach Connected"
        );
        let client_id = wait_until_client_registered(&server);
        app.set_solo_mode_armed(true);

        // First click after arming: exclusive solo, sent over the wire.
        app.handle_moded_card_click(7, false, true, 0.0, 0.3);
        assert!(wait_until(TEST_TIMEOUT, || {
            drain_listen_commands_into_audio_taps(&server);
            server
                .audio_taps()
                .and_then(|taps| taps.listen_selection(client_id))
                == Some(mictrace_proto::ListenSelection::solo(7))
        }));

        // Second click on a different card: additive, also over the wire.
        app.handle_moded_card_click(11, false, true, 0.1, 0.3);
        assert!(
            wait_until(TEST_TIMEOUT, || {
                drain_listen_commands_into_audio_taps(&server);
                matches!(
                    server
                .audio_taps()
                .and_then(|taps| taps.listen_selection(client_id)),
                    Some(mictrace_proto::ListenSelection::Multi(ref trims))
                        if trims.len() == 2
                            && trims.iter().any(|(ch, _)| *ch == 7)
                            && trims.iter().any(|(ch, _)| *ch == 11)
                )
            }),
            "the additive second click must reach the server as a two-channel Multi selection"
        );

        server.shutdown();
    }

    /// [`MictraceApp::apply_transport`]'s client-mode routing (spec/03 §3.2
    /// "Per-client replay transport", TODO M4.14), exercised end-to-end
    /// through a real `ClientSession`/`NetworkServer` loopback pair: a
    /// transport `UiCommand` (standing in for a Timeline-window button
    /// click, the same one `show_network_waveform_window` queues) must both
    /// reach the server's inbox as `Command::Transport` *and* update the
    /// local `client_transport` mirror immediately — spec/03 §3.2's
    /// "client-side mirror, no server feedback in v1" means the mirror
    /// can't wait on a round trip to reflect the click.
    #[test]
    fn transport_command_in_client_mode_transmits_over_the_wire_and_updates_the_local_mirror() {
        let (server, client_identity) = spawn_test_server_and_pair_client();
        let session = connect_test_client_session(&server, client_identity);

        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.client_session = Some(session);
        assert!(
            wait_until(TEST_TIMEOUT, || matches!(
                app.client_session
                    .as_ref()
                    .expect("session set above")
                    .state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )),
            "client session must reach Connected"
        );
        let _client_id = wait_until_client_registered(&server);

        assert_eq!(
            app.client_transport.state(),
            mictrace_engine::transport::TransportState::Live,
            "the mirror starts Live, same as a freshly connected server-side Transport"
        );

        app.handle_command(UiCommand::TransportTogglePlay);

        // Reaches the server's control-stream inbox as a real
        // `Command::Transport` — proves the wire round trip, the thing a
        // bare `ClientAudioTaps` unit test (`audio_stream::tests::
        // plan_frame_drains_queued_transport_commands_in_order`) can't
        // exercise on its own.
        assert!(
            wait_until(TEST_TIMEOUT, || {
                server
                    .command_inbox()
                    .drain()
                    .into_iter()
                    .any(|(_, command)| {
                        matches!(
                            command,
                            mictrace_proto::Command::Transport(
                                mictrace_proto::TransportCommand::TogglePlay
                            )
                        )
                    })
            }),
            "Command::Transport(TogglePlay) must reach the server's command inbox"
        );

        // The local mirror updates immediately, without waiting on any
        // server round trip -- `TogglePlay` from `Live` enters replay
        // paused at the live edge ("freeze now"). `wait_until` needs `Fn`,
        // not `FnMut` (it may re-invoke the predicate any number of
        // times), so this polls with a plain loop instead of going through
        // it -- `advance_client_transport` needs `&mut self` to tick the
        // mirror forward (the click-free fade protocol settles over two
        // ticks, `transport_mirror_strip_renders_replay_after_a_seek_
        // settles`'s own doc comment).
        let deadline = Instant::now() + TEST_TIMEOUT;
        let mut settled = false;
        while Instant::now() < deadline {
            app.advance_client_transport();
            if matches!(
                app.client_transport.state(),
                mictrace_engine::transport::TransportState::Replay { playing: false, .. }
            ) {
                settled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            settled,
            "the local mirror must settle into a paused Replay state without server feedback"
        );

        server.shutdown();
    }

    /// Review-panel regression guard on the M4.14 diff: the client
    /// transport mirror must reset back to `Live` whenever
    /// [`MictraceApp::advance_client_transport`] finds no `Connected`
    /// context — not just when a brand-new `ClientSession` is created by
    /// `start_client_connect`. This is the path `ClientSession`'s own
    /// internal auto-reconnect takes (Reconnecting -> Connected on a fresh
    /// `Welcome`, no new `ClientSession` object, so `start_client_connect`'s
    /// own reset never runs) — a transient network drop mid-replay must not
    /// leave the mirror permanently reporting stale `Replay`/paused state
    /// against audio the server has already snapped back to `Live` for the
    /// new connection epoch. Exercised directly against
    /// `advance_client_transport` (no real disconnect/reconnect needed):
    /// once `client_session` no longer resolves a `Connected` context, the
    /// very next call must reset the mirror.
    #[test]
    fn client_transport_mirror_resets_to_live_once_the_session_leaves_connected() {
        let (server, client_identity) = spawn_test_server_and_pair_client();
        let session = connect_test_client_session(&server, client_identity);

        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        app.client_session = Some(session);
        assert!(
            wait_until(TEST_TIMEOUT, || matches!(
                app.client_session
                    .as_ref()
                    .expect("session set above")
                    .state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )),
            "client session must reach Connected"
        );

        // Drive the mirror into a non-Live state without any server
        // feedback -- same "settle over two ticks" pattern as
        // `transport_command_in_client_mode_transmits_over_the_wire_and_
        // updates_the_local_mirror` above.
        app.handle_command(UiCommand::TransportTogglePlay);
        let settle_deadline = Instant::now() + TEST_TIMEOUT;
        let mut settled = false;
        while Instant::now() < settle_deadline {
            app.advance_client_transport();
            if !matches!(
                app.client_transport.state(),
                mictrace_engine::transport::TransportState::Live
            ) {
                settled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            settled,
            "the mirror must leave Live once TogglePlay lands, same as the sibling test"
        );

        // Simulate the session leaving `Connected` (a drop, or mid-auto-
        // reconnect) the same way `client_transport_context` observes it --
        // no `Connected` state to resolve a sample rate/live edge from.
        app.client_session = None;

        app.advance_client_transport();
        assert_eq!(
            app.client_transport.state(),
            mictrace_engine::transport::TransportState::Live,
            "the mirror must reset to Live as soon as there's no Connected context, \
             not just when start_client_connect builds a brand-new ClientSession"
        );

        server.shutdown();
    }

    /// Server-mode regression guard: with no `client_session` at all, the
    /// exact same moded click sequence must still land only in
    /// `self.selection`/`SharedSelection`, never attempt a network send —
    /// `apply_selection` must not have broken the pre-M4.13 behavior these
    /// non-network tests already covered
    /// (`handle_moded_card_click_first_click_exclusive_then_additive_toggle`
    /// above is the primary regression guard for that; this one just
    /// double-checks the `client_session.is_none()` case explicitly).
    #[test]
    fn moded_card_click_sequence_in_server_mode_never_touches_a_client_session() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            CliOptions::default(),
        );
        assert!(app.client_session.is_none());
        app.set_solo_mode_armed(true);

        app.handle_moded_card_click(7, false, true, 0.0, 0.3);
        app.handle_moded_card_click(11, false, true, 0.1, 0.3);

        assert!(app.client_session.is_none(), "server mode never opens one");
        match &app.selection {
            ListenSelection::Multi(trims) => assert_eq!(trims.len(), 2),
            other => panic!("expected a multi-listen selection, got {other:?}"),
        }
    }

    /// Waits for `server`'s registry to show a connected client, returning
    /// its `ClientId` — same shape as `mictrace-server/tests/network.rs`'s
    /// `wait_for_registered_client`, blocking instead of `async` since
    /// these tests run on a plain test thread, not a `#[tokio::test]`.
    fn wait_until_client_registered(
        server: &mictrace_server::net::NetworkServer,
    ) -> mictrace_server::net::ClientId {
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            if let Some(info) = server.registry().snapshot().into_iter().next() {
                return info.id;
            }
            assert!(Instant::now() < deadline, "client never registered");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // --- app-owned server (TODO M4.20) ---------------------------------------
    //
    // These build a real `MictraceApp` with its own loopback `NetworkServer`
    // (ephemeral port, in-memory paired store) and drive the per-frame network
    // work (`drain_inbound_commands`, `publish_network_state`) by hand, exactly
    // as `render_root` does each frame. No `AudioSession` is constructed: it
    // needs a live `CaptureHost`, so attach-on-start / detach-on-stop through
    // `poll_audio_start`/`stop_audio` are covered at the server level
    // (`mictrace-server/tests/network.rs`'s attach/detach section) and by
    // inspection, not here.

    fn cli_with_ephemeral_port() -> CliOptions {
        CliOptions {
            network_port: 0,
            ..CliOptions::default()
        }
    }

    /// An app that has "launched" its server: a throwaway identity and an
    /// in-memory paired store (never the user's real ones), then the same
    /// `start_network_at_launch` call `main.rs` makes.
    fn app_with_options(options: CliOptions) -> MictraceApp {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            options,
        );
        app.network_identity = Some(Arc::new(
            mictrace_server::net::ServerIdentity::load_or_generate_at(&unique_test_identity_path(
                "app-server-identity",
            ))
            .expect("build test server identity"),
        ));
        app.paired_clients =
            mictrace_server::net::pairing::PairedClientsStore::load_or_default_at(None);
        app.start_network_at_launch();
        app
    }

    fn app_with_running_server() -> MictraceApp {
        let app = app_with_options(cli_with_ephemeral_port());
        assert!(
            app.network().is_some(),
            "server must start at launch: {:?}",
            app.network_error
        );
        assert!(app.audio.is_none(), "no audio session in these tests");
        app
    }

    /// A paired, connected `ClientSession` for `app`'s own server.
    fn connect_client_to_app(
        app: &MictraceApp,
    ) -> mictrace_server::net::client_session::ClientSession {
        let identity = mictrace_server::net::client::ClientIdentity::load_or_generate_at(
            &unique_test_identity_path("app-client-identity"),
        )
        .expect("build test client identity");
        app.paired_clients.pair(
            identity.fingerprint_hex(),
            "M4.20 Test Client".to_string(),
            mictrace_proto::ClientKind::Desktop,
        );
        let session = connect_test_client_session(app.network().expect("server running"), identity);
        assert!(
            wait_until(TEST_TIMEOUT, || matches!(
                session.state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            )),
            "client must reach Connected while audio is stopped"
        );
        session
    }

    /// Runs the per-frame network work until `cond` holds or the timeout.
    fn pump_until(app: &mut MictraceApp, cond: impl Fn(&MictraceApp) -> bool) -> bool {
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            app.drain_inbound_commands();
            app.publish_network_state();
            if cond(app) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn mirrored_channel(
        session: &mictrace_server::net::client_session::ClientSession,
        channel: u16,
    ) -> Option<mictrace_proto::ChannelSnapshot> {
        session
            .mirror()?
            .snapshot
            .channels
            .into_iter()
            .find(|c| c.id == channel)
    }

    #[test]
    fn server_runs_at_launch_without_an_audio_session() {
        let app = app_with_running_server();
        assert!(app.network_error.is_none());
        assert!(!app.network().expect("server").is_audio_attached());
        assert_eq!(
            app.network().expect("server").announced_channel_count(),
            app.configured_card_count(),
            "mDNS chn is the configured card count"
        );
    }

    #[test]
    fn server_is_absent_when_networking_is_disabled() {
        let app = app_with_options(CliOptions {
            network_enabled: false,
            ..cli_with_ephemeral_port()
        });
        assert!(app.network().is_none());
        assert!(app.network_error.is_none());
        assert!(!app.network_apply_view().enabled);
    }

    #[test]
    fn server_is_absent_with_a_pending_cli_connect() {
        let app = app_with_options(CliOptions {
            connect: Some(("192.0.2.1".to_string(), 48620)),
            network_enabled: true,
            ..cli_with_ephemeral_port()
        });
        assert!(app.network().is_none(), "client mode never starts a server");
    }

    #[test]
    fn server_start_waits_for_the_first_run_wizard() {
        let mut app = MictraceApp::new(
            &test_creation_context(),
            vec![],
            LogRing::default(),
            cli_with_ephemeral_port(),
        );
        app.network_identity = Some(Arc::new(
            mictrace_server::net::ServerIdentity::load_or_generate_at(&unique_test_identity_path(
                "app-server-identity",
            ))
            .expect("identity"),
        ));
        app.setup_wizard = Some(setup_wizard::SetupWizardState::new());
        app.start_network_at_launch();
        assert!(app.network().is_none());
        app.setup_wizard = None;
        app.sync_network_after_wizard();
        assert!(app.network().is_some());
    }

    #[test]
    fn connecting_out_stops_the_server_and_disconnecting_restarts_it() {
        let mut app = app_with_running_server();
        let (other_server, other_identity) = spawn_test_server_and_pair_client();
        let session = connect_test_client_session(&other_server, other_identity);
        app.client_session = Some(session);
        app.stop_network_for_client_mode();
        assert!(app.network().is_none());
        assert!(app.network_error.is_none());
        assert!(!app.network_eligible(), "client mode is not eligible");

        app.pending_connect_actions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(crate::connect_window::ConnectAction::Disconnect);
        app.apply_pending_connect_actions();
        assert!(app.client_session.is_none());
        assert!(
            app.network().is_some(),
            "server restarts when client mode ends: {:?}",
            app.network_error
        );
        other_server.shutdown();
    }

    #[test]
    fn bind_failure_sets_the_error_and_apply_retries_it() {
        // Occupy a UDP port so the server's bind fails.
        let blocker = std::net::UdpSocket::bind("0.0.0.0:0").expect("bind blocker");
        let busy_port = blocker.local_addr().expect("blocker addr").port();
        let mut app = app_with_options(CliOptions {
            network_port: busy_port,
            ..CliOptions::default()
        });
        assert!(app.network().is_none());
        assert!(
            app.network_error.is_some(),
            "a bind failure must be surfaced"
        );
        let view = app.network_apply_view();
        assert!(view.enabled, "Apply doubles as the retry");
        assert!(view.error.is_some());

        drop(blocker);
        app.apply_network_settings();
        assert!(
            app.network().is_some(),
            "retry succeeds once the port is free: {:?}",
            app.network_error
        );
        assert!(app.network_error.is_none(), "success clears the error");
        assert!(!app.network_apply_view().enabled, "nothing pending now");
    }

    #[test]
    fn network_edits_stay_pending_until_apply_and_apply_reconnects_clients() {
        // A fixed free port so a restarted server is reachable at the same
        // address the client already dials.
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe");
        let port = probe.local_addr().expect("probe addr").port();
        drop(probe);
        let mut app = app_with_options(CliOptions {
            network_port: port,
            ..CliOptions::default()
        });
        assert!(app.network().is_some(), "{:?}", app.network_error);
        assert!(!app.network_settings_pending());
        assert!(!app.network_apply_view().enabled);

        let session = connect_client_to_app(&app);
        assert!(wait_until(TEST_TIMEOUT, || {
            app.network().is_some_and(|n| n.registry().len() == 1)
        }));

        // Edit the listen interfaces: pending, server untouched.
        {
            let mut listen = app.network_listen.lock().unwrap_or_else(|p| p.into_inner());
            listen.all_interfaces = false;
            listen.selected = vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)];
        }
        assert!(app.network_settings_pending());
        assert!(app.network_apply_view().enabled);
        assert_eq!(
            app.network().expect("server").registry().len(),
            1,
            "an edit alone must not restart the server"
        );

        app.apply_network_settings();
        assert!(app.network().is_some(), "{:?}", app.network_error);
        assert!(!app.network_settings_pending());
        // The client was dropped with the old server and comes back through
        // its normal reconnect path to the new one.
        assert!(
            wait_until(Duration::from_secs(10), || {
                app.network().is_some_and(|n| n.registry().len() == 1)
                    && matches!(
                        session.state(),
                        mictrace_server::net::client_session::ClientSessionState::Connected { .. }
                    )
            }),
            "client must reconnect to the restarted server"
        );
    }

    #[test]
    fn stopped_app_applies_a_client_rename_and_the_delta_reaches_the_client() {
        let mut app = app_with_running_server();
        let session = connect_client_to_app(&app);
        session.send_command(mictrace_proto::Command::EditChannel {
            channel: 0,
            patch: mictrace_proto::ChannelPatch::new(Some("Renamed while stopped".into())),
        });
        assert!(
            pump_until(&mut app, |_| {
                mirrored_channel(&session, 0).is_some_and(|c| c.name == "Renamed while stopped")
            }),
            "the rename must reach the connected client as a delta with audio stopped"
        );
        assert_eq!(
            app.channels.lock().unwrap_or_else(|p| p.into_inner())[0].name,
            "Renamed while stopped"
        );
    }

    #[test]
    fn stopped_app_applies_a_local_rename_and_broadcasts_it() {
        let mut app = app_with_running_server();
        let session = connect_client_to_app(&app);
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::EditChannel {
                channel: 1,
                patch: mictrace_proto::ChannelPatch::new(Some("Operator rename".into())),
            },
        );
        assert!(
            wait_until(TEST_TIMEOUT, || {
                mirrored_channel(&session, 1).is_some_and(|c| c.name == "Operator rename")
            }),
            "a server-origin edit while stopped must reach connected clients"
        );
    }

    #[test]
    fn stopped_app_applies_a_client_mic_check() {
        let mut app = app_with_running_server();
        let session = connect_client_to_app(&app);
        session.send_command(mictrace_proto::Command::SetMicCheck {
            channel: 0,
            state: mictrace_proto::CheckState::Attention,
        });
        assert!(
            pump_until(&mut app, |_| {
                mirrored_channel(&session, 0)
                    .is_some_and(|c| c.mic_check == mictrace_proto::CheckState::Attention)
            }),
            "SetMicCheck must apply and broadcast with no audio session"
        );
    }

    #[test]
    fn stopped_app_drops_session_bound_commands_without_changing_state() {
        use mictrace_proto::Command;
        let mut app = app_with_running_server();
        let session = connect_client_to_app(&app);
        let client_id = wait_until_client_registered(app.network().expect("server"));
        let before = mictrace_core::wire::state_hash(&app.build_network_snapshot());
        let origin = CommandOrigin::Client(client_id);
        for command in [
            Command::Listen(mictrace_proto::ListenSelection::solo(2)),
            Command::Transport(mictrace_proto::TransportCommand::TogglePlay),
            Command::RequestReplay {
                channel: 0,
                range: mictrace_proto::TimeRange { start: 0, end: 480 },
            },
            Command::MarkFault {
                channel: 0,
                range: mictrace_proto::TimeRange { start: 0, end: 480 },
                class: None,
                note: None,
            },
            Command::AckAlert {
                alert: 1,
                verdict: mictrace_proto::AckVerdict::Ack,
            },
        ] {
            app.dispatch_command(origin, command);
        }
        assert_eq!(
            mictrace_core::wire::state_hash(&app.build_network_snapshot()),
            before,
            "session-bound commands must not change state"
        );
        assert!(app.audio.is_none());
        assert!(app.network().expect("server").audio_taps().is_none());
        assert!(matches!(
            session.state(),
            mictrace_server::net::client_session::ClientSessionState::Connected { .. }
        ));
    }

    /// `SaveSnapshot`/`RecallSnapshot` capture/restore per-channel alert
    /// overrides that live only in the session's `AlertEngine`, so with no
    /// session they are dropped (spec/03 §3.3).
    #[test]
    fn stopped_app_drops_save_and_recall_snapshot() {
        use mictrace_proto::Command;
        let mut app = app_with_running_server();
        app.dispatch_command(
            CommandOrigin::Server,
            Command::CreateGroup {
                name: "Vox".into(),
                color: mictrace_proto::GroupColor::new(200, 40, 40, 255),
            },
        );
        let group = app.groups.lock().unwrap_or_else(|p| p.into_inner())[0].id;
        app.dispatch_command(
            CommandOrigin::Server,
            Command::SetChannelGroup {
                channel: 0,
                group: Some(group),
            },
        );
        app.dispatch_command(
            CommandOrigin::Server,
            Command::SaveSnapshot {
                group,
                name: "Act 1".into(),
            },
        );
        assert!(
            app.snapshots
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "SaveSnapshot with no session must not store a snapshot"
        );

        // A pre-existing snapshot (as loaded from a show file) is not
        // recalled either.
        let snapshot = {
            let groups = app.groups.lock().unwrap_or_else(|p| p.into_inner());
            let channels = app.channels.lock().unwrap_or_else(|p| p.into_inner());
            mictrace_core::groups::take_snapshot(
                1,
                &groups,
                &channels,
                &mictrace_core::alerts::AlertConfig::default(),
                group,
                "Act 1".into(),
                mictrace_core::groups::MicCheckResetPolicy::default(),
            )
            .expect("group exists")
        };
        app.snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(snapshot);
        app.dispatch_command(
            CommandOrigin::Server,
            Command::EditChannel {
                channel: 0,
                patch: mictrace_proto::ChannelPatch::new(Some("Changed after snapshot".into())),
            },
        );
        app.dispatch_command(
            CommandOrigin::Server,
            Command::RecallSnapshot { snapshot: 1 },
        );
        assert_eq!(
            app.channels.lock().unwrap_or_else(|p| p.into_inner())[0].name,
            "Changed after snapshot",
            "RecallSnapshot with no session must not restore names"
        );
    }

    /// A rename made on the server while stopped must reach a client both as
    /// a delta and through the periodic `StateHash`, which then matches the
    /// client's mirror: no desync-triggered reconnect.
    #[test]
    fn state_hash_is_broadcast_with_no_session_and_matches_the_mirror() {
        let mut app = app_with_running_server();
        let session = connect_client_to_app(&app);
        app.dispatch_command(
            CommandOrigin::Server,
            mictrace_proto::Command::EditChannel {
                channel: 0,
                patch: mictrace_proto::ChannelPatch::new(Some("In sync".into())),
            },
        );
        assert!(wait_until(TEST_TIMEOUT, || {
            mirrored_channel(&session, 0).is_some_and(|c| c.name == "In sync")
        }));
        for _ in 0..3 {
            app.last_hash_broadcast = Instant::now() - HASH_BROADCAST_INTERVAL;
            app.publish_network_state();
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                !session.mirror().is_some_and(|m| m.desynced),
                "a matching hash must not desync the client"
            );
            assert!(matches!(
                session.state(),
                mictrace_server::net::client_session::ClientSessionState::Connected { .. }
            ));
        }
    }

    /// Negative control for the test above: a state change that is *not*
    /// broadcast as a delta makes the next hash mismatch, which only
    /// happens if the hash really goes out with no audio session.
    #[test]
    fn state_hash_with_no_session_detects_a_silent_divergence() {
        let mut app = app_with_running_server();
        let session = connect_client_to_app(&app);
        app.channels.lock().unwrap_or_else(|p| p.into_inner())[0].name =
            "Diverged without a delta".to_string();
        app.last_hash_broadcast = Instant::now() - HASH_BROADCAST_INTERVAL;
        app.publish_network_state();
        // The client drops the connection and re-seeds from a fresh
        // `Welcome` (spec/03 §3.3), which carries the diverged name.
        assert!(
            wait_until(TEST_TIMEOUT, || {
                mirrored_channel(&session, 0).is_some_and(|c| c.name == "Diverged without a delta")
            }),
            "the mismatching hash must force a resync"
        );
    }

    #[test]
    fn announced_chn_follows_the_card_count() {
        let mut app = app_with_running_server();
        let cards = app.configured_card_count();
        *app.channels.lock().unwrap_or_else(|p| p.into_inner()) = build_channel_entries(cards + 3);
        app.publish_network_state();
        assert_eq!(
            app.network().expect("server").announced_channel_count(),
            cards + 3
        );
    }

    /// With no client connected the stopped app asks egui for no repaint at
    /// all; with one idle client it asks for one when the next `StateHash`
    /// is due.
    #[test]
    fn idle_repaint_requests_are_none_without_clients_and_bounded_with_one() {
        /// Publishes, runs an egui pass and reads the repaint delay it asks
        /// for. A waker-driven repaint shows as `ZERO` for one pass, so keep
        /// going until the delay settles.
        fn settled_repaint_delay(app: &mut MictraceApp) -> Duration {
            let mut delay = Duration::ZERO;
            for _ in 0..50 {
                // Inside the pass, like `render_root` calls it.
                let ctx = app.repaint_ctx.clone();
                let output = ctx.run_ui(egui::RawInput::default(), |_| {
                    app.publish_network_state();
                });
                delay = output
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map_or(Duration::MAX, |v| v.repaint_delay);
                if delay > Duration::ZERO {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            delay
        }
        let mut app = app_with_running_server();
        assert_eq!(settled_repaint_delay(&mut app), Duration::MAX);

        let _session = connect_client_to_app(&app);
        assert!(wait_until(TEST_TIMEOUT, || {
            app.network().is_some_and(|n| !n.registry().is_empty())
        }));
        let delay = settled_repaint_delay(&mut app);
        assert!(
            delay > Duration::ZERO && delay <= HASH_BROADCAST_INTERVAL,
            "one idle client: wake at most every hash interval, got {delay:?}"
        );
    }
}

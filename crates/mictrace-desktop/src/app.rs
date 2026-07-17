use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mictrace_core::diagnostics::LogRing;
use mictrace_core::patch::Patch;
use mictrace_core::project::ChannelEntry;
use mictrace_engine::decimate::WaveformColumn;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::{
    channel_ring_path, ReplayFlusher, ReplayRamHandle, ReplayReader, ReplayWriter,
};
use mictrace_engine::ring::SampleRing;
use mictrace_engine::transport::TransportCommand;
use mictrace_server::capture::{self, CaptureHost};
use mictrace_server::device::{self, DeviceInfo, DeviceKind};
use mictrace_server::engine_thread::{
    self, EngineThreadHandle, LatestMeters, LatestTransport, LatestWaveforms, PendingImpulse,
    SharedSelection, TickLoad, TransportControl, CARD_WAVEFORM_COLUMNS,
};
use mictrace_server::latency::{self, LatencyResult};
use mictrace_server::replay_flusher::{
    self, FlushStats, FlushTargets, ReplayFlusherHandle, FLUSH_INTERVAL,
};

use crate::cli::CliOptions;
use crate::keymap::{command_for_key, UiCommand};
use crate::patch_editor;
use crate::viewmodel::{
    apply_card_click, build_channel_cards, build_transport_strip, card_waveform_amplitudes,
    export_plan, scrub_seek_sample, ChannelCardVm, ExportPlan, ListenState,
};

/// M1 has no persisted project yet (M2+ wires load/save into the UI), so the
/// grid starts sized to the default input device's channel count (falling
/// back to this when no default input is found) with a 1:1 patch.
const FALLBACK_CHANNEL_COUNT: u16 = 16;
/// Spec ceiling (00-overview.md: "up to 128 channels").
const MAX_CHANNEL_COUNT: u16 = 128;
const TICK_BLOCK_MS: usize = 5;
const CARD_COLUMNS: usize = 4;
/// Diagnostics counters/tick-load refresh on their own fixed cadence,
/// decoupled from how often the Diagnostics *window* actually repaints.
/// egui repaints reactively on every input event a viewport receives (hover,
/// move — not just its own repaint timer), so without this a value could
/// visibly update dozens of times a second while the mouse moves over that
/// window and appear frozen otherwise. Caching the computed stats and only
/// refreshing them at this interval makes the readout advance at one
/// consistent rate no matter how often the window itself repaints.
const DIAGNOSTICS_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

struct AudioSession {
    capture: CaptureHost,
    engine: EngineThreadHandle,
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
    /// T2 (spec/01 §threads): stopped (with a final msync pass) on teardown.
    replay_flusher: ReplayFlusherHandle,
    /// Keeps the per-channel `ReplayFlusher` mappings registered while the
    /// session runs; dropped after T2 stops so no mapping outlives teardown.
    flush_targets: FlushTargets,
    flush_stats: FlushStats,
    /// Where this session's replay rings live (disk dir or `--replay-ram`
    /// handles). `None` if setup failed outright (replay disabled, audio
    /// still runs).
    replay: Option<ReplayStore>,
    /// Spec/02 §2.3: replay files are "deleted on clean exit unless the user
    /// pins them" — toggled by the transport strip's pin button, consulted
    /// by `stop_audio`. Only meaningful for `ReplayStore::Disk`; RAM rings
    /// cannot outlive the process, so the button is absent in RAM mode and
    /// this stays `false`.
    replay_pinned: bool,
}

/// Where a session's replay rings live — the one place the `--replay-ram`
/// storage decision surfaces outside `mictrace_engine::replay`. `Clone` so
/// the export worker thread can carry its own view (a `PathBuf` copy or a
/// vector of cheap `Arc` handles).
#[derive(Clone)]
enum ReplayStore {
    /// Default: mmap'd ring files in this directory, deleted on clean stop
    /// unless pinned.
    Disk(PathBuf),
    /// `--replay-ram` (spec/01 §memory budget): per-channel in-memory rings,
    /// indexed by channel; `None` where that channel's create failed. Freed
    /// when the session (and any in-flight export workers) drop; nothing to
    /// delete or pin.
    Ram(Vec<Option<ReplayRamHandle>>),
}

impl ReplayStore {
    /// Opens the M2.4 read path over one channel's ring, whichever backing
    /// this session records to — the export worker never branches beyond
    /// this call.
    fn open_reader(&self, channel: u32) -> std::io::Result<ReplayReader> {
        match self {
            ReplayStore::Disk(dir) => ReplayReader::open(&channel_ring_path(dir, channel)),
            ReplayStore::Ram(handles) => handles
                .get(channel as usize)
                .and_then(Option::as_ref)
                .map(ReplayReader::open_ram)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "no RAM replay ring for this channel",
                    )
                }),
        }
    }
}

/// Creates the session's replay rings — one `ReplayWriter` per channel
/// (spec/02 §2.3; every channel gets one since the patch is live-editable
/// and re-creating a ring mid-session would truncate under live mappings,
/// which `mictrace_engine::replay`'s safety contract forbids). Disk mode
/// also registers each ring's `ReplayFlusher` for T2; RAM mode (the
/// `--replay-ram` flag, spec/01 §memory budget) registers none — there is
/// nothing to `msync`, so T2 just idles over an empty target set. Failures
/// are per-channel and non-fatal either way: a channel without a ring
/// simply has no replay (logged), and monitoring is never blocked on disk
/// (or memory) problems.
fn create_replay_rings(
    channel_count: usize,
    sample_rate: u32,
    flush_targets: &FlushTargets,
    replay_ram: bool,
) -> (Vec<Option<ReplayWriter>>, Option<ReplayStore>) {
    if replay_ram {
        return create_ram_replay_rings(channel_count, sample_rate);
    }
    let dir = std::env::temp_dir().join(format!("mictrace-replay-{}", std::process::id()));
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!("replay disabled: could not create replay dir {dir:?}: {err}");
        return (vec![], None);
    }
    let mut writers = Vec::with_capacity(channel_count);
    for channel in 0..channel_count as u32 {
        let path = channel_ring_path(&dir, channel);
        match ReplayWriter::create(&path, sample_rate) {
            Ok(writer) => {
                match ReplayFlusher::open(&path) {
                    Ok(flusher) => flush_targets.insert(channel, flusher),
                    // Recording still works; only lazy msync is lost for
                    // this channel (a crash-without-power-loss keeps data).
                    Err(err) => {
                        tracing::warn!("replay flusher unavailable for channel {channel}: {err}")
                    }
                }
                writers.push(Some(writer));
            }
            Err(err) => {
                tracing::warn!("replay disabled for channel {channel}: {err}");
                writers.push(None);
            }
        }
    }
    (writers, Some(ReplayStore::Disk(dir)))
}

/// `--replay-ram` twin of the disk arm above: all-RAM rings via the same
/// `ReplayWriter` API, with each channel's clonable `ReplayRamHandle` kept
/// as the session's "path" for later readers (exports). A failed create
/// (allocation refused) is logged per channel, exactly like a failed file.
fn create_ram_replay_rings(
    channel_count: usize,
    sample_rate: u32,
) -> (Vec<Option<ReplayWriter>>, Option<ReplayStore>) {
    let mut writers = Vec::with_capacity(channel_count);
    let mut handles = Vec::with_capacity(channel_count);
    for channel in 0..channel_count as u32 {
        match ReplayWriter::create_ram(sample_rate) {
            Ok((writer, handle)) => {
                writers.push(Some(writer));
                handles.push(Some(handle));
            }
            Err(err) => {
                tracing::warn!("RAM replay disabled for channel {channel}: {err}");
                writers.push(None);
                handles.push(None);
            }
        }
    }
    (writers, Some(ReplayStore::Ram(handles)))
}

/// The clean-stop half of spec/02 §2.3's "deleted on clean exit unless the
/// user pins them": removes a disk session's ring directory unless pinned.
/// RAM rings have nothing on disk — their memory frees when the store (and
/// any export worker's clone) drops. Split from `stop_audio` so the
/// pin/delete decision is testable without a live audio session.
fn cleanup_replay_store(store: Option<ReplayStore>, pinned: bool) {
    if let Some(ReplayStore::Disk(dir)) = store {
        if pinned {
            tracing::info!("replay pinned: keeping ring files in {dir:?}");
        } else if let Err(err) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("could not remove replay dir {dir:?}: {err}");
        }
    }
}

/// Where the transport strip's exports land (spec/02 §2.3's "save this
/// crackle for the shop" — the file must survive the session, so never the
/// replay dir, which is deleted on clean stop): the user's home directory,
/// falling back to the temp dir when the platform reports none. Project
/// persistence (M2.8+) will move this into the project dir per §2.3.
fn export_output_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_else(std::env::temp_dir)
}

/// Runs one strip export (M2.4's `ReplayReader::export_wav` per channel of
/// `plan`) and returns the strip's one-line status. Worker-thread only: each
/// export copies up to the whole 300 s ring (~28.8 MB @ 48 kHz) plus file
/// I/O. The readers opened here safely coexist with the live tick-thread
/// writers — reads are seqlock-validated, and a range the writer overwrites
/// mid-copy fails that channel's export cleanly rather than exporting torn
/// audio — and the same holds for both replay backings (`ReplayStore`
/// hides disk-vs-RAM). Failures are per-channel: one bad ring never blocks
/// the others.
fn run_export(store: &ReplayStore, out_dir: &Path, plan: &ExportPlan) -> String {
    if let Err(err) = std::fs::create_dir_all(out_dir) {
        return format!(
            "Export failed: could not create {}: {err}",
            out_dir.display()
        );
    }
    let mut exported = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for &channel in &plan.channels {
        match export_channel(store, out_dir, channel, &plan.range) {
            Ok(path) => {
                exported += 1;
                tracing::info!("exported channel {channel} to {path:?}");
            }
            // 1-indexed for display, matching the card/patch-editor labels.
            Err(err) => errors.push(format!("ch {}: {err}", channel + 1)),
        }
    }
    if errors.is_empty() {
        format!("Exported {exported} file(s) to {}", out_dir.display())
    } else {
        format!(
            "Exported {exported} file(s) to {}; failed {}",
            out_dir.display(),
            errors.join("; ")
        )
    }
}

/// Exports one channel's `range`, clamped to what its ring still holds — the
/// UI's plan was made against a slightly stale snapshot, and under a live
/// writer the window keeps moving, so the overlap is what's honestly
/// exportable (an empty overlap is an error, never a silence-filled WAV;
/// `export_wav` re-validates the final clamp seqlock-style anyway). The
/// filename encodes the channel (1-indexed for humans) and the absolute
/// sample range, so repeated exports of the same audio overwrite their own
/// file instead of piling up.
fn export_channel(
    store: &ReplayStore,
    out_dir: &Path,
    channel: u32,
    range: &Range<u64>,
) -> std::io::Result<PathBuf> {
    let reader = store.open_reader(channel)?;
    let valid = reader.valid_range();
    let clamped = range.start.max(valid.start)..range.end.min(valid.end);
    if clamped.start >= clamped.end {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "range no longer in the replay window",
        ));
    }
    let path = out_dir.join(format!(
        "mictrace-ch{:03}-{}-{}.wav",
        channel + 1,
        clamped.start,
        clamped.end
    ));
    reader.export_wav(clamped, &path)?;
    Ok(path)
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

/// Diagnostics' counters/tick-load, refreshed at most every
/// `DIAGNOSTICS_REFRESH_INTERVAL` — see that const's doc comment for why.
#[derive(Clone, Copy)]
struct DiagnosticsStats {
    input_xruns: u64,
    output_slips: u64,
    output_underruns: u64,
    tick_load_fraction: f32,
    tick_load_last_duration: Duration,
    /// T2's completed msync passes / failed msyncs (a failing disk shows up
    /// here long before anyone scrubs).
    replay_flush_passes: u64,
    replay_flush_errors: u64,
    /// Lowest-numbered unpatched device input, if any — the one the latency
    /// test will use for its loopback cable.
    spare_input: Option<u16>,
}

/// Sums `overruns()` only across device inputs `patch` currently has a
/// channel mapped to. An unpatched input (e.g. the latency test's spare
/// loopback channel) has no consumer — the engine tick thread only drains
/// rings a logical channel maps to — so it overflows continuously by design,
/// not because anything is actually wrong. Counting it toward "xruns" would
/// make the M1.12 zero-xruns bar unmeetable the moment any input is
/// intentionally left unpatched, which is exactly what happened before this
/// was fixed (`rings[i]` indexes by raw device input, matching `Patch`'s
/// `device_input` field directly — no channel-id translation needed here).
fn patched_input_xruns(rings: &[Arc<SampleRing>], patch: &Patch) -> u64 {
    let patched_inputs: HashSet<u16> = patch.entries().iter().map(|e| e.device_input).collect();
    rings
        .iter()
        .enumerate()
        .filter(|(i, _)| patched_inputs.contains(&(*i as u16)))
        .map(|(_, r)| r.overruns())
        .sum()
}

pub struct MictraceApp {
    devices: Vec<DeviceInfo>,
    log_ring: LogRing,
    /// `--replay-ram` (spec/01 §memory budget): every session this app
    /// starts records replay into all-RAM rings instead of mmap'd files.
    replay_ram: bool,
    show_diagnostics: bool,
    show_patch_editor: bool,
    diagnostics_stats: Option<DiagnosticsStats>,
    diagnostics_last_refresh: Instant,

    channels: Vec<ChannelEntry>,
    patch: Arc<Mutex<Patch>>,
    selection: ListenSelection,
    shared_selection: SharedSelection,
    focused_index: usize,

    audio: Option<AudioSession>,
    audio_error: Option<String>,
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
    /// Reused scratch for the card half-waveform paint path (spec/05 §5.2):
    /// each card's window snapshot and its re-decimated per-pixel amplitudes
    /// land here, cleared and refilled card by card, so a steady-state frame
    /// allocates nothing for waveforms (§5.10's "keep painting O(columns)").
    waveform_columns: Vec<WaveformColumn>,
    waveform_amps: Vec<f32>,
    /// The transport strip's one-line export result ("Exporting…", "Exported
    /// 2 file(s) to …", or an error), written by the export worker thread
    /// (see `start_export`) and displayed under the strip until superseded.
    export_status: Arc<Mutex<Option<String>>>,
}

impl MictraceApp {
    pub fn new(devices: Vec<DeviceInfo>, log_ring: LogRing, options: CliOptions) -> Self {
        let channel_count = devices
            .iter()
            .find(|d| d.kind == DeviceKind::Input && d.is_default)
            .map_or(FALLBACK_CHANNEL_COUNT, |d| d.channels)
            .clamp(1, MAX_CHANNEL_COUNT);
        // Ids are 0-indexed to match `Patch`/`EngineTick`/`MeterFrame`, which
        // all address channels as device input `0..count` — the display name
        // is 1-indexed for humans, but `id` itself must never be shifted from
        // that internal indexing or the patch/meter join in `viewmodel.rs`
        // silently mismatches (a channel always reads as unpatched/silent).
        let channels: Vec<ChannelEntry> = (0..channel_count)
            .map(|i| ChannelEntry {
                id: i,
                name: format!("Ch {}", i + 1),
            })
            .collect();
        let mut patch = Patch::new();
        patch.map_one_to_one(channel_count);

        Self {
            devices,
            log_ring,
            replay_ram: options.replay_ram,
            show_diagnostics: false,
            show_patch_editor: false,
            diagnostics_stats: None,
            diagnostics_last_refresh: Instant::now(),
            channels,
            patch: Arc::new(Mutex::new(patch)),
            selection: ListenSelection::None,
            shared_selection: SharedSelection::default(),
            focused_index: 0,
            audio: None,
            audio_error: None,
            last_latency: None,
            latency_error: None,
            latency_test: Arc::new(Mutex::new(LatencyTestState::Idle)),
            latency_test_requested: Arc::new(AtomicBool::new(false)),
            pending_command: None,
            waveform_columns: Vec::with_capacity(CARD_WAVEFORM_COLUMNS),
            waveform_amps: Vec::new(),
            export_status: Arc::new(Mutex::new(None)),
        }
    }

    fn start_audio(&mut self) {
        self.audio_error = None;
        let Some(input) = device::default_input_device() else {
            self.audio_error = Some("No default input device".into());
            return;
        };
        let Some(output) = device::default_output_device() else {
            self.audio_error = Some("No default output device".into());
            return;
        };
        match capture::start(&input, &output) {
            Ok(host) => {
                let sample_rate = host.sample_rate();
                let block_len = (sample_rate as usize * TICK_BLOCK_MS / 1000).max(1);

                // Replay write side (M2.1/M2.2 wired live here, per M2.3):
                // rings + T2 flusher come up with the session. Under
                // `--replay-ram` (M2.8) the rings are in-memory and no flush
                // targets register; T2 still spawns so the session's thread
                // lifecycle is identical in both modes.
                let flush_targets = FlushTargets::default();
                let (replay_writers, replay) = create_replay_rings(
                    self.channels.len(),
                    sample_rate,
                    &flush_targets,
                    self.replay_ram,
                );
                let (replay_flusher, flush_stats) =
                    replay_flusher::spawn(flush_targets.clone(), FLUSH_INTERVAL);

                let transport = TransportControl::default();
                let (engine, meters, tick_load, pending_impulse, transport_view, waveforms) =
                    engine_thread::spawn(
                        host.input_rings().to_vec(),
                        self.patch.clone(),
                        self.channels.len(),
                        host.output().clone(),
                        sample_rate,
                        block_len,
                        self.shared_selection.clone(),
                        replay_writers,
                        transport.clone(),
                    );
                self.audio = Some(AudioSession {
                    capture: host,
                    engine,
                    meters,
                    tick_load,
                    pending_impulse,
                    transport,
                    transport_view,
                    waveforms,
                    replay_flusher,
                    flush_targets,
                    flush_stats,
                    replay,
                    replay_pinned: false,
                });
            }
            Err(err) => self.audio_error = Some(err.to_string()),
        }
    }

    fn stop_audio(&mut self) {
        if let Some(session) = self.audio.take() {
            let AudioSession {
                capture,
                engine,
                replay_flusher,
                flush_targets,
                replay,
                replay_pinned,
                ..
            } = session;
            // Teardown order matters: stop T1 first (drops the writers'
            // mappings), then T2 (which runs one final msync pass), then
            // release the flusher mappings, and only then delete the ring
            // files — no mapping may outlive its file per
            // `mictrace_engine::replay`'s safety contract (unlink itself is
            // fine on unix, but keeping the order strict keeps it fine
            // everywhere).
            engine.stop();
            replay_flusher.stop();
            drop(flush_targets);
            drop(capture);
            capture::stop_all_on_this_thread();
            // Clean exit deletes the session's replay files unless the user
            // pinned them (spec/02 §2.3); RAM rings just drop with `replay`.
            cleanup_replay_store(replay, replay_pinned);
        }
        self.last_latency = None;
        self.latency_error = None;
        *self.latency_test.lock().unwrap_or_else(|p| p.into_inner()) = LatencyTestState::Idle;
        self.diagnostics_stats = None;
    }

    /// Recomputes Diagnostics' counters/tick-load at most once every
    /// `DIAGNOSTICS_REFRESH_INTERVAL`, regardless of how often the
    /// Diagnostics viewport itself repaints (see that const's doc comment).
    /// Transitions to/from "audio not running" happen immediately rather
    /// than waiting out the throttle, since that's a discrete state change
    /// worth reflecting right away, not a fluctuating counter.
    fn refresh_diagnostics_stats(&mut self) {
        let Some(session) = self.audio.as_ref() else {
            self.diagnostics_stats = None;
            return;
        };
        let now = Instant::now();
        if self.diagnostics_stats.is_some()
            && now.duration_since(self.diagnostics_last_refresh) < DIAGNOSTICS_REFRESH_INTERVAL
        {
            return;
        }
        let device_input_count = session.capture.input_rings().len() as u16;
        let patch_guard = self.patch.lock().unwrap_or_else(|p| p.into_inner());
        let spare_input = patch_guard.first_unpatched_input(device_input_count);
        let input_xruns = patched_input_xruns(session.capture.input_rings(), &patch_guard);
        drop(patch_guard);
        self.diagnostics_stats = Some(DiagnosticsStats {
            input_xruns,
            output_slips: session.capture.output().slips(),
            output_underruns: session.capture.output().underruns(),
            tick_load_fraction: session.tick_load.load_fraction(),
            tick_load_last_duration: session.tick_load.last_duration(),
            replay_flush_passes: session.flush_stats.passes(),
            replay_flush_errors: session.flush_stats.errors(),
            spare_input,
        });
        self.diagnostics_last_refresh = now;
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

    fn handle_command(&mut self, cmd: UiCommand) {
        // Transport commands go straight to the tick thread's queue (M2.3);
        // they need a running session but not any channels/focus state.
        match cmd {
            UiCommand::TransportLive
            | UiCommand::TransportJumpBack10s
            | UiCommand::TransportTogglePlay
            | UiCommand::TransportSeek(_) => {
                if let Some(session) = &self.audio {
                    let transport_cmd = match cmd {
                        UiCommand::TransportLive => TransportCommand::Live,
                        UiCommand::TransportTogglePlay => TransportCommand::TogglePlay,
                        UiCommand::TransportSeek(sample) => TransportCommand::Seek(sample),
                        _ => TransportCommand::JumpBack(
                            u64::from(session.capture.sample_rate()) * 10,
                        ),
                    };
                    session.transport.send(transport_cmd);
                }
                return;
            }
            // Export is UI-side work (M2.4's read path), not a tick-thread
            // transport change, so it never touches the command queue.
            UiCommand::TransportExport => {
                self.start_export();
                return;
            }
            // Pinning is likewise UI-side state, read at stop time (spec/02
            // §2.3). Only a disk session can pin — RAM rings can't outlive
            // the process, so the toggle is inert (and the button hidden)
            // under `--replay-ram`.
            UiCommand::ToggleReplayPin => {
                if let Some(session) = &mut self.audio {
                    if matches!(session.replay, Some(ReplayStore::Disk(_))) {
                        session.replay_pinned = !session.replay_pinned;
                    }
                }
                return;
            }
            _ => {}
        }
        if self.channels.is_empty() {
            return;
        }
        let count = self.channels.len();
        match cmd {
            UiCommand::FocusNext => self.focused_index = (self.focused_index + 1) % count,
            UiCommand::FocusPrev => self.focused_index = (self.focused_index + count - 1) % count,
            UiCommand::ToggleSoloFocused => {
                let channel = u32::from(self.channels[self.focused_index].id);
                let next = apply_card_click(&self.selection, channel, false);
                self.set_selection(next);
            }
            UiCommand::ToggleMultiFocused => {
                let channel = u32::from(self.channels[self.focused_index].id);
                let next = apply_card_click(&self.selection, channel, true);
                self.set_selection(next);
            }
            UiCommand::ClearSelection => self.set_selection(ListenSelection::None),
            // Already dispatched (and returned) above.
            UiCommand::TransportLive
            | UiCommand::TransportJumpBack10s
            | UiCommand::TransportTogglePlay
            | UiCommand::TransportSeek(_)
            | UiCommand::TransportExport
            | UiCommand::ToggleReplayPin => {}
        }
    }

    fn set_export_status(&self, status: &str) {
        *self.export_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(status.to_string());
    }

    /// Kicks off the strip's [export] (spec/05 §5.4, wired to M2.4's
    /// `export_wav`) on a worker thread — never inline in `update()`, since
    /// an export copies up to ~28.8 MB per channel and does file I/O. The
    /// worker posts its one-line result into `export_status` for the strip.
    /// A worker racing `stop_audio` is benign: its `ReplayReader`s were
    /// opened before the ring dir is deleted (an unlinked-but-mapped file
    /// stays readable on unix), and a reader that fails to open afterwards
    /// just reports that channel's export as failed.
    fn start_export(&mut self) {
        let Some(session) = &self.audio else {
            return;
        };
        let Some(store) = session.replay.clone() else {
            self.set_export_status("Export unavailable: replay is disabled");
            return;
        };
        let snapshot = session.transport_view.snapshot();
        let sample_rate = session.capture.sample_rate();
        let focused = self
            .channels
            .get(self.focused_index)
            .map(|ch| u32::from(ch.id));
        let Some(plan) = export_plan(&self.selection, focused, snapshot, sample_rate) else {
            self.set_export_status("Nothing to export yet");
            return;
        };
        self.set_export_status("Exporting…");
        let status = self.export_status.clone();
        let out_dir = export_output_dir();
        std::thread::spawn(move || {
            let message = run_export(&store, &out_dir, &plan);
            *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        });
    }

    /// The Instant Replay transport strip (spec/05 §5.4):
    /// `[LIVE] [<<10 s] [play/pause] [cursor time] [scrub bar 5 min]
    /// [export]` — always visible while audio runs, prominently amber while
    /// in replay. The channel grid above keeps rendering *live* meters
    /// regardless (§5.4: "you must never lose sight of now") — only the
    /// monitored audio is historical. Every control returns a `UiCommand`
    /// (§5.10: keys, clicks, and future OSC share one path) for the caller
    /// to dispatch through `handle_command`, exactly like a key press.
    fn show_transport_strip(&mut self, ui: &mut egui::Ui) -> Option<UiCommand> {
        let Some(session) = &self.audio else {
            return None;
        };
        let snapshot = session.transport_view.snapshot();
        let sample_rate = session.capture.sample_rate();
        let vm = build_transport_strip(snapshot, sample_rate);
        let mut cmd = None;

        let amber = egui::Color32::from_rgb(255, 179, 0);
        let live_green = egui::Color32::from_rgb(46, 200, 87);
        let readout_color = if vm.in_replay { amber } else { live_green };
        egui::Frame::group(ui.style())
            .stroke(if vm.in_replay {
                egui::Stroke::new(2.0_f32, amber)
            } else {
                ui.style().visuals.window_stroke
            })
            .fill(if vm.in_replay {
                // A dark amber wash so the whole strip — not just the
                // readout — reads as "you are listening to the past".
                egui::Color32::from_rgb(58, 42, 6)
            } else {
                ui.style().visuals.panel_fill
            })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // ASCII/emoji-safe labels rather than the spec sketch's
                    // dingbats (⏪/⏯/●): see the "pk" font-coverage comment
                    // in `show_card`.
                    let live_button = egui::Button::new("LIVE").fill(if vm.in_replay {
                        ui.visuals().widgets.inactive.bg_fill
                    } else {
                        egui::Color32::from_rgb(21, 89, 45)
                    });
                    if ui.add(live_button).clicked() {
                        cmd = Some(UiCommand::TransportLive);
                    }
                    if ui.button("<< 10 s").clicked() {
                        cmd = Some(UiCommand::TransportJumpBack10s);
                    }
                    let play_label = if vm.in_replay && vm.playing {
                        "Pause"
                    } else {
                        "Play"
                    };
                    if ui.button(play_label).clicked() {
                        cmd = Some(UiCommand::TransportTogglePlay);
                    }

                    // Cursor time: "LIVE", or "-MM:SS.T (playing|paused)".
                    let readout = if vm.in_replay {
                        format!(
                            "REPLAY {} ({})",
                            vm.cursor_label,
                            if vm.playing { "playing" } else { "paused" }
                        )
                    } else {
                        vm.cursor_label.clone()
                    };
                    ui.colored_label(readout_color, readout);

                    // 5-min scrub bar: right edge = now; the dimmed left part
                    // is the not-yet-recorded extent of a young session.
                    // Click or drag = seek there and play (spec/02 §2.3:
                    // scrubbing = seek + play) through the same UiCommand
                    // path as everything else.
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(240.0, 20.0),
                        egui::Sense::click_and_drag(),
                    );
                    let painter = ui.painter();
                    painter.rect_filled(rect, 3.0, egui::Color32::from_gray(24));
                    let recorded_w = rect.width() * vm.recorded_fraction.clamp(0.0, 1.0);
                    painter.rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(rect.right() - recorded_w, rect.top()),
                            rect.max,
                        ),
                        3.0,
                        egui::Color32::from_gray(60),
                    );
                    let cursor_x = rect.left() + rect.width() * vm.cursor_fraction.clamp(0.0, 1.0);
                    painter.line_segment(
                        [
                            egui::pos2(cursor_x, rect.top()),
                            egui::pos2(cursor_x, rect.bottom()),
                        ],
                        egui::Stroke::new(2.0_f32, readout_color),
                    );
                    if response.clicked() || response.dragged() {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let fraction = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                            cmd = Some(UiCommand::TransportSeek(scrub_seek_sample(
                                fraction,
                                snapshot.live_edge,
                                sample_rate,
                            )));
                        }
                    }

                    if ui.button("Export").clicked() {
                        cmd = Some(UiCommand::TransportExport);
                    }

                    // Spec/02 §2.3: replay files are "deleted on clean exit
                    // unless the user pins them" — the pin toggle lives here
                    // beside Export (both are "keep this audio" actions).
                    // RAM rings (--replay-ram) cannot outlive the process,
                    // so that mode shows a small readout instead of a
                    // toggle that couldn't keep its promise.
                    match &session.replay {
                        Some(ReplayStore::Disk(dir)) => {
                            let pin_button = egui::Button::new(if session.replay_pinned {
                                "Pinned"
                            } else {
                                "Pin"
                            })
                            .fill(if session.replay_pinned {
                                egui::Color32::from_rgb(120, 84, 10)
                            } else {
                                ui.visuals().widgets.inactive.bg_fill
                            });
                            let hover = if session.replay_pinned {
                                format!("Replay files will be kept in {} after Stop", dir.display())
                            } else {
                                "Keep this session's replay files after Stop \
                                 (otherwise they are deleted on clean exit)"
                                    .to_string()
                            };
                            if ui.add(pin_button).on_hover_text(hover).clicked() {
                                cmd = Some(UiCommand::ToggleReplayPin);
                            }
                        }
                        Some(ReplayStore::Ram(_)) => {
                            ui.small("RAM replay (not kept on exit)");
                        }
                        None => {}
                    }
                });
                ui.horizontal(|ui| {
                    ui.small("keys: L = LIVE, R = back 10 s, P = play/pause, E = export");
                    let status = self
                        .export_status
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    if let Some(status) = status {
                        ui.small(status);
                    }
                });
            });
        cmd
    }

    fn show_card(&mut self, ui: &mut egui::Ui, card: &ChannelCardVm, index: usize) {
        let focused = index == self.focused_index;
        egui::Frame::group(ui.style())
            .stroke(if focused {
                egui::Stroke::new(2.0_f32, egui::Color32::YELLOW)
            } else {
                ui.style().visuals.window_stroke
            })
            .show(ui, |ui| {
                ui.set_min_width(150.0);
                ui.label(format!("{} — {}", card.channel, card.name));

                let level = ((card.rms_db + 60.0) / 60.0).clamp(0.0, 1.0);
                let (rect, _resp) =
                    ui.allocate_exact_size(egui::vec2(130.0, 12.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 2.0, egui::Color32::DARK_GRAY);
                let mut filled = rect;
                filled.set_width(rect.width() * level);
                ui.painter().rect_filled(filled, 2.0, egui::Color32::GREEN);

                // "pk" rather than a Unicode triangle glyph: egui's bundled
                // font subset doesn't include every dingbat (▲, ● and
                // similar geometric-shape glyphs render as a tofu box on it,
                // even though common emoji like 🎧 are covered) — plain
                // ASCII renders correctly on every platform regardless of
                // font coverage.
                ui.label(format!("{:.1} dB  pk {:.1}", card.rms_db, card.peak_db));
                if card.clip {
                    ui.colored_label(egui::Color32::RED, "CLIP");
                }

                // Half-waveform (spec/05 §5.2): the last ~60 s as a unipolar
                // envelope — baseline at the bottom, flat when silent,
                // spikes on program — re-decimated UI-side to this strip's
                // pixel width from the latest-wins window snapshot. Painted
                // directly with `Painter`, O(pixel columns) per §5.10; both
                // scratch buffers live on `self`, so steady-state frames
                // allocate nothing here.
                let (rect, _resp) =
                    ui.allocate_exact_size(egui::vec2(130.0, 22.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 2.0, egui::Color32::from_gray(28));
                if let Some(session) = &self.audio {
                    session
                        .waveforms
                        .snapshot_channel(card.channel, &mut self.waveform_columns);
                    let width_px = rect.width().round().max(1.0) as usize;
                    card_waveform_amplitudes(
                        &self.waveform_columns,
                        width_px,
                        &mut self.waveform_amps,
                    );
                    let count = self.waveform_amps.len().max(1) as f32;
                    let stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(120, 200, 140));
                    for (i, &amp) in self.waveform_amps.iter().enumerate() {
                        let height = amp.clamp(0.0, 1.0) * (rect.height() - 1.0);
                        if height <= 0.0 {
                            continue;
                        }
                        let x = rect.left() + (i as f32 + 0.5) * rect.width() / count;
                        ui.painter().line_segment(
                            [
                                egui::pos2(x, rect.bottom()),
                                egui::pos2(x, rect.bottom() - height),
                            ],
                            stroke,
                        );
                    }
                }

                // Listening state is shown via the button's fill color
                // rather than an appended glyph (e.g. "🎧●"), for the same
                // font-coverage reason — a color fill can't fail to render.
                let button = egui::Button::new("🎧").fill(match card.listen {
                    ListenState::None => ui.visuals().widgets.inactive.bg_fill,
                    ListenState::Soloed => egui::Color32::from_rgb(255, 179, 0),
                    ListenState::Multi => egui::Color32::from_rgb(46, 139, 87),
                });
                if ui.add(button).clicked() {
                    let multi = ui.input(|i| i.modifiers.command);
                    let next = apply_card_click(&self.selection, card.channel, multi);
                    self.set_selection(next);
                }
            });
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
        self.stop_audio();
    }
}

impl eframe::App for MictraceApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.input(|i| {
            for event in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                {
                    if let Some(cmd) = command_for_key(*key, *modifiers) {
                        // Deferred: mutating self inside `ctx.input` would double-borrow.
                        self.pending_command = Some(cmd);
                    }
                }
            }
        });
        if let Some(cmd) = self.pending_command.take() {
            self.handle_command(cmd);
        }
        self.poll_latency_test();
        if self.latency_test_requested.swap(false, Ordering::Relaxed) {
            self.run_latency_test();
        }

        let meters = self
            .audio
            .as_ref()
            .map(|a| a.meters.snapshot())
            .unwrap_or_default();
        let cards = build_channel_cards(&self.channels, &meters, &self.selection);

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("mictrace");
            ui.horizontal(|ui| {
                if self.audio.is_some() {
                    if ui.button("Stop audio").clicked() {
                        self.stop_audio();
                    }
                } else if ui.button("Start audio").clicked() {
                    self.start_audio();
                }
                if ui.button("Patch editor").clicked() {
                    self.show_patch_editor = !self.show_patch_editor;
                }
                ui.checkbox(&mut self.show_diagnostics, "Diagnostics");
            });
            if let Some(err) = &self.audio_error {
                ui.colored_label(egui::Color32::RED, err);
            }

            // Instant Replay transport strip (M2.7 — spec/05 §5.4):
            // LIVE / << 10 s / play-pause / cursor time / 5-min scrub bar /
            // export, prominently amber while in replay. The grid below
            // keeps showing *live* meters regardless — only the monitored
            // audio is historical. Strip clicks dispatch through the same
            // `UiCommand` path as key presses (§5.10).
            if let Some(strip_cmd) = self.show_transport_strip(ui) {
                self.handle_command(strip_cmd);
            }
            ui.separator();

            ui.label("Audio devices");
            egui::ScrollArea::vertical()
                .id_salt("device-list")
                .max_height(80.0)
                .show(ui, |ui| {
                    if self.devices.is_empty() {
                        ui.label("No audio devices found.");
                    }
                    for device in &self.devices {
                        let kind = match device.kind {
                            DeviceKind::Input => "in",
                            DeviceKind::Output => "out",
                        };
                        let default_marker = if device.is_default { " (default)" } else { "" };
                        ui.label(format!(
                            "[{kind}] {}{default_marker} — {} ch @ {} Hz",
                            device.name, device.channels, device.sample_rate
                        ));
                    }
                });
            ui.separator();

            ui.label("Channel grid");
            egui::ScrollArea::vertical()
                .id_salt("channel-grid")
                .show(ui, |ui| {
                    egui::Grid::new("channel-grid-cells")
                        .num_columns(CARD_COLUMNS)
                        .show(ui, |ui| {
                            for (i, card) in cards.iter().enumerate() {
                                self.show_card(ui, card, i);
                                if (i + 1) % CARD_COLUMNS == 0 {
                                    ui.end_row();
                                }
                            }
                        });
                });
        });

        if self.show_patch_editor {
            let patch = self.patch.clone();
            let channels = self.channels.clone();
            let device_input_count = self
                .audio
                .as_ref()
                .map(|a| a.capture.input_rings().len() as u16)
                .unwrap_or(self.channels.len() as u16);
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("patch-editor"),
                egui::ViewportBuilder::default()
                    .with_title("Patch Editor")
                    .with_inner_size([420.0, 480.0]),
                move |ctx, _class| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut guard = patch.lock().unwrap_or_else(|p| p.into_inner());
                        patch_editor::show(ui, &mut guard, &channels, device_input_count);
                    });
                },
            );
        }

        // Second deferred viewport with animated content: the multi-window bet
        // validation (05 §5.10, 07 §M0). Always shown so it's exercised on every
        // launch, on all three desktop OSes.
        ctx.show_viewport_deferred(
            egui::ViewportId::from_hash_of("second-viewport"),
            egui::ViewportBuilder::default()
                .with_title("mictrace — second viewport")
                .with_inner_size([320.0, 220.0]),
            |ctx, _class| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.label("Multi-window bet validation (07 §M0): this viewport animates independently of the main window.");
                    let time = ui.input(|i| i.time);
                    let (rect, _response) =
                        ui.allocate_exact_size(egui::vec2(200.0, 100.0), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    let radius = 30.0 + 15.0 * (time as f32).sin();
                    painter.circle_filled(rect.center(), radius, egui::Color32::from_rgb(80, 160, 255));
                });
                ctx.request_repaint();
            },
        );

        if self.show_diagnostics {
            self.refresh_diagnostics_stats();
            let log_ring = self.log_ring.clone();
            let audio_stats = self.diagnostics_stats;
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
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("diagnostics"),
                egui::ViewportBuilder::default()
                    .with_title("Diagnostics")
                    .with_inner_size([520.0, 460.0]),
                move |ctx, _class| {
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
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.heading("Diagnostics");
                        match audio_stats {
                            Some(stats) => {
                                ui.label(format!("Input xruns: {}", stats.input_xruns));
                                ui.label(format!(
                                    "Output clock slips: {}   underruns: {}",
                                    stats.output_slips, stats.output_underruns
                                ));
                                ui.label(format!(
                                    "Tick load: {:.0}% ({:.2} ms / 5 ms budget)",
                                    stats.tick_load_fraction * 100.0,
                                    stats.tick_load_last_duration.as_secs_f32() * 1000.0
                                ));
                                ui.label(format!(
                                    "Replay flush passes: {}   msync errors: {}",
                                    stats.replay_flush_passes, stats.replay_flush_errors
                                ));
                            }
                            None => {
                                ui.label("Audio not running.");
                            }
                        }
                        ui.label("Network clients: 0 (M4)");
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
                            ui.colored_label(egui::Color32::RED, err);
                        }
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

        // 30 Hz repaint while audio is running (05 §5.10); fully event-driven
        // (no repaint request) once stopped.
        if self.audio.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring_with_overruns(capacity: usize, overruns: usize) -> Arc<SampleRing> {
        let ring = Arc::new(SampleRing::new(capacity));
        for i in 0..(capacity + overruns) {
            ring.push(i as f32);
        }
        ring
    }

    #[test]
    fn patched_input_xruns_ignores_unpatched_inputs() {
        let rings = vec![
            ring_with_overruns(4, 5), // device input 0: patched below
            ring_with_overruns(4, 7), // device input 1: left unpatched
        ];
        let mut patch = Patch::new();
        patch.set(0, 0);
        assert_eq!(patched_input_xruns(&rings, &patch), rings[0].overruns());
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
            patched_input_xruns(&rings, &patch),
            rings[0].overruns() + rings[1].overruns()
        );
    }

    /// Self-cleaning replay dir with one real ring file for export tests;
    /// unique per test so parallel runners never collide.
    struct TempReplayDir(PathBuf);

    impl TempReplayDir {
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
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir {dir:?}: {e}"));
            Self(dir)
        }
    }

    impl Drop for TempReplayDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn run_export_writes_a_wav_through_the_m24_read_path() {
        let dir = TempReplayDir::new("export-ok");
        let mut writer =
            ReplayWriter::create_with_capacity(&channel_ring_path(&dir.0, 0), 48_000, 48_000)
                .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.25_f32; 4_800]);

        let out_dir = dir.0.join("out");
        let plan = ExportPlan {
            channels: vec![0],
            range: 0..4_800,
        };
        // The live writer stays open: strip exports run against a recording
        // session, and `ReplayReader` coexists with it by design.
        let message = run_export(&ReplayStore::Disk(dir.0.clone()), &out_dir, &plan);

        // Filename is channel (1-indexed) + the clamped absolute range.
        let wav = out_dir.join("mictrace-ch001-0-4800.wav");
        let bytes = std::fs::read(&wav).unwrap_or_else(|e| panic!("exported wav: {e}"));
        // 44-byte canonical header + 4800 i16 samples.
        assert_eq!(bytes.len(), 44 + 4_800 * 2);
        assert!(message.contains("Exported 1 file(s)"), "got: {message}");
        assert!(message.contains(&out_dir.display().to_string()));
    }

    #[test]
    fn run_export_clamps_to_what_the_ring_still_holds() {
        let dir = TempReplayDir::new("export-clamp");
        let mut writer =
            ReplayWriter::create_with_capacity(&channel_ring_path(&dir.0, 0), 48_000, 1_000)
                .unwrap_or_else(|e| panic!("create ring: {e}"));
        // 2500 samples through a 1000-sample ring: only 1500..2500 survive.
        writer.append(&[0.5_f32; 2_500]);

        let out_dir = dir.0.join("out");
        let plan = ExportPlan {
            channels: vec![0],
            range: 0..2_500, // the UI's stale snapshot wanted everything
        };
        let message = run_export(&ReplayStore::Disk(dir.0.clone()), &out_dir, &plan);
        assert!(
            out_dir.join("mictrace-ch001-1500-2500.wav").exists(),
            "export should clamp to the surviving range; got: {message}"
        );
    }

    #[test]
    fn run_export_reports_per_channel_failures_without_blocking_others() {
        let dir = TempReplayDir::new("export-partial");
        let mut writer =
            ReplayWriter::create_with_capacity(&channel_ring_path(&dir.0, 1), 48_000, 48_000)
                .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.1_f32; 480]);

        let out_dir = dir.0.join("out");
        let plan = ExportPlan {
            channels: vec![0, 1], // channel 0 has no ring file at all
            range: 0..480,
        };
        let message = run_export(&ReplayStore::Disk(dir.0.clone()), &out_dir, &plan);
        assert!(
            out_dir.join("mictrace-ch002-0-480.wav").exists(),
            "the healthy channel must still export; got: {message}"
        );
        assert!(
            message.contains("Exported 1 file(s)") && message.contains("ch 1:"),
            "the missing ring must be reported (1-indexed), got: {message}"
        );
    }

    #[test]
    fn export_channel_rejects_a_fully_aged_out_range() {
        let dir = TempReplayDir::new("export-aged");
        let mut writer =
            ReplayWriter::create_with_capacity(&channel_ring_path(&dir.0, 0), 48_000, 1_000)
                .unwrap_or_else(|e| panic!("create ring: {e}"));
        writer.append(&[0.5_f32; 5_000]); // valid range is now 4000..5000

        let err = export_channel(&ReplayStore::Disk(dir.0.clone()), &dir.0, 0, &(0..500))
            .expect_err("a range with no overlap left must fail, not export silence");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    // Regression test for the M1 channel-indexing bug: `ChannelEntry` ids
    // were once 1-indexed while `Patch`/`EngineTick`/`MeterFrame` all address
    // channels as device input `0..count` — the mismatch silently broke the
    // highest-numbered channel (its meter frame never arrived, so it always
    // read as unpatched/silent) and shifted every other channel's audio by
    // one. The default 1:1 patch `new()` builds must stay aligned with the
    // channel ids it builds, or this regresses silently again.
    /// `--replay-ram` (M2.8): the export worker runs the identical path over
    /// RAM rings — `ReplayStore` hides the backing, so the WAV comes out the
    /// same way, and a channel whose RAM ring failed to create is a
    /// per-channel error exactly like a missing ring file.
    #[test]
    fn run_export_reads_ram_rings_through_the_same_path() {
        let dir = TempReplayDir::new("export-ram"); // out_dir only; no ring files
        let (mut writer, handle) = ReplayWriter::create_ram_with_capacity(48_000, 48_000)
            .unwrap_or_else(|e| panic!("create RAM ring: {e}"));
        writer.append(&[0.25_f32; 4_800]);

        let out_dir = dir.0.join("out");
        let store = ReplayStore::Ram(vec![None, Some(handle)]); // channel 0's create "failed"
        let plan = ExportPlan {
            channels: vec![0, 1],
            range: 0..4_800,
        };
        // The live writer stays open, as in the disk-mode test above.
        let message = run_export(&store, &out_dir, &plan);

        let wav = out_dir.join("mictrace-ch002-0-4800.wav");
        let bytes = std::fs::read(&wav).unwrap_or_else(|e| panic!("exported wav: {e}"));
        assert_eq!(bytes.len(), 44 + 4_800 * 2);
        assert!(
            message.contains("Exported 1 file(s)") && message.contains("ch 1:"),
            "the missing RAM ring must be reported per-channel, got: {message}"
        );
    }

    /// Spec/02 §2.3's clean-exit rule, both halves: unpinned disk sessions
    /// delete their ring dir, pinned ones keep it byte-for-byte, and RAM
    /// stores are a no-op either way.
    #[test]
    fn cleanup_replay_store_deletes_unless_pinned() {
        let dir = TempReplayDir::new("cleanup-pin");
        let ring = dir.0.join("ch_000.ring");
        std::fs::write(&ring, b"ring bytes").unwrap_or_else(|e| panic!("write ring: {e}"));

        // Pinned: the dir and its contents survive the clean stop.
        cleanup_replay_store(Some(ReplayStore::Disk(dir.0.clone())), true);
        assert_eq!(
            std::fs::read(&ring).unwrap_or_else(|e| panic!("pinned ring: {e}")),
            b"ring bytes"
        );

        // Unpinned: the whole dir goes.
        cleanup_replay_store(Some(ReplayStore::Disk(dir.0.clone())), false);
        assert!(!dir.0.exists(), "unpinned replay dir must be deleted");

        // RAM stores and disabled replay never touch the filesystem.
        cleanup_replay_store(Some(ReplayStore::Ram(vec![None])), false);
        cleanup_replay_store(None, false);
    }

    #[test]
    fn default_channels_and_patch_share_the_same_indexing() {
        let app = MictraceApp::new(vec![], LogRing::default(), CliOptions::default());
        let patch = app.patch.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!app.channels.is_empty());
        for ch in &app.channels {
            assert_eq!(
                patch.input_for_channel(ch.id),
                Some(ch.id),
                "channel {} should be 1:1 patched to the same-numbered device input",
                ch.id
            );
        }
    }
}

//! cpal stream host (spec/02-audio-engine.md §2.1, TODO M1.5): independent
//! input and output devices as two cpal streams, decoupled by the engine's
//! SPSC rings. Both streams must share the engine's nominal sample rate — the
//! engine follows the input device. Same nominal rate ≠ same clock: two
//! devices have two crystals, so a watermark-based clock-slip compensator
//! drops or duplicates a single output frame when the output ring drifts too
//! far from center, rather than letting it slowly fill or drain over a show.
//! Every slip and every underrun is counted for Diagnostics.
//!
//! `cpal::Stream` is `!Send` on macOS (CoreAudio), so streams live in a
//! thread-local `Vec` on the thread that opened them, never behind an `Arc`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{BufferSize, Stream, SupportedBufferSize};
use mictrace_core::patch::{MonitorBus, OutputPatch};
use mictrace_engine::ring::{SampleRing, DEFAULT_CAPACITY_FRAMES};

use crate::engine_thread::TICK_INTERVAL;

thread_local! {
    static OWNED_STREAMS: RefCell<Vec<Stream>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("cpal error: {0}")]
    Cpal(#[from] cpal::Error),
    #[error(
        "input and output devices must share a sample rate (input {input} Hz vs output {output} Hz)"
    )]
    SampleRateMismatch { input: u32, output: u32 },
    #[error("unsupported sample format {0:?} (v1 requires f32)")]
    UnsupportedSampleFormat(cpal::SampleFormat),
}

/// −3 dBFS-style watermarks on ring occupancy, not level: above `HIGH` the
/// output ring is backing up (device draining slower than we're feeding it,
/// or the input device is running fast) and we drop a frame; below `LOW` it's
/// starving and we duplicate one. Both are monitor-grade, inaudible in
/// practice (spec/02-audio-engine.md §2.1).
pub const HIGH_WATERMARK_PCT: f32 = 0.75;
pub const LOW_WATERMARK_PCT: f32 = 0.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlipAction {
    None,
    DropOne,
    DuplicateOne,
}

pub fn watermark_action(occupancy: usize, capacity: usize) -> SlipAction {
    if capacity == 0 {
        return SlipAction::None;
    }
    let high = (capacity as f32 * HIGH_WATERMARK_PCT) as usize;
    let low = (capacity as f32 * LOW_WATERMARK_PCT) as usize;
    if occupancy >= high {
        SlipAction::DropOne
    } else if occupancy <= low {
        SlipAction::DuplicateOne
    } else {
        SlipAction::None
    }
}

/// Hardware I/O buffer size, in frames, matching the engine's own tick
/// cadence (`TICK_INTERVAL`). Left to `BufferSize::Default`, many devices —
/// especially USB audio interfaces — pick a far larger buffer (256–512
/// frames is common, i.e. 5.3–10.7ms one-way at 48kHz on top of whatever the
/// engine itself adds), which is what was blowing the M1.12 ≤10ms budget
/// despite the engine's own contribution being a fixed, already-verified
/// 5ms. Requesting a buffer this small explicitly means hitting that budget
/// doesn't depend on every operator manually tuning Audio MIDI
/// Setup/the driver's control panel per device.
fn target_buffer_frames(sample_rate: u32) -> u32 {
    ((sample_rate as f32 * TICK_INTERVAL.as_secs_f32()).round() as u32).max(1)
}

/// Resolves Settings→Audio's buffer-size choice (spec/05 §5.9) against the
/// tick-matched heuristic above: an explicit operator override always wins,
/// `None` ("Auto" in the UI) falls back to `target_buffer_frames`.
fn resolve_buffer_frames(buffer_frames_override: Option<u32>, sample_rate: u32) -> u32 {
    buffer_frames_override.unwrap_or_else(|| target_buffer_frames(sample_rate))
}

/// Requests `frames` as the stream's fixed buffer size, clamped to what the
/// device actually reports supporting. Left at `BufferSize::Default`
/// (unchanged) if the device doesn't report a supported range at all —
/// blindly requesting a size outside what a device supports fails stream
/// creation outright, which would be worse than just accepting that
/// device's own default.
fn request_buffer_size(
    config: &mut cpal::StreamConfig,
    supported: &SupportedBufferSize,
    frames: u32,
) {
    if let SupportedBufferSize::Range { min, max } = supported {
        config.buffer_size = BufferSize::Fixed(frames.clamp(*min, *max));
    }
}

/// The dual-mono output ring pair shared between the engine tick thread
/// (writer, after mixing) and the cpal output RT callback (reader).
pub struct OutputRings {
    left: SampleRing,
    right: SampleRing,
    /// `SlipAction::DropOne` count — the output ring is backing up (device
    /// draining slower than it's fed, or the input device running fast).
    drops: AtomicU64,
    /// `SlipAction::DuplicateOne` count — the output ring is running dry
    /// (device draining faster, or the input device running slow). Split
    /// from `drops` rather than one combined `slips` counter because the two
    /// point at opposite root causes and a combined total can't distinguish
    /// them: a field run's 14658-slip total over 2 hours read as plausible
    /// ordinary clock drift either way, but only the direction split says
    /// which side of the crystal mismatch it actually is.
    duplicates: AtomicU64,
    underruns: AtomicU64,
}

impl OutputRings {
    pub fn new(capacity: usize) -> Self {
        Self {
            left: SampleRing::new(capacity),
            right: SampleRing::new(capacity),
            drops: AtomicU64::new(0),
            duplicates: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> usize {
        self.left.capacity()
    }

    /// Frames dropped because the ring was backing up (`SlipAction::DropOne`).
    pub fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }

    /// Frames duplicated because the ring was running dry
    /// (`SlipAction::DuplicateOne`).
    pub fn duplicates(&self) -> u64 {
        self.duplicates.load(Ordering::Relaxed)
    }

    /// Combined clock-slip total (drops + duplicates) — kept for callers
    /// that just want "how much slip activity," e.g. the panel's headline
    /// figure; see [`Self::drops`]/[`Self::duplicates`] for the direction
    /// breakdown.
    pub fn slips(&self) -> u64 {
        self.drops().saturating_add(self.duplicates())
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Zeroes all counters (Diagnostics' "Reset stats" button) — see
    /// `SampleRing::reset_overruns`'s doc comment for why `Relaxed` is fine
    /// here despite racing the RT callback/tick thread.
    pub fn reset_counters(&self) {
        self.drops.store(0, Ordering::Relaxed);
        self.duplicates.store(0, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
    }

    /// Called from the engine tick thread after mixing. Applies watermark
    /// clock-slip compensation before writing.
    pub fn push_frame(&self, frame: [f32; 2]) {
        match watermark_action(self.left.len(), self.capacity()) {
            SlipAction::DropOne => {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
            SlipAction::DuplicateOne => {
                self.duplicates.fetch_add(1, Ordering::Relaxed);
                self.left.push(frame[0]);
                self.right.push(frame[1]);
                self.left.push(frame[0]);
                self.right.push(frame[1]);
            }
            SlipAction::None => {
                self.left.push(frame[0]);
                self.right.push(frame[1]);
            }
        }
    }

    /// Called from the cpal output RT callback. Underrun (ring ran dry) emits
    /// silence and counts it rather than blocking.
    pub fn pop_frame(&self) -> [f32; 2] {
        let l = self.left.pop();
        let r = self.right.pop();
        if l.is_none() || r.is_none() {
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        [l.unwrap_or(0.0), r.unwrap_or(0.0)]
    }
}

/// Splits one interleaved RT-callback block into per-channel rings. Extra
/// device channels beyond `rings.len()` are silently ignored.
pub fn deinterleave_into(interleaved: &[f32], channel_count: usize, rings: &[Arc<SampleRing>]) {
    if channel_count == 0 {
        return;
    }
    for (i, &sample) in interleaved.iter().enumerate() {
        let ch = i % channel_count;
        if let Some(ring) = rings.get(ch) {
            ring.push(sample);
        }
    }
}

/// Owns the live input rings (one per device input channel) and the shared
/// output ring pair. Dropping this drops the cpal streams stored in this
/// thread's `OWNED_STREAMS`... actually streams outlive `CaptureHost` in the
/// thread-local, so call [`stop`] explicitly to tear them down.
pub struct CaptureHost {
    input_rings: Vec<Arc<SampleRing>>,
    output: Arc<OutputRings>,
    /// Shared with the live output callback — see [`CaptureHost::routing`].
    routing: Arc<OutputRouting>,
    sample_rate: u32,
    /// The buffer size cpal actually negotiated for each stream, in frames —
    /// `None` when the device didn't report a supported range and
    /// `request_buffer_size` left it at `BufferSize::Default` (spec/05 §5.9's
    /// Settings→Audio "measured" buffer-size readout: what's actually
    /// running, not just what was requested).
    input_buffer_frames: Option<u32>,
    output_buffer_frames: Option<u32>,
}

impl CaptureHost {
    /// The live monitor-output routing. Call
    /// [`OutputRouting::apply`] on it to re-route monitoring while audio is
    /// running — the change is picked up by the next callback block, with no
    /// stream rebuild and no dropout.
    pub fn routing(&self) -> &Arc<OutputRouting> {
        &self.routing
    }

    pub fn input_rings(&self) -> &[Arc<SampleRing>] {
        &self.input_rings
    }

    pub fn output(&self) -> &Arc<OutputRings> {
        &self.output
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn input_buffer_frames(&self) -> Option<u32> {
        self.input_buffer_frames
    }

    pub fn output_buffer_frames(&self) -> Option<u32> {
        self.output_buffer_frames
    }
}

fn negotiated_buffer_frames(config: &cpal::StreamConfig) -> Option<u32> {
    match config.buffer_size {
        BufferSize::Fixed(frames) => Some(frames),
        BufferSize::Default => None,
    }
}

/// Lock-free monitor-output routing, shared with the output callback.
///
/// One `AtomicU8` per physical output: `ROUTE_SILENT` / `ROUTE_LEFT` /
/// `ROUTE_RIGHT`. The audio callback only indexes and `load`s — no
/// allocation, no lock, no syscall (AGENTS.md: "the audio callback is
/// sacred"), so an operator can re-route monitoring live without restarting
/// the stream or glitching audio the way a device change does.
///
/// Sized once at stream-build time from the device's real channel count, so
/// the callback can never be asked to write past the end of its buffer.
pub struct OutputRouting {
    slots: Vec<AtomicU8>,
}

/// This output carries nothing; the callback writes silence.
pub const ROUTE_SILENT: u8 = 0;
/// This output carries the monitor bus's left side.
pub const ROUTE_LEFT: u8 = 1;
/// This output carries the monitor bus's right side.
pub const ROUTE_RIGHT: u8 = 2;

impl OutputRouting {
    /// A routing for `output_count` outputs, all silent until applied to.
    pub fn new(output_count: usize) -> Self {
        Self {
            slots: (0..output_count)
                .map(|_| AtomicU8::new(ROUTE_SILENT))
                .collect(),
        }
    }

    /// Overwrites the whole table from a core `OutputPatch`. Safe to call
    /// from the UI thread while the callback is running: each store is
    /// independent and relaxed, so a caller mid-update can briefly be heard
    /// as a partially-applied routing, never as a torn or out-of-bounds one.
    pub fn apply(&self, patch: &OutputPatch) {
        let table = patch.routing_table(self.slots.len().min(u16::MAX as usize) as u16);
        for (slot, bus) in self.slots.iter().zip(table) {
            let code = match bus {
                None => ROUTE_SILENT,
                Some(MonitorBus::Left) => ROUTE_LEFT,
                Some(MonitorBus::Right) => ROUTE_RIGHT,
            };
            slot.store(code, Ordering::Relaxed);
        }
    }

    /// How many physical outputs this table covers.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[inline]
    fn route(&self, output: usize) -> u8 {
        self.slots
            .get(output)
            .map_or(ROUTE_SILENT, |s| s.load(Ordering::Relaxed))
    }
}

/// Opens independent input and output cpal streams at the input device's
/// nominal sample rate (v1 requires both devices already support the same
/// rate — the UI only offers matching output configs, per
/// spec/05-desktop-ui.md §5.9). Must be called on the thread that will keep
/// `CaptureHost` alive: the underlying `Stream`s are stashed in a thread-local
/// because they're `!Send` on macOS.
///
/// Builds both streams but does **not** play them — call
/// [`play_all_on_this_thread`] once the caller's engine tick thread is
/// spawned and ready to drain `CaptureHost::input_rings()`. Playing here
/// used to race that setup: at 128 channels, the input rings started filling
/// the instant the RT callback went live while the caller was still doing
/// per-channel replay-ring allocation (a multi-million-element allocation
/// each) on its own thread before ever spawning the engine thread, so every
/// input ring (a few hundred ms of headroom) overran continuously for the
/// whole stall before anything existed to drain it.
///
/// `buffer_frames_override` is Settings→Audio's manual buffer-size control
/// (spec/05 §5.9): `None` keeps the existing `target_buffer_frames` heuristic
/// tied to the engine's own tick interval; `Some(frames)` is an explicit
/// operator choice, still clamped to what each device actually supports by
/// `request_buffer_size` below.
pub fn start(
    input_device: &cpal::Device,
    output_device: &cpal::Device,
    output_patch: &OutputPatch,
    buffer_frames_override: Option<u32>,
) -> Result<CaptureHost, CaptureError> {
    let input_config = input_device.default_input_config()?;
    let output_config = output_device.default_output_config()?;

    if input_config.sample_rate() != output_config.sample_rate() {
        return Err(CaptureError::SampleRateMismatch {
            input: input_config.sample_rate(),
            output: output_config.sample_rate(),
        });
    }
    if input_config.sample_format() != cpal::SampleFormat::F32 {
        return Err(CaptureError::UnsupportedSampleFormat(
            input_config.sample_format(),
        ));
    }
    if output_config.sample_format() != cpal::SampleFormat::F32 {
        return Err(CaptureError::UnsupportedSampleFormat(
            output_config.sample_format(),
        ));
    }

    let sample_rate = input_config.sample_rate();
    let input_channels = input_config.channels() as usize;
    let output_channels = output_config.channels() as usize;

    let input_rings: Vec<Arc<SampleRing>> = (0..input_channels)
        .map(|_| Arc::new(SampleRing::new(DEFAULT_CAPACITY_FRAMES)))
        .collect();
    let output = Arc::new(OutputRings::new(DEFAULT_CAPACITY_FRAMES));

    let target_buffer_frames = resolve_buffer_frames(buffer_frames_override, sample_rate);
    let mut input_stream_config = input_config.config();
    request_buffer_size(
        &mut input_stream_config,
        input_config.buffer_size(),
        target_buffer_frames,
    );
    tracing::info!(
        "input stream: requested {target_buffer_frames} frames, device reports supported \
         range {:?}, actually configured {:?}",
        input_config.buffer_size(),
        input_stream_config.buffer_size
    );
    let input_buffer_frames = negotiated_buffer_frames(&input_stream_config);
    let rings_for_callback = input_rings.clone();
    let input_stream = input_device.build_input_stream(
        input_stream_config,
        move |data: &[f32], _: &cpal::InputCallbackInfo| {
            deinterleave_into(data, input_channels, &rings_for_callback);
        },
        |err| tracing::error!("input stream error: {err}"),
        None,
    )?;

    let mut output_stream_config = output_config.config();
    request_buffer_size(
        &mut output_stream_config,
        output_config.buffer_size(),
        target_buffer_frames,
    );
    tracing::info!(
        "output stream: requested {target_buffer_frames} frames, device reports supported \
         range {:?}, actually configured {:?}",
        output_config.buffer_size(),
        output_stream_config.buffer_size
    );
    let output_buffer_frames = negotiated_buffer_frames(&output_stream_config);
    let output_for_callback = output.clone();
    let routing = Arc::new(OutputRouting::new(output_channels));
    routing.apply(output_patch);
    let routing_for_callback = Arc::clone(&routing);
    let output_stream = output_device.build_output_stream(
        output_stream_config,
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            for frame in data.chunks_mut(output_channels.max(1)) {
                let [l, r] = output_for_callback.pop_frame();
                // Every physical output gets whatever the operator routed to
                // it, defaulting to silence — not "L, R, then silence", which
                // pinned monitoring to outputs 1-2 on interfaces (Dante cards,
                // DVS) where that pair is usually already spoken for.
                for (output, sample) in frame.iter_mut().enumerate() {
                    *sample = match routing_for_callback.route(output) {
                        ROUTE_LEFT => l,
                        ROUTE_RIGHT => r,
                        _ => 0.0,
                    };
                }
            }
        },
        |err| tracing::error!("output stream error: {err}"),
        None,
    )?;

    OWNED_STREAMS.with(|streams| {
        let mut streams = streams.borrow_mut();
        streams.push(input_stream);
        streams.push(output_stream);
    });

    Ok(CaptureHost {
        input_rings,
        output,
        routing,
        sample_rate,
        input_buffer_frames,
        output_buffer_frames,
    })
}

/// Starts every stream `start` built on this thread but left unplayed —
/// call once the caller has finished whatever setup (replay rings, the
/// engine tick thread) needs to happen before the RT callbacks start
/// delivering real audio, per `start`'s doc comment.
pub fn play_all_on_this_thread() -> Result<(), CaptureError> {
    OWNED_STREAMS.with(|streams| {
        for stream in streams.borrow().iter() {
            stream.play()?;
        }
        Ok(())
    })
}

/// Drops every stream owned by this thread, stopping capture and playback.
pub fn stop_all_on_this_thread() {
    OWNED_STREAMS.with(|streams| streams.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_defaults_to_silence_so_a_stream_never_starts_loud() {
        let routing = OutputRouting::new(8);
        assert_eq!(routing.len(), 8);
        assert!((0..8).all(|o| routing.route(o) == ROUTE_SILENT));
    }

    #[test]
    fn routing_applies_a_patch_by_output_index() {
        let routing = OutputRouting::new(64);
        let mut patch = OutputPatch::new();
        patch.set(32, MonitorBus::Left);
        patch.set(33, MonitorBus::Right);
        routing.apply(&patch);

        assert_eq!(routing.route(32), ROUTE_LEFT);
        assert_eq!(routing.route(33), ROUTE_RIGHT);
        assert_eq!(
            routing.route(0),
            ROUTE_SILENT,
            "outputs 1-2 no longer assumed"
        );
        assert_eq!(routing.route(63), ROUTE_SILENT);
    }

    #[test]
    fn re_applying_clears_outputs_dropped_from_the_patch() {
        let routing = OutputRouting::new(4);
        routing.apply(&OutputPatch::stereo_front());
        assert_eq!(routing.route(0), ROUTE_LEFT);

        let mut moved = OutputPatch::new();
        moved.set(2, MonitorBus::Left);
        routing.apply(&moved);
        assert_eq!(routing.route(2), ROUTE_LEFT);
        assert_eq!(
            routing.route(0),
            ROUTE_SILENT,
            "a re-route must silence the output it left, not leave it feeding"
        );
    }

    /// The bounds guard: a patch built against a 64-channel Dante card, applied
    /// to a 2-channel device, must not be able to index past the callback's
    /// frame — that would be a write out of bounds in the audio callback.
    #[test]
    fn routing_ignores_outputs_beyond_the_device() {
        let routing = OutputRouting::new(2);
        let mut patch = OutputPatch::new();
        patch.set(0, MonitorBus::Left);
        patch.set(48, MonitorBus::Right);
        routing.apply(&patch);

        assert_eq!(routing.len(), 2);
        assert_eq!(routing.route(0), ROUTE_LEFT);
        assert_eq!(
            routing.route(48),
            ROUTE_SILENT,
            "out of range reads as silent"
        );
    }

    #[test]
    fn an_output_device_reporting_no_channels_is_harmless() {
        let routing = OutputRouting::new(0);
        routing.apply(&OutputPatch::stereo_front());
        assert!(routing.is_empty());
        assert_eq!(routing.route(0), ROUTE_SILENT);
    }

    #[test]
    fn negotiated_buffer_frames_reads_back_a_fixed_size_and_none_for_default() {
        let mut config = cpal::StreamConfig {
            channels: 2,
            sample_rate: 48_000,
            buffer_size: BufferSize::Default,
        };
        assert_eq!(negotiated_buffer_frames(&config), None);
        config.buffer_size = BufferSize::Fixed(256);
        assert_eq!(negotiated_buffer_frames(&config), Some(256));
    }

    #[test]
    fn watermark_action_boundaries() {
        assert_eq!(watermark_action(80, 100), SlipAction::DropOne);
        assert_eq!(watermark_action(10, 100), SlipAction::DuplicateOne);
        assert_eq!(watermark_action(50, 100), SlipAction::None);
        assert_eq!(watermark_action(0, 0), SlipAction::None);
    }

    // Regression coverage for the M1.12 latency investigation: an early
    // version of `capture::start` left buffer size at `BufferSize::Default`,
    // which on real hardware was often 256–512 frames — several ms of added
    // latency on its own, on top of the engine's own tick contribution. The
    // fix was requesting a tick-sized buffer explicitly, clamped to what
    // each device actually supports.
    #[test]
    fn target_buffer_frames_matches_tick_interval() {
        // 5ms at 48kHz.
        assert_eq!(target_buffer_frames(48_000), 240);
        // Must scale with sample rate, not be a fixed frame count regardless
        // of it — half the rate should be roughly half the frames.
        assert_eq!(target_buffer_frames(24_000), 120);
    }

    #[test]
    fn resolve_buffer_frames_prefers_an_explicit_override() {
        assert_eq!(resolve_buffer_frames(Some(512), 48_000), 512);
    }

    #[test]
    fn resolve_buffer_frames_falls_back_to_the_tick_heuristic_when_auto() {
        assert_eq!(
            resolve_buffer_frames(None, 48_000),
            target_buffer_frames(48_000)
        );
    }

    #[test]
    fn request_buffer_size_clamps_to_device_supported_range() {
        let mut config = cpal::StreamConfig {
            channels: 2,
            sample_rate: 48_000,
            buffer_size: BufferSize::Default,
        };
        // Target (240) inside the supported range: used as-is.
        request_buffer_size(
            &mut config,
            &SupportedBufferSize::Range { min: 64, max: 4096 },
            240,
        );
        assert_eq!(config.buffer_size, BufferSize::Fixed(240));

        // Target below the device's minimum: clamped up rather than
        // rejected outright (a too-small request would fail stream
        // creation entirely on a real device).
        config.buffer_size = BufferSize::Default;
        request_buffer_size(
            &mut config,
            &SupportedBufferSize::Range {
                min: 512,
                max: 4096,
            },
            240,
        );
        assert_eq!(config.buffer_size, BufferSize::Fixed(512));

        // Target above the device's maximum: clamped down.
        config.buffer_size = BufferSize::Default;
        request_buffer_size(
            &mut config,
            &SupportedBufferSize::Range { min: 16, max: 128 },
            240,
        );
        assert_eq!(config.buffer_size, BufferSize::Fixed(128));
    }

    #[test]
    fn request_buffer_size_leaves_default_when_device_range_unknown() {
        // A device that can't report a supported range at all: leave
        // `BufferSize::Default` untouched rather than guess a value that
        // might not be supported and fail stream creation.
        let mut config = cpal::StreamConfig {
            channels: 2,
            sample_rate: 48_000,
            buffer_size: BufferSize::Default,
        };
        request_buffer_size(&mut config, &SupportedBufferSize::Unknown, 240);
        assert_eq!(config.buffer_size, BufferSize::Default);
    }

    #[test]
    fn push_frame_duplicates_at_low_watermark_and_counts_slip() {
        let out = OutputRings::new(8);
        out.push_frame([0.3, 0.3]); // occupancy starts at 0 <= low -> duplicate
        assert_eq!(out.duplicates(), 1, "must count as a duplicate, not a drop");
        assert_eq!(out.drops(), 0);
        assert_eq!(out.slips(), 1, "combined total still reflects it");
        assert_eq!(out.left.len(), 2);
        assert_eq!(out.right.len(), 2);
    }

    #[test]
    fn push_frame_drops_at_high_watermark_and_counts_slip() {
        let out = OutputRings::new(8);
        let capacity = out.capacity();
        let high = (capacity as f32 * HIGH_WATERMARK_PCT) as usize;
        for _ in 0..high {
            out.left.push(0.0);
            out.right.push(0.0);
        }
        out.push_frame([0.5, 0.5]);
        assert_eq!(out.drops(), 1, "must count as a drop, not a duplicate");
        assert_eq!(out.duplicates(), 0);
        assert_eq!(out.slips(), 1, "combined total still reflects it");
        assert_eq!(out.left.len(), high, "dropped frame must not grow the ring");
    }

    #[test]
    fn pop_frame_emits_silence_and_counts_underrun_when_empty() {
        let out = OutputRings::new(8);
        assert_eq!(out.pop_frame(), [0.0, 0.0]);
        assert_eq!(out.underruns(), 1);
    }

    #[test]
    fn reset_counters_zeroes_both_slips_and_underruns() {
        let out = OutputRings::new(8);
        out.push_frame([0.3, 0.3]); // low-watermark duplicate: counts a slip, pushes 2 frames
        assert_eq!(out.duplicates(), 1);
        out.pop_frame(); // one of the two duplicated frames
        out.pop_frame(); // the other
        out.pop_frame(); // ring now empty: counts an underrun
        assert_eq!(out.underruns(), 1);

        // Also exercise the drop side so reset is proven to zero both
        // directions, not just whichever one happened to fire above.
        let capacity = out.capacity();
        let high = (capacity as f32 * HIGH_WATERMARK_PCT) as usize;
        for _ in 0..high {
            out.left.push(0.0);
            out.right.push(0.0);
        }
        out.push_frame([0.5, 0.5]);
        assert_eq!(out.drops(), 1);

        out.reset_counters();
        assert_eq!(out.drops(), 0);
        assert_eq!(out.duplicates(), 0);
        assert_eq!(out.slips(), 0);
        assert_eq!(out.underruns(), 0);
    }

    #[test]
    fn deinterleave_splits_channels_in_order() {
        let rings: Vec<Arc<SampleRing>> = (0..2).map(|_| Arc::new(SampleRing::new(16))).collect();
        let interleaved = [1.0, 10.0, 2.0, 20.0, 3.0, 30.0];
        deinterleave_into(&interleaved, 2, &rings);
        assert_eq!(rings[0].pop(), Some(1.0));
        assert_eq!(rings[0].pop(), Some(2.0));
        assert_eq!(rings[0].pop(), Some(3.0));
        assert_eq!(rings[1].pop(), Some(10.0));
        assert_eq!(rings[1].pop(), Some(20.0));
        assert_eq!(rings[1].pop(), Some(30.0));
    }

    #[test]
    fn deinterleave_with_zero_channels_does_not_panic() {
        let rings: Vec<Arc<SampleRing>> = Vec::new();
        deinterleave_into(&[1.0, 2.0, 3.0], 0, &rings);
    }
}

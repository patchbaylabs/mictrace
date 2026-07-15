//! Engine tick thread — T1 (spec/01-architecture.md §threads): a plain OS
//! thread (not async), woken every ~5 ms with elevated priority. Each wake:
//! drains input rings through `EngineTick` (meters + mix), writes the mixed
//! block to the output ring (clock-slip compensation happens inside
//! `OutputRings::push_frame`), and republishes `MeterFrame`s to a
//! latest-wins slot at 30 Hz — decoupled from the tick rate so a busy UI
//! drops frames instead of lagging (spec/05-desktop-ui.md §5.10).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mictrace_core::patch::Patch;
use mictrace_engine::meters::MeterFrame;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::EngineTick;

use crate::capture::OutputRings;

/// Live-editable patch, shared between whatever UI thread owns the patch
/// editor and this tick thread. The lock is only ever held for the O(channel
/// count) lookup that builds this tick's channel->ring mapping — never across
/// `EngineTick::run` — so an in-progress UI edit can't stall the RT thread.
pub type SharedPatch = Arc<Mutex<Patch>>;

pub const TICK_INTERVAL: Duration = Duration::from_millis(5);
pub const METER_EMIT_INTERVAL: Duration = Duration::from_millis(1000 / 30);

/// Latest-wins snapshot of the most recent per-channel meter frames
/// (05 §5.10: frame channels are latest-wins, never an unboundedly queued
/// backlog). Cheap to clone; every clone shares the same underlying slot.
#[derive(Clone, Default)]
pub struct LatestMeters(Arc<Mutex<Vec<MeterFrame>>>);

impl LatestMeters {
    fn publish(&self, frames: &[MeterFrame]) {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        slot.clear();
        slot.extend_from_slice(frames);
    }

    /// Snapshot for the UI's `ViewModel` layer: never blocks on core locks
    /// held across painting.
    pub fn snapshot(&self) -> Vec<MeterFrame> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The local operator's live listen selection. The UI's `UiCommand` path
/// writes here; the tick thread reads it once per tick. A `Multi` selection's
/// `HashMap` is cloned on that read — a handful of entries at 200 Hz is not a
/// real cost, so this stays a plain `Mutex` rather than a lock-free
/// triple-buffer (unlike the per-channel DSP path, this isn't the thing
/// M1.11's bench gates).
#[derive(Clone, Default)]
pub struct SharedSelection(Arc<Mutex<ListenSelection>>);

impl SharedSelection {
    pub fn set(&self, selection: ListenSelection) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = selection;
    }

    fn get(&self) -> ListenSelection {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

pub struct EngineThreadHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl EngineThreadHandle {
    /// Signals the thread to stop after its current tick and joins it.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Spawns T1. `device_rings[i]` is the ring for physical device input `i`;
/// each tick, the patch is consulted to fan those out into `channel_count`
/// logical channels for `EngineTick` (spec/04-data-model.md §Patch: "editing
/// the patch is safe live... applied at the engine-tick fan-out"). An
/// unpatched channel reads a permanently-empty ring, which `EngineTick`
/// already treats as silence. The mixed output goes to `output.push_frame`
/// each tick.
pub fn spawn(
    device_rings: Vec<Arc<SampleRing>>,
    patch: SharedPatch,
    channel_count: usize,
    output: Arc<OutputRings>,
    sample_rate: u32,
    block_len: usize,
    selection: SharedSelection,
) -> (EngineThreadHandle, LatestMeters) {
    let meters = LatestMeters::default();
    let meters_for_thread = meters.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = stop.clone();

    let join = std::thread::Builder::new()
        .name("mictrace-engine-tick".into())
        .spawn(move || {
            if let Err(err) =
                thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Max)
            {
                tracing::warn!("could not elevate engine tick thread priority: {err:?}");
            }

            let mut tick = EngineTick::new(channel_count, block_len, sample_rate);
            // Never pushed to; pop() always returns None, i.e. silence — the
            // stand-in ring for any channel with no current patch entry.
            let silent_ring = SampleRing::new(2);
            let mut refs: Vec<&SampleRing> = Vec::with_capacity(channel_count);

            let mut next_tick = Instant::now();
            let mut next_meter_emit = Instant::now();

            while !stop_for_thread.load(Ordering::Relaxed) {
                {
                    let patch_guard = patch.lock().unwrap_or_else(|p| p.into_inner());
                    refs.clear();
                    for ch in 0..channel_count {
                        let ring = patch_guard
                            .input_for_channel(ch as u16)
                            .and_then(|input| device_rings.get(input as usize))
                            .map_or(&silent_ring, |r| r.as_ref());
                        refs.push(ring);
                    }
                }

                let current_selection = selection.get();
                let (frames, mix) = tick.run(&refs, &current_selection);

                for &frame in mix {
                    output.push_frame(frame);
                }

                let now = Instant::now();
                if now >= next_meter_emit {
                    meters_for_thread.publish(frames);
                    next_meter_emit = now + METER_EMIT_INTERVAL;
                }

                next_tick += TICK_INTERVAL;
                let now = Instant::now();
                if next_tick > now {
                    std::thread::sleep(next_tick - now);
                } else {
                    // Fell behind (e.g. a scheduler hiccup); resync instead
                    // of spinning to catch up all at once.
                    next_tick = now;
                }
            }
        })
        .expect("failed to spawn engine tick thread");

    (
        EngineThreadHandle {
            stop,
            join: Some(join),
        },
        meters,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_engine::ring::SampleRing;

    #[test]
    fn latest_meters_publishes_and_snapshots() {
        let meters = LatestMeters::default();
        assert!(meters.snapshot().is_empty());
        let frames = vec![MeterFrame {
            channel: 0,
            rms_db: -20.0,
            peak_db: -10.0,
            clip: false,
        }];
        meters.publish(&frames);
        assert_eq!(meters.snapshot(), frames);
    }

    #[test]
    fn shared_selection_round_trips() {
        let selection = SharedSelection::default();
        assert_eq!(selection.get(), ListenSelection::None);
        selection.set(ListenSelection::solo(5));
        assert_eq!(selection.get(), ListenSelection::Solo(5));
    }

    #[test]
    fn spawn_runs_ticks_and_stops_cleanly() {
        let device_rings: Vec<Arc<SampleRing>> =
            (0..2).map(|_| Arc::new(SampleRing::new(1024))).collect();
        for ring in &device_rings {
            for i in 0..480 {
                ring.push((i as f32 * 0.01).sin() * 0.2);
            }
        }
        let mut patch = Patch::new();
        patch.map_one_to_one(2);
        let patch = Arc::new(Mutex::new(patch));

        let output = Arc::new(OutputRings::new(1024));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));

        let (handle, meters) = spawn(
            device_rings,
            patch,
            2,
            output.clone(),
            48_000,
            240,
            selection,
        );

        // Give it a few tick intervals to actually run.
        std::thread::sleep(TICK_INTERVAL * 10);
        handle.stop();

        // Something must have made it to the output ring and/or the meters.
        assert!(output.pop_frame() != [0.0, 0.0] || !meters.snapshot().is_empty());
    }

    #[test]
    fn unpatched_channel_reads_silence_not_the_wrong_device_input() {
        let device_rings: Vec<Arc<SampleRing>> =
            (0..1).map(|_| Arc::new(SampleRing::new(1024))).collect();
        for _ in 0..480 {
            device_rings[0].push(1.0); // loud, to make cross-talk obvious if it leaked
        }
        // Channel 0 is unpatched (no device input maps to it); channel 1
        // isn't referenced by the patch either. channel_count = 2 but the
        // patch is empty.
        let patch = Arc::new(Mutex::new(Patch::new()));

        let output = Arc::new(OutputRings::new(1024));
        let selection = SharedSelection::default();
        selection.set(ListenSelection::solo(0));

        let (handle, meters) = spawn(
            device_rings,
            patch,
            2,
            output.clone(),
            48_000,
            240,
            selection,
        );
        std::thread::sleep(TICK_INTERVAL * 10);
        handle.stop();

        let snapshot = meters.snapshot();
        if let Some(frame) = snapshot.iter().find(|f| f.channel == 0) {
            assert!(
                frame.rms_db <= -100.0,
                "unpatched channel should read silence, got rms_db={}",
                frame.rms_db
            );
        }
    }
}

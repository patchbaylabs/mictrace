//! Engine tick thread — T1 (spec/01-architecture.md §threads): a plain OS
//! thread (not async), woken every ~5 ms with elevated priority. Each wake:
//! drains input rings through `EngineTick` (meters + mix), writes the mixed
//! block to the output ring (clock-slip compensation happens inside
//! `OutputRings::push_frame`), and republishes `MeterFrame`s to a
//! latest-wins slot at 30 Hz — decoupled from the tick rate so a busy UI
//! drops frames instead of lagging (spec/05-desktop-ui.md §5.10).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Live tick-timing stat for the Diagnostics window (X.4: "xruns, tick load,
/// client list, log ring"). Stores the last tick's wall-clock processing time
/// (ring drain + `EngineTick::run` + output push, *not* including the
/// end-of-tick sleep) as nanoseconds in a single `AtomicU64` — one writer (the
/// tick thread), any number of readers, no lock.
#[derive(Clone, Default)]
pub struct TickLoad(Arc<AtomicU64>);

impl TickLoad {
    fn record(&self, elapsed: Duration) {
        self.0.store(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }

    pub fn last_duration(&self) -> Duration {
        Duration::from_nanos(self.0.load(Ordering::Relaxed))
    }

    /// Fraction of the ~5 ms tick budget the last tick actually used
    /// (spec/01-architecture.md §CPU budget). >1.0 means the thread is
    /// falling behind and resyncing rather than sleeping at all.
    pub fn load_fraction(&self) -> f32 {
        self.last_duration().as_secs_f32() / TICK_INTERVAL.as_secs_f32()
    }
}

/// A latency-test impulse waiting to be written to the output ring by the
/// tick thread itself, rather than by whatever thread ran the test. The tick
/// thread is `OutputRings`' one and only producer, every tick — a second
/// thread calling `output.push_frame` directly (the loopback test's original
/// design) raced it: two producers pushing into the same ring at once, which
/// showed up as a burst of watermark-triggered slips clustered around every
/// test run (the burst overshoots the high watermark almost immediately) and
/// briefly disturbed whatever was actually being monitored live. Queuing the
/// impulse here and having the tick loop drain it into its own existing
/// `output.push_frame` calls (see `spawn`) keeps the single-producer
/// invariant intact and — as a side effect — naturally paces the impulse
/// across ticks instead of dumping it all at once.
#[derive(Clone, Default)]
pub struct PendingImpulse(Arc<Mutex<VecDeque<f32>>>);

impl PendingImpulse {
    /// Queues `samples` for the tick thread to write out, replacing any
    /// impulse still in flight (a fresh test supersedes a stale one).
    pub fn queue(&self, samples: &[f32]) {
        let mut buf = self.0.lock().unwrap_or_else(|p| p.into_inner());
        buf.clear();
        buf.extend(samples.iter().copied());
    }

    fn take_next(&self) -> Option<f32> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).pop_front()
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

/// Requests real-time POSIX scheduling (`SCHED_FIFO`, not just top priority
/// within the default timeshare class) for the calling thread. Plain
/// `ThreadPriority::Max` alone stays in whatever scheduling policy the
/// thread already has — a freshly spawned thread defaults to the same
/// normal/timeshare class as everything else, UI rendering included — so
/// under real CPU pressure (e.g. the window-server work during a live
/// window drag) the OS can still starve it for a stretch. `cpal`'s own
/// audio callback runs on a genuinely real-time OS thread and keeps
/// producing/consuming at the hardware rate regardless, so a starved tick
/// thread shows up as input ring overruns (no cushion on that side) while
/// `OutputRings`' watermark compensator quietly masks the same stall as
/// slips instead of audible underruns — i.e. exactly a stall like this is
/// what silently blows through the M1.12 "zero xruns" bar without ever
/// being audible. Falls back to `ThreadPriority::Max` in the default policy
/// if `SCHED_FIFO` can't be obtained (e.g. sandboxed/restricted builds),
/// logging either way rather than failing spawn.
fn elevate_to_realtime() {
    // SCHED_FIFO is a POSIX scheduling policy; thread-priority only exposes
    // `ThreadSchedulePolicy`/`set_thread_priority_and_policy` on cfg(unix)
    // builds. Windows has no equivalent concept, so it goes straight to the
    // same max-priority-in-default-policy fallback used here when SCHED_FIFO
    // can't be obtained.
    #[cfg(unix)]
    {
        use thread_priority::{RealtimeThreadSchedulePolicy, ThreadPriority, ThreadSchedulePolicy};

        let result = thread_priority::set_thread_priority_and_policy(
            thread_priority::thread_native_id(),
            ThreadPriority::Max,
            ThreadSchedulePolicy::Realtime(RealtimeThreadSchedulePolicy::Fifo),
        );
        if let Err(err) = result {
            tracing::warn!(
                "could not get real-time (SCHED_FIFO) scheduling for engine tick thread, falling \
                 back to max priority in the default policy — expect input xruns under CPU \
                 pressure (e.g. window dragging) since this thread can now be starved: {err:?}"
            );
            if let Err(err) = thread_priority::set_current_thread_priority(ThreadPriority::Max) {
                tracing::warn!("could not elevate engine tick thread priority at all: {err:?}");
            }
        }
    }

    #[cfg(not(unix))]
    {
        if let Err(err) =
            thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Max)
        {
            tracing::warn!(
                "could not elevate engine tick thread priority — expect input xruns under CPU \
                 pressure (e.g. window dragging) since this thread can now be starved: {err:?}"
            );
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
) -> (EngineThreadHandle, LatestMeters, TickLoad, PendingImpulse) {
    let meters = LatestMeters::default();
    let meters_for_thread = meters.clone();
    let tick_load = TickLoad::default();
    let tick_load_for_thread = tick_load.clone();
    let pending_impulse = PendingImpulse::default();
    let pending_impulse_for_thread = pending_impulse.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = stop.clone();

    let join = std::thread::Builder::new()
        .name("mictrace-engine-tick".into())
        .spawn(move || {
            elevate_to_realtime();

            let mut tick = EngineTick::new(channel_count, block_len, sample_rate);
            // Never pushed to; pop() always returns None, i.e. silence — the
            // stand-in ring for any channel with no current patch entry.
            let silent_ring = SampleRing::new(2);
            let mut refs: Vec<&SampleRing> = Vec::with_capacity(channel_count);

            let mut next_tick = Instant::now();
            let mut next_meter_emit = Instant::now();

            while !stop_for_thread.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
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

                // A queued latency-test impulse takes priority over the real
                // mix, sample-for-sample, until it's drained — see
                // `PendingImpulse`'s doc comment for why this is the tick
                // thread's job rather than a second thread writing directly.
                for &frame in mix {
                    match pending_impulse_for_thread.take_next() {
                        Some(sample) => output.push_frame([sample, sample]),
                        None => output.push_frame(frame),
                    }
                }

                let now = Instant::now();
                if now >= next_meter_emit {
                    meters_for_thread.publish(frames);
                    next_meter_emit = now + METER_EMIT_INTERVAL;
                }
                tick_load_for_thread.record(tick_start.elapsed());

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
        tick_load,
        pending_impulse,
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
    fn tick_load_records_and_reports_fraction() {
        let load = TickLoad::default();
        assert_eq!(load.last_duration(), Duration::ZERO);
        load.record(TICK_INTERVAL / 2);
        assert!((load.load_fraction() - 0.5).abs() < 1e-6);
    }

    // Regression coverage for the output-ring producer race fix: the
    // latency test used to write its impulse directly to `OutputRings` from
    // its own thread, racing the tick thread's real-time writes there every
    // tick. `PendingImpulse` exists so the tick thread stays the sole
    // producer — these tests lock in its queue/drain contract, which
    // `spawn`'s tick loop (see `take_next` in the loop body) depends on.
    #[test]
    fn pending_impulse_drains_in_order() {
        let pending = PendingImpulse::default();
        pending.queue(&[1.0, 2.0, 3.0]);
        assert_eq!(pending.take_next(), Some(1.0));
        assert_eq!(pending.take_next(), Some(2.0));
        assert_eq!(pending.take_next(), Some(3.0));
        assert_eq!(pending.take_next(), None);
    }

    #[test]
    fn pending_impulse_queue_replaces_whatever_was_still_in_flight() {
        let pending = PendingImpulse::default();
        pending.queue(&[1.0, 2.0, 3.0]);
        pending.take_next(); // partially drain, as the tick loop would mid-test
        pending.queue(&[9.0, 9.0]); // a fresh test run supersedes the stale one
        assert_eq!(pending.take_next(), Some(9.0));
        assert_eq!(pending.take_next(), Some(9.0));
        assert_eq!(pending.take_next(), None);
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

        let (handle, meters, _tick_load, _pending_impulse) = spawn(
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

        let (handle, meters, _tick_load, _pending_impulse) = spawn(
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

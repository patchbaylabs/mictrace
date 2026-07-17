//! Replay flusher thread — T2 (spec/01-architecture.md §threads: "[T2]
//! replay flusher: mmap ring writes → msync (lazy)"). A plain OS thread at
//! *low* priority — the mirror image of T1's elevation — that wakes every
//! `FLUSH_INTERVAL` and `msync`s each registered channel's replay ring
//! (spec/02-audio-engine.md §2.3: "a low-priority flusher thread `msync`s
//! lazily"). msync never happens on the tick thread: T1 only dirties mapped
//! pages via `ReplayWriter::append`, and this thread pushes them to disk,
//! bounding how much replay a *power failure* can lose (a mere crash loses
//! nothing — the OS still owns the dirty pages; see
//! `mictrace_engine::replay`).
//!
//! Channels come and go with device/patch changes, so the target set is
//! shared and editable while the thread runs ([`FlushTargets`]). The lock is
//! held only long enough to snapshot the set (Arc clones) — never across an
//! actual msync — so registration can't stall behind a slow disk, and a
//! channel removed mid-pass just finishes its in-flight flush on the last
//! Arc before the mapping drops.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use mictrace_engine::replay::ReplayFlusher;

/// How often T2 wakes to msync — the "lazy" in spec/01 §threads. Also the
/// upper bound on replay lost to a power failure; there is no benefit to
/// aggressiveness here, sequential writeback keeps SSD wear boring either
/// way (spec/01 §memory budget: "OS page cache does the work").
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// The editable set of rings T2 flushes, keyed by channel number. Cheap to
/// clone; every clone shares the same underlying set (same pattern as
/// `engine_thread::LatestMeters`). Whoever creates a channel's
/// `ReplayWriter` registers a [`ReplayFlusher`] here; whoever tears the
/// channel down removes it.
#[derive(Clone, Default)]
pub struct FlushTargets(Arc<Mutex<HashMap<u32, Arc<ReplayFlusher>>>>);

impl FlushTargets {
    /// Registers (or replaces) the flusher for `channel`. Takes effect on
    /// T2's next pass; no wakeup is sent, laziness is the point.
    ///
    /// Replacement is bookkeeping only — it does *not* license re-creating
    /// the ring file at the same path mid-session. `ReplayWriter::create*`
    /// truncates, and truncating while any mapping of the old file is alive
    /// (the still-registered flusher, an in-flight pass's Arc clone, a
    /// `ReplayReader`) violates `mictrace_engine::replay`'s mmap safety
    /// contract ("never truncated while a session runs"). To re-create a
    /// channel's ring, first [`remove`](Self::remove) it, drop the writer
    /// and every reader, and wait out any in-flight pass (or stop T2) so
    /// all mappings have closed before calling `create*` again.
    pub fn insert(&self, channel: u32, flusher: ReplayFlusher) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(channel, Arc::new(flusher));
    }

    /// Drops `channel` from the set (no-op if absent). If a pass is flushing
    /// it right now, that flush completes on the pass's own Arc clone and
    /// the mapping closes afterwards — removal never blocks on msync.
    pub fn remove(&self, channel: u32) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&channel);
    }

    fn snapshot(&self) -> Vec<(u32, Arc<ReplayFlusher>)> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(&channel, flusher)| (channel, flusher.clone()))
            .collect()
    }
}

/// Counters for the Diagnostics window (X.4) and tests: completed flush
/// passes and failed msyncs. One writer (T2), any number of readers, no
/// locks — same shape as `engine_thread::TickLoad`.
#[derive(Clone, Default)]
pub struct FlushStats {
    passes: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

impl FlushStats {
    /// Completed flush passes over the whole target set (an empty set still
    /// counts — the pass ran, there was nothing to sync).
    pub fn passes(&self) -> u64 {
        self.passes.load(Ordering::Relaxed)
    }

    /// Individual `msync` calls that returned an error (also logged via
    /// `tracing`). A failing disk shows up here long before anyone scrubs.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

/// Shutdown signal: a `Condvar` rather than the tick thread's polled
/// `AtomicBool` because T2 sleeps whole seconds at a time — `stop()` must
/// interrupt the wait, not queue behind it.
#[derive(Default)]
struct StopSignal {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl StopSignal {
    /// Blocks until [`signal`](Self::signal) is called or `interval`
    /// elapses; returns whether stop was requested.
    fn wait(&self, interval: Duration) -> bool {
        let guard = self.stopped.lock().unwrap_or_else(|p| p.into_inner());
        let (guard, _timed_out) = self
            .wake
            .wait_timeout_while(guard, interval, |stopped| !*stopped)
            .unwrap_or_else(|p| p.into_inner());
        *guard
    }

    fn signal(&self) {
        *self.stopped.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.wake.notify_all();
    }
}

pub struct ReplayFlusherHandle {
    stop: Arc<StopSignal>,
    join: Option<JoinHandle<()>>,
}

impl ReplayFlusherHandle {
    /// Interrupts the current wait, lets the thread run one final flush pass
    /// (a clean exit leaves every registered ring synced — M2.8's clean-exit
    /// deletion wants nothing left dirty either way), and joins it.
    pub fn stop(mut self) {
        self.stop.signal();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// The inverse of `engine_thread`'s `elevate_to_realtime`: T2 should lose
/// the CPU to literally everything else. msync latency is irrelevant, and
/// the one thing that must never happen is the flusher competing with T1 or
/// the cpal callbacks for a core while it grinds through 128 rings. Min
/// priority within the default timeshare policy is exactly that; failure to
/// set it is log-and-continue — flushing at normal priority is still
/// correct, just ruder.
fn lower_priority() {
    if let Err(err) =
        thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Min)
    {
        tracing::warn!("could not lower replay flusher thread priority: {err:?}");
    }
}

/// One pass over the current target set. Errors are counted and logged, not
/// fatal: one channel's bad msync (e.g. its file's volume vanished) must not
/// stop the remaining rings from flushing, this tick or ever.
fn flush_pass(targets: &FlushTargets, stats: &FlushStats) {
    for (channel, flusher) in targets.snapshot() {
        if let Err(err) = flusher.flush() {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("replay flusher: msync failed for channel {channel}: {err}");
        }
    }
    stats.passes.fetch_add(1, Ordering::Relaxed);
}

/// Spawns T2. `interval` is [`FLUSH_INTERVAL`] in production; tests pass
/// something short. The loop waits first and flushes second, so `stop()`
/// always gets a final pass over whatever is registered at that moment —
/// including channels added after the last periodic pass.
pub fn spawn(targets: FlushTargets, interval: Duration) -> (ReplayFlusherHandle, FlushStats) {
    let stats = FlushStats::default();
    let stats_for_thread = stats.clone();
    let stop = Arc::new(StopSignal::default());
    let stop_for_thread = stop.clone();

    let join = std::thread::Builder::new()
        .name("mictrace-replay-flush".into())
        .spawn(move || {
            lower_priority();
            loop {
                let stopping = stop_for_thread.wait(interval);
                flush_pass(&targets, &stats_for_thread);
                if stopping {
                    break;
                }
            }
        })
        .expect("failed to spawn replay flusher thread");

    (
        ReplayFlusherHandle {
            stop,
            join: Some(join),
        },
        stats,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    use mictrace_engine::replay::{channel_ring_path, ReplayReader, ReplayWriter};

    /// Self-cleaning replay directory, unique per test so `cargo test`'s
    /// parallel runners never collide.
    struct TempReplayDir(PathBuf);

    impl TempReplayDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("mictrace-flusher-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempReplayDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Creates a ring file for `channel` under `dir` and returns a flusher
    /// over it (the writer is dropped; these tests don't need it live).
    fn ring_with_flusher(dir: &Path, channel: u32) -> ReplayFlusher {
        let path = channel_ring_path(dir, channel);
        drop(ReplayWriter::create_with_capacity(&path, 48_000, 64).unwrap());
        ReplayFlusher::open(&path).unwrap()
    }

    #[test]
    fn targets_insert_replace_and_remove() {
        let dir = TempReplayDir::new("targets");
        let targets = FlushTargets::default();
        assert!(targets.snapshot().is_empty());

        targets.insert(0, ring_with_flusher(dir.path(), 0));
        targets.insert(1, ring_with_flusher(dir.path(), 1));
        assert_eq!(targets.snapshot().len(), 2);

        // Re-registering a channel replaces its flusher rather than piling
        // up a second entry. Opened over the *existing* file — re-creating
        // it would truncate under the registered flusher's live mapping,
        // which `insert`'s docs forbid.
        targets.insert(
            1,
            ReplayFlusher::open(&channel_ring_path(dir.path(), 1)).unwrap(),
        );
        assert_eq!(targets.snapshot().len(), 2);

        targets.remove(0);
        let snapshot = targets.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].0, 1);
        targets.remove(0); // absent: a no-op, not a panic
        assert_eq!(targets.snapshot().len(), 1);
    }

    #[test]
    fn flushes_periodically_and_tolerates_channel_churn() {
        let dir = TempReplayDir::new("churn");
        let path0 = channel_ring_path(dir.path(), 0);
        let mut writer = ReplayWriter::create_with_capacity(&path0, 48_000, 4096).unwrap();

        let targets = FlushTargets::default();
        targets.insert(0, ReplayFlusher::open(&path0).unwrap());
        let (handle, stats) = spawn(targets.clone(), Duration::from_millis(5));

        // Keep appending while the flusher runs — exactly the live-session
        // overlap: T1 dirtying pages, T2 msyncing them.
        let block: Vec<f32> = (0..240).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        for _ in 0..10 {
            writer.append(&block);
            std::thread::sleep(Duration::from_millis(2));
        }

        // Churn the set mid-run: a channel appears, another goes away.
        targets.insert(1, ring_with_flusher(dir.path(), 1));
        targets.remove(0);
        std::thread::sleep(Duration::from_millis(25));

        handle.stop();
        assert!(
            stats.passes() >= 2,
            "expected several passes, got {}",
            stats.passes()
        );
        assert_eq!(stats.errors(), 0);

        // msync never disturbed what the writer wrote.
        let reader = ReplayReader::open(&path0).unwrap();
        assert_eq!(reader.write_cursor(), writer.write_cursor());
    }

    #[test]
    fn stop_interrupts_a_long_wait_and_runs_a_final_pass() {
        let dir = TempReplayDir::new("final-pass");
        let targets = FlushTargets::default();
        targets.insert(0, ring_with_flusher(dir.path(), 0));

        let start = std::time::Instant::now();
        let (handle, stats) = spawn(targets, Duration::from_secs(3600));
        handle.stop();

        // stop() must interrupt the Condvar wait, not sit out the hour...
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "stop() should return promptly, took {:?}",
            start.elapsed()
        );
        // ...and the shutdown path owes exactly one final flush pass (the
        // interval is far too long for a periodic pass to have happened).
        assert_eq!(stats.passes(), 1);
        assert_eq!(stats.errors(), 0);
    }
}

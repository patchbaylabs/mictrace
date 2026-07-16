//! Allocation-counting harness for M1.4's "no allocation after init" claim
//! (spec/01-architecture.md §threads, TODO M1.4). Lives as an integration test
//! (its own compilation unit) rather than inside `src/`, because installing a
//! counting `#[global_allocator]` requires `unsafe impl GlobalAlloc`, and
//! `mictrace-engine`'s lib crate forbids unsafe code outright.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

struct CountingAllocator;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

/// `ALLOC_COUNT` is process-global, so two tests measuring before/after
/// windows concurrently would see each other's init-phase allocations and
/// fail spuriously. Every test in this binary takes this lock around its
/// whole body.
static SERIAL: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::ReplayWriter;
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::EngineTick;

#[test]
fn engine_tick_run_allocates_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let channel_count = 8;
    let block_len = 240;
    let sample_rate = 48_000;

    let rings: Vec<SampleRing> = (0..channel_count).map(|_| SampleRing::new(1024)).collect();
    let refill = |rings: &[SampleRing]| {
        for ring in rings {
            for i in 0..block_len {
                ring.push((i as f32 * 0.001).sin());
            }
        }
    };
    let refs: Vec<&SampleRing> = rings.iter().collect();

    let mut tick = EngineTick::new(channel_count, block_len, sample_rate);
    let selection = ListenSelection::multi((0..channel_count as u32).map(|c| (c, 0.5)));

    // Warm-up tick: touches every code path once so any one-time lazy
    // allocation (e.g. a HashMap's first insert bucket) doesn't get counted
    // against the steady-state assertion below.
    refill(&rings);
    let _ = tick.run(&refs, &selection);

    refill(&rings);
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let _ = tick.run(&refs, &selection);
    let after = ALLOC_COUNT.load(Ordering::SeqCst);

    assert_eq!(
        before, after,
        "EngineTick::run must not allocate once warmed up"
    );
}

/// M2.1's RT contract: the replay append path runs inside the engine tick, so
/// it must be pure stores into the pre-sized mapping — no allocation, ever,
/// including across the wraparound (which is just index arithmetic, not a
/// buffer move).
#[test]
fn replay_append_allocates_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let path = std::env::temp_dir().join(format!(
        "mictrace-noalloc-replay-{}.ring",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    // Capacity chosen so the appends below wrap several times.
    let mut writer = match ReplayWriter::create_with_capacity(&path, 48_000, 1024) {
        Ok(w) => w,
        Err(e) => panic!("could not create replay ring for no-alloc test: {e}"),
    };
    let block: Vec<f32> = (0..240).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();

    // Warm-up append, mirroring the tick harness above.
    writer.append(&block);

    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    for _ in 0..8 {
        writer.append(&block);
    }
    let after = ALLOC_COUNT.load(Ordering::SeqCst);

    assert_eq!(
        before, after,
        "ReplayWriter::append must not allocate once the ring exists"
    );

    drop(writer);
    let _ = std::fs::remove_file(&path);
}

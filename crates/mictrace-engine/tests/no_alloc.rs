//! Allocation-counting harness for M1.4's "no allocation after init" claim
//! (spec/01-architecture.md §threads, TODO M1.4). Lives as an integration test
//! (its own compilation unit) rather than inside `src/`, because installing a
//! counting `#[global_allocator]` requires `unsafe impl GlobalAlloc`, and
//! `mictrace-engine`'s lib crate forbids unsafe code outright.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAllocator;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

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
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::EngineTick;

#[test]
fn engine_tick_run_allocates_nothing_after_init() {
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

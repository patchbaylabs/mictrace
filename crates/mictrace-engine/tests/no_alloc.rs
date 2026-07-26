//! Allocation-counting harness for M1.4's "no allocation after init" claim
//! (spec/01-architecture.md §threads, TODO M1.4). Lives as an integration test
//! (its own compilation unit) rather than inside `src/`, because installing a
//! counting `#[global_allocator]` requires `unsafe impl GlobalAlloc`, and
//! `mictrace-engine`'s lib crate forbids unsafe code outright.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

struct CountingAllocator;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Only allocations made *by the measuring thread* count. The RT claim
    /// under test is about the tick thread's own behavior, and every
    /// measured code path here runs on the test's thread — but the libtest
    /// harness concurrently spawns worker threads (and allocates for its
    /// bookkeeping) on *other* threads even while `SERIAL` is held, which
    /// used to fail a measured window spuriously under `--workspace` load.
    /// `const`-initialized so reading it inside `alloc` can never itself
    /// allocate.
    static TRACK: Cell<bool> = const { Cell::new(false) };
}

/// Brackets a measured window: counts only this thread's allocations while
/// `f` runs and returns how many there were.
fn allocations_during<R>(f: impl FnOnce() -> R) -> (usize, R) {
    TRACK.with(|t| t.set(true));
    let before = ALLOC_COUNT.load(Ordering::SeqCst);
    let result = f();
    let after = ALLOC_COUNT.load(Ordering::SeqCst);
    TRACK.with(|t| t.set(false));
    (after - before, result)
}

/// Two tests measuring windows concurrently would still interleave their
/// increments into the shared `ALLOC_COUNT`, so every test in this binary
/// takes this lock around its whole body.
static SERIAL: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // `try_with`: allocation during TLS teardown must not panic.
        if TRACK.try_with(Cell::get).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

use mictrace_engine::decimate::{ChannelDecimator, WAVEFORM_WINDOW_SECS};
use mictrace_engine::ltc::{encode_frames, Fps, LtcDecoder, LtcTimecode};
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::{i16_to_f32, ReplayWriter};
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::{EngineTick, MixTap};
use mictrace_engine::transport::{TapSource, Transport, TransportCommand};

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
    let (allocs, _) = allocations_during(|| tick.run(&refs, &selection));

    assert_eq!(
        allocs, 0,
        "EngineTick::run must not allocate once warmed up"
    );
}

/// TODO X.27's RT contract: the input-drift-correction resample path
/// (`run_with`'s `extra_lead` argument, driving `block_len + 1`-in/
/// `block_len`-out Catmull-Rom resampling on a correcting tick) must be as
/// allocation-free as the plain drain path above — `raw_drain_scratch` is
/// sized once in `EngineTick::new`, so a correcting tick must not touch the
/// allocator either.
#[test]
fn engine_tick_run_with_extra_lead_allocates_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let channel_count = 8;
    let block_len = 240;
    let sample_rate = 48_000;

    let rings: Vec<SampleRing> = (0..channel_count).map(|_| SampleRing::new(1024)).collect();
    // `block_len` fresh samples per channel per tick: `run_with` drains
    // exactly that many more when a lead sample is supplied (see this
    // module's doc comment on the correcting path).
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
    let extra_lead: Vec<Option<f32>> = (0..channel_count).map(|_| Some(0.5f32)).collect();

    // Warm-up tick on the correcting path, same reasoning as the plain-path
    // test above.
    refill(&rings);
    let _ = tick.run_with(&refs, &selection, MixTap::Live, (1.0, 1.0), &extra_lead);

    refill(&rings);
    let (allocs, _) = allocations_during(|| {
        tick.run_with(&refs, &selection, MixTap::Live, (1.0, 1.0), &extra_lead)
    });

    assert_eq!(
        allocs, 0,
        "EngineTick::run_with's correcting/resample path must not allocate once warmed up"
    );
}

/// M2.5's RT contract: the decimator runs on the tick path per spec/02 §2.1,
/// so `process_block` must be pure compares/stores into the buffers sized in
/// `new` — including on ticks that complete and emit columns and timeline
/// points (every buffer is pre-sized, so not even the first emission
/// allocates; no warm-up tick is needed).
#[test]
fn decimator_process_block_allocates_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let block_len = 240;
    let mut dec = ChannelDecimator::new(0, 48_000, block_len, WAVEFORM_WINDOW_SECS);
    let block: Vec<f32> = (0..block_len)
        .map(|i| (i as f32 * 0.01).sin() * 0.5)
        .collect();

    // A full second of ticks: 60 column emissions and one timeline point.
    let (allocs, (emitted_columns, emitted_points)) = allocations_during(|| {
        let mut emitted_columns = 0usize;
        let mut emitted_points = 0usize;
        for _ in 0..(48_000 / block_len) {
            let out = dec.process_block(&block, 0.0);
            emitted_columns += out.columns.len();
            emitted_points += out.points.len();
        }
        (emitted_columns, emitted_points)
    });

    assert_eq!(emitted_columns, 60);
    assert_eq!(emitted_points, 1);
    assert_eq!(
        allocs, 0,
        "ChannelDecimator::process_block must never allocate after new"
    );
}

/// M2.1's RT contract: the replay append path runs inside the engine tick, so
/// it must be pure atomic stores into the ring sized once at construction —
/// no allocation, ever, including across the wraparound (which is just index
/// arithmetic, not a buffer move) — and the same for the M2.3 playback reads
/// through the writer.
#[test]
fn replay_append_and_read_allocate_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());

    // Capacity chosen so the appends below wrap several times.
    let (mut writer, _handle) = match ReplayWriter::create_with_capacity(48_000, 1024) {
        Ok(pair) => pair,
        Err(e) => panic!("could not create replay ring for no-alloc test: {e}"),
    };
    let block: Vec<f32> = (0..240).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
    let mut out = [0i16; 240];

    // Warm-up append, mirroring the tick harness above.
    writer.append(&block);
    let _ = writer.read_at(writer.write_cursor() - 240, &mut out);

    let (allocs, _) = allocations_during(|| {
        for _ in 0..8 {
            writer.append(&block);
            let _ = writer.read_at(writer.write_cursor() - 240, &mut out);
        }
    });

    assert_eq!(
        allocs, 0,
        "ReplayWriter::append/read_at must not allocate once the ring exists"
    );
}

/// M3.8's RT contract: LTC decode runs on the tick path per spec/02 §2.1
/// ("LTC decode (only on the designated LTC channel)"), so `process_block`
/// must be pure edge-timing arithmetic into the decoder's own scalar state
/// -- unlike `ChannelMeter`'s sliding-window `VecDeque` above, there is no
/// heap-backed state at all here, so (as with `ChannelDecimator`) there's no
/// warm-up phase to skip.
#[test]
fn ltc_decoder_process_block_allocates_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let sample_rate = 48_000;
    let block_len = 240;
    let fps = Fps::Fps30;
    let mut tc = LtcTimecode {
        hours: 0,
        minutes: 0,
        seconds: 0,
        frames: 0,
    };
    let mut frames = Vec::new();
    for _ in 0..20 {
        frames.push((tc, 0u32));
        tc = tc.increment(fps, false);
    }
    let samples_per_bit = sample_rate as f32 / (fps.nominal() * 80.0);
    let signal = encode_frames(&frames, false, samples_per_bit, 1.0, false);

    let mut decoder = LtcDecoder::new(sample_rate);
    let (allocs, decoded_any) = allocations_during(|| {
        let mut decoded_any = false;
        for chunk in signal.chunks(block_len) {
            if decoder.process_block(chunk).is_some() {
                decoded_any = true;
            }
        }
        decoded_any
    });

    assert!(decoded_any, "expected at least one decoded LTC frame");
    assert_eq!(allocs, 0, "LtcDecoder::process_block must never allocate");
}

/// M2.3's RT contract: the whole replay *read* path — transport plan, ring
/// read through the writer, i16→f32 fill of the replay scratch, and the
/// faded replay-tap mix — runs on the tick thread every tick while
/// scrubbing, so none of it may allocate once warmed up.
#[test]
fn replay_playback_tick_allocates_nothing_after_init() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let channel_count = 4;
    let block_len = 240;

    let (mut writer, _handle) = match ReplayWriter::create_with_capacity(48_000, 4096) {
        Ok(pair) => pair,
        Err(e) => panic!("could not create replay ring for no-alloc test: {e}"),
    };

    let rings: Vec<SampleRing> = (0..channel_count).map(|_| SampleRing::new(1024)).collect();
    let refs: Vec<&SampleRing> = rings.iter().collect();
    let mut tick = EngineTick::new(channel_count, block_len, 48_000);
    let selection = ListenSelection::solo(0);
    let mut transport = Transport::new();
    let mut i16_scratch = [0i16; 240];
    let mut live_edge = 0u64;

    let run_one = |tick: &mut EngineTick,
                   transport: &mut Transport,
                   writer: &mut ReplayWriter,
                   live_edge: &mut u64,
                   i16_scratch: &mut [i16]| {
        for ring in &rings {
            for i in 0..block_len {
                ring.push((i as f32 * 0.001).sin());
            }
        }
        let plan = transport.tick(block_len as u64, *live_edge);
        let tap = match plan.source {
            TapSource::Live => MixTap::Live,
            TapSource::Silence => MixTap::Silence,
            TapSource::Replay { start } => {
                let n = writer.read_at(start, i16_scratch);
                if let Some(block) = tick.replay_block_mut(0) {
                    for (slot, &s) in block.iter_mut().zip(i16_scratch[..n].iter()) {
                        *slot = i16_to_f32(s);
                    }
                    for slot in block[n..].iter_mut() {
                        *slot = 0.0;
                    }
                }
                MixTap::Replay
            }
        };
        let _ = tick.run_with(&refs, &selection, tap, plan.fade, &[]);
        writer.append(tick.channel_block(0));
        *live_edge += block_len as u64;
    };

    // Build up history live, then scrub back so the measured ticks exercise
    // the replay tap. The live warm-up runs well past the meters' 300 ms RMS
    // window (60 blocks at 240 samples/48 kHz): each `ChannelMeter`'s
    // sliding-window deque grows (reallocating) until the window first
    // fills, and only then reaches its steady no-alloc state — the same
    // init-phase, sized-once pattern as every other buffer here, but one
    // that takes 60 ticks rather than one to warm up. The replay-side
    // warm-up after the seek covers the two fade ticks and one steady one.
    for _ in 0..70 {
        run_one(
            &mut tick,
            &mut transport,
            &mut writer,
            &mut live_edge,
            &mut i16_scratch,
        );
    }
    transport.command(TransportCommand::Seek(0), live_edge);
    for _ in 0..3 {
        run_one(
            &mut tick,
            &mut transport,
            &mut writer,
            &mut live_edge,
            &mut i16_scratch,
        );
    }

    let (allocs, _) = allocations_during(|| {
        for _ in 0..8 {
            run_one(
                &mut tick,
                &mut transport,
                &mut writer,
                &mut live_edge,
                &mut i16_scratch,
            );
        }
    });

    assert_eq!(
        allocs, 0,
        "the replay playback tick path must not allocate once warmed up"
    );
}

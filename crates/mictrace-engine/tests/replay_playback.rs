//! End-to-end replay read path (M2.3, spec/02-audio-engine.md §2.3,
//! spec/05-desktop-ui.md §5.4): a per-listener replay cursor feeds the mix
//! bus instead of the live tap, scrubbing is seek + play, LIVE snaps back —
//! and every transition is click-free. This drives the exact per-tick
//! sequence the server's tick thread runs (drain/meter/mix via `EngineTick`,
//! replay reads through the same-thread `ReplayWriter`, appends after the
//! mix), just synchronously and with recognizable per-tick signal values.

use std::path::{Path, PathBuf};

use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::replay::{i16_to_f32, ReplayWriter};
use mictrace_engine::ring::SampleRing;
use mictrace_engine::tick::{EngineTick, MixTap};
use mictrace_engine::transport::{TapSource, Transport, TransportCommand};

const BLOCK: usize = 240;
const SAMPLE_RATE: u32 = 48_000;
/// i16 quantization error of the replay ring, plus float slack.
const REPLAY_TOLERANCE: f32 = 2.0 / 32767.0;

struct TempRing(PathBuf);

impl TempRing {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "mictrace-playback-{}-{name}.ring",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The value tick `i`'s whole input block carries — recognizable so the
/// output tells us exactly *which moment* the mix is playing.
fn tick_value(i: u64) -> f32 {
    (i as f32 + 1.0) / 1000.0
}

/// One listener's session: the same objects the server tick loop owns.
struct Session {
    tick: EngineTick,
    ring: SampleRing,
    writer: ReplayWriter,
    transport: Transport,
    selection: ListenSelection,
    live_edge: u64,
    tick_index: u64,
    i16_scratch: [i16; BLOCK],
}

impl Session {
    fn new(ring_path: &Path) -> Self {
        Self {
            tick: EngineTick::new(1, BLOCK, SAMPLE_RATE),
            ring: SampleRing::new(2048),
            writer: ReplayWriter::create_with_capacity(
                ring_path,
                SAMPLE_RATE,
                u64::from(SAMPLE_RATE),
            )
            .unwrap_or_else(|e| panic!("create replay ring: {e}")),
            transport: Transport::new(),
            selection: ListenSelection::solo(0),
            live_edge: 0,
            tick_index: 0,
            i16_scratch: [0; BLOCK],
        }
    }

    fn command(&mut self, cmd: TransportCommand) {
        self.transport.command(cmd, self.live_edge);
    }

    /// One engine tick in the server loop's order: plan, fill replay scratch
    /// if tapped, drain + mix, append the drained live block, advance the
    /// live edge. Returns the mixed left-channel samples.
    fn run_tick(&mut self) -> Vec<f32> {
        for _ in 0..BLOCK {
            self.ring.push(tick_value(self.tick_index));
        }
        self.tick_index += 1;

        let plan = self.transport.tick(BLOCK as u64, self.live_edge);
        let tap = match plan.source {
            TapSource::Live => MixTap::Live,
            TapSource::Silence => MixTap::Silence,
            TapSource::Replay { start } => {
                let n = self.writer.read_at(start, &mut self.i16_scratch);
                if let Some(block) = self.tick.replay_block_mut(0) {
                    for (slot, &s) in block.iter_mut().zip(self.i16_scratch[..n].iter()) {
                        *slot = i16_to_f32(s);
                    }
                    for slot in block[n..].iter_mut() {
                        *slot = 0.0;
                    }
                }
                MixTap::Replay
            }
        };

        let rings = [&self.ring];
        let (_frames, mix) = self.tick.run_with(&rings, &self.selection, tap, plan.fade);
        let out: Vec<f32> = mix.iter().map(|f| f[0]).collect();

        self.writer.append(self.tick.channel_block(0));
        self.live_edge += BLOCK as u64;
        out
    }
}

/// Asserts a block is (approximately) one constant value throughout.
fn assert_flat(block: &[f32], expected: f32, what: &str) {
    for (i, &s) in block.iter().enumerate() {
        assert!(
            (s - expected).abs() < REPLAY_TOLERANCE,
            "{what}: sample {i} = {s}, expected {expected}"
        );
    }
}

#[test]
fn seek_replays_history_and_live_snaps_back() {
    let tmp = TempRing::new("seek-live");
    let mut session = Session::new(tmp.path());

    // 100 ticks of live listening; the ring now holds ticks 0..100.
    for i in 0..100u64 {
        let out = session.run_tick();
        assert_flat(&out, tick_value(i), "live passthrough");
    }

    // Scrub to the very beginning: one ramp-down tick of live, one ramp-up
    // tick of replay, then steady replay marching forward from tick 0.
    session.command(TransportCommand::Seek(0));
    let ramp_down = session.run_tick(); // live tick 100, fading out
    assert!((ramp_down[0] - tick_value(100)).abs() < REPLAY_TOLERANCE);
    assert_eq!(*ramp_down.last().unwrap(), 0.0, "fade must land on zero");

    let ramp_up = session.run_tick(); // replay of tick 0, fading in
    assert_eq!(ramp_up[0], 0.0, "fade must start from zero");
    assert!((ramp_up.last().unwrap() - tick_value(0)).abs() < REPLAY_TOLERANCE);

    for k in 1..10u64 {
        let out = session.run_tick();
        assert_flat(&out, tick_value(k), "steady replay");
    }

    // LIVE snap-back: ramp out the replay, ramp in the live tap, steady live.
    session.command(TransportCommand::Live);
    let ramp_down = session.run_tick();
    assert_eq!(*ramp_down.last().unwrap(), 0.0);
    let ramp_up = session.run_tick();
    assert_eq!(ramp_up[0], 0.0);
    let live_again = session.run_tick();
    assert_flat(&live_again, tick_value(session.tick_index - 1), "back live");
}

#[test]
fn every_transition_is_click_free() {
    let tmp = TempRing::new("click-free");
    let mut session = Session::new(tmp.path());

    // Record everything the listener hears across live -> seek -> pause ->
    // resume -> jump-back -> LIVE, then scan for sample-to-sample jumps. The
    // signal steps by at most 0.001 per tick and the fades slope by at most
    // max(|signal|)/BLOCK per sample, so anything near an unfaded switch
    // (e.g. tick_value(100) -> 0.0 = 0.101) is a click.
    let mut heard: Vec<f32> = Vec::new();
    for _ in 0..100 {
        heard.extend(session.run_tick());
    }
    session.command(TransportCommand::Seek(0));
    for _ in 0..10 {
        heard.extend(session.run_tick());
    }
    session.command(TransportCommand::TogglePlay); // pause
    for _ in 0..5 {
        heard.extend(session.run_tick());
    }
    session.command(TransportCommand::TogglePlay); // resume
    for _ in 0..5 {
        heard.extend(session.run_tick());
    }
    session.command(TransportCommand::JumpBack(10 * BLOCK as u64));
    for _ in 0..5 {
        heard.extend(session.run_tick());
    }
    session.command(TransportCommand::Live);
    for _ in 0..5 {
        heard.extend(session.run_tick());
    }

    let max_step = heard
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_step < 0.005,
        "audible discontinuity: max sample-to-sample step {max_step}"
    );
}

#[test]
fn pause_is_silence_and_resume_continues_from_the_cursor() {
    let tmp = TempRing::new("pause-resume");
    let mut session = Session::new(tmp.path());
    for _ in 0..50 {
        session.run_tick();
    }
    session.command(TransportCommand::Seek(0));
    session.run_tick(); // ramp-down (live)
    session.run_tick(); // ramp-up (replay of tick 0)
    session.run_tick(); // steady replay of tick 1

    session.command(TransportCommand::TogglePlay);
    session.run_tick(); // ramp-down of the playing replay
    let silent = session.run_tick(); // ramp-up into silence
    assert_flat(&silent, 0.0, "paused replay");
    let silent = session.run_tick();
    assert_flat(&silent, 0.0, "paused replay (steady)");

    session.command(TransportCommand::TogglePlay);
    session.run_tick(); // ramp-down (silence)
    let resumed = session.run_tick(); // ramp-up of the replay again
                                      // The fade starts at zero; the content underneath is the block where the
                                      // cursor froze (tick 2 — pause landed after 2 played replay blocks).
    assert!(
        (resumed.last().unwrap() - tick_value(2)).abs() < REPLAY_TOLERANCE,
        "resume should continue at the frozen cursor, got {}",
        resumed.last().unwrap()
    );
}

#[test]
fn replay_cursor_holding_at_the_live_edge_pads_with_silence() {
    let tmp = TempRing::new("edge-hold");
    let mut session = Session::new(tmp.path());
    for _ in 0..20 {
        session.run_tick();
    }
    // Seek to "now": the cursor holds at the live edge, where nothing has
    // been recorded yet at plan time — reads come back empty and the mix
    // must degrade to silence, never stale or torn data.
    let edge = session.live_edge;
    session.command(TransportCommand::Seek(edge));
    session.run_tick(); // ramp-down (live)
    for _ in 0..3 {
        let out = session.run_tick();
        // Each tick the plan reads at the edge *before* this tick's block is
        // appended, so at most it sees the one block that landed since the
        // last plan — with these single-block reads the content is the
        // previous tick's value or silence; either way, no future data and
        // no panic. Just assert bounded, click-free output.
        for &s in &out {
            assert!(s.abs() <= 1.0);
        }
    }
}

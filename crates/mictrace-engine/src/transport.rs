//! Replay transport — the per-listener replay cursor (spec/02-audio-engine.md
//! §2.3: "a replay cursor per listener feeds the monitor mix *instead of* the
//! live tap"; spec/05-desktop-ui.md §5.4). One [`Transport`] exists per
//! listener; v1 has the local operator, and each future network client (M4)
//! gets its own instance, so scrubbing never affects anyone else.
//!
//! Per spec/05 §5.4 the transport is orthogonal to *which* channels are being
//! heard: "Replay applies to the current listen selection". So this module
//! carries no channel set — `ListenSelection` keeps choosing the channels and
//! trims, and the transport only decides whether those channels' blocks come
//! from the live tap or from their replay rings at the cursor (spec/02 §2.8's
//! "replay (channel + cursor)" mode is exactly a selection plus this cursor).
//! Speed is 1.0 only in v1; scrubbing = seek + play.
//!
//! ## Click-free switching
//!
//! Every transport change (seek, pause/resume, LIVE snap-back) is a waveform
//! discontinuity, which played raw is an audible click. [`Transport::tick`]
//! therefore never switches sources inside a block. A requested change is
//! staged and applied across two ticks: the current source plays one final
//! block under a linear gain ramp 1 → 0 (ending at exactly zero), then the new
//! source starts under a ramp 0 → 1. At ~5 ms per block the whole transition
//! is ~10 ms — inaudible as a fade, impossible as a click. A command landing
//! mid-fade simply replaces the staged target; the fade machinery re-runs.
//!
//! RT contract: `Transport` is a plain-`Copy`-state machine — `command` and
//! `tick` never allocate, never block, and are called only from the engine
//! tick thread (the UI hands commands over via a queue owned by the host,
//! see `mictrace-server`).

/// What a listener asks the transport to do (spec/05 §5.4's strip:
/// `[LIVE] [<<10 s] [play/pause] [scrub bar]`). All positions are absolute
/// sample times on the engine-start clock shared with meters/timeline/alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportCommand {
    /// Snap back to the live tap.
    Live,
    /// Jump to an absolute sample time (scrub = seek). Clamped to the live
    /// edge; times that have already aged out of the 300 s ring simply play
    /// silence until the cursor reaches surviving audio. Entering replay
    /// from live starts playing, same as a fresh scrub always has; but a
    /// seek while already in replay preserves the current play/pause state
    /// rather than forcing playback, so repositioning the cursor after an
    /// explicit pause (`TogglePlay`) doesn't quietly resume it — only
    /// `TogglePlay` (the `>` button) does that.
    Seek(u64),
    /// Step the cursor back `n` samples — from the current replay cursor, or
    /// from the live edge when listening live (the `<<10 s` button). Enters
    /// replay playing when live; preserves the play/pause state otherwise.
    JumpBack(u64),
    /// Step the cursor forward `n` samples (the `>>10 s` button), clamped to
    /// the live edge. A no-op while already live — there's nothing ahead of
    /// "now" to jump to.
    JumpForward(u64),
    /// Toggle play/pause. When live, this enters replay *paused* at the live
    /// edge ("freeze now"); LIVE or a seek resumes motion.
    TogglePlay,
}

/// The listener-visible transport state, published to the UI each tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportState {
    #[default]
    Live,
    Replay {
        /// Absolute sample time of the next sample to play.
        cursor: u64,
        playing: bool,
    },
}

/// Where this tick's monitor-mix blocks come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapSource {
    /// The blocks just drained from the input rings.
    Live,
    /// Each selected channel's replay ring at absolute time `start` (one
    /// block's worth).
    Replay { start: u64 },
    /// Zeros — replay is paused. Modeled as a source (rather than a gain)
    /// so pause/resume go through the same click-free fade path as every
    /// other source change.
    Silence,
}

/// One tick's mixing instructions: the source to tap and a linear gain ramp
/// `(start, end)` to apply across the block (post-soft-clip). `(1.0, 1.0)`
/// in steady state; `(1.0, 0.0)` / `(0.0, 1.0)` bracket a source change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickPlan {
    pub source: TapSource,
    pub fade: (f32, f32),
}

/// Where the fade state machine is between source changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Steady,
    /// This tick played the old source ramped 1 → 0; the staged change is
    /// applied on the next tick.
    RampDown,
    /// This tick played the new source ramped 0 → 1.
    RampUp,
}

/// Per-listener transport state machine. See the module docs for the fade
/// protocol; hosts call [`command`](Self::command) for each queued UI command
/// and then exactly one [`tick`](Self::tick) per engine tick.
#[derive(Debug)]
pub struct Transport {
    active: TransportState,
    /// A requested state change waiting for the ramp-down tick to finish.
    pending: Option<TransportState>,
    phase: Phase,
}

impl Default for Transport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport {
    pub fn new() -> Self {
        Self {
            active: TransportState::Live,
            pending: None,
            phase: Phase::Steady,
        }
    }

    /// The state most recently requested — what commands compose against
    /// (two quick presses mid-fade must chain, not race the fade).
    fn target(&self) -> TransportState {
        self.pending.unwrap_or(self.active)
    }

    /// The state currently feeding the mix (the staged target, if any, takes
    /// over within two ticks). For UI display.
    pub fn state(&self) -> TransportState {
        self.active
    }

    /// Applies one UI command. `live_edge` is the absolute sample time of the
    /// live "now" (the replay rings' shared write cursor); seeks clamp to it.
    /// Redundant commands (e.g. LIVE while already live) are no-ops so they
    /// never trigger a pointless fade.
    pub fn command(&mut self, cmd: TransportCommand, live_edge: u64) {
        let desired = match cmd {
            TransportCommand::Live => TransportState::Live,
            TransportCommand::Seek(t) => TransportState::Replay {
                cursor: t.min(live_edge),
                playing: match self.target() {
                    TransportState::Live => true,
                    TransportState::Replay { playing, .. } => playing,
                },
            },
            TransportCommand::JumpBack(n) => match self.target() {
                TransportState::Live => TransportState::Replay {
                    cursor: live_edge.saturating_sub(n),
                    playing: true,
                },
                TransportState::Replay { cursor, playing } => TransportState::Replay {
                    cursor: cursor.saturating_sub(n),
                    playing,
                },
            },
            TransportCommand::JumpForward(n) => match self.target() {
                TransportState::Live => TransportState::Live,
                TransportState::Replay { cursor, playing } => TransportState::Replay {
                    cursor: cursor.saturating_add(n).min(live_edge),
                    playing,
                },
            },
            TransportCommand::TogglePlay => match self.target() {
                TransportState::Live => TransportState::Replay {
                    cursor: live_edge,
                    playing: false,
                },
                TransportState::Replay { cursor, playing } => TransportState::Replay {
                    cursor,
                    playing: !playing,
                },
            },
        };
        if desired == self.target() {
            return;
        }
        self.pending = Some(desired);
    }

    /// Plans one tick of `block_len` samples and advances the cursor (while
    /// playing). Must be called exactly once per engine tick, before mixing.
    /// The cursor never runs past `live_edge`: playback that catches up to
    /// "now" holds at the edge, reading whatever has landed (short reads pad
    /// with silence), rather than snapping to live on its own — only the
    /// listener's LIVE command does that (spec/05 §5.4).
    pub fn tick(&mut self, block_len: u64, live_edge: u64) -> TickPlan {
        let fade = match self.phase {
            Phase::Steady | Phase::RampUp => {
                if self.pending.is_some() {
                    self.phase = Phase::RampDown;
                    (1.0, 0.0)
                } else {
                    self.phase = Phase::Steady;
                    (1.0, 1.0)
                }
            }
            Phase::RampDown => {
                if let Some(next) = self.pending.take() {
                    self.active = next;
                }
                self.phase = Phase::RampUp;
                (0.0, 1.0)
            }
        };

        let source = match &mut self.active {
            TransportState::Live => TapSource::Live,
            TransportState::Replay { cursor, playing } => {
                *cursor = (*cursor).min(live_edge);
                if *playing {
                    let start = *cursor;
                    *cursor = (*cursor + block_len).min(live_edge);
                    TapSource::Replay { start }
                } else {
                    TapSource::Silence
                }
            }
        };
        TickPlan { source, fade }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = 240;

    fn steady(plan: &TickPlan) -> bool {
        plan.fade == (1.0, 1.0)
    }

    #[test]
    fn live_by_default_with_no_fades() {
        let mut t = Transport::new();
        for _ in 0..3 {
            let plan = t.tick(BLOCK, 10_000);
            assert_eq!(plan.source, TapSource::Live);
            assert!(steady(&plan));
        }
        assert_eq!(t.state(), TransportState::Live);
    }

    #[test]
    fn redundant_live_command_never_triggers_a_fade() {
        let mut t = Transport::new();
        t.command(TransportCommand::Live, 10_000);
        let plan = t.tick(BLOCK, 10_000);
        assert_eq!(plan.source, TapSource::Live);
        assert!(steady(&plan), "LIVE while live must not ramp");
    }

    #[test]
    fn seek_enters_replay_through_a_two_tick_fade() {
        let mut t = Transport::new();
        t.command(TransportCommand::Seek(1_000), 48_000);

        // Tick 1: still the live tap, ramped down to exactly zero.
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(plan.source, TapSource::Live);
        assert_eq!(plan.fade, (1.0, 0.0));

        // Tick 2: the replay tap at the seek point, ramped up from zero.
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(plan.source, TapSource::Replay { start: 1_000 });
        assert_eq!(plan.fade, (0.0, 1.0));

        // Tick 3+: steady replay, cursor advancing one block per tick.
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(
            plan.source,
            TapSource::Replay {
                start: 1_000 + BLOCK
            }
        );
        assert!(steady(&plan));
        assert_eq!(
            t.state(),
            TransportState::Replay {
                cursor: 1_000 + 2 * BLOCK,
                playing: true
            }
        );
    }

    #[test]
    fn seek_clamps_to_the_live_edge_and_holds_there() {
        let mut t = Transport::new();
        t.command(TransportCommand::Seek(999_999), 5_000);
        t.tick(BLOCK, 5_000); // ramp-down
        let plan = t.tick(BLOCK, 5_000);
        assert_eq!(plan.source, TapSource::Replay { start: 5_000 });
        // Holds at the edge (reads there come back short → silence padding);
        // as the edge advances, playback tracks it rather than snapping live.
        let plan = t.tick(BLOCK, 5_000);
        assert_eq!(plan.source, TapSource::Replay { start: 5_000 });
        let plan = t.tick(BLOCK, 5_000 + BLOCK);
        assert_eq!(plan.source, TapSource::Replay { start: 5_000 });
        assert_eq!(
            t.state(),
            TransportState::Replay {
                cursor: 5_000 + BLOCK,
                playing: true
            }
        );
    }

    #[test]
    fn toggle_play_pauses_to_silence_and_resumes_at_the_same_cursor() {
        let mut t = Transport::new();
        t.command(TransportCommand::Seek(1_000), 48_000);
        t.tick(BLOCK, 48_000); // ramp-down (live)
        t.tick(BLOCK, 48_000); // ramp-up   (replay @1000, cursor -> 1240)
        t.tick(BLOCK, 48_000); // steady    (replay @1240, cursor -> 1480)

        t.command(TransportCommand::TogglePlay, 48_000);
        let paused_at = match t.target() {
            TransportState::Replay { cursor, playing } => {
                assert!(!playing);
                cursor
            }
            other => panic!("expected paused replay, got {other:?}"),
        };
        let plan = t.tick(BLOCK, 48_000); // ramp-down (still the playing tap)
        assert_eq!(plan.fade, (1.0, 0.0));
        assert!(matches!(plan.source, TapSource::Replay { .. }));

        let plan = t.tick(BLOCK, 48_000); // ramp-up into silence
        assert_eq!(plan.source, TapSource::Silence);
        assert_eq!(plan.fade, (0.0, 1.0));
        let plan = t.tick(BLOCK, 48_000); // steady silence, cursor frozen
        assert_eq!(plan.source, TapSource::Silence);
        assert!(steady(&plan));

        t.command(TransportCommand::TogglePlay, 48_000);
        t.tick(BLOCK, 48_000); // ramp-down (silence)
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(
            plan.source,
            TapSource::Replay { start: paused_at },
            "resume must pick up exactly where pause froze the cursor"
        );
    }

    /// A scrub click while explicitly paused (e.g. a waveform window's
    /// scrub area, clicked after `||`) must reposition the cursor without
    /// resuming playback — only an explicit `TogglePlay` (`>`) should make
    /// sound again. A seek that instead *enters* replay from live still
    /// starts playing immediately, same as ever.
    #[test]
    fn seek_while_paused_repositions_without_resuming_playback() {
        let mut t = Transport::new();
        t.command(TransportCommand::Seek(1_000), 48_000);
        t.tick(BLOCK, 48_000); // ramp-down (live)
        t.tick(BLOCK, 48_000); // ramp-up   (replay @1000)

        t.command(TransportCommand::TogglePlay, 48_000); // explicit pause
        assert!(matches!(
            t.target(),
            TransportState::Replay { playing: false, .. }
        ));
        t.tick(BLOCK, 48_000); // ramp-down (still playing tap)
        t.tick(BLOCK, 48_000); // ramp-up into silence

        // Scrub to a new position while paused: cursor moves, stays paused.
        t.command(TransportCommand::Seek(5_000), 48_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: 5_000,
                playing: false
            },
            "seeking while paused must not silently resume playback"
        );
        t.tick(BLOCK, 48_000); // ramp-down (silence)
        let plan = t.tick(BLOCK, 48_000); // ramp-up — still silence, not the new cursor
        assert_eq!(plan.source, TapSource::Silence);

        // Only an explicit TogglePlay resumes, from the repositioned cursor.
        t.command(TransportCommand::TogglePlay, 48_000);
        t.tick(BLOCK, 48_000); // ramp-down (silence)
        let plan = t.tick(BLOCK, 48_000); // ramp-up into replay
        assert_eq!(plan.source, TapSource::Replay { start: 5_000 });
    }

    #[test]
    fn toggle_play_while_live_freezes_at_the_live_edge() {
        let mut t = Transport::new();
        t.command(TransportCommand::TogglePlay, 7_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: 7_000,
                playing: false
            }
        );
        t.tick(BLOCK, 7_000);
        let plan = t.tick(BLOCK, 7_000 + BLOCK);
        assert_eq!(plan.source, TapSource::Silence);
    }

    #[test]
    fn live_snaps_back_through_the_same_fade() {
        let mut t = Transport::new();
        t.command(TransportCommand::Seek(0), 48_000);
        for _ in 0..4 {
            t.tick(BLOCK, 48_000);
        }
        t.command(TransportCommand::Live, 48_000);
        let plan = t.tick(BLOCK, 48_000);
        assert!(matches!(plan.source, TapSource::Replay { .. }));
        assert_eq!(plan.fade, (1.0, 0.0));
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(plan.source, TapSource::Live);
        assert_eq!(plan.fade, (0.0, 1.0));
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(plan.source, TapSource::Live);
        assert!(steady(&plan));
        assert_eq!(t.state(), TransportState::Live);
    }

    #[test]
    fn jump_back_from_live_and_from_replay() {
        let mut t = Transport::new();
        // From live: 10 s back from the live edge, playing.
        t.command(TransportCommand::JumpBack(480_000), 1_000_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: 520_000,
                playing: true
            }
        );
        t.tick(BLOCK, 1_000_000);
        t.tick(BLOCK, 1_000_000);
        // From replay: relative to the (advanced) replay cursor.
        let TransportState::Replay { cursor, .. } = t.target() else {
            panic!("expected replay");
        };
        t.command(TransportCommand::JumpBack(1_000), 1_000_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: cursor - 1_000,
                playing: true
            }
        );
        // Saturates at the start of time rather than wrapping.
        t.command(TransportCommand::JumpBack(u64::MAX), 1_000_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: 0,
                playing: true
            }
        );
    }

    #[test]
    fn jump_forward_from_replay_clamps_to_the_live_edge_and_no_ops_while_live() {
        let mut t = Transport::new();
        // While live, forward has nothing ahead of "now" to reach.
        t.command(TransportCommand::JumpForward(480_000), 1_000_000);
        assert_eq!(t.target(), TransportState::Live);

        // From replay: steps forward, preserving play state.
        t.command(TransportCommand::Seek(100_000), 1_000_000);
        t.tick(BLOCK, 1_000_000);
        t.tick(BLOCK, 1_000_000);
        let TransportState::Replay { cursor, .. } = t.target() else {
            panic!("expected replay");
        };
        t.command(TransportCommand::JumpForward(1_000), 1_000_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: cursor + 1_000,
                playing: true
            }
        );

        // Clamps at the live edge rather than overshooting into the future.
        t.command(TransportCommand::JumpForward(u64::MAX), 1_000_000);
        assert_eq!(
            t.target(),
            TransportState::Replay {
                cursor: 1_000_000,
                playing: true
            }
        );
    }

    #[test]
    fn command_landing_mid_fade_settles_on_the_latest_request() {
        let mut t = Transport::new();
        t.command(TransportCommand::Seek(1_000), 48_000);
        let plan = t.tick(BLOCK, 48_000); // ramp-down toward the seek...
        assert_eq!(plan.fade, (1.0, 0.0));
        t.command(TransportCommand::Live, 48_000); // ...but the user bailed
        let plan = t.tick(BLOCK, 48_000);
        assert_eq!(plan.source, TapSource::Live, "latest command wins");
        assert_eq!(plan.fade, (0.0, 1.0));
        assert_eq!(t.state(), TransportState::Live);
    }
}

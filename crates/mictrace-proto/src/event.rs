//! `Event`: server → client messages (spec/03-network-protocol.md §3.3).

use serde::{Deserialize, Serialize};

use crate::delta::StateDelta;
use crate::error::ProtoError;
use crate::types::{
    AlertEvent, DeniedPermission, LtcFrame, MeterBatch, StateSnapshot, TelemetryUpdate,
    TimelineBatch, WaveformBatch,
};

/// Server → client (spec/03 §3.3). `Meters`/`Timeline` travel over
/// datagrams and `Welcome`/`Delta`/`Alert`/`Pong` over the control stream
/// (spec/03 §3.2's table); this enum is the shared message vocabulary
/// either transport carries, not a statement about which one a given
/// variant uses on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Event {
    /// Sent once, right after a successful `Hello` (spec/03 §3.2's
    /// server-initiated uni stream). `clock` is the server's sample clock
    /// at the moment of the snapshot — the epoch a client's replay/timeline
    /// requests are relative to until the next `Welcome` (spec/03 §3.7's
    /// "epoch id in `Welcome`" reconnect guard).
    ///
    /// `audio_running` (v4, TODO M4.17) is whether the server currently has a
    /// live audio session; when `false`, `sample_rate`/`clock` are
    /// meaningless (spec/03 §3.3's "Values while audio is stopped"). The
    /// server re-sends a fresh `Welcome` on the same connection every time
    /// audio starts or stops (spec/03 §3.3, "Audio state rides `Welcome`"),
    /// each one a new epoch. Trailing field, so a v3 peer cannot decode a v4
    /// `Welcome` (and vice versa): `PROTO_VER` 3 → 4.
    Welcome {
        snapshot: StateSnapshot,
        sample_rate: u32,
        clock: u64,
        audio_running: bool,
    },
    Delta(StateDelta),
    /// 30 Hz, datagram (spec/03 §3.2).
    Meters(MeterBatch),
    /// 1 Hz, datagram (spec/03 §3.2).
    Timeline(TimelineBatch),
    Ltc(LtcFrame),
    Alert(AlertEvent),
    Pong {
        t: u64,
        server_clock: u64,
    },
    /// Sent instead of `Welcome` when the connecting client's TLS
    /// certificate fingerprint isn't in the server's paired-clients store
    /// (spec/03 §3.1, TODO M4.3): "this client isn't paired; show the code
    /// prompt." The client replies with [`crate::Command::Pair`]. Appended
    /// at the end of the enum for the same in-place-v1-amendment reason
    /// [`crate::Command::Pair`]'s doc comment explains — no `PROTO_VER`
    /// bump, existing variant discriminants and golden bytes are untouched.
    PairRequired,
    /// A `Command` this client just sent was refused server-side because it
    /// lacked the required permission (spec/03 §3.6, TODO M4.9) — sent
    /// instead of applying the command; unlike `PairRequired`/a QUIC close
    /// code, this is not a connection-ending refusal, just "that one
    /// command didn't happen." `detail` is a short, human-readable
    /// explanation meant for a client-side toast (e.g. "marking faults
    /// requires the mark permission — ask the server operator"). Appended
    /// at the end of the enum for the same in-place-v1-amendment reason
    /// [`PairRequired`]'s doc comment explains above — no `PROTO_VER` bump,
    /// existing variant discriminants and golden bytes are untouched.
    Denied {
        permission: DeniedPermission,
        detail: String,
    },
    /// ~60 col/s, datagram (spec/03 §3.2 "Waveform streaming"). Appended at
    /// the end of the enum for the same in-place-v1-amendment reason
    /// [`PairRequired`]'s doc comment explains above — no `PROTO_VER` bump,
    /// existing variant discriminants and golden bytes are untouched. Like
    /// `Meters`/`Timeline`, nothing on the wire ever actually constructs
    /// this variant — the datagram payload is the **bare** `WaveformBatch`
    /// (`net::broadcast`'s doc comment covers why) — it stays defined here
    /// because control-stream `Event` is still "the shared message
    /// vocabulary either transport carries" (this enum's own doc comment).
    Waveform(WaveformBatch),
    /// Sent once, immediately after every `Welcome` (spec/03 §3.2
    /// "Per-client replay transport", TODO M4.14) — the server's actual
    /// `--replay-seconds` window, so a client can size its history rings
    /// (`NetworkWaveforms`/`NetworkTimeline`) and scrub geometry to match
    /// instead of a guessed fixed constant (retires M4.7's "`Welcome`
    /// doesn't carry that value" scope cut without amending `Welcome`'s own
    /// bytes). Appended at the end of the enum for the same
    /// in-place-v1-amendment reason [`PairRequired`]'s doc comment explains
    /// above — no `PROTO_VER` bump, existing variant discriminants and
    /// golden bytes are untouched.
    ReplayConfig {
        window_secs: u32,
    },
    /// Periodic wireless-receiver telemetry (spec/04 §4.5, TODO M5.4): one
    /// [`TelemetryUpdate`] per receiver channel from one poll tick (1-4 Hz,
    /// low-volume — sent over the **reliable control stream**, exactly like
    /// [`Event::Alert`], not as a datagram; the lossy/unordered semantics
    /// `Meters`/`Timeline`/`Waveform` accept are for high-rate streams,
    /// which this isn't). Appended at the end of the enum for the same
    /// in-place-v1-amendment reason [`PairRequired`]'s doc comment explains
    /// above — no `PROTO_VER` bump, existing variant discriminants and
    /// golden bytes are untouched.
    Telemetry(Vec<TelemetryUpdate>),
}

impl Event {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::{DeltaPayload, MicCheckResetScope};
    use crate::types::{
        AlertKind, ChannelSnapshot, CheckState, Fps, LikelyCause, LtcTimecode, MeterFrame,
        PatchEntry, TimeRange, TimelineChannelPoint,
    };

    fn assert_round_trips(event: &Event) {
        let bytes = event.encode().expect("encode");
        let decoded = Event::decode(&bytes).expect("decode");
        assert_eq!(&decoded, event);
    }

    fn sample_snapshot() -> StateSnapshot {
        StateSnapshot {
            channels: vec![ChannelSnapshot {
                id: 1,
                name: "Host".into(),
                mic_check: CheckState::Unchecked,
                actor: None,
                spare: false,
            }],
            patch: vec![PatchEntry {
                device_input: 0,
                channel: 1,
            }],
            alerts: Vec::new(),
            marked_events: Vec::new(),
            telemetry_sources: Vec::new(),
            bindings: Vec::new(),
            groups: Vec::new(),
            notebook_entries: Vec::new(),
        }
    }

    fn sample_alert() -> AlertEvent {
        AlertEvent {
            id: 7,
            kind: AlertKind::Peak,
            channel: 1,
            at: 48_000,
            value: -0.4,
            replay_range: TimeRange::new(0, 48_000 * 15),
            likely_cause: LikelyCause::Unknown,
            status: crate::types::AlertStatus::Active,
        }
    }

    #[test]
    fn welcome_round_trips() {
        assert_round_trips(&Event::Welcome {
            snapshot: sample_snapshot(),
            sample_rate: 48_000,
            clock: 1_000_000,
            audio_running: true,
        });
    }

    #[test]
    fn delta_round_trips() {
        let payload = DeltaPayload::MicCheckReset(MicCheckResetScope::All);
        let delta = StateDelta::encode(&payload).expect("encode delta");
        assert_round_trips(&Event::Delta(delta));
    }

    #[test]
    fn meters_round_trips() {
        assert_round_trips(&Event::Meters(MeterBatch {
            frames: vec![
                MeterFrame {
                    channel: 1,
                    rms_db: -20.0,
                    peak_db: -6.0,
                    clip: false,
                },
                MeterFrame {
                    channel: 2,
                    rms_db: -18.0,
                    peak_db: -3.0,
                    clip: true,
                },
            ],
        }));
    }

    #[test]
    fn timeline_round_trips() {
        assert_round_trips(&Event::Timeline(TimelineBatch {
            index: 300,
            points: vec![TimelineChannelPoint {
                channel: 1,
                rms_db: -22.0,
                peak_db: -8.0,
                fd_score: 12.5,
            }],
        }));
    }

    #[test]
    fn ltc_round_trips() {
        assert_round_trips(&Event::Ltc(LtcFrame {
            hms_f: LtcTimecode {
                hours: 1,
                minutes: 2,
                seconds: 3,
                frames: 4,
            },
            fps: Fps::Fps2997Df,
            drop_frame: true,
            locked: true,
            user_bits: 0xDEAD_BEEF,
            age_frames: 0,
        }));
    }

    #[test]
    fn alert_round_trips() {
        assert_round_trips(&Event::Alert(sample_alert()));
    }

    #[test]
    fn pong_round_trips() {
        assert_round_trips(&Event::Pong {
            t: 111,
            server_clock: 222,
        });
    }

    #[test]
    fn pair_required_round_trips() {
        assert_round_trips(&Event::PairRequired);
    }

    #[test]
    fn waveform_round_trips() {
        assert_round_trips(&Event::Waveform(sample_waveform_batch()));
    }

    fn sample_waveform_batch() -> crate::types::WaveformBatch {
        crate::types::WaveformBatch::new(1_000, 2, 2, vec![-127, 127, 0, 64, -10, 10, -1, 1])
    }

    #[test]
    fn denied_round_trips_both_permission_kinds() {
        assert_round_trips(&Event::Denied {
            permission: crate::types::DeniedPermission::Mark,
            detail: "marking faults requires the mark permission — ask the server operator".into(),
        });
        assert_round_trips(&Event::Denied {
            permission: crate::types::DeniedPermission::Edit,
            detail: "editing requires the edit permission — ask the server operator".into(),
        });
    }

    #[test]
    fn replay_config_round_trips() {
        assert_round_trips(&Event::ReplayConfig { window_secs: 300 });
    }

    #[test]
    fn telemetry_round_trips_with_bound_and_unbound_updates() {
        assert_round_trips(&Event::Telemetry(vec![
            crate::types::TelemetryUpdate::new(
                "mock:demo".into(),
                0,
                Some(4),
                Some(90),
                Some(-45),
                Some(-48),
                Some(5),
                true,
            ),
            crate::types::TelemetryUpdate::new(
                "mock:demo".into(),
                1,
                None,
                None,
                None,
                None,
                None,
                false,
            ),
        ]));
    }
}

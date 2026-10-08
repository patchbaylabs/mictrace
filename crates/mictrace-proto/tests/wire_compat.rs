//! Backward-compat golden-byte tests (spec/03-network-protocol.md §3.3).
//!
//! These pin the *exact* postcard-encoded bytes of representative
//! `Command`/`Event` values. A future change to `mictrace-proto` that
//! alters those bytes (reordering enum variants, changing a field's type or
//! order, adding/removing a field in a way that shifts encoding, ...) is a
//! **wire break**: an already-deployed server and client pair would stop
//! understanding each other mid-show. If one of these tests fails, the fix
//! is either "don't make that change" or "bump `PROTO_VER` and update
//! spec/03 in the same PR" (TODO.md's Cross-cutting X.5) — never just
//! updating the constant to make the test pass again.
//!
//! This lives as an integration test (rather than a `#[cfg(test)]` module
//! inside the crate) deliberately: it exercises the same public API a real
//! downstream consumer (`mictrace-server`/`-desktop`, M4.2+) would use,
//! including the `new()` constructors `#[non_exhaustive]` structs require
//! from outside this crate.

use mictrace_proto::{
    AckVerdict, AlertEvent, AlertKind, AlertStatus, ChannelPatch, Command, DeniedPermission, Event,
    FaultClass, LikelyCause, StateSnapshot, TimeRange, TransportCommand, UniStreamHeader,
    WaveformBatch,
};

/// `Command::Ping { t: 42 }`, postcard-encoded: variant index `9` (`Ping` is
/// the 10th, zero-indexed, `Command` variant) as a one-byte varint, then
/// `t = 42` as a one-byte varint. Frozen wire format v1.
const PING_BYTES: [u8; 2] = [9, 42];

/// `Command::EditChannel { channel: 2, patch: ChannelPatch { name:
/// Some("Lav 12".into()), actor: None } }`, postcard-encoded: variant index
/// `7` (`EditChannel`), `channel = 2` (one-byte varint), the `Option<String>`
/// discriminant `1` (Some), the string's byte length `6` (one-byte varint),
/// the 6 UTF-8 bytes of `"Lav 12"`, then `ChannelPatch::actor`'s
/// `Option<Option<ActorProfileEntry>>` discriminant `0` (None) — a single
/// trailing byte. `actor` joined `ChannelPatch` at TODO M5.11, same
/// in-place-v1-amendment precedent `Command::Pair`/`Event::PairRequired`
/// documented first (v1 has never shipped, so this is an amendment of the
/// still-unreleased wire format, not a break of an already-deployed one):
/// `PROTO_VER` stays 1, only this golden constant needed updating.
const EDIT_CHANNEL_BYTES: [u8; 11] = [7, 2, 1, 6, b'L', b'a', b'v', b' ', b'1', b'2', 0];

/// `Event::Pong { t: 1, server_clock: 2 }`, postcard-encoded: variant index
/// `6` (`Pong` is the 7th, zero-indexed, `Event` variant), then `t = 1` and
/// `server_clock = 2` as one-byte varints each. Frozen wire format v1.
const PONG_BYTES: [u8; 3] = [6, 1, 2];

/// `Event::Alert(AlertEvent { id: 7, kind: Fd, channel: 3, at: 480_000,
/// value: 72.5, replay_range: 430_000..720_000, likely_cause: Hardware,
/// status: Acked { by: "Dana" } })`. Frozen wire format v1 — see the
/// in-source byte breakdown in `golden_event_alert_matches_frozen_bytes`.
const ALERT_BYTES: [u8; 24] = [
    5, 7, 1, 3, 128, 166, 29, 0, 0, 145, 66, 176, 159, 26, 128, 249, 43, 2, 1, 4, b'D', b'a', b'n',
    b'a',
];

/// `WaveformBatch { first_column: 1_000, channels: 2, cols: 2, data: [-127,
/// 127, 0, 64, -10, 10, -1, 1] }`, postcard-encoded (the **bare** struct —
/// spec/03 §3.2's datagram-payload convention, no `Event` wrapper): `1_000`
/// as a two-byte varint (`232, 7`), `channels = 2` as a one-byte varint,
/// `cols = 2` as a single raw byte (`u8` isn't varint-encoded), the `data`
/// `Vec<i8>`'s length `8` as a one-byte varint, then its 8 raw two's-
/// complement bytes (`i8` isn't varint-encoded either — `-127` is `129`,
/// `-10` is `246`, `-1` is `255`). Frozen wire format v1 (TODO M4.12).
const WAVEFORM_BATCH_BYTES: [u8; 13] = [232, 7, 2, 2, 8, 129, 127, 0, 64, 246, 10, 255, 1];

/// `Event::Waveform(WAVEFORM_BATCH_BYTES's batch)`: variant index `9`
/// (`Waveform` is the 10th, zero-indexed, `Event` variant — appended after
/// `Denied`, TODO M4.12), then the same bytes as [`WAVEFORM_BATCH_BYTES`].
/// Frozen wire format v1.
const EVENT_WAVEFORM_BYTES: [u8; 14] = [9, 232, 7, 2, 2, 8, 129, 127, 0, 64, 246, 10, 255, 1];

#[test]
fn golden_command_ping_matches_frozen_bytes() {
    let command = Command::Ping { t: 42 };
    assert_eq!(command.encode().expect("encode"), PING_BYTES);
    assert_eq!(Command::decode(&PING_BYTES).expect("decode"), command);
}

#[test]
fn golden_command_edit_channel_matches_frozen_bytes() {
    let command = Command::EditChannel {
        channel: 2,
        patch: ChannelPatch::new(Some("Lav 12".into())),
    };
    assert_eq!(command.encode().expect("encode"), EDIT_CHANNEL_BYTES);
    assert_eq!(
        Command::decode(&EDIT_CHANNEL_BYTES).expect("decode"),
        command
    );
}

#[test]
fn golden_event_pong_matches_frozen_bytes() {
    let event = Event::Pong {
        t: 1,
        server_clock: 2,
    };
    assert_eq!(event.encode().expect("encode"), PONG_BYTES);
    assert_eq!(Event::decode(&PONG_BYTES).expect("decode"), event);
}

#[test]
fn golden_event_alert_matches_frozen_bytes() {
    let event = Event::Alert(AlertEvent::new(
        7,
        AlertKind::Fd,
        3,
        480_000,
        72.5,
        TimeRange::new(430_000, 720_000),
        LikelyCause::Hardware,
        AlertStatus::Acked { by: "Dana".into() },
    ));
    assert_eq!(event.encode().expect("encode"), ALERT_BYTES);
    assert_eq!(Event::decode(&ALERT_BYTES).expect("decode"), event);
}

#[test]
fn golden_command_ack_alert_matches_frozen_bytes() {
    // variant index 4 (`AckAlert`), alert = 42 (one-byte varint), verdict
    // discriminant 0 (`Ack`, the first `AckVerdict` variant).
    const BYTES: [u8; 3] = [4, 42, 0];
    let command = Command::AckAlert {
        alert: 42,
        verdict: AckVerdict::Ack,
    };
    assert_eq!(command.encode().expect("encode"), BYTES);
    assert_eq!(Command::decode(&BYTES).expect("decode"), command);
}

#[test]
fn golden_event_denied_matches_frozen_bytes() {
    // variant index 8 (`Denied` is the 9th, zero-indexed, `Event` variant —
    // appended after `PairRequired`, TODO M4.9), `permission` discriminant 0
    // (`DeniedPermission::Mark`, the first variant), then `detail`'s byte
    // length `2` (one-byte varint) and its 2 UTF-8 bytes. Frozen wire format
    // v1.
    const BYTES: [u8; 5] = [8, 0, 2, b'n', b'o'];
    let event = Event::Denied {
        permission: DeniedPermission::Mark,
        detail: "no".into(),
    };
    assert_eq!(event.encode().expect("encode"), BYTES);
    assert_eq!(Event::decode(&BYTES).expect("decode"), event);
}

#[test]
fn golden_command_mark_fault_matches_frozen_bytes() {
    // variant index 5 (`MarkFault`), channel = 7, range = {start: 48_000,
    // end: 96_000} as varints, class = Some(Moisture) (discriminant 1,
    // then Moisture's own discriminant 5), note = Some("smells damp").
    const BYTES: [u8; 23] = [
        5, 7, 128, 247, 2, 128, 238, 5, 1, 5, 1, 11, b's', b'm', b'e', b'l', b'l', b's', b' ',
        b'd', b'a', b'm', b'p',
    ];
    let command = Command::MarkFault {
        channel: 7,
        range: TimeRange::new(48_000, 96_000),
        class: Some(FaultClass::Moisture),
        note: Some("smells damp".into()),
    };
    assert_eq!(command.encode().expect("encode"), BYTES);
    assert_eq!(Command::decode(&BYTES).expect("decode"), command);
}

fn sample_waveform_batch() -> WaveformBatch {
    WaveformBatch::new(1_000, 2, 2, vec![-127, 127, 0, 64, -10, 10, -1, 1])
}

#[test]
fn golden_waveform_batch_matches_frozen_bytes() {
    let batch = sample_waveform_batch();
    assert_eq!(batch.encode().expect("encode"), WAVEFORM_BATCH_BYTES);
    assert_eq!(
        WaveformBatch::decode(&WAVEFORM_BATCH_BYTES).expect("decode"),
        batch
    );
}

#[test]
fn golden_event_waveform_matches_frozen_bytes() {
    let event = Event::Waveform(sample_waveform_batch());
    assert_eq!(event.encode().expect("encode"), EVENT_WAVEFORM_BYTES);
    assert_eq!(Event::decode(&EVENT_WAVEFORM_BYTES).expect("decode"), event);
}

/// `Command::Transport(TransportCommand::Live)`, postcard-encoded: variant
/// index `11` (`Transport` is the 12th, zero-indexed, `Command` variant —
/// appended after `Pair`, TODO M4.14), then `TransportCommand::Live`'s own
/// discriminant `0` (the first variant, no payload). Frozen wire format v1.
const TRANSPORT_LIVE_BYTES: [u8; 2] = [11, 0];

/// `Command::Transport(TransportCommand::Seek(48_000))`, postcard-encoded:
/// variant index `11` (`Transport`), `TransportCommand::Seek`'s own
/// discriminant `1`, then `48_000` as a three-byte varint (`128, 247, 2`,
/// the same encoding `golden_command_mark_fault_matches_frozen_bytes`'s
/// `range.start` uses for the identical value). Frozen wire format v1.
const TRANSPORT_SEEK_BYTES: [u8; 5] = [11, 1, 128, 247, 2];

#[test]
fn golden_command_transport_live_matches_frozen_bytes() {
    let command = Command::Transport(TransportCommand::Live);
    assert_eq!(command.encode().expect("encode"), TRANSPORT_LIVE_BYTES);
    assert_eq!(
        Command::decode(&TRANSPORT_LIVE_BYTES).expect("decode"),
        command
    );
}

#[test]
fn golden_command_transport_seek_matches_frozen_bytes() {
    let command = Command::Transport(TransportCommand::Seek(48_000));
    assert_eq!(command.encode().expect("encode"), TRANSPORT_SEEK_BYTES);
    assert_eq!(
        Command::decode(&TRANSPORT_SEEK_BYTES).expect("decode"),
        command
    );
}

/// `Event::ReplayConfig { window_secs: 300 }`, postcard-encoded: variant
/// index `10` (`ReplayConfig` is the 11th, zero-indexed, `Event` variant —
/// appended after `Waveform`, TODO M4.14), then `window_secs = 300` as a
/// two-byte varint (`172, 2`). Frozen wire format v1.
const REPLAY_CONFIG_BYTES: [u8; 3] = [10, 172, 2];

#[test]
fn golden_event_replay_config_matches_frozen_bytes() {
    let event = Event::ReplayConfig { window_secs: 300 };
    assert_eq!(event.encode().expect("encode"), REPLAY_CONFIG_BYTES);
    assert_eq!(Event::decode(&REPLAY_CONFIG_BYTES).expect("decode"), event);
}

/// `UniStreamHeader::ReplayAudio { channel: 9, start: 48_000, samples: 960,
/// sample_rate: 48_000 }`, postcard-encoded: variant index `0`
/// (`ReplayAudio` is the first `UniStreamHeader` variant), `channel = 9`
/// (one-byte varint), `start = 48_000` (three-byte varint, `128, 247, 2` —
/// the same encoding `golden_command_mark_fault_matches_frozen_bytes`'s
/// `range.start` uses for the identical value), `samples = 960` (two-byte
/// varint, `192, 7`), then `sample_rate = 48_000` (also a three-byte
/// varint — `128, 247, 2`, postcard's LEB128 varint depends only on the
/// value's magnitude, not `u32` vs `u64`). Frozen wire format v1 (TODO
/// M4.15).
const UNI_STREAM_REPLAY_AUDIO_BYTES: [u8; 10] = [0, 9, 128, 247, 2, 192, 7, 128, 247, 2];

/// `UniStreamHeader::HistoryBackfill { window_secs: 300 }`, postcard-
/// encoded: variant index `1` (`HistoryBackfill` is the second
/// `UniStreamHeader` variant), then `window_secs = 300` as a two-byte
/// varint (`172, 2` — the same encoding `REPLAY_CONFIG_BYTES` uses for the
/// identical value). Frozen wire format v1 (TODO M4.15).
const UNI_STREAM_HISTORY_BACKFILL_BYTES: [u8; 3] = [1, 172, 2];

/// `UniStreamHeader::ActorPhoto { photo_id: 300, len: 20_000 }`: variant
/// index `2`, then `photo_id = 300` (two-byte varint `172, 2`), `len =
/// 20_000` (three-byte varint `160, 156, 1`). Frozen wire
/// format v3.
const UNI_STREAM_ACTOR_PHOTO_BYTES: [u8; 6] = [2, 172, 2, 160, 156, 1];

#[test]
fn golden_uni_stream_header_actor_photo_matches_frozen_bytes() {
    let header = UniStreamHeader::ActorPhoto {
        photo_id: 300,
        len: 20_000,
    };
    assert_eq!(
        header.encode().expect("encode"),
        UNI_STREAM_ACTOR_PHOTO_BYTES
    );
    assert_eq!(
        UniStreamHeader::decode(&UNI_STREAM_ACTOR_PHOTO_BYTES).expect("decode"),
        header
    );
}

#[test]
fn golden_uni_stream_header_replay_audio_matches_frozen_bytes() {
    let header = UniStreamHeader::ReplayAudio {
        channel: 9,
        start: 48_000,
        samples: 960,
        sample_rate: 48_000,
    };
    assert_eq!(
        header.encode().expect("encode"),
        UNI_STREAM_REPLAY_AUDIO_BYTES
    );
    assert_eq!(
        UniStreamHeader::decode(&UNI_STREAM_REPLAY_AUDIO_BYTES).expect("decode"),
        header
    );
}

#[test]
fn golden_uni_stream_header_history_backfill_matches_frozen_bytes() {
    let header = UniStreamHeader::HistoryBackfill { window_secs: 300 };
    assert_eq!(
        header.encode().expect("encode"),
        UNI_STREAM_HISTORY_BACKFILL_BYTES
    );
    assert_eq!(
        UniStreamHeader::decode(&UNI_STREAM_HISTORY_BACKFILL_BYTES).expect("decode"),
        header
    );
}

/// `Event::Welcome { snapshot: StateSnapshot::default(), sample_rate:
/// 48_000, clock: 1, audio_running: true }`, postcard-encoded: variant index
/// `0` (`Welcome`, the first `Event` variant), the empty snapshot's eight
/// empty `Vec`s as eight zero length bytes, `sample_rate = 48_000` as the
/// three-byte varint `128, 247, 2`, `clock = 1`, then the trailing
/// `audio_running` bool (`1`). Frozen wire format v4 (TODO M4.17).
const WELCOME_AUDIO_RUNNING_BYTES: [u8; 14] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 247, 2, 1, 1];

/// Same value with `audio_running: false`: identical except the final byte.
const WELCOME_AUDIO_STOPPED_BYTES: [u8; 14] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 247, 2, 1, 0];

/// The v3 shape of the same `Welcome`: no trailing `audio_running` byte.
const WELCOME_V3_BYTES: [u8; 13] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 247, 2, 1];

fn sample_welcome(audio_running: bool) -> Event {
    Event::Welcome {
        snapshot: StateSnapshot::default(),
        sample_rate: 48_000,
        clock: 1,
        audio_running,
    }
}

#[test]
fn golden_event_welcome_audio_running_matches_frozen_bytes() {
    let event = sample_welcome(true);
    assert_eq!(event.encode().expect("encode"), WELCOME_AUDIO_RUNNING_BYTES);
    assert_eq!(
        Event::decode(&WELCOME_AUDIO_RUNNING_BYTES).expect("decode"),
        event
    );
}

#[test]
fn golden_event_welcome_audio_stopped_matches_frozen_bytes() {
    let event = sample_welcome(false);
    assert_eq!(event.encode().expect("encode"), WELCOME_AUDIO_STOPPED_BYTES);
    assert_eq!(
        Event::decode(&WELCOME_AUDIO_STOPPED_BYTES).expect("decode"),
        event
    );
}

#[test]
fn v3_shaped_welcome_fails_to_decode() {
    // A v3 server's `Welcome` lacks the trailing byte (spec/03 §3.3's "v4
    // client, v3 server"): it must be a decode error, never a `Welcome`
    // with a guessed `audio_running`.
    assert!(Event::decode(&WELCOME_V3_BYTES).is_err());
}

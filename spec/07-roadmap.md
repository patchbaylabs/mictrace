# 07 — Roadmap

Milestones are vertical slices: each one ends with something a real A2 could use on a
real gig, and each is the acceptance test for the layers beneath it.

## M0 — Skeleton (1–2 weeks)

Workspace, CI (fmt, clippy `-D warnings`, test, bench-compare), crate boundaries as in
[01-architecture.md](01-architecture.md), eframe window opens **plus a second
viewport with animated content on macOS/Windows/Linux** (validates the multi-window
bet early), cpal enumerates devices.

**Accept:** `cargo test` green on macOS/Windows/Linux CI; app launches and lists
audio devices on all three.

## M1 — Local monitor (the mictrace "hello world")

Capture N channels → meters → channel grid with live RMS/peak → solo to headphones.
Patch editor (minimal). This is the latency proof point.

**Accept:** 64 ch @ 48 kHz on a laptop, measured input→output added latency ≤ 10 ms,
zero xruns over a 1-hour soak; solo switching is click-free.

## M2 — Instant Replay + waveforms

RAM-resident replay rings, transport strip, scrub/playback while recording, WAV export,
scrolling strip waveforms.

**Accept:** 128 ch × 5 min rolling in RAM (~3.7 GB, usage shown in UI), memory stable
over a sustained run; scrub to any point < 100 ms; exported WAV is sample-accurate
against a reference capture.

## M3 — Detection: FD + LTC + alerts

FD detector with fixture corpus — including the extended feature set from
[08-fault-detection.md](08-fault-detection.md) §8.2 (`lf_thump`, `click_low`,
`rattle`, `env_ceiling`, `moisture`) — LTC decode + big window, alert engine
(peak/FD/silence) with
thresholds, alert→replay jump, Timeline Window (audio + FD lanes; RF lanes arrive
in M5).

**Accept:** LTC locks within 2 frames on 24/25/29.97DF/30 fixtures; every fired alert
can be replayed with one click. (2026-07-20: FD fixture precision/recall removed from
this gate — FD quality is an ongoing, non-gating track; see TODO.md §Cross-cutting
X.11.)

## M4 — Network: server + desktop clients

`mictrace-proto`, QUIC server/client, mDNS + pairing, state sync, Opus listening,
permissions, reconnect, waveform streaming (every channel's card half-waveform on
clients — 03 §3.2, 05 §5.2's client-mode card parity), full client interaction
parity: moded solo, per-client replay scrub of the 300 s buffer (Timeline Window on
clients), replay export + history backfill over uni streams (03 §3.2, 05
§5.2–5.4). Desktop app gains client mode.

**Accept:** 4 clients on show-grade WiFi, 30 min soak: no desync (state hash check),
audio dropout rate < 1 conceal/min, client reconnect restores selection in < 3 s.

## M5 — Telemetry + show tooling

Shure SLP + Sennheiser SSC pollers, RF/battery/quality in strips and timeline,
battery/RF alerts, groups + colors, snapshots, mic check mode, notebook,
actor profiles. With telemetry in hand, fault detection deepens: RF-correlation
fusion (`likely_cause` on FD alerts) and the mic inventory + longitudinal
fingerprints with maintenance advisories
([08-fault-detection.md](08-fault-detection.md) §8.3–8.4). The OSC bridge
(03 §3.8) lands here too: focus/cue/note annotations in from show-control tools
(e.g. RCPMix on the console), alert taps out — the fault ↔ cue correlation layer.

**Accept:** live receiver (or protocol simulator) drives RF lanes end-to-end; mic
check by two clients simultaneously stays consistent; snapshot recall round-trips;
scripted RF dip against a fixture dropout classifies as `RfLink` (and as `Hardware`
with solid RF); synthetic multi-show drift fixture raises a maintenance advisory.

## M6 — iOS Remote

`mictrace-ffi` XCFramework, SwiftUI app per [06-ios-remote.md](06-ios-remote.md),
background listening, notifications, TestFlight.

**Accept:** iPhone joins, listens for 30 min screen-locked without a dropout streak

> 1 s; mic check from the stage floor syncs to the booth; TestFlight build submitted.

## Post-v1 candidates (parking lot)

- Android remote (same core, Kotlin/Compose shell)
- Learned fault classifier ([08-fault-detection.md](08-fault-detection.md) §8.5) —
  gated CPU inference naming the failure mode; blocked on fixture corpus + ack-label
  volume from v1 in the field
- LLM-backed incident summarizer ("what happened to ch 12 tonight?") — local/opt-in
  only, never a detection dependency
- OSC *control* beyond the v1 bridge — 03 §3.8 (M5.15) lands the annotation/focus
  bridge plus alert taps; direct control (mic check, thresholds, transport, Stream
  Deck surfaces) stays parked — the `UiCommand` path is already unified when it
  comes up
- Per-channel pan + headphone EQ in the monitor mix
- Output-side adaptive resampler (stereo monitor mix only — never the input path):
  lifts the input/output same-rate requirement _and_ replaces watermark sample-slip
  with continuous drift absorption (02 §2.1)
- Receiver _control_ (gain/squelch) — needs careful safety UX
- Multitrack record-to-disk beyond the replay window
- Dante/AES67 native (bypass VSC) via `statime`/open AES67 stack — big lift, big win
- Web read-only dashboard (meters/alerts over WebTransport)

## Working agreements

- Every PR that touches `mictrace-engine` runs the criterion bench-compare job.
- FD's default constants are a **generated artifact** of `cargo xtask calibrate`
  ([08-fault-detection.md](08-fault-detection.md) §8.8); hand-edits to
  `fd_defaults.rs` are rejected in review — if a constant must move, the corpus or
  the sweep justifies it.
- The fixture corpus lives in the separate `mictrace-fixtures` repo (git-lfs),
  pinned here by `fixtures.lock`; adding a fault recording is a first-class
  contribution, made via the consent-gated pipeline in
  [08-fault-detection.md](08-fault-detection.md) §8.6 (license grant required,
  maintainer listen-and-review before merge). A detector change and its motivating
  fixture land as two PRs: corpus first, then the engine PR bumps the lock.
- Protocol changes bump `proto_ver` and update [03-network-protocol.md](03-network-protocol.md)
  in the same PR — the spec directory is normative, not decorative.

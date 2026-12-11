# 01 — Architecture

## Tech stack

| Layer                 | Choice                                                               | Rationale                                                                                                                                                                           |
| --------------------- | -------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Core language         | **Rust** (stable, 1.97.0)                                            | No GC on the audio path, fearless concurrency for 128 streams × N threads, compiles to all four targets incl. iOS static lib                                                        |
| Desktop audio I/O     | **cpal**                                                             | CoreAudio / WASAPI / ALSA / JACK behind one API                                                                                                                                     |
| iOS audio I/O         | **AVAudioEngine** (Swift side)                                       | Remote is playback-only; native session handling, background audio, route changes                                                                                                   |
| Desktop UI            | **egui** (eframe)                                                    | Immediate mode fits an always-animating meter/waveform UI; `Painter` makes the custom-drawn 80 % of the app trivial; proven at scale for timeline-heavy apps (rerun.io); MIT/Apache |
| iOS UI                | **SwiftUI** over shared core via **UniFFI**                          | Native feel, AVAudioSession behavior for free                                                                                                                                       |
| Network transport     | **QUIC (quinn)**                                                     | Control on reliable streams, audio on unreliable datagrams, one port, TLS built in                                                                                                  |
| Audio codec (network) | **Opus** (`audiopus`/`opus` crate)                                   | 5–20 ms frames, excellent at 64–128 kbps, the standard for low-latency streaming                                                                                                    |
| Serialization         | **serde + postcard** (wire), **serde + JSON** (config/project files) | Compact binary on the wire, human-readable on disk                                                                                                                                  |
| Discovery             | **mDNS/Bonjour** (`mdns-sd`)                                         | `_mictrace._udp.local`, zero-config on LAN                                                                                                                                          |
| Replay storage        | **in-RAM ring buffers** (plain heap)                                 | ~3.7 GB @ 128 ch × 5 min is fine on a show machine; no disk in the audio path, no SSD wear; see § Memory budget                                                                     |

## Cargo workspace

```
mictrace/
  Cargo.toml                 # [workspace]
  crates/
    mictrace-engine/         # DSP + buffers. No I/O, no UI, no network. Pure & unit-testable.
      src/
        ring.rs              # lock-free SPSC audio rings (rt-safe)
        replay.rs            # in-RAM 5-min replay ring per channel
        meters.rs            # RMS, true-peak, peak-hold
        decimate.rs          # waveform min/max decimation for UI + timeline
        fd.rs               # fault detector (crackle/dropout scoring)
        ltc.rs               # SMPTE LTC decoder (biphase-mark)
        mixbus.rs            # per-listener monitor mix (solo/PFL summing)
      benches/               # criterion benches; fd + decimate must meet budget
    mictrace-proto/          # wire protocol: message enums, postcard codecs, versioning
    mictrace-core/           # shared app logic: state model, alert engine, session,
                             # patch, groups, snapshots, notebook. Used by server,
                             # desktop client, and iOS (via UniFFI). No UI deps.
    mictrace-server/         # capture (cpal), engine host, QUIC server, telemetry pollers
    mictrace-telemetry/      # receiver integrations: shure_slp.rs, sennheiser_ssc.rs,
                             # plugin trait `ReceiverSource`
    mictrace-desktop/        # egui/eframe app; runs as Server (embeds mictrace-server) or Client
    mictrace-ffi/            # UniFFI bindings for iOS (wraps mictrace-core + client net)
  xtask/                     # repo automation (`cargo xtask …`): FD calibration
                             # (generates fd_defaults.rs), fixture sync/scaffold/import,
                             # synthetic fixture-gen — see 08-fault-detection.md §8.8–8.9
  fixtures.lock              # pins the separate mictrace-fixtures corpus repo
                             # (revision + content hash); `cargo xtask fixture sync`
                             # fetches into .fixtures/ (gitignored) — 08 §8.9
  apps/
    ios/                     # Xcode project, SwiftUI, links mictrace-ffi (XCFramework)
  spec/                      # these documents
```

Dependency direction (strict, enforced by review):

```
engine ← core ← { server, desktop, ffi }
proto  ← core
telemetry ← server
```

`mictrace-engine` and `mictrace-proto` must stay dependency-light and `no_std`-friendly
where practical — they are the crates other projects might reuse.

## Process & thread model (server)

```
┌────────────────────────────────────────────────────────────────-─┐
│ mictrace-desktop (server mode)                                   │
│                                                                  │
│  [RT] cpal input callback ──► SPSC rings (1 per channel) ─┐      │
│  [RT] cpal output callback ◄─ monitor mix ring ◄──────────┼─-─┐  │
│                                                           ▼   │  │
│  [T1] engine tick (~5 ms):  drain rings → meters, FD,        │  │
│        LTC, decimator, replay writer, local monitor mix ──────┘  │
│  [T2] alert thread (~20 ms): alert engine, FD capture buffers,   │
│        broadcasts alert transitions to clients / OSC             │
│  [T3] tokio runtime: QUIC server, telemetry pollers,             │
│        mDNS announce                                             │
│  [T4] egui/eframe event loop (main thread)                       │
│                                                                  │
│  T1 → T4: EngineEvent channel (bounded, drop-oldest for frames)  │
│  T4 → T1/T3: UiCommand channel (bounded)                         │
└────────────────────────────────────────────────────────────────-─┘
```

Rules:

- **[RT] threads** (cpal callbacks) only move samples between pre-allocated rings.
  Nothing else. Ever.
- **T1 (engine tick)** is a plain OS thread with elevated priority, _not_ async. It
  wakes every ~5 ms, drains all input rings, and runs the full DSP chain. At 48 kHz /
  128 ch this is the hot loop; budget in § Latency & CPU.
- **T2 (alert thread)** evaluates alerts on a fixed cadence from T1's latest-value
  snapshots, never from UI frames: a minimized or covered window (which the OS stops
  drawing) must not stop alerting, broadcasting to clients, or chiming. It never
  holds two locks at once (inputs are read one lock at a time before the alert state
  is locked; outputs are sent after it's released), so the UI may nest the alert,
  channel and group locks in any order. Each
  pass's hysteresis step is capped (0.25 s) so one late pass can't satisfy a clear
  or trigger hold on its own.
- All engine → UI traffic is snapshot-style (`WaveformFrame`, `MeterFrame`): if the UI
  falls behind, old frames are dropped, never queued unboundedly.
- Client mode is the same picture minus capture: QUIC client feeds decoded Opus into
  the monitor-mix path, meter/timeline frames come from the network instead of T1.

## Latency budget (local monitoring, server)

| Stage                          | Budget                               |
| ------------------------------ | ------------------------------------ |
| Input hardware + driver buffer | 2–5 ms (128 frames @ 48 kHz typical) |
| Input ring → engine tick       | ≤ 5 ms (tick interval)               |
| Monitor mix → output ring      | 0 (same tick)                        |
| Output driver buffer           | 2–5 ms                               |
| **Total added by software**    | **≤ 10 ms** target, 15 ms max        |

Network listening (client/iOS): 20 ms Opus frame + jitter buffer (2–4 frames adaptive)
→ **60–100 ms** typical over decent WiFi. This matches the "monitoring, not IEM" use
case; do not promise in-ear latency over WiFi.

## CPU budget (server, worst case 128 ch @ 48 kHz)

Per 5 ms tick, per channel: RMS+peak (~240 samples), FD feature update, decimator
accumulate, replay memcpy. Rough target: **≤ 25 % of one performance core** for the
whole 128-ch DSP chain on an M1-class machine. `criterion` benches in
`mictrace-engine/benches` gate this; a bench regression fails CI.

## Memory budget

Replay is the big consumer. Store int16 at native sample rate, **resident in RAM**
(no disk in the audio path, no wear on show-critical SSDs):

- 48 000 Hz × 2 B × 300 s = **28.8 MB per channel**
- × 128 channels = **3.7 GB** → plain heap ring buffers, one per channel, written
  sequentially by the engine tick. Nothing touches disk until the user exports a clip.
- The UI shows current replay RAM usage; the replay window length is configurable
  so smaller machines can trade duration for memory.
- RAM also holds: decimated timeline series (trivial), per-channel DSP state, and the
  FD event capture buffers ([08-fault-detection.md](08-fault-detection.md) §8.10) — up
  to 16 concurrent captures × 65 s × 2 B ≈ 6 MB each at 48 kHz, ~100 MB worst case.

## Configuration & persistence

- **Project file** (`*.mictrace`, SQLite): patch, channels, groups, colors, actor
  profiles, alert thresholds, snapshots, notebook — a relational schema, one table per
  domain entity, rather than a single opaque blob.
- **App settings** (per machine): audio device, buffer size, network port, replay
  window length. Stored in the platform config dir (`directories` crate).
- Server autosaves the project on change (debounced 2 s) and keeps `.bak` rotations.

## Error handling & observability

- `thiserror` for library errors, `anyhow` only at binary edges.
- `tracing` with a ring-buffer subscriber; an in-app diagnostics window shows the last
  N log lines (techs won't run a terminal during a show).
- Panic on RT threads is forbidden by construction (no unwraps in engine crate; deny
  `clippy::unwrap_used` there).

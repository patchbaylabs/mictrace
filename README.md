<p align="center">
  <img src="app-icon.png" alt="mictrace logo" width="120">
</p>

<h1 align="center">mictrace</h1>

<p align="center">
  Open-source wireless-microphone monitoring for live production.
</p>

<p align="center">
  <a href="https://github.com/mictrace/mictrace/actions/workflows/ci.yml"><img src="https://github.com/mictrace/mictrace/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/rust-1.97.0-orange" alt="Rust version">
  <img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License">
</p>

On a musical, opera, or broadcast production, one person is responsible for dozens of
wireless microphones. Failures are gradual and sneaky: a sweated-out lav crackles for
two seconds during a quiet scene, an antenna drops, a battery dies mid-act. The A2/RF
tech needs to hear any channel instantly, see the recent past, and replay the last few
minutes of any mic to confirm a fault — all without touching the FOH console.

mictrace is built for exactly that job.

## Features

- **Multichannel capture** — up to 128 channels from any OS audio device (Dante VSC,
  MADI, USB interfaces) at 44.1/48 kHz
- **Independent listening** — every location solos and mixes channels on its own;
  PFL never affects other listeners
- **Instant Replay** — rolling 5-minute buffer per channel; scrub and replay while
  recording continues
- **Metering** — RMS + peak per channel, peak-hold, clip detection
- **FD detector** — continuous per-channel fault scoring for crackles, dropouts,
  handling noise, and moisture ingress, cross-checked against RF telemetry to tell
  mic-side faults from RF-link problems
- **Mic health tracking** — per-asset fingerprints across shows surface slow failures
  as maintenance advisories
- **LTC** — decode SMPTE linear timecode from any channel, inline and in a resizable
  big window
- **Timeline** — 5-minute scrolling history per channel: level, quality score, RF A/B;
  actor photo and notes
- **Receiver telemetry** — battery, RF A/B, level, and quality from Shure and
  Sennheiser wireless receivers (pluggable)
- **Alerts** — peak, FD, silence, low battery, low RF, with adjustable thresholds per
  channel or group
- **OSC bridge** — third-party show-control tools (a cue engine, QLab/SCS, a Stream
  Deck) can focus a channel and drop cue/note annotations over UDP, no pairing
  required; fired alerts tap back out as `/mictrace/alert/<kind>`. Off by default; see
  [`spec/03-network-protocol.md` §3.8](spec/03-network-protocol.md#38-osc-bridge-external-integrations)
  for the exact message addresses, or Settings→Network's "Messages" reference in-app
- **Mic Check mode, Notebook, channel groups, snapshots, input patch** — the rest of
  the day-to-day A2 toolkit

> [!NOTE]
> mictrace is under active development against the milestones in
> [`spec/07-roadmap.md`](spec/07-roadmap.md). Track current progress in
> [`TODO.md`](TODO.md).

## Product shape

Three deliverables, one codebase:

| Deliverable         | Platforms                | Role                                                             |
| -------------------- | ------------------------ | ----------------------------------------------------------------------------- |
| **mictrace Server** | macOS, Windows, Linux    | Owns the audio interface, captures up to 128 channels, runs detection/replay, serves clients |
| **mictrace Client** | macOS, Windows, Linux    | Same desktop app in client mode: connects over LAN, full UI, independent listening |
| **mictrace Remote** | iOS, iPadOS              | SwiftUI app over the shared Rust core: meters, alerts, mic check, notebook, per-channel listening over WiFi |

A server supports up to 4 simultaneous clients (desktop or iOS) — five monitoring
locations in total.

## Architecture

mictrace is a Cargo workspace. Dependency direction is strict and enforced in CI:

```
engine ← core ← { server, desktop, ffi }
proto  ← core
telemetry ← server
```

| Crate                | Purpose                                                                                     |
| --------------------- | --------------------------------------------------------------------------------------------- |
| `mictrace-engine`     | DSP + ring buffers. No I/O, no UI, no network. Dependency-light, `no_std`-friendly.            |
| `mictrace-proto`      | Wire protocol: message enums, postcard codecs. Dependency-light.                               |
| `mictrace-core`       | Shared app logic: state model, alerts, session, patch, groups, snapshots, notebook.            |
| `mictrace-server`     | Capture (`cpal`), engine host, QUIC server, telemetry pollers.                                 |
| `mictrace-telemetry`  | Wireless receiver integrations (Shure, Sennheiser), pluggable.                                 |
| `mictrace-desktop`    | `egui`/`eframe` app; runs as Server or Client. Binary: `mictrace`.                              |
| `mictrace-ffi`        | UniFFI bindings for iOS (wraps `mictrace-core` + client networking).                            |
| `xtask`               | Repo automation: fixture sync/scaffold/import, FD calibration, synthetic fixture generation.  |

`mictrace-engine` and `mictrace-proto` never transitively depend on heavy crates
(`cpal`, `eframe`, `egui`, `tokio`, `quinn`, `opus`, `mdns-sd`, `rusqlite`, `reqwest`,
…) — CI fails the build if they do, so both stay reusable outside this project.

Networking runs over QUIC (`quinn`) with Opus-encoded audio and mDNS discovery. See
[`spec/`](spec/README.md) for the full design — it is the normative source of truth
for the project; when [`TODO.md`](TODO.md) and `spec/` disagree, the spec wins.

## Getting started

### Prerequisites

- Rust, pinned via [`rust-toolchain.toml`](rust-toolchain.toml) (rustup picks it up
  automatically):
  ```bash
  rustup toolchain install 1.97.0 --component rustfmt --component clippy
  ```
- Linux only, needed for `cpal`:
  ```bash
  sudo apt-get install -y libasound2-dev
  ```

### Build and run

```bash
# Build the whole workspace
cargo build --workspace

# Run the desktop app
cargo run -p mictrace-desktop
```

### Audio fixtures (optional)

Fixture-driven tests (FD detector, LTC decode) pull audio from a separate,
gitignored corpus pinned by [`fixtures.lock`](fixtures.lock):

```bash
cargo xtask fixture sync
```

## Testing

```bash
# Full suite, matches CI
cargo test --workspace

# Single crate
cargo test -p mictrace-engine

# Engine performance budget (128-channel tick must stay under 25% of a 5 ms
# tick's CPU budget — see spec/01-architecture.md)
cargo bench -p mictrace-engine --bench tick

# Format and lint (CI-gated, clippy denies warnings)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

`mictrace-engine`'s hand-rolled atomics in `ring.rs` are additionally checked with
Miri (CI-enforced) and, opt-in locally, Loom:

```bash
cargo +nightly miri test -p mictrace-engine
RUSTFLAGS="--cfg loom" cargo test --release -p mictrace-engine
```

## Design principles

1. **The audio callback is sacred.** No allocation, no locks, no syscalls, no logging
   on the real-time thread. Everything crossing in or out goes through pre-allocated
   lock-free rings.
2. **The server is the source of truth.** Clients render state; they do not compute
   it. Clients edit shared state (notes, mic-check marks) via commands to the server.
3. **Everything user-facing is observable from history.** If an alert fired, the
   timeline shows why, five minutes later.
4. **Degrade gracefully.** An 8-channel USB interface on a laptop works as well as a
   128-channel Dante tower — channel count, buffer sizes, and stream quality all scale.

## Documentation

| Doc                                                | Contents                                                              |
| --------------------------------------------------- | ------------------------------------------------------------------------- |
| [`spec/00-overview.md`](spec/00-overview.md)         | Vision, feature list, goals/non-goals, glossary                       |
| [`spec/01-architecture.md`](spec/01-architecture.md) | Tech stack, workspace layout, threading model, latency budget          |
| [`spec/02-audio-engine.md`](spec/02-audio-engine.md) | Capture, ring buffers, instant replay, meters, FD detector, LTC decode |
| [`spec/03-network-protocol.md`](spec/03-network-protocol.md) | Server/client model, discovery, control protocol, audio streaming |
| [`spec/04-data-model.md`](spec/04-data-model.md)     | Channels, groups, snapshots, actor profiles, notebook, alerts, persistence |
| [`spec/05-desktop-ui.md`](spec/05-desktop-ui.md)     | Windows and views: channel grid, timeline, LTC window, mic check, notebook |
| [`spec/06-ios-remote.md`](spec/06-ios-remote.md)     | iOS remote app: SwiftUI shell, shared Rust core, audio playback         |
| [`spec/07-roadmap.md`](spec/07-roadmap.md)           | Milestones M0–M6 with acceptance criteria                              |
| [`spec/08-fault-detection.md`](spec/08-fault-detection.md) | Failure taxonomy, RF fusion, mic health fingerprints, fixture pipeline |

Agent-facing repo conventions (setup, workflow, code style, PR rules) live in
[`AGENTS.md`](AGENTS.md).

## Trademarks and non-affiliation

mictrace is an independent, community-developed project. It is not affiliated with,
authorized by, sponsored by, or endorsed by Shure, Sennheiser, Audinate (Dante), or any
other manufacturer. Product and company names are trademarks or registered trademarks of
their respective owners, and are used here only to describe interoperability — never to
imply any affiliation or endorsement.

Where mictrace communicates with a manufacturer's receivers, it does so over publicly
documented or independently observed protocols; see
[`crates/mictrace-telemetry/PROVENANCE.md`](crates/mictrace-telemetry/PROVENANCE.md) for
how each integration was derived.

## License

Licensing is split by crate:

- **GPL-3.0-or-later** for the applications: `mictrace-core`, `mictrace-server`,
  `mictrace-telemetry`, `mictrace-desktop`, `mictrace-ffi`, `xtask`, and the iOS app.
- **MIT OR Apache-2.0** for the reusable core crates: `mictrace-engine` and
  `mictrace-proto`, so other audio projects can adopt them with no copyleft strings
  attached.

See [`LICENSE`](LICENSE), [`LICENSE-APACHE`](LICENSE-APACHE), and
[`LICENSE-MIT`](LICENSE-MIT) at the repo root; each crate's `Cargo.toml` `license`
field states which applies.

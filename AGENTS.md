# AGENTS.md

## Project Overview

**mictrace** is an open-source, multiplatform wireless-microphone monitoring tool for
live production (up to 128 channels, server + up to 4 remote clients over LAN). See
`spec/00-overview.md` for the full product vision.

- **Language/runtime**: Rust (stable 1.97.0, pinned in `rust-toolchain.toml`), edition 2021.
- **Desktop UI**: `egui`/`eframe` (immediate mode).
- **iOS**: SwiftUI app (`apps/ios/`, not yet built out) over a shared Rust core via UniFFI.
- **Network**: QUIC (`quinn`), Opus audio codec, mDNS discovery — per `spec/03-network-protocol.md`.
- **Audio I/O**: `cpal` (CoreAudio/WASAPI/ALSA/JACK).

**`spec/` is the normative source of truth.** Read `spec/README.md` for the doc index
before making architectural changes. `TODO.md` is the agent-executable backlog derived
from `spec/` — **when `TODO.md` and `spec/` disagree, the spec wins**; fix `TODO.md` in
the same PR. Work milestones in `TODO.md` in order; each milestone's Gate must pass
before starting the next.

## Repository Layout (Cargo workspace)

```
crates/
  mictrace-engine/     # DSP + ring buffers. No I/O, no UI, no network. Dependency-light,
                       # no_std-friendly. Dual-licensed MIT OR Apache-2.0 (reusable).
  mictrace-proto/      # Wire protocol: message enums, postcard codecs. Dependency-light.
                       # Dual-licensed MIT OR Apache-2.0 (reusable).
  mictrace-core/       # Shared app logic: state model, alerts, session, patch, groups,
                       # snapshots, notebook. No UI deps. Used by server/desktop/iOS.
  mictrace-server/     # Capture (cpal), engine host, QUIC server, telemetry pollers.
  mictrace-telemetry/  # Wireless receiver integrations (Shure, Sennheiser), pluggable.
  mictrace-desktop/    # egui/eframe app; runs as Server or Client. Bin: `mictrace`.
  mictrace-ffi/        # UniFFI bindings for iOS (wraps mictrace-core + client net).
xtask/                 # `cargo xtask` repo automation: fixture sync/scaffold/import,
                       # FD calibration, synthetic fixture generation.
apps/ios/              # Xcode project, links mictrace-ffi via XCFramework (not yet built).
spec/                  # Normative design specification — read this first.
fixtures.lock          # Pins the separate mictrace-fixtures corpus repo (revision + hash).
```

**Dependency direction is strict and enforced in CI** (`dep-direction` job):

```
engine ← core ← { server, desktop, ffi }
proto  ← core
telemetry ← server
```

`mictrace-engine` and `mictrace-proto` must never transitively depend on heavy crates
(`cpal`, `eframe`, `egui`, `glow`, `wgpu`, `winit`, `tokio`, `quinn`, `quinn-proto`,
`opus`, `audiopus`, `mdns-sd`, `rusqlite`, `reqwest`) — CI fails the build if they do.

## Setup Commands

- Install the pinned toolchain (rustup will pick it up automatically from
  `rust-toolchain.toml`): `rustup toolchain install 1.97.0 --component rustfmt --component clippy`
- Linux only, needed for `cpal`: `sudo apt-get install -y libasound2-dev`
- Build the workspace: `cargo build --workspace`
- Fetch the audio fixture corpus (optional, needed for fixture-driven tests):
  `cargo xtask fixture sync`

## Development Workflow

- Run the desktop app: `make dev` (debug build — `cargo run -p mictrace-desktop`; window
  title says "mictrace (debug build)") or `make prod` (release build — `cargo run
  --release -p mictrace-desktop`). Debug builds start noticeably slower at high channel
  counts (`mictrace_engine::replay`'s per-channel ring zero-init only collapses to a fast
  lazy-zeroed allocation when LLVM's optimizer runs) — use `make prod` for anything
  performance-sensitive, e.g. testing near the 128-channel ceiling.
- Check without building: `cargo check --workspace`
- `xtask` subcommands (see `xtask/src/main.rs`):
  - `cargo xtask fixture sync` — fetch `fixtures.lock`'s pinned revision into `.fixtures/`
  - `cargo xtask fixture new <class> <slug>` — scaffold a new fixture (stub)
  - `cargo xtask fixture import <file>` — import a `*.mtfixture` bundle into
    `faults/<class>/NNN-slug/` corpus layout
  - `cargo xtask fixture-gen` — synthesize fixtures at test time (stub)
  - `cargo xtask calibrate [--check]` — sweep the synced corpus, per-class ROC, write
    `crates/mictrace-engine/src/fd_defaults.rs` with corpus-hash provenance; `--check`
    verifies it's reproducible (CI mode) without writing. Skips with a warning (exit 0)
    instead of failing when the corpus isn't configured/synced.

## Testing Instructions

- Run the full test suite (matches CI): `cargo test --workspace`
- Run tests for one crate: `cargo test -p mictrace-engine`
- Run the criterion benchmark that CI gates on (128-channel engine tick, must stay
  under 25% of a 5 ms tick's CPU budget — `spec/01-architecture.md` §CPU budget):
  `cargo bench -p mictrace-engine --bench tick`
- `ring.rs`'s hand-rolled atomics are checked two ways, both required before touching
  that file:
  - `make miri` (CI-enforced). Note the `-- ring` filter CI uses — running the
    whole crate under Miri drags the engine's FD/LTC/calibrate/fixture-gate
    workloads through a MIR-level interpreter and takes hours, for no UB
    coverage `ring.rs`'s own tests don't already give you.
  - `RUSTFLAGS="--cfg loom" cargo test --release -p mictrace-engine --lib ring::loom_tests` (opt-in locally,
    slow state-space exploration, not run in CI)
- Format and lint (both CI-gated, `-D warnings` on clippy):
  ```
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  ```

## Code Style Guidelines

- `thiserror` for library errors; `anyhow` only at binary edges (`spec/01-architecture.md`
  §Error handling).
- `tracing` for logging, feeding an in-app ring-buffer diagnostics window — never `println!`.
- **The audio callback is sacred**: no allocation, no locks, no syscalls, no logging on
  real-time (`cpal` callback) threads. Everything crossing in/out goes through
  pre-allocated lock-free SPSC rings (`crates/mictrace-engine/src/ring.rs`).
- `mictrace-engine` denies `clippy::unwrap_used` / `clippy::expect_used` and forbids
  `unsafe_code` except where isolated for the ring buffers — panics on RT threads are
  not acceptable.
- Keep `mictrace-engine` and `mictrace-proto` free of heavy dependencies (see the list
  above); they're meant to be reusable outside this project.

## Build and Deployment

CI (`.github/workflows/ci.yml`) runs on every push to `main` and every PR, across
Linux/macOS/Windows, with five jobs that must all pass:

1. **test** — `cargo fmt --check`, `cargo clippy --workspace --all-targets -D warnings`,
   `cargo test --workspace` on all three OSes.
2. **dep-direction** — verifies `mictrace-engine`/`mictrace-proto` stay dependency-light.
3. **bench-compare** — `cargo bench -p mictrace-engine --bench tick`; hard-fails over
   the spec CPU-budget ceiling, warns (non-fatal) if >150% of
   `crates/mictrace-engine/benches/baseline_ns.txt`.
4. **calibrate-check** — `cargo xtask calibrate --check`: re-sweeps the corpus
   `fixtures.lock` pins and verifies `crates/mictrace-engine/src/fd_defaults.rs` is
   reproducible from it (spec/08 §8.8's "hand-edited constants are rejected in
   review"). Skips with a warning (exit 0) rather than failing while the corpus is
   unconfigured/unsynced — true today, so this job is green but not yet verifying
   anything.
5. **miri** — `cargo +nightly miri test -p mictrace-engine -- ring` for `ring.rs`
   UB detection (`make miri`; the `-- ring` filter is deliberate — see above).

## Pull Request Guidelines

- Every commit must carry a DCO `Signed-off-by:` trailer (`git commit -s`) — the DCO
  workflow blocks PRs without it. Local clones may have a `prepare-commit-msg` hook
  that adds it automatically; use `-s` explicitly when in doubt (fresh clones, CI).
- One task in `TODO.md` ≈ one PR. Check off the corresponding item with the merge date
  (`[x] (YYYY-MM-DD)`) as part of the PR.
- Every PR touching `mictrace-engine`: no `unwrap`/`expect` (clippy denies these), the
  criterion bench-compare must not regress, and the fixture gate must stay green (once
  it exists).
- If a PR's change contradicts `TODO.md`, update `TODO.md` in the same PR — the spec
  (`spec/`) is the tie-breaker, never `TODO.md`.
- Tasks marked `⛔ HUMAN` in `TODO.md` need a human (hardware, recordings, accounts,
  legal) — skip them and continue with non-dependent tasks, noting blocked ones in the
  PR description.

## Additional Notes

- Licensing is split: GPL-3.0-or-later for the applications (`mictrace-core`,
  `-server`, `-telemetry`, `-desktop`, `-ffi`, `xtask`, iOS app), MIT OR Apache-2.0 dual
  license for the reusable core crates (`mictrace-engine`, `mictrace-proto`). Check
  `license` in a crate's `Cargo.toml` before assuming which applies.
- `mictrace-desktop` embeds DejaVu Sans Mono (`crates/mictrace-desktop/assets/fonts/`,
  installed by `theme::apply`) — the only third-party asset vendored into the tree. Its
  Bitstream Vera / DejaVu licence permits embedding and redistribution but requires the
  notice ship with it, so keep `LICENSE-DejaVu.txt` beside the `.ttf`.
- `cpal::Stream` is `!Send` on macOS — keep streams in a thread-local `Vec` on the
  owning thread, never in an `Arc`.
- Slint/egui model updates from background threads must go through the event loop
  (`invoke_from_event_loop` equivalent); engine↔UI communication uses bounded crossbeam
  channels, drop-oldest for frame data so a slow UI never causes unbounded queueing.
- `.fixtures/` (the audio fixture corpus) is gitignored and fetched on demand via
  `cargo xtask fixture sync`; it lives in a separate `mictrace-fixtures` repo pinned by
  `fixtures.lock`.

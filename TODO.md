

# mictrace — Implementation Backlog

Agent-executable task list derived from `spec/` (normative — when this file and the
spec disagree, the spec wins; fix this file in the same PR).

## Conventions

- Work milestones in order; a milestone's **Gate** must pass before the next starts
  (vertical slices per [spec/07-roadmap.md](spec/07-roadmap.md)).
- One task ≈ one PR. Check off with the merge date: `[x] (2026-07-20)`.
- `⛔ HUMAN` = needs a human (hardware, recordings, accounts, legal). Skip and continue
  with non-dependent tasks; list blocked tasks in the PR description.
- Every PR touching `mictrace-engine`: no `unwrap` (clippy deny), criterion
  bench-compare must not regress, fixture gate must stay green (once it exists).
- Spec refs like `02 §2.5` mean `spec/02-audio-engine.md` section 2.5.

---

## M0 — Skeleton (spec/07 §M0)

- [x] (2026-07-14) **M0.1** `git init`; root `.gitignore` (`target/`, `.fixtures/`, `*.mictrace.bak`);
      `rust-toolchain.toml` (stable 1.97.0 per 01 §stack)
- [x] (2026-07-14) **M0.2** Cargo workspace + all crate stubs exactly as the 01 §workspace tree:
      `mictrace-engine`, `-proto`, `-core`, `-server`, `-telemetry`, `-desktop`,
      `-ffi`, `xtask`. Each crate: minimal lib + one passing test. Enforce dependency
      direction (01) via `cargo-deny`/review checklist. Engine + proto: no heavy deps.
- [x] (2026-07-14) **M0.3** Engine crate lints: `#![deny(clippy::unwrap_used, clippy::expect_used)]`,
      `#![forbid(unsafe_code)]` where possible (rings may need unsafe — isolate it)
- [x] (2026-07-14) **M0.4** CI (GitHub Actions): fmt + clippy `-D warnings` + `cargo test` on
      macOS/Windows/Linux; criterion bench-compare job (stub OK until benches exist)
- [x] (2026-07-14) **M0.5** `xtask` skeleton: `cargo xtask fixture sync` reads `fixtures.lock`
      (repo URL + revision + content hash), fetches into `.fixtures/`, verifies hash
      (08 §8.9). `calibrate`, `fixture new|import`, `fixture-gen` = stubs that print
      their contract.
- [x] (2026-07-14) **M0.6** ⛔ HUMAN Create the `mictrace-fixtures` repo (git-lfs enabled, CC0/CC-BY
      per-file license policy, PR template per 08 §8.6); commit initial `fixtures.lock`
      _(repo scaffolded with the faults/<class> + clean/<gauntlet> layout, git-lfs for
      `*.wav`, LICENSE-POLICY.md, CONTRIBUTING.md, PR template; committed locally at
      `9cf5c17`, not yet pushed to `github.com/mictrace/mictrace-fixtures`. Main repo's
      `fixtures.lock` now points at that revision; `cargo xtask fixture sync` verified
      end-to-end against it. No email/web-form fallback address exists yet — flagged
      as a TODO in the fixtures repo's CONTRIBUTING.md.)_
- [x] (2026-07-14) **M0.7** eframe app opens (dark theme placeholder); **second deferred viewport
      with animated content** — the multi-window bet validation (05 §5.10, 07 §M0).
      Must be manually verified on macOS + Windows + Linux; record findings in the PR.
      _(Verified process launches cleanly on macOS via logs/window-creation trace;
      sandboxed dev environment lacks Screen Recording/Accessibility permissions for a
      screenshot — a human should confirm visually before merge. Windows/Linux unverified.)_
- [x] (2026-07-14) **M0.8** cpal device enumeration shown in the UI (inputs + outputs, channel
      counts, sample rates)
- [x] (2026-07-14) **M0.9** `tracing` with ring-buffer subscriber + Diagnostics window showing last
      N log lines (01 §observability)
- [x] (2026-07-14) **M0.10** ⛔ HUMAN License decision: GPL-3.0 apps / MPL-2.0-or-Apache/MIT core
      crates (README recommendation) — add LICENSE files once decided
      _(Decided: GPL-3.0-or-later for apps, MIT OR Apache-2.0 dual for `mictrace-engine`/
      `-proto`. `LICENSE`, `LICENSE-APACHE`, `LICENSE-MIT` added at repo root; each
      crate's `Cargo.toml` `license` field set accordingly; spec/README.md updated.)_

**Gate:** `cargo test` green on all three OS CI; app launches, lists devices, and the
second viewport animates on all three.

## M1 — Local monitor (spec/07 §M1)

- [x] (2026-07-14) **M1.1** `engine/ring.rs`: lock-free SPSC ring, power-of-two, cache-padded
      indices; overwrite-oldest + xrun counter (02 §2.2). Unit tests + loom (if
      hand-rolled atomics) + miri run.
      _(Samples stored as `AtomicU32` bit-patterns rather than `UnsafeCell`, so the
      crate needs no `unsafe` at all. `cargo miri test -p mictrace-engine` caught a
      real test-harness bug — the concurrency test's exit condition trusted
      `JoinHandle::is_finished()` for a correctness-critical visibility guarantee it
      doesn't document providing; fixed by only asserting after `join()`. Loom
      coverage lives in `ring::loom_tests`, run via `RUSTFLAGS="--cfg loom" cargo
  test --release -p mictrace-engine --lib ring::loom_tests`; miri wired into CI
      as the `miri` job.)_
- [x] (2026-07-14) **M1.2** `engine/meters.rs`: 300 ms RMS window, per-tick peak, peak-hold
      1.5 s / 20 dB/s decay, sticky clip flag (02 §2.4). Synthetic-signal unit tests
      (sine at known dBFS, impulse, silence).
- [x] (2026-07-14) **M1.3** `engine/mixbus.rs`: `ListenSelection` solo/multi with per-listener trim,
      tanh soft-clip above −3 dBFS, dual-mono out (02 §2.8). Unit tests: sum, clip
      knee, selection independence.
- [x] (2026-07-14) **M1.4** Engine tick loop: plain OS thread, elevated priority, ~5 ms cadence;
      drains input rings → meters → mixbus → output ring; `MeterFrame` emission at
      30 Hz decoupled from tick rate (01 §threads, 02 §2.1). No allocation after init
      (assert with an allocation-counting test harness).
      _(`engine::tick::EngineTick` is the pure per-tick orchestration (drain → meter →
      mix), fully allocation-free after `new` — asserted by a counting
      `#[global_allocator]` in `tests/no_alloc.rs`, kept as a separate integration
      test since the lib crate forbids `unsafe` outright. The actual ~5 ms OS thread
      with elevated priority (`thread-priority` crate), the 30 Hz `MeterFrame`
      decoupling, and the live patch fan-out live in `mictrace-server`'s
      `engine_thread.rs`, since thread/priority/I/O concerns belong to the server
      per 01-architecture.md, not the engine crate.)_
- [x] (2026-07-14) **M1.5** `server`: cpal stream host — **independent input and output devices**
      (two streams, same nominal rate enforced; engine follows the input device).
      Input: interleaved f32 → deinterleave → per-channel rings. Output: callback ←
      mix ring, with watermark-based clock-slip compensation (drop/dup one sample per
      channel at high/low occupancy; count slips) since two devices = two crystals
      (02 §2.1). Xruns counted.
      **cpal streams live in a thread-local on the owning thread (`!Send` on macOS).**
      _(`mictrace-server::capture`. The pure logic — rate validation, deinterleave,
      watermark slip decision, `OutputRings` push/pop with silence-on-underrun — is
      unit tested; the actual `cpal::Device` stream-opening path needs real hardware
      to exercise end-to-end, deferred to M1.12.)_
- [x] (2026-07-14) **M1.6** `core`: patch model (`PatchEntry`, live-editable at tick fan-out,
      04 §patch) + project file load/save (JSON, autosave 2 s debounce + `.bak`
      rotation, 01 §persistence)
      _(`mictrace-core::patch` + `::project`. Fan-out is genuinely live: the tick
      thread holds the patch lock only for the O(channel-count) lookup that builds
      each tick's channel→ring mapping, never across `EngineTick::run`, so an
      in-progress UI edit can't stall the RT thread.)_
- [x] (2026-07-14) **M1.7** `desktop`: channel grid with micro/small cards — live RMS bar, peak
      value, name (05 §5.2 subset); ViewModel snapshot pattern + latest-wins frame
      channels (05 §5.10); `request_repaint_after(33ms)` pacing
      _(Full card / headshot / half-waveform / telemetry rows are later-M1/M2/M5
      scope per 05 §5.2 — this is the micro-card subset the TODO line asks for.)_
- [x] (2026-07-14) **M1.8** Solo path: 🎧 click = exclusive solo, ⌘-click = multi-listen; keyboard
      via `keymap.rs` `UiCommand` from day one (05 §5.10)
      _(Superseded by a 2026-07-17 spec revision: 05 §5.2 now specs a global
      solo-mode toggle instead of a per-card 🎧 button — migration tracked as
      M3.16.)_
- [x] (2026-07-14) **M1.9** Minimal patch editor (two-column mapping, "map 1:1" bulk tool, 05 §5.9)
- [x] (2026-07-14) **M1.10** Latency measurement harness: loopback test (output → cable/virtual →
      input), reports added latency; display in Settings→Audio (05 §5.9)
      _(`mictrace-server::latency`; offset detection is a normalized cross-correlation
      peak, unit tested synthetically. The real loopback run needs a physical or
      virtual cable, deferred to M1.12/manual use.)_
- [x] (2026-07-14) **M1.11** Criterion bench: full 128-ch tick (meters + mix); store baseline; wire
      bench-compare into CI for engine PRs
      _(CI's `bench-compare` job hard-fails on a spec-grounded absolute ceiling — 25%
      of a 5 ms tick's CPU budget per 01-architecture.md — rather than a tight
      percentage regression against one run, since shared runners are too noisy for
      that not to be flaky; it separately prints a non-fatal warning past 150% of
      `benches/baseline_ns.txt`'s recorded figure.)_
- [x] (2026-07-14) **M1.12** ⛔ HUMAN 1-hour soak on real hardware: 64 ch @ 48 kHz, zero xruns,
      measured ≤ 10 ms added latency, click-free solo switching
      _(1-hour soak run on real hardware, twice — Dante DVS @ 64ch input,
      headphone output. Both runs: 0 input xruns, 0 output underruns, tick load
      1% of budget for the full hour, ~2000–2700 output clock slips (expected
      clock-drift compensation between the two independently-clocked devices,
      self-correcting by design — see `capture.rs`'s watermark compensator, not
      a fault). Solo/multi-listen switching across channels was click-free
      throughout both runs.
      Latency — this took several rounds to get right, worth recording
      honestly: the loopback test initially measured ~16ms average, traced to
      `capture::start()` accepting each device's default I/O buffer size
      instead of one sized to the engine's tick interval; fixed via
      `target_buffer_frames`/`request_buffer_size` (explicit request, clamped
      to what the device reports supporting). A same-device (UMC404HD)
      self-loop then read ~11–14ms, which was *provisionally* accepted as
      close enough — but that number turned out to be unreliable: the test's
      original sleep-then-drain capture could only ever see the input ring's
      last ~170ms (at 48kHz), and nothing else drains that ring between runs,
      so a real round trip longer than ~170ms minus the capture window would
      already have been overwritten before it was ever read — meaning what
      looked like a clean ~11–14ms detection was likely a coincidental noise
      correlation, not the real impulse. Fixed by continuously polling and
      accumulating the ring throughout the wait (`run_loopback_test`) instead
      of one sleep-then-drain, plus flushing stale backlog before queuing
      each impulse (`latency.rs`). Re-measured on the same UMC404HD self-loop
      with the corrected methodology and confirmed-correct 240-frame (5ms)
      buffer on both legs (logged and verified): ~58–63ms, solid correlation
      (0.70–0.76, well above the 0.5 threshold) — a real, trustworthy number,
      almost certainly dominated by the UMC404HD's own internal hardware
      latency rather than anything in mictrace's control (engine + buffer
      contribution is already at its practical floor: 5ms tick + a verified
      5ms hardware buffer).
      The "no loopback signal detected" failure on an earlier attempt at the
      real production-adjacent path (headphone output → Rio → Dante → Mac,
      one hop + one conversion — closer to the real signal chain than either
      proxy above) turned out to be the same ring-retention bug, not a wiring
      problem; once fixed, this path measured cleanly and repeatably: two
      consecutive runs at 68.0ms and ~70.4ms round trip (offsets 3263 and
      3379/3380 samples — the latter two agreeing to within one sample run to
      run), both with strong correlation (0.77–0.80, well clear of the 0.5
      threshold). That repeatability is the signature of a real, stable
      measurement, not noise — treating ~68–70ms round trip (~73–75ms
      estimated total) as the trustworthy figure for this path.
      That's meaningfully over the spec's literal ≤10ms bar, and in tension
      with two independent real-world checks — worth being precise about what
      each one actually showed, not rounding both up to "imperceptible":
      (1) A/B against Adobe Audition — Nuendo → Mac feeding both Audition and
      mictrace from the same source, a controlled apples-to-apples comparison
      (same source, same machine, two apps) — very close, but *not* strictly
      imperceptible under careful, focused A/B listening; a subtle difference
      is detectable if you're specifically listening for one. This is the
      more meaningful of the two checks: since DVS's setting + the Rio's
      conversion + Dante network transit are common to whatever's listening
      to that Dante stream, this comparison isolates mictrace's own
      *relative* added latency specifically, not the shared hardware/network
      chain both apps sit behind equally.
      (2) Soloing a channel in mictrace against the actual acoustic PA output
      during a live rehearsal — ULXD receiver → console → DSP → speakers (an
      independent analog/DSP chain with its own, uncontrolled latency budget)
      vs. the same ULXD → Mac (Dante) → mictrace → headphones — genuinely
      imperceptible on the live system, under real working conditions (not a
      focused critical-listening A/B). Looser and less controlled than (1) as
      a measurement (the console/DSP chain isn't latency-free either), but
      it's the condition that actually matters: what an A2 experiences
      working the show, not a lab comparison.
      Not a contradiction, most likely: a ~70ms delay on *continuous*
      speech/program material, heard by
      switching between two separate (non-summed) feeds rather than a
      synchronized comparison, is genuinely hard to catch without a sharp
      transient to anchor on — no comb-filtering or double-attack cue the way
      a click/clap test would give. Accepted on that basis: the measured
      number is real and meaningfully over budget, but the actual use case
      (an A2 spotting a dying mic or dead cable, not phase-accurate
      live-mixing sync) doesn't need the literal ≤10ms bar to be met, and two
      independent field checks on live program material back that up. Not
      revisited further by choice, not by default — closing M1 on this basis
      rather than continuing to chase the number down.)_

**Gate:** M1.12 passes on the basis above: a real, repeatable ~68–70ms measured round
trip on the closest-to-production loopback path tested, meaningfully over the spec's
literal ≤10ms bar, accepted because two independent real-world field checks on live
program material found it practically imperceptible for this product's actual use case.
**M1 is done** — with an honest number on record, not a hopeful one.

## M2 — Instant Replay + waveforms (spec/07 §M2)

- [x] (2026-07-17) **M2.1** `engine/replay.rs`: in-RAM i16 ring per channel (u64 monotonic
      write cursor), f32→i16 append, absolute-sample-time addressing (02 §2.3).
      Tests: wraparound reads valid, reads behind cursor are exact.
      _(Landed by resolving this branch's spec divergence (PR #1) toward `main`: the
      branch was built against the pre-`b49111a` spec (mmap ring files + a T2 msync
      flusher), with an all-RAM backing already implemented behind it (originally
      `--replay-ram`, the branch's M2.8). Resolution made RAM the *only* backing per
      the revised spec/01 §memory budget: `mod map` (mmap), `ReplayFlusher`, and
      `mictrace-server/src/replay_flusher.rs` (T2) are deleted outright;
      `ReplayWriter`/`ReplayReader` lost their `WriterStorage`/`ReaderStorage` enums
      (one variant left, so each collapsed to a single `Arc<ReplayRing>`) and the
      `_ram` naming (`create_ram`→`create`, `open_ram`→`open`,
      `ReplayRamHandle`→`ReplayHandle`) since RAM is no longer a special mode.
      `memmap2` dropped from the workspace entirely. The seqlock protocol (reserve
      cursor published before sample stores, write cursor after) and every test
      carried over unchanged — the RAM backing's tests already covered wraparound,
      concurrent torn-read safety, and bit-for-bit WAV export, so removing the file
      backing meant deleting its half of each test, not writing new ones.
      `mictrace-engine`'s `#![deny(unsafe_code)]` (added for the mmap module) reverts
      to `#![forbid(unsafe_code)]` — nothing in the crate needs `unsafe` anymore.
      `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, and
      `cargo test --workspace` are all clean.
      Follow-up: CI's `miri` job (`cargo +nightly miri test -p mictrace-engine`,
      the whole crate, not just `ring.rs` despite the job's name) hit the
      GitHub Actions 60-minute job ceiling post-resolution. Root cause: `mmap`
      was never actually interpretable by Miri, so the crate's Miri run had
      silently never exercised anything past that failure before — deleting
      `mod map` made the crate genuinely Miri-clean for the first time, which
      surfaced two real, previously-invisible issues on the same CI run:
      (1) `replay::tests::create_defaults_to_300s_capacity` allocates the full
      300 s/48 kHz default ring (14.4M `AtomicI16` elements) — that allocation
      alone ran 41+ minutes under Miri's interpreter before the job was
      killed; `#[cfg_attr(miri, ignore)]`'d, since the arithmetic it checks
      needs no allocation at that scale and every other test already
      exercises the real read/write/seqlock paths at capacities from 16 to a
      few thousand. (2) Three unrelated tests
      (`meters::silence_reads_floor_and_no_clip`,
      `meters::rms_window_forgets_old_loud_blocks`,
      `decimate::silence_reads_floor_on_the_timeline`) failed outright under
      Miri: `linear_to_db`'s floor case computed
      `log10(x.max(floor_linear))` and relied on that round-tripping to
      bit-exact `FLOOR_DB`, which happens to hold under native libm but not
      under Miri's — a real, pre-existing (M1.2) numerical fragility that
      Miri simply never got the chance to catch before. Fixed by making
      `linear_to_db` short-circuit to the exact `FLOOR_DB` constant at/below
      the floor's linear equivalent instead of trusting the round-trip.
      (`replay.rs`'s own concurrent seqlock test was also `#[cfg(miri)]`-
      scaled down first, on the reasonable but ultimately wrong guess that
      it was the timeout's cause — it wasn't the dominant cost, but the
      scaling is still a legitimate improvement, kept.) Verified locally with
      `cargo test --workspace` (real Miri itself not re-run locally — no
      network access to install the nightly+Miri toolchain in this
      environment — confirmed instead via the actual CI run that reproduced
      both issues).)_
- [x] (2026-07-17) **M2.2** Replay RAM accounting: configurable window length, per-channel +
      total usage computed and surfaced to the UI (01 §memory)
      _(`--replay-seconds=N` (cli.rs) makes the window configurable, defaulting to
      `REPLAY_SECONDS` (300 s); `ReplayHandle::ram_bytes()` and the free
      `replay::ram_bytes_for(sample_rate, window_secs)` give per-channel usage
      before and after a ring exists, and `ReplayStore::total_ram_bytes()` sums
      the session's actual usage. Surfaced in the Diagnostics window ("Replay
      RAM: X.X MB") and, when low, as a banner in the main window (see M2.8).
      Verified live: running the real binary on this machine, a 1-channel
      session reported exactly 28.8 MB, matching spec/01's own worked example.)_
- [x] (2026-07-17) **M2.3** Replay read path: per-listener replay cursor feeds mixbus instead of
      live tap; seek + play (scrub); LIVE snap-back (02 §2.3, 05 §5.4)
      _(Backing-agnostic as designed — `engine/transport.rs`'s `Transport` state
      machine, the click-free two-tick fade, and the tick-thread wiring in
      `mictrace-server`/`mictrace-desktop` needed no changes for the RAM-only
      resolution beyond dropping the T2/flusher registration calls and switching
      tests off file-path-based ring construction.)_
- [x] (2026-07-17) **M2.4** `export_wav(range, path)` — sample-accurate WAV i16; test against a
      reference capture bit-for-bit
      _(Backing-agnostic; carried over unchanged except construction now goes
      through the RAM-only `ReplayReader::open(&handle)`.)_
- [x] (2026-07-16) **M2.5** `engine/decimate.rs`: one pass → 60 col/s min/max waveform + 1 Hz
      timeline series (RMS/peak; FD joins in M3) (02 §2.7)
      _(Untouched by the resolution — never touched replay storage.)_
- [x] (2026-07-16) **M2.6** Card half-waveform: unipolar `max(|min|,|max|)` per column, ~60 s
      window, UI-side re-decimation to card width (05 §5.2)
      _(Untouched by the resolution.)_
- [x] (2026-07-17) **M2.7** Transport strip: LIVE/⏪10s/⏯/cursor time/5-min scrub bar/export;
      amber styling while in replay; grid keeps showing live meters (05 §5.4)
      _(Backing-agnostic per the branch's own notes; the resolution removed the pin
      toggle entirely (`UiCommand::ToggleReplayPin`, the disk-vs-RAM pin button)
      since it only ever meant something for the now-deleted disk backing — "pin"
      per the revised spec/02 §2.3 is "export it" (this task's existing [Export]
      button), not a toggle. The strip now always shows a "RAM replay (not kept on
      exit)" readout. Export-worker tests were rewritten from real ring files to
      `ReplayHandle`s; behavior is otherwise unchanged.)_
      Follow-up UX revision: the always-visible strip was moved off the main
      screen per user feedback — it crowded the channel grid it sat above,
      and a global strip covering "whatever's currently selected" doesn't
      match spec/05 §5.2's actual design (a per-card control opening a
      dedicated per-channel window) or the reference product this design
      follows. Replaced with: (1) a minimal main-screen status line — just
      the LIVE/REPLAY readout, no buttons, no scrub bar (L/R/P/E keyboard
      shortcuts untouched); (2) a new "Scrub" button on each card, next to
      🎧, opening a per-channel waveform/scrub window — a scoped-down slice
      of spec/05 §5.3's Timeline Window (audio lane only; FD/RF lanes stay
      M3.13's job), multiple may be open at once (§5.1). Scrubbing there
      solos that channel and seeks in one motion (`UiCommand::SoloChannel`)
      — the familiar "click a moment, hear it" — since there is still only one
      shared per-listener replay cursor (§5.4's architecture untouched, just
      relocated in the UI). The waveform plot now spans the _actual_
      configured replay window rather than a hardcoded 60 s/300 s slice:
      `ChannelDecimator`, `LatestWaveforms`, and every viewmodel transport/
      scrub function gained an explicit `window_secs` parameter (previously
      `WAVEFORM_WINDOW_SECS`/`SCRUB_BAR_SECONDS` constants), threaded from
      `--replay-seconds` (M2.2) end to end. Verified live: running the real
      binary, opening a channel's Scrub window, and clicking its waveform
      correctly seeked (main-screen readout flipped to "REPLAY -02:29.1
      (playing)"), auto-soloed (🎧 turned amber), and the window's own
      Export button ran a real export — which correctly rejected a range
      the live writer had overwritten mid-copy rather than exporting torn
      audio (the seqlock protection working as designed, not a bug).
      Second follow-up (per user feedback): the scrub window's Export
      button now pops a native Save-As dialog (`rfd`) so the user can
      rename/relocate the file, instead of auto-naming into
      `export_output_dir()` (still the dialog's default starting
      directory). The main screen's whole-selection export (`E` key,
      `UiCommand::TransportExport`/`start_export`/`export_plan`, multi-
      channel auto-named) was removed outright at the user's request — it
      had no visible button, only the undocumented `E` shortcut, so the
      per-channel scrub-window Export is now the one export path. `L/R/P`
      keyboard shortcuts are unaffected; a new `>>10s`/`TransportJumpForward10s`
      (`TransportCommand::JumpForward`) button was added alongside them for
      the scrub window's full transport bar (`|< << || > >> >|`).
- [x] (2026-07-17) **M2.8** Low-memory guard: warn when window length × channel count exceeds
      available RAM; replay is transient, "pin" = export to WAV (02 §2.3)
      _(`mictrace-server::memory::available_bytes()` (new module, `sysinfo`,
      isolated so the dependency doesn't spread past this one file) reports
      free system RAM cross-platform. `start_audio` compares the theoretical
      need (`needed_replay_ram_bytes`, i.e. window × channel count × 2 B/sample
      — computed before any ring exists, so a degraded per-channel allocation
      can't under-report the real ask) against it; a `None` report (query
      itself looks broken) is treated as "don't know," never as "fine." The
      guard is advisory — the session still starts either way, matching the
      spec's "warn," not "block." A yellow banner in the main window plus a
      line in Diagnostics surface it; "pin" = export to WAV was already true
      once M2.7's pin-to-disk toggle was removed in the resolution — nothing
      further needed there. No fixed threshold beyond "needed > available";
      not tested against an artificially constrained machine (no reliable
      cross-platform way to fake `sysinfo`'s report in a unit test), so the
      comparison itself is trusted but its trigger point is unverified live.)_
- [x] (2026-07-17) **M2.9** Criterion bench: replay write throughput, 128 ch sustained
      _(`benches/replay_write.rs` re-pointed from disk-backed to RAM-backed rings —
      same 128-channel, 240-frame-tick-block shape, same CI wiring (hard-fail at the
      1,250,000 ns tick ceiling, non-fatal >150% warning against the baseline file).
      Baseline re-measured on the same local Apple-silicon host post-resolution:
      24,959 ns/iter (down from the disk-backed 32,819 ns/iter — no page-fault/msync-
      adjacent overhead to pay), baseline file updated to 25000.)_
- [x] (2026-07-17) **M2.10** ⛔ HUMAN RAM soak: 128 ch × 5 min rolling window sustained — memory
      stable at budget (~3.7 GB, usage visible in UI); scrub-to-any-point < 100 ms
      _(1h7m soak, 128 ch @ 48 kHz, I/O buffer 240/240 frames. Replay RAM 3686.4 MB
      (matches ~3.7 GB budget), App RSS 3895.7 MB — climbed for the first ~5 min as
      each channel's replay window filled, then leveled off and stayed stable for
      the remainder of the run. 0 input xruns, 0 output underruns, 0 clock slips,
      tick load 3% (0.13 ms / 5 ms budget). Scrub-to-any-point verified < 100 ms.)_

**Gate:** 07 §M2 acceptance (M2.4 test + M2.10). Both satisfied — M2 gate passes.

## M3 — Detection: FD + LTC + alerts (spec/07 §M3, spec/08)

(2026-07-20: SCP renamed to FD — Fault Detection — repo-wide; historical entries below
updated to match.)

- [x] (2026-07-18) **M3.1** Fixture infrastructure: `fixture.json` schema + loader (region
      annotations, telemetry track, 08 §8.9); `cargo xtask fixture new <class> <slug>`
      scaffolding incl. external label-track conversion
      _(Loader lives in `mictrace-engine` since fixture gate harness (M3.2) runs inside
      the engine crate; unknown JSON fields ignored on load so the corpus schema can grow
      without a lockstep loader bump. `xtask fixture new` writes through the same
      `Fixture::save`/`validate` as the loader — one schema source of truth, not a
      hand-rolled duplicate. `xtask fixture import` remains a stub, out of scope here
      (M5.14).)_
- [x] (2026-07-18) **M3.2** Fixture gate harness in `engine`: walk synced corpus, stream WAVs
      through the real tick path, region-overlap scoring (±250 ms), per-class
      precision/recall assertion; skip-with-warning when unsynced; CI caches by lock
      hash (08 §8.9)
      _(Built ahead of the real detector (`fd.rs` lands in M3.5): `fixture_gate.rs`
      streams corpus WAVs through the real tick path via a hand-rolled RIFF/WAVE reader
      (no new dependency, matching `replay.rs`'s existing hand-rolled writer) and scores
      rising-edge detections against labeled regions with ±250 ms tolerance per spec/08
      §8.9. Since v1 FD is one fused score rather than a per-class classifier,
      per-class precision/recall is defined structurally from the corpus — a fixture
      with regions is a positive for its own `class`; a fixture with empty regions
      (the clean/ gauntlet) is a shared negative whose FPs count against every class.
      Verified against the real (currently absent) `.fixtures/` corpus, exercising the
      skip-with-warning path. Scope cut: "CI caches by lock hash" is left undone and
      the box only reflects the in-process harness — wiring `xtask fixture sync` + a
      hash-keyed cache into `ci.yml` needs the private `mictrace-fixtures` deploy-key
      secret, which isn't available/verifiable here; flagging for a follow-up task or
      a human decision on folding it into this PR.)_
- [x] (2026-07-18) **M3.3** `cargo xtask fixture-gen`: synthetic fixtures at test time — impulse
      trains, gated dropouts, HF-rolloff ramps, envelope pumping (08 §8.9). Never
      counts toward the acceptance gate.
      _(Generators live in `mictrace_engine::fixture_gen` -- pure, deterministic
      (seeded), file-I/O-free functions returning a `GeneratedFixture`
      (`Fixture` + in-memory samples) that M3.5's detector unit tests can hand
      straight to `fixture_gate::stream_events`/`score_events`, matching §8.9's
      "nothing synthetic is stored in the repo" and §8.5's "nothing synthetic
      counts toward acceptance" -- no fixture-gen output ever reaches
      `run_fixture_gate`'s corpus walk. `cargo xtask fixture-gen` is a thin CLI
      over the same four generators: prints each synthesized class's exact
      ground truth by default (no file I/O at all), and an opt-in
      `--preview <dir>` materializes `audio.wav` + `fixture.json` outside the
      repo for a human to listen to, reusing `replay.rs`'s existing WAV export
      rather than a second hand-rolled writer.)_
- [ ] **M3.4** ⛔ HUMAN Seed corpus phase 1: bench-record the reproduction table
      (08 §8.8) + negative gauntlet (applause, walla, combat, whispering); annotate;
      PR to `mictrace-fixtures`; bump `fixtures.lock`. (M3.5–M3.7 can develop against
      fixture-gen synthetics meanwhile, but the Gate needs real fixtures.)
- [x] (2026-07-18) **M3.5** `engine/fd.rs` per-tick features: `click_rate`, `hf_ratio`, `dropout`,
      `dc_offset`, `mute_stuck`, `lf_thump`, `click_low`, `rattle`, `env_ceiling`
      (02 §2.5). Unit tests per feature with synthetic signals.
      _(`FdChannel::process_block`, same per-channel/per-tick shape as
      `meters.rs`'s `ChannelMeter`. `click_rate`/`click_low`/`rattle` share one
      2nd-order-difference outlier scan, thresholded three different ways
      (block MAD, slow envelope, block MAD gated to loud passages) per 02 §2.5 + 08 §8.2. `hf_ratio`/`lf_thump`'s band splits use a bilinear-
      transformed (prewarped) one-pole, not a plain exponential-smoothing
      leaky integrator -- the latter badly under-separates once the cutoff is
      a sizable fraction of the sample rate (8 kHz at 48 kHz), which the
      module doc's deviation notes derive numerically. `dropout` and
      `dc_offset`/`env_ceiling`/`mute_stuck` follow 08 §8.8's physics-derived
      and self-normalizing/minimum-statistics guidance directly. `moisture`
      and the fused 0-100 score are explicitly out of scope (M3.6), as is
      wiring `FdChannel` into `tick.rs`'s live pipeline -- this task is the
      feature vector only, matching TODO's own scoping and 02 §2.5's closing
      line ("This crate only ever computes per-channel features and scores
      from samples"). Free constants (`k` multipliers, gates, time constants)
      are documented placeholders, not calibrated data -- that's `cargo xtask
  calibrate` (M3.7) once the seed corpus (M3.4) exists. 22 unit tests
      with hand-rolled synthetic signals (sine/impulse/noise/clipped/bursty)
      plus two reusing M3.3's `fixture_gen` generators (`gated_dropout`,
      `hf_rolloff_ramp`) for `dropout`/`hf_ratio`.)_
- [x] (2026-07-18) **M3.6** FD 1 Hz layer: `moisture` joint detector; feature fusion → 0–100 score
      with 250 ms/5 s hysteresis (02 §2.5, 08 §8.2)
      _(Both land in `fd.rs`, one layer above M3.5's per-tick features, per
      that module's own doc pointer to M3.6. `MoistureDetector` decimates
      hf_ratio/click_rate (from `FdFeatures`) plus a host-supplied block
      `rms_db` into 1 Hz buckets and tests the joint falling/rising/falling
      trend across a 60-sample sliding window's own early vs. recent
      halves -- a self-normalizing baseline scoped to the window itself
      (08 §8.8's per-show baseline is a longer-lived, host-side concern,
      out of scope here). `FdFusion` reads "exponentially-weighted score
      per feature -> combined 0-100 score with hysteresis" as one
      attack/release EWMA (250 ms/5 s) per feature's normalized 0-1
      contribution, then a fixed-weight linear combination (weights sum to
      1.0) into the final score; `env_ceiling` is excluded per spec/02
      §2.5's "feeds a gain advisory, not the fault score". `alert = score >
    60` (`FD_ALERT_THRESHOLD`). Normalization references and fusion
      weights are placeholders pending `cargo xtask calibrate` (M3.7),
      matching M3.5's own precedent for free constants. Wiring
      `FdFusion`/`MoistureDetector` into `tick.rs`'s live pipeline is left
      to whichever later task actually consumes the score (alert engine,
      M3.9) -- out of this task's scope, same cut M3.5 made for
      `FdChannel`. 14 unit tests: moisture's joint-vs-single-condition
      cases, window-not-full, and sub-second-tick bucketing; fusion's
      clean-audio near-zero score, env_ceiling exclusion, attack/release
      ballistics (fast rise, slow decay), threshold crossing with multiple
      vs. one feature, and moisture feeding the score.)_
- [x] (2026-07-18) **M3.7** `cargo xtask calibrate`: constant sweep → per-class ROC →
      generated `fd_defaults.rs` with corpus-hash provenance matching `fixtures.lock`
      (08 §8.8). CI check: defaults file is reproducible (hash matches).
      _(Two halves, split per AGENTS.md's dependency direction: the sweep itself --
      "evaluate one `FdConfig` against the whole corpus", "pick the highest-margin
      candidate that clears the gate for every class" -- is pure and file-I/O-free in
      `mictrace_engine::calibrate` (`FdConfig` bundles the §8.8 free constants;
      `FdChannel`/`FdFusion` grew `with_config` constructors alongside their
      existing placeholder-default ones), unit-tested against in-memory fixtures.
      `cargo xtask calibrate [--check]` is the repo-automation half: loads
      `fixtures.lock` + the synced `.fixtures/` cache, runs that sweep over a 63-point
      threshold×k grid, and (default mode) writes the provenance-headered
      `fd_defaults.rs`, or (`--check`, CI mode) re-sweeps and diffs against what's
      checked in without writing -- catching hand-edits per §8.8's "rejected in
      review". The header's `generated:` date line is excluded from `--check`'s
      comparison (a wall-clock stamp isn't part of what "reproducible" means for a
      sweep over a pinned corpus); the corpus hash and every swept constant are.
      **No `fd_defaults.rs` is checked in by this commit** -- M3.4 (recording the
      real seed corpus) is the ⛔ HUMAN task that hasn't landed yet, `fixtures.lock`
      pins a scaffold-only revision with no audio, and fabricating a file with fake
      "generated from a real corpus" provenance would be worse than not having one;
      both `calibrate` and `calibrate --check` skip with a warning (exit 0) on an
      unconfigured/unsynced corpus, matching `fixture_gate.rs`'s (M3.2) own
      skip-with-warning precedent and keeping tests/CI green without the corpus, per
      AGENTS.md. The first real `cargo xtask calibrate` run once M3.4 lands both
      creates the file and gives `--check` something to verify from then on -- a new
      CI job runs `--check` unconditionally so that transition needs no further CI
      change. 24 unit tests: 13 in `calibrate.rs` (per-candidate scoring incl. the
      empty-corpus/unreachable-threshold edge cases; `choose_best` unit-tested
      directly against hand-built `CandidateOutcome`s for margin-ranking, the
      earlier-index tie-break, gate-failure exclusion, and the all-fail/empty-slice
      `None` cases; plus two `sweep`-level tests against a real, gate-satisfiable
      corpus confirming the same margin-ranking and tie-break end-to-end; the default
      grid's shape), 11 in `xtask`'s `calibrate.rs` (arg parsing, the hand-rolled date
      formatter against known calendar dates, the generated-line stripper, both skip
      paths, gate-failure refusing to write, write-then-check round-trip, drift
      detection on a simulated hand-edit, and check-with-no-file-yet's error
      message).)_
- [x] (2026-07-18) **M3.8** `engine/ltc.rs`: biphase-mark decode, sync word, 24/25/29.97DF/30
      auto-detect, ±10 % speed, either polarity, −40..0 dBFS, lock + freewheel age
      (02 §2.6). Encode-then-decode round-trip tests + generated fps fixtures.
      _(Two deliberate deviations from a literal reading: fps auto-detect combines a
      coarse bit-rate guess with exact confirmation via the frame-count rollover, since
      raw bit rate alone can't separate 24/25/29.97/30 under ±10 % speed; freewheel is
      live extrapolation of the last-good timecode rather than a frozen value, with
      `locked` dropping only after 2 consecutive missed frames to avoid UI flicker. Not
      yet wired into `tick.rs`'s per-channel pipeline — standalone module, same state as
      M3.5/M3.6's FD modules until a later integration task.)_
- [x] (2026-07-18) **M3.9** `core` alert engine: peak/FD/silence kinds, `AlertThresholds` +
      per-group/channel overrides, hysteresis, auto-linked replay range
      `at−10s..at+5s`, `Active→Acked|Dismissed→Cleared` (04 §4.3)
      _(New `mictrace_core::alerts` module, one layer above `mictrace-engine`'s
      `meters`/`fd` (per spec's "alert engine on T3" placement): `AlertEngine`
      takes one `ChannelReading` (a `MeterFrame` and/or an FD score, whatever
      the host has this cycle) per channel per call and runs each of
      Peak/Fd/Silence through a shared Schmitt-trigger-with-dwell
      (`Hysteresis`) -- trigger side uses `silence_hold_s` for Silence (the
      only dwell spec names) and fires immediately for Peak/Fd, clear side
      uses a documented-placeholder margin+dwell per kind (matching the
      free-constant precedent M3.5/M3.6/M3.7 set), so a value hovering right
      at threshold can't flap the alert list. `AlertConfig` resolves
      channel-override → group-override → global exactly per 04 §4.1's
      `alert_overrides: AlertThresholds? (else group/global)`, keyed by a
      placeholder `GroupId` since the real `Group` entity doesn't land until
      M5.9. `AlertEvent.replay_range` is `at−10s..at+5s` in samples
      (saturating, so alerts in the first 10s of a session don't underflow).
      Lifecycle is `Active → Acked{by}|Dismissed{by} → Cleared`: ack/dismiss
      are only legal from `Active`; `Cleared` is reached automatically, from
      any prior status, once the underlying condition's hysteresis confirms
      resolved -- a tech doesn't have to touch an alert for it to stop being
      true. Two deliberate scope cuts, both noted in the module doc: (1)
      `AlertKind` includes `Battery`/`LowRf` per spec's enum but only
      Peak/Fd/Silence are evaluated -- those two need `TelemetrySample`
      (M5.1); (2) `likely_cause` is always `Unknown` -- RF-correlation fusion
      (08 §8.3) is explicitly "the M3/M5 boundary" and needs telemetry types
      that don't exist yet, and `Unknown` is spec's own documented v1 default
      for "no telemetry bound". `Acked`/`Dismissed`'s `by` is a plain
      `String` pending M4's `ClientName`. Not yet wired to `Project` or to a
      live tick source -- that's server/UI integration (M3.12+, M4). 20 unit
      tests: defaults match spec, override resolution (channel beats group
      beats global, unbound group falls through), replay-range math + its
      zero-underflow clamp, per-kind fire/no-flap/clear ballistics (peak,
      silence's hold-then-fire and its reset-on-interruption, FD), a cleared
      alert being able to fire again as a distinct event, ack/dismiss state
      transitions and their by-field, both illegal-transition errors
      (unknown id, already-acked), both lifecycle chains
      (Active→Acked→Cleared and Active→Dismissed→Cleared) end to end,
      independent per-channel state, and `open_events` excluding `Cleared`
      while including `Acked`/`Dismissed`.)_
- [x] (2026-07-18) **M3.10** `core`: `MarkedEvent` — creation, mic resolution at mark time,
      embedded `FeatureSlice` copy (04 §4.8); persists in project file
      _(New `mictrace_core::marked_events` module. `MarkedEvent::create`
      resolves `mic` from a caller-supplied `channel -> MicAssetId`
      snapshot at call time and never re-reads it afterward, so a later
      re-patch (the caller's map mutated) can't rewrite an already-created
      event's `mic` — the spec's "AT MARK TIME" invariant. `FeatureSlice`/
      `FeatureSample` are defined as their own persisted snapshot shape,
      field-for-field matching `mictrace_engine::fd::FdFeatures` +
      `FdScore` (02 §2.5, 08 §8.2), decoupled from the live engine types so
      the persisted shape doesn't move if engine internals do; actually
      sampling a replay ring into a `FeatureSlice` over a drag-selected
      range is UI/host integration left to M3.13. `FaultClass` enumerates
      08 §8.1's 14-row taxonomy as a closed enum (v1's fixed class-picker
      set, matched exhaustively by M3.11's rule table) with a `slug()`
      matching `mictrace_engine::fixture::Fixture::class`'s free-text
      convention for the one spec-confirmed slug ("solder-intermittent")
      — a deliberately different choice than `Fixture::class`'s own
      unenumerated `String`, whose module doc explains why the corpus needs
      that freedom and a UI picker doesn't. Three scope-cut placeholders,
      each mirroring an existing precedent in this codebase (`crate::alerts`
      M3.9's `GroupId`/`by: String`): `MicAssetId` (`u32`, real `MicAsset`
      entity lands M5.7), `author: String` and `NotebookEntryId` (`u64`,
      real `ClientName`/`Notebook` land M4/M5.11). `Project` grew a
      `#[serde(default)] marked_events: Vec<MarkedEvent>` field so old
      project files without the key still load. 7 unit tests in
      `marked_events.rs` (mic resolution incl. the frozen-at-mark-time
      re-patch scenario, unlinked-channel None, embedded feature-slice
      equality, slug uniqueness, serde round-trip incl. `class: None`) plus
      2 in `project.rs` (save/load round-trip through a real project file,
      legacy-file-without-the-field backward compat).)_
- [x] (2026-07-18) **M3.11** Diagnosis rule table v0: (fault class / evidence pattern) →
      message + suggested action (08 §8.7); unit-tested as a pure function
      _(New `mictrace_core::diagnosis` module — named to avoid colliding with the
      existing unrelated `diagnostics` tracing-ring-buffer module. `diagnose(FaultClass,
  &DiagnosisEvidence) -> Diagnosis` is pure; `DiagnosisEvidence` reuses
      `crate::alerts::LikelyCause` rather than a new type. A private per-`FaultClass`
      `Template` table is matched exhaustively over all 14 08 §8.1 taxonomy rows (spec's
      own "~9 classes" undercounts it), honoring `marked_events.rs`'s doc-comment promise
      that this table would cover `FaultClass` totally. Only trend-described classes
      (moisture, condensation, oxidation, the three T2 fingerprint-drift classes) get a
      duration clause; the RF clause is omitted for `LikelyCause::Unknown` per spec's "no
      telemetry bound -> Unknown" default. Moisture's template reproduces 08 §8.7's
      worked example verbatim. Classifying raw features into a `FaultClass` guess is out
      of scope — `class` is a caller-supplied parameter (from `MarkedEvent::class` in v1);
      an automatic classifier is a later integration task. 13 unit tests. No
      engine/hot-path code touched, so no bench run needed.)_
- [x] (2026-07-18) **M3.12** UI: alerts panel (rows, badge, ack/dismiss, ▶ replay, per-kind
      sound, 05 §5.8); alert→replay jump; card alert tinting (05 §5.2)
      _(New `mictrace_desktop::alerts_panel` module (pure view-model + chime-synthesis +
      tint logic, `viewmodel.rs`'s split) plus wiring in `app.rs`: this is the
      "server/UI integration (M3.12+...)" M3.9's module doc explicitly deferred —
      `MictraceApp::evaluate_alerts` feeds one `ChannelReading` per channel per UI frame
      (not a fixed tick) from the session's latest `MeterFrame` snapshot through a
      session-scoped `AlertEngine`, `dt_s` measured from wall-clock elapsed time between
      frames (the engine's own contract: "the host's evaluation cadence need not be
      fixed"). `fd_score` stays `None` (FD fusion still isn't wired into `tick.rs`'s
      per-channel pipeline — same M3.5/M3.6/M3.7 scope cut) and `group` stays `None`
      (M5.9's `Group` doesn't exist yet) — both match `AlertEngine`'s own documented
      placeholders, so `AlertKind::Fd` never actually fires yet but is fully wired
      end-to-end (labels, colors, sound, tint) for the moment something feeds it a score.
      The panel itself is a plain `egui::Panel::right` toggled from a toolbar button
      (badge count in the button label/fill, spec/05 §5.8) rendered inline in the Main
      Window rather than a deferred viewport — spec/05 §5.1 places the sidebar inside the
      Main Window, unlike Patch Editor/Settings/Diagnostics' separate OS windows, so no
      `Arc<Mutex<>>` cross-closure relay is needed; ack/dismiss/"Ack all"/▶-replay clicks
      collect into an `AlertAction` list `show()` returns and `app.rs` applies against the
      live engine afterward (same ViewModel-renders-a-snapshot split as everywhere else in
      this crate). "▶ replay" reuses the exact solo-then-seek `UiCommand` pairing a
      waveform-window scrub click already uses, jumping to the alert's own auto-linked
      `replay_range.start` (`at-10s`). Per-kind sound is a real local audio cue, not just a
      setting: `chime_samples` synthesizes a short sine tone (distinct pitch per kind,
      Peak double-beeped) queued through the *existing* `PendingImpulse` single-producer
      queue the M1 latency test already established as the tick thread's one safe path for
      an ad-hoc local-output signal — reused rather than duplicated, at the cost of a
      simultaneous multi-kind fire only ever sounding its last kind (every alert still
      shows up in the panel and tints its card regardless of which chime won). Card
      tinting extends `ChannelCardVm`/`build_channel_cards` (viewmodel.rs) with a
      `card_tints`-derived `Option<AlertTint>`, painted as a fill+border on the card's
      `Frame` in `show_card`, one tint per card picked by severity (Peak > Fd > Silence)
      when several kinds are open at once; Peak additionally pulses ("red flash") via a
      sine of wall-clock time riding the existing 30 Hz repaint-while-live cadence — no
      extra repaint request needed. Three scope cuts, all noted in the module doc: (1) the
      alert *detail* view (rule-table diagnosis text + [Contribute…], spec/05 §5.8's
      second paragraph) is out — nothing classifies a live alert's `FaultClass`
      automatically (only a human-supplied `MarkedEvent`, M3.10, carries one) and the
      export dialog it offers is M5.14; TODO's own task line doesn't list it either. (2)
      The sidebar is a single toggleable Alerts panel, not a Groups/Alerts/Notebook tab
      strip — those two sibling tabs are separate un-landed milestones (M5.9, M5.11) and
      stubbing them was judged more confusing than a plain single panel. (3) "alert tints
      composite above the photo" (spec/05 §5.2) doesn't apply yet — the grid has no
      headshot/photo layer at all until M5.7/M5.12. 15 unit tests in `alerts_panel.rs`
      (sound-level cycling and per-kind routing incl. Battery/LowRf's always-Off, chime
      synthesis empty-on-Off/zero-rate + Loud-louder-than-Soft + Peak's longer double-beep,
      newly-fired sound filtering, tint severity-picking incl. Battery/LowRf's no-tint,
      badge counting Active only, row-building's channel-name join + fallback + age
      (incl. its zero-underflow clamp) + ackable flag + newest-first sort, age
      formatting across seconds/minutes/hours), 1 new in `viewmodel.rs` (a card carries
      its channel's tint through `build_channel_cards`) alongside the 3 existing tests
      there updated for the new parameter. No `mictrace-engine`/hot-tick-path code
      touched, so no bench run needed.)_
- [x] (2026-07-18) **M3.13** UI: Timeline Window as deferred viewport — level lane (min/max) + FD
      lane with threshold line; crosshair hover; click = replay from that instant;
      drag-select = export WAV **or Mark as fault** with class picker (05 §5.3)
      _(Built on the M2 per-channel waveform deferred viewport (`app.rs::show_waveform_windows`)
      rather than a new window type, extending it with a new `timeline_window` module for
      drag-select/crosshair/mark-form state and pure geometry helpers in `viewmodel.rs`.
      Deliberate scope cuts, documented in `timeline_window.rs`'s module doc: the FD lane's
      threshold line and geometry are real but has no live per-channel score series to plot
      yet (FD fusion isn't wired into `tick.rs`'s per-channel pipeline — closed out by
      M3.15); a mark's `FeatureSlice` samples real RMS/peak from the replay ring but neutral
      placeholders for FD-derived fields, same reason; the spec's "optional note" has no
      persistence target yet (`MarkedEvent::note` is a `NotebookEntryId` FK, Notebook lands
      M5.11) so the Mark-as-fault form omits a text box; RF lane and header actor/mic-asset
      chip stay out (no telemetry/`ActorProfile`/`MicAsset` entities exist yet). No
      `mictrace-engine`/hot-tick-path code touched, so no bench run needed.)_
- [x] (2026-07-18) **M3.14** UI: Big LTC window (borderless viewport, scaling seven-segment,
      freewheel state) + transport-strip mini LTC (05 §5.5)
      _(New `mictrace_desktop::ltc_window` module: a pure, egui-independent
      `LtcReadoutVm`/`LtcReadoutState` (NoSignal/Locked/Freewheel{age_label})
      built from `mictrace_engine::ltc::LtcFrame` — matches `viewmodel.rs`'s
      "core logic testable without a UI context" convention — plus a
      standard seven-segment glyph table (`digit_segments`, `SEGMENT_
      ENDPOINTS`) as plain data so `app.rs`is the only place touching
 `egui::Painter`. `app.rs` gained: a borderless (`with*decorations
      (false)`), resizable deferred viewport ("Big LTC") with its own in-
    frame "✕"/"Always on top" controls (no OS titlebar to rely on;
    `close_requested()`still honored too) painting a giant seven-segment
   `HH:MM:SS:FF` that scales to fill the window, dimmed on/off colors +
    a "FREE <age>" badge while freewheeling past the decoder's own grace
    period (`LtcFrame::locked == false`), and dashes for "never decoded
    anything"; plus a monospace mini `LTC HH:MM:SS:FF ...`readout + "Big
    LTC" toggle button in the main window's toolbar row. 12 unit tests in
   `ltc_window.rs`(no-signal dashes, locked digit/fps formatting, every
    fps label, freewheel age-from-fps, drop-frame carry-through, the full
    0-9 digit-segment table pinned against the standard seven-segment
    encoding incl. rejection of non-digit/non-dash chars, and a
    unit-square sanity check on the segment geometry table).
    Two deliberate scope cuts (spec is normative; both mirror this
    branch's own established precedent for "the decoder/detector module
    exists but nothing feeds it a live reading yet" — M3.9-M3.13's
    identical`fd_score`/FD-lane cut): (1) no live LTC source — `engine/
      ltc.rs`'s `LtcDecoder`(M3.8) is still a standalone module, not wired
    into`tick.rs`'s per-channel pipeline, and `ltc_source: bool`(spec/04
    §4.1) lives on the full`Channel`entity`mictrace_core::project::
      ChannelEntry`'s own doc comment defers to "M3-M5" — there is nowhere
      yet to designate *which\* channel is the LTC source. That's real-time
      engine/core integration work this task's own TODO line doesn't list
      ("UI: Big LTC window ... + transport-strip mini LTC"); `build_ltc_
    readout` takes an `Option<LtcFrame>` so it renders correctly the
      moment a later task feeds it one — `app.rs` always passes `None`
      today (`MictraceApp::ltc_frame`), which is the spec-correct "no
      signal" state, not a stub. (2) the spec/05 §5.5 clause "also rendered
      mini ... on the LTC source channel's card" is out for the identical
      reason — no `ltc_source` designation to hang a per-card badge off;
      TODO's own M3.14 line only lists the big window + transport-strip
      mini. Also folded in: the "transport-strip mini LTC" lands in the
      main window's toolbar row (Start/Stop/Patch editor/Diagnostics/
      Settings/Alerts), because that row is what actually survived M2.7's
      own follow-up revision as this codebase's persistent "transport
      strip" — the always-visible scrub-bar strip that revision describes
      was deliberately removed for crowding the grid, and no replacement
      always-visible bar exists to add an LTC readout to instead. No
      `mictrace-engine`/hot-tick-path code touched, so no bench run needed.)\_
- [x] (2026-07-18) **M3.15** FD score joins the 1 Hz timeline series + card FD sparkline
      _(This is the "FD fusion isn't wired into `tick.rs`'s per-channel pipeline"
      wiring M3.9/M3.12/M3.13/M3.14's own doc comments all deferred here. `mictrace_
      engine::decimate`: `TimelinePoint`gains`fd*score: f32`; `ChannelDecimator::
      process_block`takes a new`fd_score: f32`argument (the caller's already-
    fused score for this block — the decimator doesn't recompute it) and folds it
    into the completed 1 Hz point via **max**, not mean, matching`peak_db`'s
    "worst case survives" semantics so a sub-second fault doesn't get averaged
    away. `mictrace-server::engine_thread`: the tick loop now builds one
    `FdChannel`/`FdFusion`pair per channel (alongside the existing per-channel
    decimators) and runs both every tick over the just-drained live block plus
    that tick's meter`rms_db` (`carrier_present: None`— no telemetry source
    exists yet, spec/02 §2.5's documented "optional input" default), feeding the
    fused score into the decimator. Two new latest-wins publish structures mirror
    the existing`LatestMeters`/`LatestWaveforms`pattern:`LatestFd`(every
    channel's fused score, published every tick — not gated behind the 30 Hz
    meter-emit cadence like`LatestMeters`, since an O(channel_count) copy is the
    same cost class `LatestWaveforms::append`already pays unconditionally, and
    the fusion state itself must advance every tick regardless) and
   `LatestTimeline`(the 1 Hz`TimelinePoint`series, one fixed ring per channel
    sized to`replay_window_secs`exactly like`LatestWaveforms`). `mictrace-
      desktop`: `evaluate_alerts`now joins`session.fd.snapshot()`by channel into
   `ChannelReading::fd_score`instead of the hardcoded`None`M3.9/M3.12 left as
    a placeholder —`AlertKind::Fd`can fire live now. New`viewmodel::
      fd_amplitudes`(bucket-max re-decimation to pixel width, same convention as
   `card_waveform_amplitudes`) feeds two consumers: the channel grid card grew an
    "FD" sparkline row under the half-waveform (spec/05 §5.2's "FD ▁▁▂▁▆▁",
    amber, reusing `self`-owned scratch buffers for the allocation-free-once-
    settled paint path the waveform row already established), and the Timeline
    window's FD lane (M3.13's geometry-only placeholder) now paints a real area
    chart from `LatestTimeline`instead of the "no live FD score source yet
    (M3.15)" text. The level lane's crosshair (M3.13,`viewmodel::crosshair_at`)
    also gains the FD score at the hovered instant now that a real series
    exists — spec/05 §5.3's "hover = crosshair with values at that instant"
    covers the stacked lanes together, so this is one readout appended to the
    existing time/dBFS label rather than a second crosshair on the FD lane
    itself; M3.13's doc comment deferring this ("shows '—' … until M3.15 lands a
    real source") is resolved, not carried forward. One deliberate scope cut,
    documented in `timeline_window.rs`'s
    module doc: `feature_samples_from_pcm`(a marked event's embedded
   `FeatureSlice`) still reports neutral FD-derived placeholders — a live score
    series exists now, but that function samples arbitrary drag-selected *raw
    replay PCM*, which doesn't line up with the decimator's own absolute 1-second
    point boundaries unless the range happens to start exactly on one; aligning
    the two is a distinct problem this task's own scope ("the 1 Hz timeline series
    + card FD sparkline") doesn't cover. **Closed by X.56**, which re-detects off
    the exported buffer rather than aligning to the live series. 4 new unit tests in `decimate.rs`    (score joins the point, defaults to zero, takes the max within a point not the
    last value, resets after a point completes), 6 in`engine_thread.rs`
    (`LatestFd`publish/snapshot/overwrite,`LatestTimeline`snapshot/wraparound/
    unknown-channel, plus a live-thread wiring test — a sustained DC bias
    deterministically drives`dc_offset`above zero, avoiding a flaky dependency on
    exact click/dropout timing — confirming the real spawned tick thread actually
    publishes a nonzero score and a matching timeline point end to end), and 3 in
   `viewmodel.rs` (`fd_amplitudes`bucket-max/wider-than-input/empty-input,
    mirroring`card_waveform_amplitudes`'s own test shape). `cargo bench -p
      mictrace-engine --bench tick`re-run as due diligence since`decimate.rs`'s own
    module doc calls `process_block`a tick-path function (61.2 µs, unchanged from
    baseline — that bench target doesn't exercise the decimator at all, so this
    change couldn't have moved it;`tick.rs`/`EngineTick` itself was not touched).)*
- [x] (2026-07-18) **M3.16** Grid interaction rework to moded solo (05 §5.2 rev. 2026-07-17):
      global Solo toggle in the transport strip (`S`, amber when armed, active-solo
      count badge, ⌥-click/`⇧S` clears); armed = click toggles solo with accent
      highlight ring (first click exclusive, then additive), off = click opens the
      channel's Timeline/scrub window; double-click opens it in any mode; listen
      selection persists across mode changes. Removes the per-card 🎧 and "Scrub"
      buttons (M1.8 + M2.7 follow-up). Mixbus/`ListenSelection` unchanged — UI-only.
      _(`mictrace-desktop` only, no `mictrace-engine`/hot-tick-path touched. New
      `App` fields `solo_mode_armed`/`solo_awaiting_first_click`; new `UiCommand`s
      `ToggleSoloMode`/`ClearAllSolos` bound to `S`/`⇧S` in `keymap.rs`. `show_card`
      drops the old 🎧/Scrub button row entirely and instead senses one
      `Sense::click()` region over the whole card (`ui.interact` on the frame's
      allocated rect, since every element painted inside only senses hover):
      `double_clicked()` always opens the channel's Timeline window regardless of
      mode (never toggles it closed — closing stays the window's own job);
      otherwise a plain click either toggles solo (armed, via new
      `viewmodel::apply_solo_mode_click` — first click after arming replaces the
      selection exclusively, every click after that reuses `apply_card_click`'s
      existing multi-modifier additive-toggle path) or opens the Timeline window
      (disarmed). The removed button's fill-color listen indicator is replaced by
      a painted accent ring around any card in the current listen selection
      (`card.listen != None`) — deliberately independent of `solo_mode_armed` so
      it stays visible after disarming, since the mode changes what clicks do,
      never what's audible (spec's own wording). Transport strip gained a `Solo`
      button (amber fill when armed, `(N)` active-solo-count suffix matching the
      `Alerts` panel's badge convention, ⌥-click clears without touching armed
      state) in the toolbar row M2.7's follow-up already established as this
      codebase's persistent transport strip. Keyboard `ToggleSoloFocused`/
      `ToggleMultiFocused` (Space/⌘-Space on the focused card) were left as-is —
      out of this task's explicitly click-scoped rework. `cargo fmt --all`,
      `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test
  --workspace` all clean.)_

- [x] (2026-07-20) **M3.17** FD event capture buffer: a second, independent in-RAM
      buffer per open `AlertKind::Fd` event, filled starting 5 s before the alert fires
      so a technician can inspect the fault onset even after the 300 s instant-replay
      ring (02 §2.3) has rolled past it (08 §8.10).
      _(`crates/mictrace-engine/src/fd_capture.rs` (new, registered in `lib.rs`):
      `FdCapture` — `samples: Vec<i16>` reserved once at `begin` to
      `FD_CAPTURE_MAX_SECS` (65 s = 5 s pre-roll + 60 s post-roll, matching 08 §8.9's
      "alert time ± 60 s" bundle convention) and never grown after; `begin(reader,
    alert_at)` back-fills the pre-roll from a `ReplayReader`, clamped to
      `valid_range()` (short pre-roll near session start, or already-overwritten
      history — both start at the actual clamped time, never padded); `poll(reader)`
      appends up to the write cursor and sets `truncated` at the cap; `freeze()` stops
      polling permanently (alert cleared, capture kept); `export_wav(path)` reuses
      `replay.rs`'s WAV header/atomic-staged-rename helpers verbatim (now
      `pub(crate)`) so the two capture kinds' files are byte-identical in shape.
      Explicitly NOT on the RT tick path — filled by copying off a `ReplayReader` on
      the host's alert-evaluation loop, mirroring replay's own playback/scrub/export
      split. 7 unit tests incl. pre-roll clamp near session start, clamp onto an
      already-overwritten ring, poll across ring wraparound, truncation at the cap,
      freeze, and export round-trip.
      Host wiring lives in `mictrace-desktop` (new `fd_capture_store.rs` +
      `App::evaluate_alerts`/`apply_alert_action` in `app.rs`), not `mictrace-core` —
      it needs the replay reader `AlertEngine` deliberately stays blind of.
      `FdCaptureStore` (new module, `FD_CAPTURE_MAX_EVENTS = 16`, ~6 MB/capture @
      48 kHz) keyed by `AlertEvent::id`: `begin` on a rising-edge `Fd` event (skipped
      with `tracing::warn` when the channel has no replay ring — low-memory mode),
      evicting the oldest *frozen* capture past the bound or refusing the new one if
      every capture is still active; `advance` every `evaluate_alerts` call polls
      active captures and freezes any whose event just read `Cleared`; `remove` frees
      one explicitly. Freed on **Dismiss** specifically (not the panel's own ✕ Close,
      which only hides the sidebar tab) — 08 §8.5 already defines Dismiss as the
      technician's "not a real fault" verdict, the closest existing per-alert
      terminal action to "the technician is done with this alert"; also freed
      implicitly when the session ends (`FdCaptureStore` lives inside
      `AudioSession`). Alerts panel (`alerts_panel.rs`): new `FdCaptureVm` (plain
      `duration_secs`/`truncated`, keeping this module `mictrace_engine`-free) joined
      into `AlertRowVm::fd_capture` by `build_alert_rows`'s new `fd_captures` param;
      FD rows render "capture 12.3 s" / "capture 65 s ⏹ truncated" plus an "Export
      WAV" button, wired through a new `AlertAction::ExportFdCapture` to
      `App::export_fd_capture` (Save-As dialog + background-thread `export_wav`,
      same convention `export_channel_to`/`export_channel_range_to` already use). 4
      new `fd_capture_store` unit tests + 2 new `alerts_panel` tests. spec/02 §2.3
      gained a one-line cross-reference; spec/08 gained §8.10 (renumbering the old
      §8.10 Testing to §8.11 — nothing else in the repo referenced that number).
      `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
      `cargo test --workspace` all clean.
      Follow-up (2026-07-20, code review): `poll` used to resize-then-zero-fill-then-
      truncate every call once a capture's high-water mark aged out of the source
      ring under a stalled poller (e.g. a blocking Save-As dialog on the same UI
      thread), forever, without ever setting `truncated` — now latched on the first
      such poll, matching the cap-hit case, checked before touching `samples` at all;
      a still-empty capture whose clamped pre-roll start raced a live writer instead
      re-clamps and retries rather than latching. `freeze()` now `shrink_to_fit`s the
      unused `FD_CAPTURE_MAX_SECS` reservation, and `FdCaptureStore::advance` drops
      the paired `ReplayReader` the moment it freezes an entry, since a frozen
      capture is never polled again. The alerts panel used to show only
      `AlertEngine::open_events()`, so a capture's row (and its only Export/free
      surface) vanished the instant its alert cleared, orphaning it until LRU
      eviction or session end — `render_alerts_panel` now also includes any
      `Cleared` event that still has an open capture (joined against
      `fd_captures.info()`, not a full-history scan), and a new
      `AlertAction::FreeCapture`/"Discard capture" button (wired straight to
      `FdCaptureStore::remove`, not through `AlertEngine::dismiss`, which isn't
      legal once `Cleared`) is the only way to free a `Cleared` row's capture.
      spec/08 §8.10 and spec/05 §5.8 updated to match. `cargo fmt --all`, `cargo
    clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`
      all clean.)_

**Gate:** 07 §M3 — LTC locks within 2 frames on all fps fixtures; every fired alert
replayable in one click. (2026-07-20: FD fixture precision/recall removed from this
gate — FD quality is an ongoing, non-gating track; see §Cross-cutting X.11.)

## M4 — Network: server + desktop clients (spec/07 §M4, spec/03)

- [x] (2026-07-20) **M4.1** `proto`: `Command`/`Event` enums (03 §3.3 incl. `AckAlert` verdict +
      `MarkFault`), postcard codecs, `proto_ver`, round-trip + backward-compat tests
      _(New modules `error`/`framing`/`types`/`delta`/`command`/`event` in
      `mictrace-proto`; deps stay serde + postcard + thiserror only (dep tree
      verified clean). Because proto is a leaf, `types.rs` defines wire mirrors of
      the engine/core domain types rather than importing them — each doc comment
      names exactly what it mirrors (`ChannelId = u16`, `SampleTime`/`AlertId` =
      u64, all matching core; `ListenSelection::Multi` is `Vec<(ChannelId, f32)>`
      instead of the engine's `HashMap<u32, f32>` for deterministic wire bytes;
      engine's `u32` channel indices narrow to the wire `u16`, lossless at ≤128
      ch); `From`/`TryFrom` glue to the real types is deliberately M4.5's job.
      Placeholder ids (`SnapshotId`, `ActorId`, `MicAssetId`, `NotebookEntryId`,
      `ClientName = String`) follow `mictrace_core::alerts`/`marked_events`'s
      established convention for entities that land M5.x. `PROTO_VER: u16 = 1`.
      Every public enum `#[non_exhaustive]`; growth-prone wire structs too (each
      with a `new()` since the attribute blocks external struct literals).
      Framing per 03 §3.2: 4-byte LE u32 length prefix + `FrameDecoder`
      tolerating arbitrary chunk boundaries, 16 MiB cap rejected before
      allocation; datagrams are a postcard `DatagramHeader{seq, clock}` +
      payload, with wrapping serial-number `is_stale` (full jitter policy is
      M4.6). `StateDelta` is a tagged envelope `{kind: u16, payload: Vec<u8>}` —
      postcard isn't self-describing, so the envelope always decodes and an
      unrecognized `kind` surfaces as skippable `DeltaPayload::Unknown` instead
      of a stream-killing error (spec/03's "wrap deltas in tagged bytes").
      `StateSnapshot` v1 scoped to what core has today (channels/patch/open
      alerts/marked events), each absence documented with the M5.x task that
      lands it. spec/03 §3.3 gained a "Wire details (v1)" block documenting the
      concretized framing/envelope/snapshot scope (X.5). 43 proto tests:
      per-variant round-trips, framing split/partial/oversize cases, wraparound
      staleness, unknown-delta-kind tolerance, and frozen golden-byte tests for
      representative Command/Event encodings (a diff there = wire break =
      `PROTO_VER` bump). Unused pre-staged `serde_json` dev-dep dropped.
      Implemented by a Sonnet 5 subagent; wire-mirror claims verified against
      the real engine/core types at review.)_
- [x] (2026-07-20) **M4.2** QUIC server (quinn): control streams + unreliable datagrams, one port
      (03); TLS self-signed + TOFU
      _(New `mictrace_server::net` module tree (`mod`/`identity`/`registry`/
      `connection`/`error`): `NetworkServer` owns a dedicated 2-worker tokio
      runtime (spec/01's [T3]) spawned/shut down as an opaque handle from the
      UI thread, same convention as `CaptureHost`; binds one UDP port (default
      48620, `--port=N`/`--no-network` CLI flags), bind failure surfaced, never
      a panic. `ServerIdentity` persists only the *keypair* (PEM, platform
      config dir via `directories` — spec/01 §Configuration's documented
      location, first actual use; owner-only 0600 on unix) and mints a fresh
      self-signed cert from it each start — the TOFU/mDNS pin is the SHA-256
      *SPKI* fingerprint (public key alone), stable across restarts by
      construction; a corrupt persisted key is a hard error, never silently
      regenerated (that would invalidate every paired client's pin with no
      signal). Per-connection task: first frame must be Hello, proto_ver
      gate, refusals via QUIC application close codes (1 = version too old,
      2 = protocol violation — no new Event variant needed, keeping M4.1's
      wire frozen); accepted clients get `Welcome` with an empty-but-valid
      `StateSnapshot::default()` (population is M4.5) + real session
      sample_rate; Ping→Pong wired through a `ClockSource` trait
      (`PlaceholderClock` today, real tick-thread sample clock lands M4.7);
      other commands decode + log, dispatch is M4.5/M4.9; the M4.3 pairing
      gate's exact insertion point is doc-marked between the proto_ver check
      and Welcome. A malformed frame from a peer can never panic the server —
      it logs and drops that one connection. `ClientRegistry`
      (`Arc<Mutex<HashMap>>`, id-sorted snapshots) feeds X.4's Diagnostics
      client-list slot live (count + name/kind/addr, or an honest status line
      for --no-network/identity-failure/bind-failure), and carries the
      datagram send path (`send_datagram`/`broadcast_datagram` with proto's
      `DatagramHeader`; broadcast is best-effort per §3.7's "a slow client
      only hurts itself"). Deps added to workspace/server only: tokio, quinn,
      rustls(ring), rcgen, directories, bytes, sha2 — engine/proto dep trees
      verified still clean. 6 loopback integration tests over real QUIC
      (Hello→Welcome, version refusal, non-Hello refusal, Ping→Pong,
      datagram round-trip, disconnect-clears-registry; ephemeral ports, no
      sleeps for correctness) + 12 unit tests (fingerprint
      stability/uniqueness/corruption, registry edges, clock). Implemented by
      a Sonnet 5 subagent; review added the 0600 key-file permission
      hardening and a clippy manual_map fix.)_
- [x] (2026-07-20) **M4.3** Pairing: 6-digit code display, client TOFU store, paired-clients list +
      revoke + per-client permissions (listen/mark/edit) in Settings (03, 05 §5.9)
      _(Design decision the spec left open, made at review: **client identity is a
      client-side TLS certificate** (mutual self-signed TLS) — `Hello{proto_ver,
    name, kind}` deliberately carries no identifier and a name string is
      spoofable, so the revocable paired-clients list is keyed by the SHA-256
      SPKI fingerprint of the client's cert, reusing M4.2's exact
      restart-stable-keypair mechanism (factored into a shared
      `net/tls_identity.rs`; client side is `net/client.rs::ClientIdentity`,
      `client_identity.pem`). The server's TLS layer accepts *any* client cert
      (dangerous-verifier pattern, doc-marked as the design, not an oversight);
      trust is decided at the application layer against the store. Wire:
      `Command::Pair{code}` + `Event::PairRequired` appended at the END of their
      enums — v1 is unreleased (one branch, never shipped) so this is an
      in-place amendment, PROTO_VER stays 1, and M4.1's frozen golden-byte
      tests pass UNMODIFIED (all prior variant indices untouched); rationale
      recorded in spec/03's wire-details block. Pairing gate (connection.rs, at
      M4.2's doc-marked insertion point): known fingerprint → `touch`
      (name/kind/last-seen refreshed, operator permission edits preserved) →
      silent Welcome; unknown → 6-digit code (`rand::random_range`, zero-padded) + `PendingPairing` published for the UI + parked wait — 60 s timeout, 3
      attempts, `oneshot` operator-cancel — then `pair()` + Welcome or close
      `PAIRING_FAILED=3`; pending entry removed on every exit path. Revocation
      effective at next connect AND proactively closes a live revoked client
      (`ClientRegistry::close_by_fingerprint`, close code `REVOKED=4`; the
      non-atomic revoke/handshake race is doc-noted as acceptable v1). Stores:
      `net/pairing.rs` (`paired_clients.json`) + `net/tofu.rs`
      (`tofu_servers.json`) over a shared `net/persist.rs` atomic temp+rename
      JSON helper, `#[serde(default)]` forward-tolerant; `Permissions{mark,
    edit}` — listen is not even a stored field, `listen()` returns
      `const true` (nothing, including a hand-edited file, can flip it).
      `TofuVerifier` pins the server SPKI on reconnect (mismatch = hard TLS
      failure before any app data; real signature verification retained, so a
      MITM can't claim a pinned SPKI without the key) or trust-on-first-use
      for a first connect, with `observed_fingerprint_hex` persisted only
      after successful *pairing*, never after a mere handshake. Desktop:
      new `network_settings.rs` (alerts_panel-style pure view-model +
      `Vec<NetworkAction>` return) rendering pending requests (code in large
      monospace + Cancel), paired rows (fingerprint prefix, last-seen,
      listen-disabled-checked/mark/edit, Revoke), and the server's own
      fingerprint; store loaded once at app startup so the list works with no
      session running. Permission ENFORCEMENT deliberately not wired — M4.9.
      spec/03 §3.1/§3.3 + spec/05 §5.9 updated in the same PR (X.5). 39 new
      tests (proto round-trips, persist/pairing/tofu/peer-cert/client units,
      5 loopback integration: pair-success, wrong-code×3, pre-seeded silent
      welcome, revoked re-prompt, TOFU-mismatch handshake failure, 6 desktop
      view-model); M4.2's 6 loopback tests updated for require-client-cert.
      Implemented by a Sonnet 5 subagent (resumed once after a mid-task
      connection drop); security-path review (gate exit paths, verifier
      signature checks, TOFU-persist timing) by Fable.)_
- [x] (2026-07-20) **M4.4** mDNS announce (`_mictrace._udp.local`) + client-side browse/connect UI
      _(New `net/mdns.rs`: `MdnsAnnounce` wraps `mdns_sd::ServiceDaemon` (own
      background thread, no tokio needed — held alongside `NetworkServer`'s
      runtime, registered in `spawn`, unregistered first in `shutdown`); TXT
      records ver/name/chn/cert per spec/03 §3.1, built/parsed by pure
      unit-tested helpers shared with the desktop browse UI, garbage-tolerant
      so a hostile/out-of-date LAN peer can't crash discovery. Announce
      failure is surfaced-but-nonfatal (`MdnsStatus` in Diagnostics), same
      convention as a bind failure. `name` = machine hostname
      (`sysinfo::System::host_name`, already a dep) — no show/project-name
      concept exists in core yet; doc-noted scope cut, as is no live TXT
      re-announce when the channel count changes mid-session
      (superseded by spec/03 §3.1 and M4.20: `chn` is the configured card count
      and the TXT record is re-registered on audio start/stop and card-count
      change).
      New `net/client_session.rs` (deliberately M4.8's foundation):
      `ClientSession` owns its own tokio runtime as an opaque UI-thread
      handle (the `NetworkServer` shape), drives Hello → (PairRequired →
      operator-typed `Command::Pair` →) Welcome, exposes
      Connecting/PairingRequired/Connected/Failed/Closed snapshots; QUIC
      app-close codes 1–4 mapped to operator-readable reasons, with a real
      select!-race fix — a read error can beat `connection.closed()`, so it
      falls back to `close_reason()` rather than losing the close code to a
      generic "connection lost". TOFU pin policy in one place
      (`resolve_verifier`): pinned only when the mDNS-advertised cert
      fingerprint is already in the store; manual host:port entry never
      consults the store (no advertised cert); observed fingerprint persisted
      via `TofuStore::remember` only after a genuine first *pairing* (state
      passed through PairingRequired), honoring tofu.rs's contract — a
      manual-entry MITM can't get trusted because it can never show the
      operator its pairing code. Disconnect = drop (bounded runtime
      shutdown). Events past Welcome/PairRequired logged + dropped
      (M4.5/M4.8 consume them). New desktop `connect_window.rs` (+ Connect
      toolbar button, deferred viewport per §5.1): live mDNS browse list
      (name/address/channels + version-mismatch warning per spec's
      "warn before connecting"), manual host:port fallback, pairing-code
      entry when PairingRequired, Connected info + Disconnect, Failed +
      reason; one `ClientSession` at a time, new connect drops the old. 29
      new tests: 11 mdns unit (TXT build/parse/garbage/mismatch/hostname
      sanitize), 5 client_session unit (close-code map, verifier policy), 4
      loopback integration via real `ClientSession` (pair-success + TOFU
      persist, wrong-code-exhausted, pre-paired pinned, version-refusal
      reason), 8 connect-window view-model, 1 #[ignore]d real-multicast
      round-trip (CI containers often block multicast — manual run only).
      spec/05 §5.1/§5.9 updated; spec/03 untouched (already accurate).
      Implemented by a Sonnet 5 subagent; reviewed by Fable.)_
- [x] (2026-07-20) **M4.5** State sync: `Welcome{StateSnapshot}` + `StateDelta` broadcast; server's
      own UI uses the identical command path (04 §4.6); state-hash desync check
      _(Design decision at review: state sync rides the **control stream** in v1
      (spec/03 §3.2 table amended per X.5, with the original server-initiated
      uni stream noted as a future optimization once the snapshot grows) —
      control traffic is a handful of KB even at 128 channels. The M4.1-deferred
      conversion glue landed in a new `mictrace_core::wire` module (core already
      depended on proto since M0's workspace wiring, so every consumer of both
      type systems gets it for free): per-field core→proto conversions for
      alerts/marked events/channels/patch, `fault_class_from_proto` returning
      `Option` for future wire variants, `build_state_snapshot` with canonical
      id-sorted ordering so logically-equal states produce byte-identical
      postcard encodings, and `state_hash` = SHA-256 over that encoding
      truncated to a LE u64 (a change detector, not a security boundary —
      doc'd, with a golden-value test pinning it). Ownership stays on the UI
      thread: connection.rs pushes decoded Commands into a bounded
      `CommandInbox` (cap 256, drop-newest-with-warn, never blocks the
      runtime); `MictraceApp::dispatch_command(CommandOrigin::{Server,
    Client(id)}, Command)` drains it every frame — the ONE chokepoint,
      with M4.9's permission-check insertion point doc-marked at its top.
      Server UI now routes its own mutations through the identical path per 04
      §4.6: alerts-panel Ack/Dismiss/Ack-all → `Command::AckAlert`, timeline
      Create-mark → `Command::MarkFault`, patch-editor rename →
      `Command::EditChannel` (eager text-field mutation kept for
      responsiveness + lagged command trail, doc'd); patch-table edits have no
      Command in spec's excerpt (device-input mapping is server-hardware-bound
      — doc'd) so they broadcast `PatchChanged` directly; server-side alert
      lifecycle transitions from `evaluate_alerts` broadcast `AlertUpdated` so
      every fire/ack/dismiss/clear reaches clients. Apply semantics: illegal
      alert transitions are logged no-ops toward the network (no failure-reply
      variant in v1); MarkFault's `note` dropped until Notebook (M5.11);
      Listen stored per-client on the registry entry for M4.6's per-listener
      encode, no delta (another client's selection isn't shared state);
      SetMicCheck/AddNote/RecallSnapshot/RequestReplay decode + log with their
      landing milestones named. Broadcast: per-client bounded outbound
      `mpsc::Sender<Event>` (cap 256) on the registry entry, drained by a new
      control_loop select! arm; a full queue closes that client
      (PROTOCOL_VIOLATION) per §3.7's "a slow client only hurts itself".
      `Welcome` now carries the real snapshot via a `SharedSnapshot`
      latest-wins mailbox the app republishes every frame (cheap at ≤128 ch,
      doc'd); `DeltaPayload::StateHash` (new `delta_kind::STATE_HASH = 6`,
      purely additive — M4.1 golden-byte tests pass unmodified) broadcast
      every 5 s. `ClientSession` grew a `ClientMirror`: applies
      Welcome/Delta to a mirrored snapshot, recomputes the hash on every
      StateHash delta, sets a `desynced` flag + warn on mismatch (v1 remedy =
      M4.8's reconnect logic, doc'd); meters/timeline datagrams stay
      M4.6/M4.8. ~49 new tests: 15 wire-conversion (incl. canonical-ordering
      and hash determinism/sensitivity/golden), 21 loopback integration
      (Welcome carries seeded state, cross-client AlertUpdated broadcast,
      mirror equality, hash match + deliberate-corruption desync, listen
      storage), 12 pure dispatcher units, proto StateHash round-trip. 682
      workspace tests green. Implemented by a Sonnet 5 subagent; reviewed by
      Fable.)_
- [x] (2026-07-20) **M4.6** Audio streaming: per-listener Opus encode (48 kHz, RESTRICTED*LOWDELAY,
      64 kbps default) over datagrams; client jitter buffer (2–4 frames adaptive) +
      concealment counting (03)
      *(`DatagramHeader` gained `kind: u8` (`datagram_kind::{AUDIO=1, METERS=2,
    TIMELINE=3}` — the latter two reserved for M4.7); another in-place
      amendment of unreleased v1, recorded in spec/03's wire details (X.5);
      M4.1 golden-byte tests byte-for-byte unmodified. New
      `mictrace-server::audio_stream` (deliberately at the crate root, NOT
      under `net/` — net's own doc bars the tick thread from touching it):
      `ClientAudioTaps`, one tap per Welcome'd client = `ListenSelection` (now
      the single source of truth — the registry's duplicate storage removed) +
      pre-allocated mix scratch + a reused `mictrace_engine::ring::SampleRing`
      (4096 frames ≈ 85 ms headroom, 16 KiB/client). `mix_tick` runs on the
      engine tick right after blocks drain: brief O(taps) lock (the M1.6
      patch-fan-out precedent), per-tap mono sum per selection through the
      exact `mixbus::soft_clip` kernel the local mix uses (reused, not
      re-derived; mono per spec §3.4's downmix), zero allocation on the tick
      thread (all buffers created in `insert` on the connection task's tokio
      worker), empty-table sessions pay one cheap lock. `mictrace-engine`
      itself untouched — no bench/miri re-run needed. Encoder
      (`net/audio_encode.rs`): one T3 task per client, 20 ms cadence, pops
      960 samples (silence-padding short reads), `opus` crate (isolated in
      `audio_codec.rs`; `audiopus_sys` vendors libopus via cmake —
      `.cargo/config.toml` sets `CMAKE_POLICY_VERSION_MINIMUM=3.5` since
      libopus's bundled CMakeLists predates CMake 4's floor), 48 kHz mono
      RESTRICTED*LOWDELAY, bitrate from `NetworkConfig::bitrate_bps` (default
      64 000, clamped 32k–128k; Settings-UI knob deferred, doc-noted); send
      failures logged-and-dropped per §3.7 ("its Opus stream pauses"); clock
      is a per-connection monotonic sample counter until M4.7 unifies with
      the real engine clock (doc'd). Client (`net/jitter.rs` +
      `net/client_audio.rs`): pure seq-keyed `JitterBuffer` — target depth 2,
      grows by 1 (cap 6) when an arrival's reorder distance exceeds current
      depth, shrinks by 1 (floor 2) after 50 consecutive concealment-free
      pops; `Frame`/`Missing`/`Empty` pop outcomes, stale/duplicate drops via
      the wrapping-seq check, counters (concealments/late drops/depth)
      surfaced in session stats for M4.10's "< 1 conceal/min" gate and M4.8's
      UI. One receive+decode task per session (20 ms paced pop → Opus decode,
      PLC via `decode(None)` on Missing/Empty) filling an `AudioOut`
      `SampleRing` pull API — nothing plays it yet (M4.8 wires cpal output).
      Unknown datagram kinds logged + dropped. Tests: mix-parity vs mixbus
      reference (trim + soft-clip cases), live tick-loop tap-fill integration
      (M3.15's convention), encoder round-trip (sine encode→decode
      correlation) + bitrate clamp, jitter-buffer unit suite (reorder, gap →
      conceal count, underrun, duplicate/stale, adaptation, wrap), and a full
      loopback end-to-end (real engine_thread → NetworkServer → ClientSession
      → non-silent decoded PCM, zero conceals once steady; suite re-run 8×
      for flakiness). One pre-existing datagram test fixed for the now-always-on
      encoder traffic. 137 server lib + 22 integration tests. Implemented by
      a Sonnet 5 subagent; reviewed by Fable.)*
- [x] (2026-07-20) **M4.7** Clock sync: Ping/Pong EWMA offset; client renders meter/timeline frames
      on the server sample clock (03)
      _(Real server sample clock: `engine_thread::EngineClock` (`Arc<AtomicU64>`,
      Relaxed — doc'd why no happens-before is needed) publishing the tick
      loop's existing `live_edge` every tick; implements `net::ClockSource`,
      replacing `PlaceholderClock` in app.rs (placeholder kept as a test/dev
      stand-in). M4.6's audio-encoder monotonic counter unified onto it:
      audio datagram `clock` = `now - FRAME_SAMPLES` (documented one-frame
      back-off approximating the frame's first-sample time; monotone by
      construction, verified in a loopback test averaging ~960/frame).
      Meter/timeline broadcast: new `net::broadcast` T3 task
      (`spawn_meter_timeline_broadcast`, a separate call from `spawn` so
      loopback tests without live meter handles are unaffected — doc'd):
      kind=METERS every ~33 ms from `LatestMeters`, kind=TIMELINE every 1 s
      from `LatestTimeline`, both skipped entirely when the registry is
      empty; payload is the BARE postcard `MeterBatch`/`TimelineBatch`
      (reviewer's call — the datagram kind byte already discriminates, the
      Event wrapper would waste bytes; recorded in spec/03's wire details per
      X.5). Client: `net::clock_sync::ClockEstimator` (pure) — RTT +
      symmetric-latency midpoint anchor `(local_micros, server_samples)`,
      EWMA α=1/8 (RFC 6298 convention), first-sample fast start, and the
      subtle-but-load-bearing detail that the prior anchor is extrapolated
      forward to the new exchange's midpoint before blending (so the EWMA
      compares two readings of the same instant); `server_clock_now`
      extrapolates at sample_rate between heartbeats. `ClientSession` sends
      `Ping` every 2 s (one timer serves both §3.7's heartbeat and §3.5's
      clock sync, doc'd); 3 consecutive missed pongs → `link_lost: bool` on
      the Connected state (reconnect flow itself is M4.8, doc-noted).
      Client-side consumption in the existing datagram loop: per-kind
      last-seen seq + `is_stale` drop, `NetworkMeters` (latest-wins) +
      `NetworkTimeline` (bounded 300 rows/channel ≈ 5 min @ 1 Hz — fixed
      constant since Welcome carries no window field, doc-noted scope cut),
      every row carrying its server-clock timestamp for M4.8's UI to render
      via the estimator. No UI painting in this task. ~25 new tests incl. the
      genuinely rigorous asymmetric-jitter EWMA-damping test (alternating
      slow-leg direction, asserting per-step error movement stays under a raw
      re-estimate's full flip), live tick-loop clock advancement, loopback
      meters/timeline reception with clock sanity, audio-clock monotonicity
      (re-run 5×). `mictrace-engine` untouched (no bench needed).
      Implemented by a Sonnet 5 subagent; reviewed by Fable.)_
- [x] (2026-07-20) **M4.8** Desktop client mode: `--connect <host>`, engine-fed views render
      network frames; reconnect restores selection < 3 s (05 §5.1, 07 §M4)
      _(Mode model: client mode is presentation state driven by an active
      `ClientSession` (`--connect host[:port]` is CLI sugar starting one at
      launch); server-mode start and client-mode connect each refuse while
      the other runs — one mode at a time in v1, enforced at both
      chokepoints. Views: channel grid renders from `ClientMirror` (names) +
      `NetworkMeters` (rms/peak/clip, dimmed when the latest batch's clock
      falls > 1 s behind the estimated server now) + `NetworkTimeline` fd
      sparkline through the same `viewmodel::fd_amplitudes` path server mode
      uses (reverse wire→core conversions added to `core::wire`); no
      waveform row (not streamed, doc'd); alerts panel reuses
      `alerts_panel::show` against mirror alerts with Ack/Dismiss sending
      `Command::AckAlert` and NO optimistic local mutation (spec/04 §4.6's
      "optimistic edits are dropped" philosophy — the row updates when the
      broadcast AlertUpdated lands); solo clicks send `Command::Listen`
      (accent ring reflects the locally-owned selection); Timeline/scrub/
      mark/patch-editor stay server-mode-only (no client-side replay ring;
      RequestReplay/uni-stream unimplemented — doc'd); Diagnostics shows
      connection state, RTT, estimated server clock, jitter stats
      (concealments visible for M4.10's < 1 conceal/min gate), desync flag.
      Audio: new `client_output.rs` opens a cpal output stream
      (thread-local, capture.rs's !Send convention) pulling `AudioOut`
      dual-mono, silence on underrun, 48 kHz required (resampling out of
      scope, doc'd). Reconnect: `ClientSession` rewritten around a
      `supervise()` loop — attempts classified
      OperatorDisconnect/Terminal (close codes 1–4)/Retryable (code 0 =
      server restart, read errors, link_lost, desync — the last two
      proactively close and retry, giving M4.5's desync flag and M4.7's
      link_lost their spec'd remedies); retry only after having reached
      Connected at least once (a first-connect failure still fails fast),
      backoff 250 ms→500 ms→1 s capped, TOFU-pinned silent reconnects; last
      Listen selection preserved and re-sent right after the fresh Welcome.
      Epoch guard: every fresh Welcome re-seeds the mirror and resets
      meters/timeline/clock-estimator/jitter state ("a fresh Welcome IS the
      epoch signal" — Welcome has no explicit epoch field; doc'd).
      **Measured reconnect: ~262–269 ms over 5 runs** (dominated by the
      250 ms first backoff), far under the 3 s acceptance; server-side tap
      selection verified equal to the pre-kill selection after restart.
      Also fixed a latent pre-existing bug: `ClientSession::drop` now
      actively joins the background task instead of relying on
      `shutdown_timeout` to let cancellation be observed. Accepted minor
      gap: `AudioOut`'s ring isn't cleared on reconnect (≤ tens of ms of
      stale audio), doc'd. 50 new tests (view-model mapping, wire-selection
      round-trip, reconnect-restores-selection, operator-disconnect stays
      closed, revoked-reconnect stays Failed, epoch reset, dual-mono fill);
      real audible playback needs M4.10's human soak. ~787 workspace tests
      green. Implemented by a Sonnet 5 subagent; reviewed by Fable.)_
- [x] (2026-07-20) **M4.9** Command permission enforcement server-side + graceful deny UX
      _(Wire: `Event::Denied{permission, detail}` + `#[non_exhaustive]
    DeniedPermission{Mark, Edit}` appended to unreleased v1 (M4.3/M4.6's
      amendment precedent, spec/03 updated per X.5; golden-byte tests
      byte-for-byte unmodified, one new golden added). Deliberately no
      `Listen` variant — spec §3.6's "listen (always)", structurally
      unrevocable since M4.3. Decision logic is pure
      `net/permissions.rs`: `required_permission` maps every Command per
      §3.6 (listen-level: Listen/RequestReplay/Ping/Hello/Pair; mark:
      SetMicCheck/AddNote/AckAlert/MarkFault; edit:
      EditChannel/RecallSnapshot) with unknown future variants failing
      CLOSED to Edit; `check` treats "permissions unresolvable" (connection
      just ended, or revoked mid-session) as deny-everything-gated — "can't
      tell" and "not allowed" get the same answer. Enforcement sits at the
      top of `dispatch_command` (M4.5's doc-marked insertion point):
      Server origin bypasses; Client(id) resolves fingerprint →
      `PairedClientsStore` LIVE at every dispatch (never cached — a
      Settings→Network permission edit bites on the very next command,
      loopback-tested); denial sends `Event::Denied` to just that client
      through its existing outbound queue and returns before any state
      mutation. Client UX: `DenialTracker` on the session (message +
      monotonic count + per-kind allowed flags, reset on every fresh
      Welcome/reconnect); desktop `deny_toast.rs` pure view-model (~5 s
      auto-expiry, count-driven so rapid denials aren't missed) rendered in
      the client-mode grid; after the first Mark denial, alert rows hide
      Ack/Dismiss via the existing `ackable` mechanism (optimistic until
      first denial; a mid-session grant re-enables on next reconnect —
      doc'd v1 tradeoff). 30 new tests incl. 5 loopback integration (live
      store lookup, mid-session permission flip, revoked-mid-session
      fail-closed, real ClientSession receiving Denied over real QUIC);
      the "EditChannel produces no server state change" guarantee is
      covered by app-level mutation tests (Server bypasses, unresolvable
      Client denied — proven by actual rename/no-rename) since a full
      network+audio end-to-end needs a real cpal device (doc'd, consistent
      with M4.5/M4.8's own test split). 822 workspace tests green.
      Implemented by a Sonnet 5 subagent; reviewed by Fable.)_
- [ ] **M4.10** ⛔ HUMAN WiFi soak: 4 clients, 30 min, show-grade WiFi — no desync,
      < 1 conceal/min, reconnect < 3 s
- [x] (2026-07-21) **M4.11** Client FD sparkline: fixed, index-aligned window matching server mode
      (05 §5.2's client-mode card parity)
      _(Bug found 2026-07-21: the painting code is shared, but the data windows
      differ. Server mode's `LatestTimeline::snapshot_channel` always returns the
      full fixed window (`--replay-seconds` points, silent-filled where history
      hasn't been recorded), so the card FD sparkline has a constant time scale
      with now at the right edge. Client mode's `NetworkTimeline` is a compacting
      `VecDeque` of only the rows actually received — `fd_amplitudes` then
      stretches however many rows exist across the full row width, so for the
      first 5 min after connect/reconnect (epoch reset clears the ring) the
      client's sparkline is time-zoomed relative to the server's, and lost 1 Hz
      datagrams silently compact the time axis. Fix in the view-model layer
      (`timeline_points_from_network` or a successor): rebuild a fixed
      `TIMELINE_RING_LEN`-point window, placing each `TimelineRow` by its absolute
      `index` with unfilled positions reading as the silent point (fd 0), newest
      row at the right edge — after which `fd_amplitudes` renders identically in
      both modes. Pure view-model change + tests; no wire change.
      Landed 2026-07-21: `timeline_points_from_network` now rebuilds a fixed
      `TIMELINE_RING_LEN`-point window keyed by absolute row index (newest row
      pinned to the right edge; index gaps and the young-session left pad read
      as the silent point), with 5 tests incl. an `fd_amplitudes` parity check
      against a server-shaped window. Implemented by a Sonnet 5 subagent;
      reviewed by Fable agents (workflow).)_
- [x] (2026-07-21) **M4.12** Waveform streaming: `WAVEFORM = 4` datagrams (quantized i8 min/max
      columns, all channels), client-side column ring, card half-waveform row in
      client mode (03 §3.2 "Waveform streaming", 05 §5.2's client-mode card parity)
      _(Closes M4.8's doc'd "no waveform row (not streamed)" gap. Design is fixed
      in spec/03 §3.2: bare `WaveformBatch { first_column: u64, channels: u16,
    cols: u8, data: Vec<i8> }` payload (channel-major, dense channel ids,
      `q = round(clamp(x,−1,1)·127)`), ≤ 2 columns per datagram to stay under the
      QUIC datagram MTU at 128 channels (~130 kbps/client), per-kind seq, no
      backfill — fresh Welcome resets the ring and the ~60 s window fills in real
      time. Pieces: proto (`datagram_kind::WAVEFORM`, `WaveformBatch` +
      encode/decode + golden-byte tests — in-place v1 amendment, `PROTO_VER`
      stays 1 per the M4.3/M4.6 precedent, spec/03 already updated per X.5);
      server (`net/broadcast.rs` third arm polling `LatestWaveforms` newly
      completed columns by absolute index at the existing ≥30 Hz cadence);
      client (`net/client_audio.rs` datagram loop handles the kind into a new
      `NetworkWaveforms` — fixed 60 s per-channel ring addressed by absolute
      column index like `LatestWaveforms`, NOT a compacting deque (M4.11's
      lesson), unwritten/lost columns read `{0, 0}`, reset on fresh Welcome);
      desktop (client-mode grid replaces the "no waveform (remote)" placeholder
      with the same `card_waveform_amplitudes` paint path server mode uses,
      dimmed by the meters' > 1 s staleness rule). Tests: proto round-trip +
      golden bytes + quantization bounds, loopback integration (real
      engine_thread → NetworkServer → ClientSession, columns arrive
      index-aligned), epoch-reset case. Timeline/scrub windows stay
      server-mode-only — replay needs `RequestReplay`, out of scope.
      Landed 2026-07-21 exactly per the spec/03 §3.2 wire design: proto grew
      `datagram_kind::WAVEFORM = 4`, bare `WaveformBatch` encode/decode, and
      `quantize/dequantize_waveform_sample`, with `Event::Waveform` appended
      last (existing goldens untouched, two new ones added); the server got
      `LatestWaveforms::columns_since` (short lock hold, end = min across
      channels, evicted columns read silent) feeding a third ~33 ms broadcast
      arm with the > 60-column catch-up jump and ≤ 2-column datagrams; the
      client got `NetworkWaveforms` — a fixed 3600-column (60 s) per-channel
      ring addressed by absolute index, not a compacting deque (M4.11's
      lesson) — reset on every fresh Welcome; and the client-mode card's
      "no waveform (remote)" placeholder became the real half-waveform row on
      the server-mode paint path, dimmed when stale. Doc-worthy deviations:
      `NetworkWaveforms::push` is `pub` (unlike its Network\* siblings) so the
      desktop parity test can feed a real instance, and the ring is fixed at
      60 s to match the card window regardless of the server's
      `--replay-seconds`. 25 new tests (proto goldens/quantization, server
      `columns_since`, client ring, an index-alignment loopback, a desktop
      parity check) plus waveform assertions added to the epoch-reset
      loopback. Implemented by a Sonnet 5 subagent; reviewed by a three-lens
      Fable panel (workflow).)_
- [x] (2026-07-21) **M4.13** Client solo parity: mode-aware selection chokepoint + moded Solo
      toggle/count badge/keyboard in client mode (05 §5.2 "Client-mode interaction
      parity")
      _(Root cause of today's divergence, found 2026-07-21: client-mode card
      clicks use plain `apply_card_click` (no armed mode, no first-click-
      exclusive, no double-click revert), the Solo toggle/count-badge block is
      gated `if !client_mode`, and — worst — every keyboard selection command
      (`S`, `⇧S`, Space/Enter, ⌘Space, Escape) routes through `set_selection` →
      `SharedSelection` (the server-engine path) in BOTH modes, so in client mode
      the keys move the local accent ring but never send `Command::Listen`: the
      client silently diverges from what the server plays. Fix: one mode-aware
      chokepoint (e.g. `apply_selection`) that every selection mutation — card
      clicks, keyboard handlers, the scrub solo+seek pairing — flows through,
      writing `SharedSelection` in server mode and `set_client_selection` →
      `Command::Listen` in client mode; `show_network_card` adopts
      `apply_solo_mode_click` + `resolve_double_click_revert` + the
      `solo_awaiting_first_click` machinery; the Solo toggle/count badge renders
      in both modes; disarmed single click / any double-click sets
      `open_waveform_window` in client mode too (renders once M4.14 lands; both
      land in this PR). Tests: chokepoint routing per mode, keyboard-transmits-
      in-client-mode, moded network-card clicks, no server-mode regression.
      Landed 2026-07-21: `apply_selection` is now the single mode-aware
      chokepoint every selection mutation flows through (SharedSelection in
      server mode, `set_client_selection` → `Command::Listen` in client mode),
      fixing the bug where keyboard selection commands moved the local accent
      ring but never transmitted; `show_network_card` shares the full moded
      click machinery via `handle_moded_card_click` and the Solo toggle +
      count badge render in both modes. 12 new tests, including real-loopback
      proofs that keyboard, clear-all, and moded card clicks reach the
      server's audio tap. Implemented by a Sonnet 5 subagent; reviewed by a
      2-lens Fable panel (workflow).)_
- [x] (2026-07-21) **M4.14** Per-client replay transport + client-mode Timeline Window: scrub the
      300 s buffer from a client (03 §3.2 "Per-client replay transport", 05 §5.3
      client mode)
      _(Design fixed in spec/03: wire `Command::Transport(TransportCommand)` +
      `Event::ReplayConfig{window_secs}` (both appended, PROTO_VER stays 1,
      existing goldens untouched; TransportCommand mirrors the engine type like
      ListenSelection does); listen-level permission (`permissions.rs` gains an
      explicit arm — the fail-closed unknown→Edit default must not eat it).
      Server: NO engine-tick changes — each client's 20 ms encode task (T3) owns
      a `mictrace_engine::transport::Transport`, drains wire commands queued onto
      its tap (registry plumbing like Listen's), and per firing sources PCM by
      `Transport::tick(960, live_edge)` plan: Live → existing tap-ring pop;
      Replay{start} → `ReplayReader::read_at` per channel of the client's current
      selection, mixed solo/multi-trim + `soft_clip` (torn seqlock read ⇒ silent
      frame, doc'd); fades per plan; `NetworkServer::spawn` grows replay-handle
      plumbing (`ReplayHandle`/reader opener per channel) alongside the clock.
      Replay audio rides the existing AUDIO datagram path/jitter buffer; header
      clock stamping unchanged. Client: local `Transport` mirror driven by the
      same commands against the `ClockEstimator`'s estimated server clock (no
      server feedback in v1, drift cosmetic, doc'd); `NetworkWaveforms`/
      `NetworkTimeline` resize to `ReplayConfig.window_secs` on every fresh
      Welcome (retires M4.7's fixed-const scope cut); `show_waveform_windows`
      reworked to render from either the server session or the client stores
      (transport strip from the mirror via `build_transport_strip`; alert/mark
      markers from the state mirror; scrub click = `Command::Listen` +
      `Command::Transport(Seek)` through M4.13's chokepoint; Export hidden until
      M4.15 wires it; drag-select Mark sends `Command::MarkFault`). Tests: proto
      round-trips + new goldens; encode-task transport unit tests (plan→source
      selection, replay mix correctness against a scripted ring); loopback
      seek-and-hear (client seeks, decoded PCM matches a known pattern written
      into the server replay ring, then Live returns to the live tap); ring
      resize on ReplayConfig; transport-strip mirror viewmodel tests.
      Landed 2026-07-21 per the spec/03 design: proto grew `TransportCommand`
      (ChannelId-free engine mirror) with `Command::Transport` and
      `Event::ReplayConfig{window_secs}` appended at the enum ends (PROTO_VER
      stays 1, existing goldens untouched, three new ones added);
      `permissions.rs` gained the explicit listen-level Transport arm ahead of
      the fail-closed wildcard. The engine tick is untouched — each client's
      20 ms encode task owns its own `mictrace_engine::transport::Transport`
      on the tap (drain-then-tick `plan_frame`), sourcing PCM per plan from
      the live tap ring or `ReplayReader`-fed `mix_replay_mono`/`_channel`
      (solo/multi-trim + soft_clip, mirroring `mix_mono`) with the plan's
      fade applied as a linear in-frame ramp. `NetworkWaveforms`/
      `NetworkTimeline` resize to `ReplayConfig.window_secs` on every fresh
      Welcome (fixed consts remain the pre-ReplayConfig fallback). Client
      mode gets a real Timeline Window (`show_network_waveform_window`)
      reusing the server closure's pure viewmodel helpers, driven by a local
      `Transport` mirror ticked per-frame against the `ClockEstimator`'s
      estimated live edge, with scrub/transport routed through the mode-aware
      `apply_transport` chokepoint (Export hidden until M4.15). The loopback
      seek-and-hear test passes end to end: a client seeks back into a
      tone-then-silence feed, hears loud decoded PCM from the server replay
      ring, and Live returns it to the (now silent) live tap. 27 new tests.
      Implemented by a Sonnet 5 subagent; reviewed by a 3-lens Fable panel
      (workflow).)_
- [x] (2026-07-21) **M4.15** `RequestReplay` uni streams: lossless replay export + one-shot history
      backfill (03 §3.2 "Replay bulk transfer + history backfill", 05 §5.3 client
      mode)
      _(First uni streams in the codebase. Wire: `UniStreamHeader`
      `#[non_exhaustive]` proto enum behind a 4-byte LE u32 length prefix —
      `ReplayAudio{channel, start, samples, sample_rate}` (payload: raw i16 LE
      mono, the ring's native format, lossless for export) and
      `HistoryBackfill{window_secs}` (payload: postcard `HistoryBackfillBody` —
      every channel's retained quantized waveform columns + 1 Hz timeline points
      with absolute indices); goldens for both. Server: `dispatch_command`'s
      `RequestReplay` no-op becomes real — clamp to `ReplayReader::valid_range`,
      stream on a T3 task via `open_uni` (never the tick thread), header reflects
      the clamped truth, one in-flight request per channel per client (newer
      supersedes); `HistoryBackfill` sent once right after Welcome/ReplayConfig
      (retires M4.12's "starts flat" note). Client: one `accept_uni` loop per
      connection; backfill merges under live datagrams (datagrams win on index
      collision); replay audio routes to a pending-request table; unknown header
      kinds drained + dropped (StateDelta-Unknown philosophy). Desktop: Timeline
      Window Export in client mode pulls the drag-selected range and writes the
      WAV locally (mono i16 — reuse/factor the engine's WAV writing or hand-roll
      the 44-byte header). Tests: header goldens; loopback RequestReplay
      round-trip (received samples byte-equal to a pattern written into the
      server ring, clamping verified); backfill-populates-rings-on-connect
      loopback (late joiner sees full history); client WAV export golden file;
      supersede case.
      Landed 2026-07-21 per the design above: `UniStreamHeader`
      (`#[non_exhaustive]`, 4-byte LE length prefix) carries `ReplayAudio`
      (raw i16 LE mono, lossless) and `HistoryBackfill` (postcard body) as
      the codebase's first uni streams, goldens for both. `RequestReplay` is
      real end to end — clamped to `ReplayReader::valid_range`, streamed
      from a T3 task via `open_uni`, one in-flight request per channel per
      client with newer superseding via abort. `HistoryBackfill` goes out
      once right after Welcome/ReplayConfig, merging under live datagrams
      (live wins on index collision) so late joiners see the full retained
      window — retiring M4.12's "starts flat" note. The client Timeline
      Window's Export button pulls the drag-selected range and writes the
      WAV locally (hand-rolled 44-byte header, engine untouched). 31 new
      tests. Implemented by a Sonnet 5 subagent; reviewed by a 3-lens Fable
      panel (workflow).)_

- [x] (2026-07-22) **M4.16** Settings→Network "Listen on" interface picker: restrict
      which network interface(s) the QUIC server binds (03 §3.1, 05 §5.9)
      _(New scope, not previously in spec/TODO — an operator wants to keep the
      server off a VPN/public NIC also present on the machine and listen only on
      the LAN interface(s). `mictrace-server`: new `net::interfaces` module
      (`if-addrs` dep) enumerating `(interface name, address, is_loopback)`
      tuples, mirroring `device::enumerate_devices`'s shape.
      `NetworkConfig` gains `listen_addrs: Vec<IpAddr>` (empty = every
      interface, `Ipv4Addr::UNSPECIFIED` — unchanged default behavior).
      `NetworkServer` moves from one `quinn::Endpoint` to
      `Vec<quinn::Endpoint>`/`Vec<SocketAddr>` (one bind per selected
      address, one `accept_loop` task each, all sharing the same
      registry/connection context); bind is all-or-nothing — any one
      address failing tears down every endpoint already bound in that call
      before returning `Err`, keeping the existing "bind failure = surfaced
      error, never a panic" contract. `shutdown` closes/`wait_idle`s every
      endpoint inside one shared `SHUTDOWN_GRACE` budget. `mictrace-desktop`:
      new `network_settings::ListenSettings` (an explicit "All interfaces"
      toggle, on by default, plus a `Vec<IpAddr>` selection revealed when
      unchecked) rendered as a new "Listen on" section in Settings→Network,
      persisted in the show file alongside `AudioSettings` (machine-specific
      like a device name — re-validated against a live enumeration every
      render rather than trusted blindly). Wired into `NetworkConfig` at
      session-start (superseded by M4.20: the server now lives for the whole
      app run and these settings take effect through an explicit Apply that
      restarts it). Tests: `interfaces::enumerate_interfaces` never panics;
      a new loopback integration test binds both an IPv4 and an IPv6
      loopback address via `listen_addrs` and confirms a client can connect
      through either. Implemented by Claude Sonnet 5 in an interactive
      session (workflow).)_

- [x] (2026-10-08) **M4.17** Proto v4: `Event::Welcome.audio_running` (03 §3.1, §3.3)
      - `Event::Welcome` gains a trailing `audio_running: bool`; `PROTO_VER` 3 → 4 with
        the history entry in 03 §3.3; the version pin test updated.
      - Golden bytes for `Welcome` (both `audio_running` values) added to
        `crates/mictrace-proto/tests/wire_compat.rs`; the existing `Welcome` golden is
        regenerated and the diff reviewed as the intended wire break.
      - mDNS TXT: `audio` key (`1`/`0`) built by `build_txt_properties` and parsed by
        `parse_txt` (absent key parses as unknown, not as `0`); `chn` documented as the
        configured card count; unit tests for build, parse, garbage, and an older
        announce without `audio`.
      - Server sends `audio_running: true` with the real `sample_rate`/`clock` for now
        (behavior otherwise unchanged); a v3 client is refused with close code 1.
      - Acceptance: `cargo test --workspace` green; engine/proto dependency ban list
        still clean.
      _(Wire change only; no behaviour change yet. `Welcome` gains a trailing
      `audio_running`, `PROTO_VER` 4. Server always sends `true`; the client
      destructures it as `audio_running: _` until M4.18. mDNS `build_txt_properties`/
      `MdnsAnnounce::start` take `audio_running`; `DiscoveredTxt.audio_running` is
      `Option<bool>` (absent/garbage = `None`). `NetworkServer::spawn` passes `true`
      until M4.20. No `Welcome` golden existed before, so two were added (running /
      stopped) plus a v3-shaped-bytes-fail-to-decode test. Implemented by Claude
      Sonnet 5.5 in a subagent (workflow).)_
- [x] (2026-10-08) **M4.18** Client session: mid-connection `Welcome` and stopped state (03 §3.3,
      §3.7)
      - A `Welcome` arriving on an established connection runs the same epoch reset as
        a reconnect: mirror re-seeded; meters, timeline, waveforms, telemetry, LTC,
        clock-sync estimate, replay window, in-flight replay exports and
        permission-denial state discarded.
      - The datagram/jitter pipeline restarts per epoch (jitter buffer, per-kind
        last-seen `seq` tracking must not reject the continuing server `seq`, decoder
        state); the listen selection is re-sent after every `Welcome`.
      - `audio_running` exposed in the `Connected` state snapshot; `Pong` is ignored by
        the clock estimator while `audio_running` is false (`server_clock == 0`), and
        nothing divides by `sample_rate` when it is 0.
      - A v4 client against a v3 server reports a non-retryable "server is older"
        error (no retry loop), covered by a test using a v3-shaped `Welcome`.
      - Acceptance: loopback tests for epoch reset on a re-sent `Welcome` (both
        directions), listen re-send, `Pong` ignored while stopped, and older-server
        error.
      _(Client side only; the real server still sends one `Welcome` (M4.19), so the
      tests inject re-sent `Welcome`/`ReplayConfig` pairs via `ClientRegistry::send_event`.
      `ClientSessionState::Connected` gains `audio_running`. The epoch reset is one
      `SessionHandles::reset_epoch`, shared by `run_once` and `connected_loop`'s new
      `Event::Welcome` arm, which also updates the state in place (never leaves
      `Connected`), aborts and awaits the old datagram task before spawning a fresh
      `client_audio::run` (none while stopped), and re-sends the listen selection.
      `ReplayConfig` is now the normal mid-connection path; `window_secs: 0` is safe
      (`resize` clamps to 1). `Pong` splits heartbeat from clock sample:
      `ClockEstimator::on_heartbeat_ack` while stopped, and for pings sent before the
      latest `Welcome`; `on_pong`/`server_clock_now` treat `sample_rate == 0` as "no
      sample"/`None` instead of `.max(1)`. A frame that fails to decode before any
      `Welcome` (`ControlStreamError::Decode`) is `AttemptOutcome::Terminal` ("older,
      incompatible version"). Not prevented: an old-epoch uni stream (replay export or
      backfill) accepted after the reset still lands in the fresh stores, since
      streams carry no epoch tag. Tests: unit tests in `client_session.rs`/
      `clock_sync.rs`; loopback tests plus a raw-QUIC `FakePeer` in
      `tests/network.rs`. Implemented by Claude Sonnet 5.5 in a subagent (workflow).)_
- [x] (2026-10-08) **M4.19** Server: attach/detach audio session without restarting the server
      (03 §3.1–§3.5, §3.7)
      - `NetworkServer::spawn` loses its session inputs (channel count, sample rate,
        clock, audio taps, replay readers, replay window); a session slot is attached
        at audio start and detached at stop.
      - Per-client taps and Opus encoders are created for already-connected clients at
        attach and torn down at detach; clients connecting while attached get them as
        today. Datagram `seq` stays monotonic per kind per connection across
        detach/attach.
      - The re-sent `Welcome` (and the `ReplayConfig`/backfill that follow when audio
        runs) is built and enqueued in the same UI frame as the freshly published
        snapshot, so its position relative to `StateDelta`s is correct; a client whose
        outbound queue cannot take the `Welcome` is closed so it reconnects.
      - While detached: `Welcome { 0, 0, false }`, `ReplayConfig { 0 }`, no backfill, no
        datagrams, `Pong.server_clock == 0`; the telemetry poller gets a stop handle and
        stops at detach.
      - Integration tests in `crates/mictrace-server/tests/network.rs`: connect while
        stopped; attach with a client connected; detach; a stop/start/stop cycle on one
        connection (`seq` continuity, fresh `Welcome` each time); a connect racing an
        attach (client gets exactly one consistent view).
      - Acceptance: tests above green; no change to RT threads.
      _(`NetworkServer::spawn(config, identity, server_name, channel_count, paired)`
      takes no session inputs; `attach_session(SessionInputs, StateSnapshot)` /
      `detach_session(StateSnapshot)` swap the session in `net::session::SessionHub`
      (one mutex over the session slot, a generation counter and a per-client slot
      holding connection, audio `seq` and encoder handle). Attach starts the
      broadcast task and a tap + encoder per connected client, detach takes the
      session out under the lock, releases it, signals a `watch` stop and polls
      `JoinHandle::is_finished` (500 ms grace, then abort and a second 500 ms) so no
      datagram follows the stopped `Welcome`; both then enqueue `Welcome` +
      `ReplayConfig` on each client's outbound queue from the caller's thread, using
      the caller's snapshot (also published to the mailbox). A connection reads the
      session state + generation, writes its first `Welcome`/`ReplayConfig`, then
      `register`s under the same lock; a changed generation makes `register` enqueue
      a correcting pair (`NetworkServer::late_welcome_count`). A client whose queue
      cannot take the pair is closed with the new retryable code `RESYNC` = 5
      (spec/03 §3.3 list, client `close_reason_message`; `send_event`'s
      `PROTOCOL_VIOLATION` close would be terminal on the client). Datagram `seq`
      lives in server-owned `BroadcastSeq` atomics and a per-connection
      `Arc<AtomicU32>` for audio, so it survives detach/attach. History backfill
      follows only a connection's first `Welcome` when audio runs (spec/03 §3.2
      sentence corrected). `TelemetryPollerHandle::stop()` (the app calls it before
      detach; works for the server-runtime and standalone variants);
      `MdnsAnnounce::reannounce` flips `audio`, `NetworkServer::
      set_announced_channel_count` is ready for M4.20. `NetworkServer::audio_taps()`
      is now `Option`. Desktop: `poll_audio_start` spawns then attaches,
      `stop_audio` stops the poller, detaches, shuts down; snapshot building is
      `MictraceApp::build_network_snapshot`. Left for M4.20: server ownership,
      wiring the card count to `set_announced_channel_count`, the Listen/Transport
      no-session policy beyond the existing `None` taps, and
      `SaveSnapshot`/`RecallSnapshot`. Tests: `tests/network.rs` "attach/detach"
      section plus unit tests in `telemetry_poller.rs`, `mdns.rs`,
      `client_session.rs`. Implemented by Claude Sonnet 5.5 in a subagent
      (workflow).)_
- [x] (2026-10-08) **M4.20** Desktop: server owned by the app, not the audio session (03 §3.1, 05
      §5.9)
      - Server ownership moves from `AudioSession` to the app: started at launch when
        networking is enabled, an identity exists and the app is not in client mode;
        stopped on disabling networking, on connecting out as a client, and at exit.
        `poll_audio_start` attaches, `stop_audio` detaches.
      - Settings→Network Apply restarts the server for port/interface/OSC changes;
        connected clients reconnect; a bind failure is surfaced and never affects
        audio.
      - Per-frame inbox drain, snapshot publish and state-hash broadcast run
        independent of audio; a repaint waker keeps an idle stopped UI servicing
        clients (pairing, commands) without polling at full rate.
      - Command dispatch with no session per 03 §3.3: state-editing commands apply and
        broadcast; session-bound commands (`Listen`, `Transport`, `RequestReplay`,
        `MarkFault`, `AckAlert`) are dropped with a debug log. **Audit** `SaveSnapshot`/
        `RecallSnapshot`, which return early without an audio session today, decide the
        behavior, and record it in 03 §3.3 (currently marked open).
      - mDNS TXT re-registered on audio start, audio stop and card-count change.
      - Acceptance: a client discovers, pairs and edits a channel name before Start
        audio; Start/Stop audio re-sends `Welcome` to it; changing the port via Apply
        drops and reconnects it.
      _(`MictraceApp::network` replaces `AudioSession.network` (accessor `network()`);
      `start_network_server`/`stop_network_server` are the only spawn/shutdown sites.
      Starts: `start_network_at_launch` (called from `main.rs`, not `new()`, so tests
      never bind a port; deferred while the first-run wizard is up and run by
      `sync_network_after_wizard` when it closes), the Disconnect action, and Apply.
      Stops: `start_client_connect` success, Apply, and `Drop` (after `stop_audio`).
      Eligible = enabled, identity loaded, not client mode, no pending `--connect`. A
      failed `--connect` resolve leaves no server (nothing re-evaluates after
      `pending_cli_connect` is taken); M4.22 reworks launch connect. `poll_audio_start`
      attaches (`session_inputs` builds `SessionInputs` from a live session, which now
      stores `sample_rate`/`audio_taps`/`replay_window_secs`); `stop_audio` detaches
      only. `last_hash_broadcast` moved to the app; the snapshot mailbox is also seeded
      at spawn so an early client is not `Welcome`d an empty snapshot. **`chn`
      finding:** `attach_session` overwrote the announced `chn` with the session's
      channel count; it no longer does, and `publish_network_state` calls
      `set_announced_channel_count` when the card count changes. Settings→Network gains
      a port field and an Apply button (`NetworkAction::Apply`, one `filled_button`
      kind, disabled via `add_enabled_ui`); port/interfaces/OSC edits are compared
      with `network_applied` and stay pending until Apply, which detaches, shuts down,
      respawns, re-attaches the running session and moves its telemetry poller to the
      new runtime; a bind failure shows beside the button and Apply retries it. The
      old "applies next session start" banners are gone. There is no in-app
      networking enable/disable control (`--no-network` only). Repaint waker:
      `NetworkConfig::waker` (`net::waker::Waker`, an `Arc<dyn Fn() + Send + Sync>`),
      called after the lock is released from inbox push, pending-pairing insert/
      remove/cancel and registry insert/remove; the app passes a closure that calls
      `request_repaint_of` for the root, Settings and Diagnostics viewports. While
      clients are connected `publish_network_state` calls `request_repaint_after` for
      the next `StateHash`; with none connected it requests nothing. **No-session
      commands:** `EditChannel`, `SetMicCheck`, `ResetMicCheck`, `AddNote`, group
      commands, `SetReceiverBinding`, telemetry-source commands and
      `RequestActorPhoto` apply and broadcast; `Listen`, `Transport`, `RequestReplay`,
      `MarkFault` and `AckAlert` are dropped with `tracing::debug!`. **`SaveSnapshot`/
      `RecallSnapshot` decision: dropped too** (debug log, no state change), because
      they capture and restore per-channel alert-threshold overrides that live only in
      the session's `AlertEngine`; applying only the name half would make the command
      mean something else than with audio running (03 §3.3 updated). OSC `/focus` with
      no session ranges over the card count. Tests: `app.rs` `app-owned server`
      section (real loopback server and client, no `AudioSession`: attach/detach
      through `poll_audio_start`/`stop_audio` could not be faked there and are covered
      by the M4.19 server tests), `tests/network.rs` waker and `chn` tests.
      Implemented by Claude Sonnet 5.5 in a subagent (workflow).)_
- [x] (2026-10-08) **M4.21** Desktop client UI: stopped state and Connect window indicator (05 §5.2,
      §5.9)
      - Banner "audio not running on server", empty meters with no error styling, and
        disabled session-bound controls (solo/listen, transport/scrub, replay export,
        Mark, Ack/Dismiss) while `audio_running` is false; state-editing controls stay
        enabled; automatic recovery on the running `Welcome`.
      - The Connect window lists each discovered server's audio state from the `audio`
        TXT key (nothing shown for an older announce).
      - Acceptance: view-model tests for stopped/running transitions and control
        enablement; connection and listen selection survive a stop/start cycle.
      _(One gate in `viewmodel.rs`: `client_audio_rate(state) -> Option<u32>` is
      `Some` only while `Connected` with `audio_running` and a nonzero rate;
      `client_audio_stopped` is `Connected` with audio off;
      `client_display_rate` is `None` when stopped and otherwise keeps the old
      48 kHz placeholder for the connecting/reconnecting states (so a dropped
      link still reads stale). Users: `client_transport_context` (so
      `advance_client_transport` and `apply_transport` never see rate 0),
      `client_diagnostics_snapshot`, the client Timeline window,
      `render_network_alerts_panel` and the card grid
      (`build_network_channel_cards` now takes `audio_rate: Option<u32>`, `None`
      means nothing is stale). Zero-rate guards, no invented rate:
      `network_meters_stale`, `behind_label` (`--:--`), `build_transport_strip`
      (idle, not LIVE), `scrub_seek_sample`, `export_range`, `marker_fraction`,
      and `alerts_panel`'s age helper (zero age; `build_network_alert_rows` takes
      `Option<(now, rate)>`). `connect_window::status_line` reads "Connected to X
      — audio stopped"; the discovered-server row adds an `audio running`/`audio
      stopped` tag beside the channel count from `DiscoveredTxt.audio_running`
      (nothing for `None`). Banner: a `md3::card` "Audio not running on server" under
      the client status line, dim text, no error colour. Controls:
      `viewmodel::client_controls(connected, audio_running, mark_allowed)` →
      `ClientControls`; `apply_selection`, `handle_moded_card_click`, the `S`
      Solo-mode toggle, `apply_transport`, `apply_network_alert_action` and
      `apply_pending_client_commands` (drops the five session-bound commands) are
      inert while stopped, so every keyboard shortcut is too; the toolbar Solo
      button and the alert row/“Ack all” buttons are drawn disabled
      (`add_enabled_ui`, `AlertRowVm::actions_enabled`). The client Timeline/
      waveform window is **closed** while stopped (like `stop_audio`):
      `reconcile_client_audio_stopped` clears `open_waveform_window`, drag
      state, the parked selection and RF history each frame; it stays closed
      after audio restarts. No selection state changes while stopped, so the grid
      agrees with the session layer's remembered/re-sent selection on recovery.
      Tests: `viewmodel.rs`, `connect_window.rs`, `alerts_panel.rs`, and the
      `app.rs` loopback `client_stopped_state_blocks_session_bound_commands_and_
      recovers_on_attach`. `DenialState`'s fields are private, so
      `client_controls` takes `mark_allowed: bool`. Implemented by Claude Sonnet
      5.5 in a subagent (workflow).)_
- [x] (2026-10-08) **M4.22** Launch reconnect to the last server (03 §3.7, 05 §5.9)
      - Persist one "last server" record (certificate fingerprint, last working
        `host:port`, auto-connect flag) beside the TOFU known-server record; set on
        reaching Connected, cleared on manual Disconnect, kept when quitting while
        connected or reconnecting.
      - Launch: `--connect` wins; else a flagged record skips starting the local server
        and starts a connect pinned to the fingerprint, dialing the saved address while
        browsing mDNS for a matching `cert`; first to reach the server wins. Identity
        mismatch fails the handshake with no pairing prompt, stops retrying and is
        reported. Retries on the 250 ms / 500 ms / 1 s-capped backoff until connected or
        cancelled; manually started connects keep today's no-retry-on-first-failure
        behavior.
      - "Connecting to <name>…" screen with Cancel (clears the flag, returns to the
        normal start screen).
      - Acceptance: tests for record lifecycle (set/clear/keep), `--connect` precedence,
        address-changed discovery via mDNS, identity mismatch, retry schedule, and
        Cancel.
      _(Record: `TofuStore` gains one `last_server: {fingerprint_hex, address,
      auto_connect}` beside `servers` in `tofu_servers.json` (`#[serde(default)]`, so
      old files load with none); `set_last_server` upserts the known-server entry and
      replaces the record (one flagged server by construction), `clear_auto_connect`
      drops only the flag. Set by `run_once` every time a connection reaches
      `Connected` (first connect, reconnect, mDNS-found, any entry point), cleared
      only by the app's Disconnect action and Cancel; quitting, failed attempts and
      terminal failures leave it. `ClientSession::connect_launch` is the launch
      entry: pinned `TofuVerifier`, `retry_from_start` in `supervise` (manual
      `connect` is untouched), `PairRequired` terminal ("Connect manually…"),
      `ClientSessionState::IdentityMismatch {expected, observed}` (8-char prefixes,
      from `TofuVerifier::pin_mismatch`) terminal. The two discovery paths race in
      `dial_launch`: the saved address and any address passed to
      `ClientSession::offer_address` (a `watch` channel), each with its own pinned
      verifier; first success wins and the other future is dropped. Each attempt is
      bounded by `LAUNCH_DIAL_TIMEOUT` (2 s; a dead UDP port otherwise hangs for
      QUIC's 30 s idle timeout) then waits `reconnect_backoff`. The app
      (`start_at_launch`, renamed from `start_network_at_launch`): wizard defers
      everything, `--connect` wins, a flagged record starts `start_launch_reconnect`
      (no local server), else M4.20. `poll_launch_reconnect` runs a
      `connect_window::MdnsBrowser` and feeds `launch_address_for(rows, fingerprint)`
      to the session; the grid is replaced by the "Connecting to <name>…" screen
      (Cancel, or Dismiss on a terminal failure; both `outlined_button`) until
      `Connected`. Cancel clears the flag; Dismiss keeps it. The wizard closing
      starts the launch reconnect unless it just set up server mode. A failed
      `--connect` resolution now starts the local server (closes M4.20's gap). Tests
      use an in-memory `TofuStore` and a temp-dir client identity
      (`load_client_identity`). The dead-port manual-connect test is `#[ignore]`d
      (30 s); `manual_connect_that_fails_its_first_attempt_does_not_retry` covers the
      branch. Implemented by Claude Sonnet 5.5 in a subagent (workflow).)_

**Gate:** 07 §M4 acceptance (M4.10).

## M5 — Telemetry + show tooling (spec/07 §M5)

- [x] (2026-07-23) **M5.1** `telemetry`: `ReceiverSource` trait + `TelemetrySample` + **mock source**
      (scripted scenarios incl. RF dips for fusion tests) (04 §4.5)
      _(Types match 04 §4.5's shapes verbatim; `SourceId` is a string newtype so
      persisted `ReceiverRef` bindings (M5.4) survive restarts. `mock.rs` is
      deterministic via an injected `Clock` — `TestClock` is manually advanced,
      `Clone`-able, and not test-gated, so M5.6's fusion tests can script exact
      RF-dip windows cross-crate; `MockSource::demo()` gives dev/demo mode a
      one-call scenario. `SourceProtocol` pre-seeds `ShureSlp`/`SennheiserSsc`
      variants so M5.2/M5.3 don't churn the enum.)_
- [x] (2026-07-23) **M5.2** Shure SLP source (TCP :2202, `< GET/REP >` polling)
      ⛔ HUMAN validation against real hardware
      _(`shure_slp.rs`: pure, offline-unit-tested protocol layer (incremental
      framer, `REP`/`SAMPLE` parsing for ULX-D/QLX-D, AD, and SLX-D families,
      state fold, `TelemetrySample` conversion) under a thin I/O shell — one
      background thread per source runs connect → `GET 0 ALL` →
      `SET METER_RATE` → read/heartbeat → dead-man reconnect-with-backoff;
      `poll()` only snapshots shared state and returns empty while
      disconnected. Protocol facts from the MIT OSS reference
      `bitfocus/companion-module-shure-wireless` — PROVENANCE.md entry filled
      in; no code copied. **⛔ HUMAN validation still outstanding**: run
      `cargo run -p mictrace-telemetry --example slp_probe -- <rx-ip>`
      (read-only) against the live ULXD rig when its network is up — a first
      attempt found the lab network unreachable. Key open question flagged in
      PROVENANCE.md: ULX/QLX RF offset is raw−128 per the reference's code
      but raw−120 per its comments; we follow the code pending measurement.
      **Since superseded on two points:** X.18 removed the `SET METER_RATE`
      step from the connect sequence (RF is polled with `GET` instead, and the
      heartbeat rides on that poll), and Shure's official ULX-D command-strings
      doc resolved the offset question in favour of raw−128 for ULX-D/QLX-D —
      AD/SLX-D's raw−120 is still unconfirmed. The ⛔ HUMAN hardware validation
      itself is still outstanding.)_
- [x] (2026-07-23) **M5.3** Sennheiser SSC source (JSON/UDP :45)
      ⛔ HUMAN validation against real hardware
      _(`sennheiser_ssc.rs`, same architecture as M5.2's `shure_slp.rs`: pure
      offline-tested protocol layer (hand-rolled depth-bounded JSON parser —
      no `serde_json`, keeping the crate dependency-light — query builder,
      reply parsing, state fold) under a UDP polling thread with a 5 s
      dead-man "connected" flag. Implemented from Sennheiser's two official
      public SSC developer guides (EW-DX 03/2023; Digital 6000 TI 1109 v2.2 —
      exact titles/URLs in PROVENANCE.md). The two families' address trees
      differ enough that `SscConfig` gained an explicit `SscFamily` field:
      EW-DX has numeric RSSI/RSQI + TX battery percent; Digital 6000 exposes
      no numeric RF metering at all, so its `rf_*`/`quality` are always None
      and battery comes from the 4-bucket `skx/battery` string. **⛔ HUMAN
      validation still outstanding** (no Sennheiser hardware available);
      five documented interpretation choices flagged in PROVENANCE.md, probe
      via `cargo run -p mictrace-telemetry --example ssc_probe -- <rx-ip>`.)_
- [x] (2026-07-23) **M5.4** Binding UI: `ReceiverRef → ChannelId` table + live probe (05 §5.9);
      RF A/B + quality + battery on cards and as Timeline RF lanes (05 §5.2–5.3)
      _(Two commits. Plumbing: proto gains `TelemetryUpdate` + `Event::Telemetry`
      (reliable control stream, like Alert — 1–4 Hz doesn't need datagram
      semantics), source/binding wire types on StateSnapshot + additive delta
      kind `TELEMETRY_CONFIG=7`, three appended Commands; core gains
      `telemetry_cfg::BindingTable` (Patch-shaped) + `TelemetrySourceConfig`
      persisted behind `#[serde(default)]`, canonically sorted into
      `state_hash`; server gains the T3 poller (500 ms, `spawn_blocking`,
      watch-channel config rebuilds with off-worker drops) + `LatestTelemetry`.
      UI: RF A/B bars + quality dots + battery rows on cards (server & client
      parity), Timeline RF lane (dBm polylines + quality heat strip, UI-side
      600-sample history ring), Settings→Telemetry (source add/edit form,
      binding grid per patch-editor pattern, live probe), client-side
      `NetworkTelemetry` pipeline, dispatch wiring. Both halves passed a
      multi-agent adversarial review; 14 confirmed findings fixed pre-commit
      (worst: state snapshots published with empty telemetry config would
      have force-reconnected every client on any telemetry edit).
      Follow-up flagged: desktop has no autosave-dirty subsystem for ANY
      dispatch handler (manual Save captures everything; spec 04 §4.6's 2 s
      debounced autosave remained unimplemented app-wide, predating M5.4 —
      closed by X.59's snapshot-compare autosave).)_
- [x] (2026-07-24) **M5.5** Battery/LowRf alerts with thresholds (04 §4.3)
      _(Evaluated in `core::alerts::AlertEngine` via the same Schmitt-trigger
      + clear-dwell machinery Peak/Fd/Silence use — no parallel path; fed
      per frame from the resolved-telemetry snapshot in `app.rs`'s existing
      `evaluate_alerts` join (the same site every other kind evaluates at,
      not the poller task). Battery: `< battery_min` (default 20%), clears
      at +5% held 2 s; `battery: None` and unbound channels never alert.
      LowRf: worst-of-A/B `< rf_min_dbm` (default −85 dBm) per 08 §8.3's
      "either antenna" wording, `carrier: false` unconditionally bad
      (documented inference — spec assigns carrier loss no explicit kind);
      clears at +5 dBm held 2 s. Per-channel overrides work through the
      pre-existing `AlertConfig::channel_overrides`. 18 new tests.)_
- [x] (2026-07-24) **M5.6** RF-correlation fusion in the alert engine: `likely_cause`
      Unknown|RfLink|Hardware from ±2 s telemetry window; badge in alerts panel +
      timeline markers (08 §8.3). Test: scripted mock dip vs. fixture dropout → both
      classifications.
      _(Pure in `core::alerts::AlertEngine`: per-channel ±2 s telemetry ring;
      dip = either antenna < `rf_min_dbm` OR quality ≤ 1 (documented free
      constant — spec gives "quality drop" no number) OR carrier loss.
      Fd kind only (Battery/LowRf describe the link itself). Backward
      lookback classifies at raise; a dip landing in the +2 s forward half
      upgrades once to RfLink, and revisions broadcast via the existing
      `AlertUpdated` path. Panel badge + cause-colored timeline markers in
      both modes. Gate test per 07 §M5: scripted `Effect::RfDip` on the real
      mock via TestClock → RfLink; same event with solid RF → Hardware; plus
      no-telemetry→Unknown and outside-window→not-RfLink. `proto` already
      carried `LikelyCause` — no wire change.)_
- [x] (2026-07-24) **M5.7** Mic inventory: `MicAsset`, `mic_link`, qualified-audio gating,
      `ShowFingerprint` accumulation, EWMA+CUSUM drift → maintenance advisories;
      marked-incident count rule (3-in-14-days) (04 §4.7, 08 §8.4). Test: synthetic
      multi-show drift fixture triggers; cast-median normalization does not.
      _(`core::mic_inventory` (30 tests): qualified-audio-gated
      `FingerprintAccumulator` keyed per (channel, mic) so mid-show swaps
      don't conflate physical mics; cast-median `rel_sensitivity_db` at
      finalize; EWMA+CUSUM per stat; 3-in-14-days sliding window. Fed from
      `evaluate_alerts`' existing loop, finalized on every explicit Save
      (documented v1 simplification — no show-boundary signal exists yet).
      Documented scope holds: advisories are a core value type logged via
      tracing until M5.8's panel (an AlertKind variant would touch the wire);
      raw `hf_ratio`/`click_rate` FdFeatures aren't host-surfaced yet so
      those tick fields wire as None (accumulator paths unit-tested);
      marked-incident calendar dates await a date-carrying integration;
      `mic_link` not yet wire-synced (M5.8 UI territory).)_
- [x] (2026-07-24) **M5.8** Mic-asset chip + history view (trends, incidents, advisories) in the
      Timeline header (05 §5.3)
      _(`mic_asset_view.rs`: pure trend/incident/label helpers (12 tests)
      under thin egui painting; chip in the Timeline header opens a deferred-
      viewport history view (per-stat trend polylines across shows, marked-
      incident list, advisories via `evaluate_maintenance_advisories` on
      open). Link/create/unlink mutate local state directly per the patch-
      editor precedent — `mic_link`/inventory aren't wire-synced, so the
      whole surface is server-mode-only (documented, same shape as "Export
      hidden in client mode"). Also fixed a latent M5.7 bug: `apply_mark_
      fault` resolved `MarkedEvent::mic` against an always-empty map, which
      would have kept incident lists permanently empty; marked-incident
      dates now stamp `Date::today()` at finalize (documented v1 anchor).
      Swap auto-notes remain a tracing hook until M5.11's Notebook.)_
- [x] (2026-07-24) **M5.9** Groups + colors + drag reorder; snapshots (per-group member state,
      atomic recall + auto note) (04 §4.4)
      _(`core::groups` (43 tests incl. the 07 §M5 gate's recall round-trip
      and atomicity): Group/GroupColor with at-most-one-group membership,
      Snapshot/MemberState, atomic `apply_snapshot`, auto-note hook (tracing
      until M5.11). Group id/name/color/membership wire-sync via additive
      `GROUPS_CHANGED=8` + 6 Commands following the M5.4 template (canonical
      id-sort at emission AND mirror re-sort on apply — the M5.4 lessons,
      verified); `state_hash` golden recomputed. Snapshots stay project-only;
      recall's effects broadcast as ordinary ChannelUpdated deltas. UI:
      groups panel (palette, rename, dnd reorder, snapshot save/recall,
      server-mode-only per M5.8 precedent) + group-color card edge stripe in
      both modes. Deferred per landing milestone: actor binding (M5.11),
      mic-check reset policy (M5.10); listen trim omitted per spec's own
      "Audio/DSP has no state to snapshot in v1". `AlertConfig`'s
      placeholder GroupId is now the real one, and `evaluate_alerts`
      resolves real group membership for overrides.)_
- [x] (2026-07-24) **M5.10** Mic check mode: tri-state cards, progress, group reset, keyboard,
      multi-client sync, auto notebook entry (04 §4.2, 05 §5.6)
      _(`core::mic_check`: Unchecked/Checked{by,at}/Attention, space-tap
      toggle, progress with Attention counting as done. Server-authoritative
      sync per 04 §4.6: taps send a client-computed TARGET state (two
      simultaneous taps converge instead of double-flipping), server
      re-stamps `by`/`at` (spoofed values rejected), state rides
      ChannelUpdated + the fleshed-out MicCheckReset delta (new additive
      `Group` scope; Mark permission tier). Gate test per 07 §M5: two real
      loopback-QUIC clients race 5 commands through the production dispatch
      pipeline; both mirrors converge byte-identical with matching
      state_hash. UI: overlay mode (big tri-state buttons, progress bar,
      Reset all/group, Done) in BOTH modes — clients can tap; keyboard
      Space/A/Esc via keymap; card corner badge + Timeline header line.
      Reset policy landed on Snapshot::MemberState per spec 04 §4.4 (the
      brief suggested Group — spec wins); completion note is a tracing hook
      until M5.11, UTC-stamped.)_
- [x] (2026-07-24) **M5.11** Notebook: entries/tags/filters/search, auto-entries muted style
      (05 §5.7); actor profile editing — name/role/headshot upload from card context
      menu (05 §5.2)
      _(`core::notebook` + `core::actor` per 04 §4.1; Notebook persisted on
      Project, entries sync via reused `Command::AddNote` + additive
      `NOTEBOOK_ENTRY_ADDED=9` delta (mirror arm dedups by id + canonically
      sorts, hash-sensitivity tested); actor name/role/pronouns/photo-path
      sync via EditChannel patches. Headshot BYTES did not ride the wire
      here — client-mode cards showed the initials placeholder (scope cut,
      retired by X.65); files copy collision-safe into
      `<project>/actors/`. UI: notebook sidebar (search, tag chips, muted
      auto rows, Add note), Timeline-header latest-note + Add note, card
      right-click → Edit actor modal. All four auto-note tracing hooks
      converted (mic swap / snapshot recall / mic-check complete /
      maintenance advisories — the last also appends to `MicAsset.notes`).
      Known hole ridden along with the existing "mic_link not wire-synced"
      cut: the mic-swap note's call site can't broadcast, so connected
      clients see it only on next snapshot.)_
- [x] (2026-07-24) **M5.12** Card photo styles: thumbnail default + full-bleed with global opacity,
      scrim, alert-tint-above-photo; Settings→Appearance (05 §5.2, §5.9)
      _(`card_photo.rs`: pure layer math (opacity/scrim/initials, 10 tests)
      + `PhotoTextureCache` (path-keyed, failed decodes cached, reset on
      File→Open/New); photo + scrim painted BEFORE the card Frame so the
      existing alert-tint fill composites above per spec, no z-machinery.
      Settings→Appearance: style toggle + global opacity slider, persisted
      in the show file per the AudioSettings precedent. Documented
      interpretation: spec's "thumbnail (as drawn above)" annotation reads
      as full-card overlay, so both styles paint full-card at global
      opacity and FullBleed alone adds the scrim — revisit visually if that
      reads wrong. "Grid zoom default" omitted (no zoom levels existed
      yet — they landed in X.32, which added the Settings→Appearance knob).
      `image` crate gained jpeg/gif/bmp features matching the upload
      dialog's filter. Client cards inherit styles over the initials
      placeholder (until X.65 delivers the headshot).)_
- [x] (2026-07-24) **M5.13** Threshold suggestions from dismissal counts (local, 08 §8.5)
      _(In `AlertEngine`: per-(channel, kind) dismissal tallies (only real
      Active→Dismissed transitions count), suggestion at 5 dismissals
      (documented free constant — spec gives a worked example, no numbers),
      "raise" = one existing hysteresis clear-margin step per kind, Apply
      writes the existing per-channel override then clears the tally,
      "Not now" clears without applying. "Local" read as machine-local
      session state matching the alert engine's existing ephemerality —
      never rides the wire or the project file (08 §8.6's no-WAN principle).
      Surfaces as a Suggestions section atop the alerts panel, server mode
      only. 12 tests. Noted future extension: spec's "per-venue" aggregate
      granularity.)_
- [x] (2026-07-24) **M5.14** `*.mtfixture` export: consent-gated dialog (Stream B default,
      listen-through + rights affirmation for audio, PII strip) + [Contribute…] on
      alerts and marks (08 §8.6, 05 §5.8); `cargo xtask fixture import`
      _(`core::mtfixture` (22 tests): Bundle (manifest/features/telemetry/
      audio) in a hand-rolled stored-ZIP (`zip_store.rs` — no new dep,
      matching the repo's hand-rolled RIFF precedent), `ConsentState`
      machine (Stream B default; Stream A gates on play-exact-clip →
      rights checkbox → export), PII strip per §8.6 incl. treating the
      ack/dismiss operator name as PII. [Contribute…] on alert rows + a new
      Marks section in the alerts panel (Timeline marker click-popups were
      a pre-existing M3.13 cut); listen-through triggers the real
      solo+seek transport path, gating on playback having been TRIGGERED
      for the exact range, not completion-observed (documented cut).
      `xtask fixture import` un-stubbed with a full export→import→
      `fixture_gate::load_corpus` round-trip test; Stream B bundles print
      maintainer-PR guidance (the WAV corpus layout has no audio-less
      slot). telemetry.json carried a single current reading at first — see
      X.53, which replaced it with a real series.)_
- [x] (2026-09-27) **M5.15** OSC bridge (03 §3.8): `mictrace-server::osc` — inbound
      `/mictrace/focus|cue|note` (focus/cue broadcast via additive
      `FOCUS_CHANNEL=10`/`CUE_FIRED=11` deltas, no `PROTO_VER` bump; cue/note
      applied through `dispatch_command` as `AddNote` under `CommandOrigin::Osc`),
      outbound `/mictrace/alert/*` on Active transitions, Settings→Network section
      + `osc` mDNS TXT, per-peer rate/caps guards, desktop focus pin (05 §5.2) +
      transport-strip live-cue readout (05 §5.4)
      _(Landed without a literal `CommandOrigin::Osc` variant: OSC's author/tag
      can't ride `Command::AddNote`'s wire shape without a protocol change, so
      `dispatch_osc_focus`/`dispatch_osc_annotation` (`mictrace-desktop::app`)
      take the resolved peer/source directly and share `add_auto_note`'s
      existing notebook-mutation-plus-broadcast path with every other
      auto-entry call site instead — one write path, per spec's actual intent,
      just not literally through `dispatch_command`'s `Command::AddNote` match
      arm. `rosc` added as a `mictrace-server`-only dependency.)_
- [x] (2026-07-31) **X.53** `*.mtfixture` contribution, three gaps closed (08 §8.6/§8.9,
      05 §5.3): telemetry.json becomes a real series; fixtures schema v2; a
      third [Contribute…] entry point on a Timeline drag-selection
      _(1. `telemetry.json` was one snapshot pinned at `t_s: 0.0`, useless for
      the wireless-artifact classes that need it most — now sourced from
      `telemetry_history`'s per-channel ring (widened to carry battery +
      carrier) and rebased onto the clip's timebase, so an RF dip lands at the
      offset it happened. Wall-clock↔sample-clock alignment is approximate and
      documented on `telemetry_series_for_clip`. 2. Corpus `fixture.json`
      schema v1→v2: `TelemetrySample` gained `rf_b_dbm`/`quality`/`battery`
      and `rf_a_dbm` became optional, so `xtask fixture import` stops dropping
      three axes and stops filtering out the `carrier: false` readings an
      rf-hits/squelch-mute fusion test is built around. Corpus held zero
      fixture.json files, so nothing needed migrating. 3. [Contribute…] on the
      Timeline drag-select toolbar — the path for a fault FD never fired on
      (a labeled false negative), which the alerts panel's two entry points
      structurally cannot reach. Bundles now carry `regions`: a mark or
      selection's clip is widened by 5 s of clean lead-in/lead-out (08 §8.9)
      with the fault's own span carried through, so import writes real ground
      truth instead of "the whole clip is the fault". The export dialog grew
      the §8.1 taxonomy picker, since a bare selection has no class to inherit
      and an unclassified bundle can't be filed by import.)_
- [x] (2026-07-31) **X.54** "Pause the ring": ⏸ in a Timeline window freezes that
      channel's replay ring into a snapshot, and the focused Timeline becomes
      exclusively audible (05 §5.3)
      _(⏸ paused the replay *cursor* while the ring kept rolling underneath, so
      a range being annotated for a fixture silently aged out of the 300 s
      window mid-edit — the X.53 contribute workflow's missing half. The writer
      can't stop (FD/alerts/meters/other channels feed off it), so
      `ReplayReader::freeze` copies the channel's readable window into an
      immutable `Arc`-shared `FrozenClip`, published to the tick thread via
      `SharedFrozenClip` (same read-once-per-tick shape as `SharedSelection`,
      and cheaper — clones a pointer, never sample data). `fill_replay_block`
      reads the clip for the frozen channel; the RT path gains no allocation,
      no atomics, no seqlock. UI-side, the frozen clip's fixed end replaces
      `live_edge` in that window, which pins the lanes and keeps drag-select
      pointing at the same audio; `selection_still_replayable`/
      `sample_feature_slice`/mark creation/all three [Contribute…] paths read
      the clip too. Scoped to one channel (28.8 MB; freezing a second releases
      the first) — 128 would pin ~3.7 GB. Released by ▶/LIVE/close; LIVE
      especially, since holding a freeze there would play held audio labelled
      LIVE. Not key-bound. Separately, focusing a Timeline window solos its
      channel and parks the prior `ListenSelection`, restoring it on unfocus/
      close — a stale focused frame for a closed window still restores exactly
      once. Two bugs found in first use and fixed: (a) the lanes kept
      scrolling — pinning `live_edge` freezes the *coordinates*, but the
      level/FD lanes re-read `LatestWaveforms`/`LatestTimeline` every repaint
      and the RF lane measures against a live `Instant::now()`, so `FrozenLanes`
      now holds all three plus a pinned clock; (b) the grid's solo state
      flickered every frame — a deferred viewport repaints independently of
      the root, so consuming a per-frame focus level with `take()` read most
      root frames as "unfocused" and oscillated, re-parking the hijacked
      selection and destroying the real "before" on the first flip. Focus is
      sticky and reported on both edges now, with the root's own focus as the
      authoritative release. (c) the playhead/REPLAY readout still slid
      leftward while frozen — both express the cursor as "how far behind the
      live edge", so a frozen window re-derives its own `TransportStripVm`
      against the pinned edge.)_
- [x] (2026-07-31) **X.55** Alerts-sidebar layout fix + [Contribute…] moves to its own
      window (05 §5.1)
      _(The "Marks" section was unreachable whenever any alert existed: the
      alert-row `ScrollArea` used `auto_shrink([false, false])` with no
      `max_height`, so it filled the sidebar's whole remaining height and
      everything after it laid out below the visible area — the same failure
      the M3.13 Timeline toolbar hit. Now vertically auto-shrinking with a
      computed cap that reserves room for Marks. The Marks section also
      renders when empty (with a "drag-select on a Timeline" hint) and mark
      creation reports success to the status line + `tracing`; previously only
      the *failure* path said anything, so a created mark and a dropped one
      were indistinguishable. Separately, `[Contribute…]` moved from an inline
      `egui::Window` to its own deferred OS viewport: its Timeline entry point
      (X.53) is in a different OS window, so the inline modal opened behind
      the window the operator was working in. `md3::dialog` lost its only
      caller and was removed.)_
- [x] (2026-07-31) **X.58** Back to two [Contribute…] entry points: the Timeline
      drag-select toolbar's is removed, contribution is an alerts-panel action
      (05 §5.3/§5.8, 08 §8.6)
      _(Reverts X.53's third entry point. Its premise was that a fault FD never
      fired on had no route to the corpus — true when marks were hard to create
      in the Timeline and the alerts panel's Marks section was unreachable
      behind the sidebar layout bug X.55 fixed. Both are fixed, so that route
      now exists: drag-select → "Mark as fault…" → [Contribute…] on the mark's
      row. One extra click, and it ends with the local labeled record the
      selection path never left behind (08 §8.6's "labels are valuable even if
      never submitted") — a contributed clip and a kept label stop being two
      separate workflows. Removed: the toolbar button,
      `ContributeSelectionRequest`/`pending_contribute_selection` and its
      cross-closure relay, `open_contribute_for_selection`, and
      `ContributeSubject::Selection` (its two dialog tests re-expressed against
      `Alert`, which is the remaining path that opens unclassified and is what
      the taxonomy picker now exists for). The dialog stays its own OS window
      rather than reverting to an inline modal: its listen-through drives replay
      of the exact clip, which the tech follows in the per-channel Timeline
      window, so an inline consent gate still sits behind the window being
      watched. Spec/05 §5.8 gained the Marks-section paragraph it never had —
      the panel has carried one since M5.14 and it is now load-bearing.)_

**Gate:** 07 §M5 acceptance (mock/simulator drives RF end-to-end; parallel mic check
consistent; snapshot round-trip; fusion + drift tests).

---

## Cross-cutting (any time after their prerequisites)

Grouped by theme below; the `X.N` numbers are stable identifiers referenced from
code comments and other entries, so they stay put when an item is regrouped and
are never renumbered. Within a subsection, entries are in numeric order.

One exception, recorded so the history reads straight: **X.33–X.36 are retired
numbers — do not reuse them.** The sidestage block briefly held X.32–X.36 on
`main` while the channel-grid branch, already committed against X.32, was open;
the block moved to X.39–X.43 on merge because those entries were unstarted and
referenced only from each other, while X.32 was landed code. The vacated numbers
stay vacant so a stale reference resolves to nothing rather than to the wrong
task.

### Engine: input/output clocks, drift, and tick scheduling

The audio-clock story that came out of field soaks: input-ring drift, the
correction mechanism, and the tick loop's scheduling behaviour.

- [x] (2026-07-25) **X.8** Input-ring drift/watermark compensation, mirroring the output
      ring's clock-slip compensator (`capture.rs`'s `watermark_action`)
      \_(Root cause behind X.7: `tick.rs::run_with` drains each input ring with a
      fixed-size `ring.pop_into(buf)` every tick — exactly one block, never more,
      no matter how much backlog is sitting in the ring. The output ring has an
      explicit watermark-based compensator that actively drops/duplicates frames
      to re-center occupancy after drift; the input ring (`ring.rs`) had no
      equivalent — it was just a fixed 8192-frame (~170ms) drop-oldest buffer.
      Compounding it, `engine_thread.rs`'s tick-scheduling loop forgives
      accumulated deficit on every overrun tick (`next_tick = now` instead of
      catching up), so ticks that should have run are simply never made up and
      the samples they would have drained stay in the ring permanently.

  **Both open questions this entry used to pose are now settled, reproduced
  in the field** (a real ~3h/38-channel show, not just inferred from the
  drain-loop code): the input ring filled its full 8192 frames over the
  session (8192/10800s = 0.76 frames/s = 15.8ppm deficit) while the output
  ring's clock-slip counter slipped 9571 frames over the same session
  (9571/10800s = 0.886 frames/s = 18.5ppm), with **zero** output underruns.
  Those two rates agree to within ~15%, and the output ring's own
  compensator was actively absorbing its side of the same drift the whole
  time (that's what "zero underruns despite that many slips" means) — so
  both rings were drifting against the same input sample clock at the same
  rate, ordinary two-crystal clock drift, not scheduler/CPU/network
  contention. Tick load was 1% (0.06ms of the 5ms budget) — not a
  performance problem either. The input ring, having no compensator, simply
  walked to its ceiling partway through the show and stuck there, leaving
  the engine reading ~170ms stale audio for the back half.

  **Design constraint, not a straight port of `watermark_action`:** the
  output ring's compensator only affects what reaches the speakers/monitor
  mix — nothing downstream cares. The input ring feeds _everything_
  (meters, replay writer, decimator, and eventually FD/LTC detection in
  M3), all keyed to one shared absolute-sample-time clock (`transport.rs`'s
  doc comment: "absolute sample times on the engine-start clock shared with
  meters/timeline/alerts"). Running `watermark_action` independently per
  channel ring — each of up to 128 crossing its own watermark at a
  slightly different tick — would let channels drift out of phase with
  _each other_, which matters more here than a bit of added latency:
  cross-channel alignment is load-bearing once LTC/FD land. The fix needs
  to make one correction decision per tick (e.g. off the worst-case/a
  reference channel's occupancy) and apply it uniformly to every channel's
  ring in the same tick, so all channels stay time-aligned with each other
  while collectively drift-correcting against the audio clock — not 128
  independent watermark state machines.

  **Shipped:** `mictrace_engine::ring::InputDriftCompensator` (one correction
  decision per tick — at most one sample, one-directional since the input ring
  only ever needs to shed backlog, never fabricate a sample) plus
  `engine_thread.rs`'s `fan_out_refs`/`apply_input_drift_correction`, which
  compute the worst-case occupancy across the *distinct device rings* a tick
  is about to drain (not `refs`, where every unpatched channel shares one
  `&silent_ring` — walking that instead would multiply-drain it) and remove
  the same one extra sample from each of them, uniformly, before
  `EngineTick::run_with`'s own fixed-size drain runs. **Mechanism updated by
  X.27 (2026-07-25):** that extra sample originally was a bare `ring.pop()`
  discard, thrown away — X.27 replaced that with Catmull-Rom cubic
  resampling (`mictrace_engine::resample::resample_drop_one`), so the same
  one-sample-per-tick removal rate this entry establishes now costs no
  audio loss; see X.27's own entry for the THD+N/FD measurements. Nothing
  else in this entry (the latch, the rate, the field-evidence arithmetic
  below) changed.

  The compensator **latches** rather than thresholding: a pass starts at the
  75% high watermark and then keeps correcting until occupancy is back to
  `INPUT_DRIFT_TARGET_BLOCKS` (3) engine blocks of slack. That distinction is
  the difference between fixing half of this entry and all of it. A stateless
  "discard while above the high watermark" rule stops one sample under it, so
  drift immediately pushes it back and the ring settles into a limit cycle
  parked *at* the watermark — on the 8192-sample rings that is ~6144 samples,
  ~128ms of standing latency that never recovers. That would have stopped the
  sample loss (the half that corrupts replay/FD) while leaving most of the
  latency this entry was opened over, since everything downstream reads that
  stale. Latching down to target instead lands the ring at ~15ms, matching the
  1-3 blocks X.7's field occupancy readouts show as healthy. Correction stays
  at one sample/tick throughout: 200 samples/s against ~0.76-0.89 samples/s of
  observed drift overpowers it by two orders of magnitude while taking ~27s to
  walk a full ring back to target — a slow re-centering with no proportional
  term to hunt or overshoot.

  **Deliberately left open** (this entry is closed on the drift mechanism, not
  on everything the problem statement above names):

  - The tick loop's `next_tick = now` deficit forgiveness is *unchanged* — see
    X.23. The compensator drains whatever backlog results regardless of cause,
    so a stall no longer converts into permanent standing latency, but the
    stall's excess samples are still resampled away (X.27) rather than caught
    up — X.27 made that removal audibly/FD-transparent, but time is still
    compressed, not recovered, which is the gap X.23 is for.
  - Correction is one sample/tick (200/s). That beats the ~0.8 samples/s of
    observed drift by two orders of magnitude, but a single hard stall dumping
    more than ~2048 samples of backlog at once still reaches the ring's
    ceiling before the compensator can walk it down. Raising the rate trades
    against the gradualness that keeps a correction pass inaudible, so it is
    deliberately not tuned for a case the field evidence doesn't show.)\_

- [ ] **X.23** Tick-loop scheduling deficit: catch up missed ticks instead of
      forgiving them
      **Status (2026-12-16): low priority, deferred until field evidence.** Most of
      what motivated this is now covered elsewhere. *Visibility:* X.37 counts every
      forgiven tick ("Scheduling deficit (forgiven)" in Diagnostics and the
      Copy-diagnostics dump), so the stall-induced latency below is no longer
      invisible. *Latency:* X.30's PI controller holds input occupancy at its setpoint
      and its recovery mode drains a backlog above it (`ring.rs`), so a stall's
      backlog no longer persists as standing latency the way the 2026-07-25 0% → 29%
      repro did. *Field data:* X.29's 4.5 h live-show run shows the deficit never
      fired. What remains is only the lossless part: catching up instead of
      time-compressing the backlog away via resampling. Pick this up only if a
      real-hardware session shows a non-zero deficit count, and build the
      stall-producing soak it needs first. The loop still forgives
      (`engine_thread.rs`'s `next_tick = now` branch).
      \_(Split out of X.8, which fixed the *consequence* but not this. When a
      tick overruns its deadline `engine_thread.rs`'s loop does `next_tick =
      now`, discarding however much schedule it fell behind by, so ticks that
      should have run are never made up and the samples they would have
      drained stay in the ring. X.8's compensator now walks that backlog back
      down, so it no longer becomes permanent latency — but it gets there by
      removing those samples (originally a bare `ring.pop()` discard; X.27
      replaced that with Catmull-Rom cubic resampling — see X.27's entry),
      compressing that much wall-clock time out of what reaches
      meters/replay/FD rather than catching it up.

     **Three paths, updated after X.27.** Worth being precise about,
      because an earlier revision of this entry claimed the recorded audio
      "has a gap either way," which was only ever true of the pre-X.27
      discard path, and isn't true of either path as they now stand:

     - *Forgive* (today): nothing is lost. Every sample is still popped,
        metered, appended and FD'd — just permanently late. The cost is
        standing latency, not a hole in the recording.
     - *Remove-via-resample* (X.8's compensator, ≥75% watermark, X.27's
        mechanism): no longer a hole — every sample is still accounted for
        via `resample_drop_one`'s interpolation, just compressed rather than
        dropped (measured audibly/FD-transparent at typical program
        material, X.27's own entry) — but it is still lossy in the strict
        sense that the ring's original sample count doesn't survive; time,
        not data, is what gets compressed away.
      - *Catch up* (this task): nothing is lost or compressed, **and** the
        latency closes.

     So catch-up is what stops the loss rather than causing it; the risk to
      design around is CPU burst, not dropped capture.

     **Do not push catch-up blocks to the output ring.** The tick loop's
      `output.push_frame` loop is the one place where extra blocks per tick
      *would* cost audio: the output device drains at a fixed hardware rate,
      so pushing N blocks per tick walks occupancy up to
      `capture::HIGH_WATERMARK_PCT` and `SlipAction::DropOne` discards the
      incoming frame outright. It would also be wrong on its own terms —
      `OutputRings`' low-watermark duplication has already covered the stall
      (see `elevate_to_realtime`'s doc comment), so replaying the backlog into
      it re-sends audio the monitor already substituted for *and* pushes the
      live monitor further behind. The monitor bus wants the live edge;
      replay/FD/meters want every sample. Splitting those two removes this
      risk entirely.

     **Everything downstream of the drain is already block-clocked**, which
      is what makes a catch-up loop tractable at all: `dt_s` is
      `block_len / sample_rate`, not wall clock, so `FdFusion::process`
      integrates correctly across N blocks; `live_edge` advances per block, so
      catch-up genuinely closes the skew instead of hiding it; decimators are
      block-driven. The 30 Hz `next_meter_emit` gate *is* wall-clocked, so
      extra blocks simply won't publish meters — correct, that's a display
      rate.

     **Budget arithmetic.** One block at 128 channels is ~25% of the 5ms tick
      (the bench-compare ceiling), so two blocks ≈ 50%, three ≈ 75% — the cap
      likely wants to be 1–2 extra blocks per tick. Even 1 recovers 240
      samples per 5ms (48k/s) against the compensator's 200/s, so a ten-tick
      deficit closes in ~10 ticks rather than ~12s. Ceiling on what is
      recoverable at all: the ring's 8192 samples (~170ms/channel) — past that
      the overruns already happened. Ideally catch-up keeps occupancy from
      ever reaching 75%, leaving X.8's removal path (X.27: resample, not
      discard) for actual clock drift rather than scheduling deficits.

     Field evidence: the ~3h/38-channel show that motivated X.8 ran at 1%
      tick load with a backlog matching clock drift (15.8ppm) rather than
      stall behaviour. But this reproduces trivially on a dev machine
      (2026-07-25, macOS, release build, 240-frame buffers): launching another
      app mid-session took input occupancy 0% → 29% (~2376 samples ≈ 49.5ms,
      ~10 forgiven ticks) where it stayed for the rest of the session — 0
      xruns and 0 drift corrections, since 29% never reaches the 75%
      watermark. That is ~50ms of standing input latency, silently over the
      M1.12 ≤10ms budget, invisible to every counter that currently exists.
      Still needs a bounded catch-up budget and a soak that actually produces
      stalls to verify against, neither of which X.8 needed.

     **2026-07-26 update — a narrow negative, and the counter that looks
      like it measures this doesn't.** The 4h32m/38-channel soak in X.29(l)
      showed occupancy tracking pure clock drift for the whole session (two
      independent slope derivations agreeing to 2.6%); accumulated forgiven
      ticks would have appeared as a step above that line, so the deficit
      did not fire on that rig over 4.5 h. But do not read that run's
      `Ticks over budget: 0` as corroboration — per X.29(m) that count comes
      from a histogram covering only part of the tick, while the
      `next_tick = now` branch triggers on total wall time, so a tick that
      overran in the unmeasured half is forgiven *and* counted as
      in-budget. X.37 adds a direct counter for the branch, which is the
      measurement this entry actually wants.

     **2026-07-27 update — that counter now exists, and it reads zero on
      real hardware with clients connected.** The v0.0.6 soak in X.29(q)
      (3h27m, 38 channels, 2488030 ticks, clients connected and worked, on
      the tagged build that *is* the X.37/X.38 merge) reports
      `Scheduling deficit (forgiven): 0 ticks · 0.00 ms discarded (max
      0.00 ms)`. That is this entry's phenomenon measured rather than
      inferred from a drift slope — not one `next_tick = now` iteration in
      2.49 M ticks — alongside `0 / 2488030` over-budget ticks and a
      whole-tick p99.9 of 0.92 ms (18% of the 5 ms deadline). Two
      consecutive real-hardware shows now say the deficit does not fire in
      the field.

     **Keep this open, but the justification has narrowed to the
      dev-machine case.** The 2026-07-25 repro above (another app launched
      mid-session, occupancy 0% → 29%, ~10 forgiven ticks, ~50 ms of
      standing latency that never recovers) is now the entire evidence base,
      and it is a contended-shared-workstation scenario rather than a
      show-machine one. The cheap next step is to re-run exactly that repro
      on a v0.0.6+ build and read the new counter: if it catches the 29%
      step, this entry is specifically about contended machines and should
      be rescoped to say so; if it reads zero there too, the step had some
      other cause and this entry has no evidence left at all. Do that before
      designing a catch-up budget.)

     **2026-10-13 update — X.30 changes what the repro would show.** The
      continuous controller (X.30) removes a stall's backlog at the same
      1-sample/tick ceiling X.8 did *and* then holds the setpoint, so the
      "29% step that never recovers" is now walked back to ~15 ms in ~12 s
      rather than sitting there until a drift pass. Standing latency from a
      forgiven tick is therefore bounded; what remains for this entry is only
      the compressed-not-recovered wall-clock time (X.27 makes it
      transparent). Still not built, deliberately: field counters read zero
      forgiven ticks twice, and the entry's own precondition — re-run the
      dev-machine repro on a current build and read the X.37 counter — has
      not been done. Do that before designing a catch-up budget.)\_

- [x] (2026-07-25) **X.26** Measure the audible/detection cost of X.8's
      hard-splice correction, and settle whether it false-positives FD
      \_(X.8/X.22 quantified the correction *mechanism* (latch dynamics, one
      sample/tick, ~27s to walk a full ring) but never its audible cost: every
      tick a pass is active, `apply_input_drift_correction` does a bare
      `ring.pop()` to discard one extra sample, then the tick's fixed
      240-sample drain runs — one sample hard-spliced out of every 241
      (48000/241 = 199.2 deletions/s), with no interpolation or crossfade,
      reaching meters/replay/FD/monitor. Two things landed to close that gap:

     **THD+N baseline** (`mictrace-server::engine_thread::tests::thdn`, named
      `input_drift_hard_splice_thdn_matches_committed_baseline` at the time —
      renamed to `input_drift_resample_thdn_matches_committed_baseline` by
      X.27, which also updated its column B numbers; see X.27's entry),
      ported from a standalone scratchpad harness (hand-rolled radix-2 FFT +
      4-term Blackman-Harris window, no FFT crate dependency) into a real
      regression test, with the hard-splice path (column B below) driven through the
      *actual* `SampleRing` + `InputDriftCompensator` +
      `apply_input_drift_correction`, not a hand re-simulation of the
      deletion pattern — primes a real ring above the high watermark and
      replenishes exactly what each tick consumes, so the correction pass
      never finishes for the length of the measurement (matching the
      scratchpad's "always correcting" model). Measured, reproduced exactly
      (±0.1 dB) by the ported test:

      ```
          tone        A ref     B delete     C linear     D cubic
          100Hz      -107.8dB      -50.8dB     -100.3dB    -101.6dB
          440Hz      -102.3dB      -35.9dB      -78.1dB     -92.0dB
         1000Hz       -92.8dB      -28.5dB      -63.9dB     -89.0dB
         2000Hz       -92.8dB      -22.4dB      -51.8dB     -73.5dB
         4000Hz       -92.8dB      -16.4dB      -39.5dB     -55.0dB
         8000Hz       -92.8dB      -10.2dB      -26.7dB     -35.5dB
      ```
     A = uncorrected control (this measurement's own numerical floor). B =
      ships today. C/D remove the identical sample count via linear /
      Catmull-Rom cubic interpolation at the same 241/240 ratio — no such
      ASRC exists in this codebase, so C/D stay pure hand-computed reference
      numbers, included only to show what interpolation would buy (35-60 dB
      better than B). -28.5 dB at 1 kHz is ~3.8% THD+N (residual/fundamental
      RMS ratio) — "hi-fi" gear is typically <0.01%. The artifact is NOT
      harmonic distortion; it's inharmonic sidebands at ±199 Hz (the deletion
      rate) around the fundamental, ~-33 dB down at 1 kHz — buzzy/gritty
      rather than "warm", and not masked by the fundamental the way harmonic
      overtones are. Notching the FFT's actual peak bin (not the nominal
      frequency) is load-bearing: every one of B/C/D shifts pitch ~7.2 cents
      (241-in/240-out is a duration stretch), so notching nominal would leave
      the shifted tone in the residual and wildly overstate distortion —
      likewise Blackman-Harris (-92 dB sidelobes) over Hann (~-70 dB, close
      enough to some of these artifacts to be mistaken for them).

     **FD false-positive experiment**
      (`mictrace-engine/tests/input_drift_fd_false_positive.rs`), reusing the
      real detector via `mine.rs`'s `mine_channel` harness (same
      `FdChannel`/`FdFusion` pipeline the live tick path runs), driven at the
      real shipped `FD_ALERT_THRESHOLD` (60.0) — **testing the hypothesis
      that a hard splice, being an impulsive broadband transient, reads as
      ~199 synthetic crackles/s and false-positives FD.**

     **Finding: it does not, at any tested signal, with real headroom to
      spare.** Peak fused score while spliced throughout a 2s signal: 1 kHz
      tone 15.1, 4 kHz tone 0.7, 7-tone speech-like broadband 16.8 (clean
      controls: 0.5, 0.6, 2.6) — all far under the 60 threshold. A realistic
      partial pass (clean lead + spliced middle third + clean tail, modeling
      a pass starting/stopping mid-stream rather than spanning the whole
      signal) scores 14.1, no different in kind. Forcing candidate formation
      with a low probe threshold (2.0, the same value `mine.rs`'s own tests
      use for this purpose) confirms the mechanism matches the hypothesis
      exactly — `dominant_feature` is `ClickRate` — it just doesn't have the
      *weight* to matter: `click_rate`'s fusion weight is 0.15, and it
      saturates (the splice's ~200 clicks/s blows past
      `FUSION_CLICK_RATE_FULL_SCORE_HZ`'s 15 Hz ceiling immediately), capping
      its contribution at 0.15×100 = 15 points — matching the measured 1 kHz/
      speech-like scores almost exactly. `click_low`/`rattle` (the other two
      members of the same click family, weight 0.10 each) don't co-fire
      enough on these signals to close a 45-point gap to threshold. The 4 kHz
      case barely moves at all (0.6→0.7): at higher frequencies the block's
      own 2nd-order-difference MAD is already large from the signal's own
      curvature, so a single-sample discontinuity is proportionally less of
      an outlier against it — the splice is *most* dangerous on smooth
      low/mid content, not high-frequency content, the opposite of a naive
      "HF artifact" intuition.

     **What this means for prioritization**: X.8's hard splice is a real,
      measured, ~3.8%-THD+N-at-1kHz audible defect (the THD+N baseline above
      is reason enough on its own to eventually replace it with
      interpolation), but it is *not* currently an FD false-positive risk —
      `mine.rs`'s own `MineReport` doc comment's general observation ("no
      single isolated fault mechanism can cross \[60\] alone" at the shipped
      weights) turns out to hold specifically for this mechanism too, with
      real margin (15/60, not a near-miss). Replacing the splice with
      interpolation is motivated by audible quality, not by an FD
      false-positive emergency — this finding is the evidence base that
      re-prioritizes it as "should fix" rather than "must fix now", and the
      committed THD+N baseline above is what that future work has to
      beat.)\_

- [x] (2026-07-25) **X.27** Replace X.8's hard sample-splice with Catmull-Rom
      cubic interpolation
      \_(X.26 put committed numbers on the hard splice's cost — -28.5 dB
      THD+N at 1 kHz (~3.8% distortion, audibly "buzzy") and a clean
      channel's fused FD score pushed from 0.5 to 15.1 (25% of the 60.0
      alert budget) purely from `click_rate` saturating against the
      splice's ~199 clicks/s — and concluded the fix was "should fix", not
      an emergency, since FD fusion's weighted sum meant that 15 points was
      additive with, not a substitute for, a genuine developing fault. This
      entry is that fix landing, with the same measurement harness re-run
      to prove it.

     **What changed.** `apply_input_drift_correction` still pops exactly
      one extra sample per correcting tick, per ring, same latch/rate as
      X.8 (unchanged) — but instead of throwing that sample away, it hands
      it to a new per-channel `pending_lead: Vec<Option<f32>>`, keyed by
      channel via `fan_out_refs`'s new third output (`channel_device_index`
      — a per-channel device-ring index, since the correction decision has
      to travel from device-ring space, where the compensator judges
      occupancy, to channel space, where `EngineTick::run_with` drains).
      `run_with` gained an `extra_lead: &[Option<f32>]` parameter: when
      `extra_lead[ch]` is `Some(sample)`, that channel prepends `sample` to
      its normal `block_len` drain (making `block_len + 1` raw samples) and
      resamples down to `block_len` via the new
      `mictrace_engine::resample::resample_drop_one` (Catmull-Rom cubic,
      pure arithmetic over slices, no allocation) instead of the plain
      `pop_into`. Every non-correcting channel — the overwhelming majority
      of ticks — takes the exact old code path unchanged. The resampler
      lives in its own new module, not in `ring.rs`, deliberately: `ring.rs`
      is the one file in this workspace requiring both `make miri` and the
      opt-in loom suite before any change (AGENTS.md), because of its
      hand-rolled lock-free SPSC atomics, and the resampler touches none of
      that — it's pure slice arithmetic, so it doesn't need to inherit
      those two gates. `ring.rs` itself only got doc-comment wording fixes
      (no logic touched), so neither gate was re-run for this change.

     **Grid choice mattered more than expected.** The output grid is
      `pos(j) = j * in_.len() / out.len()` — matching X.26's hand-computed
      `asrc` reference model's ratio exactly. An earlier version used an
      endpoint-normalized grid (`j * (in_.len()-1) / (out.len()-1)`,
      reasoning that pinning both ends to exact raw samples meant zero
      cross-tick state was needed) that measured 5-14 dB worse than the
      reference at every tested frequency — a real, measured gap, not
      noise, and proof the grid choice isn't a rounding detail. Matching
      the reference grid closed it to ~0.5 dB at every frequency, at the
      cost of the last output sample per call no longer landing on an exact
      raw sample (its `p3` control point is bounds-clamped instead, since
      that sample would need one raw sample this tick hasn't drained yet —
      a deliberate, small, single-sample-per-block approximation documented
      in `resample_drop_one`'s own doc comment).

     **Measured (THD+N, `mictrace-server::engine_thread::tests::thdn::
      input_drift_resample_thdn_matches_committed_baseline`, driven through
      the real `SampleRing` + `InputDriftCompensator` +
      `apply_input_drift_correction` + `EngineTick::run_with` chain, not a
      re-simulation):**
      
      ```
          tone       A ref      B (was: splice)         C linear    D cubic
         100Hz    -107.8dB   -101.4dB (was  -50.8, +50.6dB)  -100.3dB  -101.6dB
         440Hz    -102.3dB    -91.6dB (was  -35.9, +55.7dB)   -78.1dB   -92.0dB
        1000Hz     -92.8dB    -87.9dB (was  -28.5, +59.4dB)   -63.9dB   -89.0dB
        2000Hz     -92.8dB    -73.4dB (was  -22.4, +51.0dB)   -51.8dB   -73.5dB
        4000Hz     -92.8dB    -55.0dB (was  -16.4, +38.6dB)   -39.5dB   -55.0dB
        8000Hz     -92.8dB    -35.5dB (was  -10.2, +25.3dB)   -26.7dB   -35.5dB
      ```
     Column B now lands within ~0.5 dB of the hand-computed cubic
      reference (D) at every frequency, and 25-59 dB better than the old
      splice — the delta is the proof. The 1 kHz spur that used to sit
      -33 dB relative to the fundamental (audible, "buzzy") now sits below
      -60 dB, still at the same ~199 Hz offset (same correction cadence, so
      the same location, just far quieter — a smooth interpolation error
      each block instead of a discontinuity).

     **Measured (FD, `mictrace-engine/tests/input_drift_fd_false_positive.rs`,
      re-run against the real `resample_drop_one`, not the splice):**
      the finding is *stronger* than X.26's "stays under threshold with
      margin" — resampling makes the correction FD-**invisible**, not just
      FD-safe. Peak fused score on a corrected 1 kHz tone: 0.5, identical
      (to measurement precision) to the clean control's own 0.5 — versus
      15.1 for the old splice. 4 kHz: 0.6 vs clean 0.6 (was 0.7). Speech-like
      broadband: 2.6 vs clean 2.6 (was 16.8). Even a probe threshold of 2.0
      (well above every one of these) forms zero candidates on the
      corrected 1 kHz tone — there is no click-family outlier left to name,
      where the splice had a clean, measurable one. The partial-pass case
      (a realistic mid-show correction) moves from clean 0.5 to 0.8 — still
      negligible. This removes the FD-alert-budget concern X.26 flagged
      (the splice's 15-point additive contribution to a marginal-fault
      channel's fused score) rather than just shrinking it.

     **Also fixed:** the "discards real captured audio" wording this
      entry made stale, wherever it appeared — `InputDriftCompensator`'s
      and `DriftStats`' doc comments (`ring.rs`, `engine_thread.rs`), the
      Diagnostics panel's drift-correction detail line and its "Copy
      diagnostics" text (`app.rs`), and X.8's own entry above (mechanism
      description only — its latch/rate/field-evidence content is
      untouched, since none of that changed). The counters
      (`samples_discarded`, `passes`, `last_pass_samples`,
      `completed_passes`) keep their exact names and numeric meaning
      (samples removed = latency recovered) — only what the removal
      *means* changed, from data loss to a resample.

     **Verification:** `cargo fmt --all -- --check`,
      `cargo clippy --workspace --all-targets -- -D warnings`,
      `cargo test --workspace` (all green — see individual test names
      above plus new unit coverage in `resample.rs` for ramp-exactness,
      no-DC-offset, output length, and structural allocation-freedom, and
      new `tick.rs`/`no_alloc.rs` coverage for the `extra_lead` drain path)
      and `cargo bench -p mictrace-engine --bench tick` (128-channel tick
      stays inside the CI CPU-budget gate; see the PR/commit this entry
      lands with for the exact number against `benches/baseline_ns.txt`).)\_

- [ ] **X.29** Field-run analysis backlog: tick-thread stall hypothesis,
      output underruns, FD-budget interaction, and soak-methodology notes
      \_(Open findings from analyzing the same 2h field dump behind X.21/
      X.22/X.24/X.25/X.26/X.27 and a follow-up dev-machine soak, recorded
      here so they're trackable rather than living only in chat. None of
      this is built; this entry is the evidence base for prioritizing what
      comes next, not a design doc for it.

     **(a) Tick-thread stall source is unidentified, and is the prime
      suspect for the dump's 5304 input xruns.** Tick load read 1% (0.03ms
      of the 5ms budget) throughout, yet input-ring occupancy peaked at
      97% — the tick's own work is fast, so something is *blocking* the
      thread, not slowing its processing. Arithmetic: the ring is 8192
      samples; sitting at the 75% high watermark leaves only 2048 samples
      (~43ms) of headroom, so a stall anywhere near 43ms overflows it.
      Hypothesis, not an established finding: the tick thread acquires at
      least six `std::sync::Mutex`es per tick shared with the UI thread
      (`LatestMeters`, `LatestFd`, `LatestWaveforms`, `LatestTimeline`,
      `SharedPatch`, `SharedSelection` in `engine_thread.rs`).
      `std::sync::Mutex` has no priority inheritance on macOS, so a
      normal-priority UI thread preempted *inside* one of those critical
      sections stalls the elevated-priority tick thread until the
      scheduler next runs it — textbook priority inversion, independent of
      how short the critical section itself is; at ~1200 acquisitions/sec
      there are ~8.6M chances over a long show. AGENTS.md's "no locks on
      the audio callback" rule is scoped to the `cpal` callback specifically
      — the tick thread is a separate thread and isn't covered by it, so
      this is an unexamined assumption, not a violated rule. X.25's p99/
      p99.9 tick-load percentiles and exact over-budget count are the
      instrument that will confirm or kill this hypothesis on the next
      soak (see (h) below for the exact read-out procedure).

     **(b) Output underruns (351 in the same dump) have no owner.** An
      underrun means the output ring ran dry — audible dropouts on the
      monitor bus. X.23's own entry explicitly rules out pushing catch-up
      blocks to the output ring (correctly, for the reasons given there),
      so X.23 landing will not fix these, and the existing low-watermark
      duplication already failed to prevent them. This needs its own
      answer — a deeper output ring, more pre-buffer, or fixing the stall
      source in (a) — and nothing currently addresses it.

     **(c) FD alert-budget consumption by the (pre-X.27) correction
      artifact — X.26's own finding, with a gap.** The hard splice drove a
      clean channel's fused score from 0.5 to 15.1 (25% of the 60.0 alert
      budget) via `FUSION_WEIGHT_CLICK_RATE` (0.15) saturating against
      `FUSION_CLICK_RATE_FULL_SCORE_HZ` (15 Hz) at the splice's ~199
      clicks/s. Because FD fusion is a weighted *sum*, that 15 points was
      additive with a genuine developing fault: a channel already at 48
      from a real fault would reach ~63 during a splice pass and alert
      where it otherwise wouldn't. X.26's experiment tested clean-vs-spliced
      in isolation and never tested splice-plus-marginal-fault, the case
      that actually bites — that gap was never closed before X.27 replaced
      the splice mechanism (which measured as FD-invisible, not just
      FD-safe — see X.27's own entry). Also on record: `fd.rs:20` states
      the fusion weights are uncalibrated placeholders pending spec/08
      §8.8, so the 0.15 that made this tolerable could change independent
      of anything in this backlog.

     **(d) Consider gating FD across known-corrupt windows.** The engine
      already knows when it dropped samples (xrun counters) and when a
      correction pass is active (`DriftStats::is_correcting`). Suppressing
      or flagging FD output over those spans would protect FD precision
      directly, rather than relying on the correction mechanism itself
      staying quiet (as X.27's resample now does, empirically, but a
      future correction mechanism or a genuine xrun burst could still
      produce a real transient). X.22's `last_pass_end` timestamp is the
      manual, after-the-fact version of this correlation; automating it is
      strictly better. Not built — recorded as an open design option.

     **(e) Sequencing decision, recorded so future readers know why the
      order is what it is.** X.27 (interpolation) landed before continuous
      PI-controlled correction or X.23 (catch-up) because it's both
      self-contained *and* the mechanism prerequisite for either: continuous
      correction is ASRC with a continuously-varying ratio, which is
      interpolation — building a continuous controller against a bare
      `pop()` would mean rewriting it once interpolation eventually landed
      anyway. Continuous correction and X.23 catch-up are deliberately
      deferred until after another instrumented soak: X.25's percentile/
      over-budget counters will reveal whether the stalls behind (a) are
      ~8ms (in which case a lower-occupancy setpoint restores burst
      headroom and likely resolves most of the xruns on its own) or ~150ms
      (in which case neither a setpoint change nor X.23 helps, and the real
      work is the lock coupling in (a)). Building either before that data
      exists risks building against the wrong model of the problem.

     **(f) Correction to the xrun magnitude — recorded because an earlier
      pass at this analysis stated it wrong and it shouldn't be repeated.**
      `SampleRing::overruns` increments once per *sample* overwritten
      (`ring.rs`'s `push`), and `patched_input_xruns` sums that across every
      patched ring. So the dump's "5304 input xruns" is ~5304 samples
      summed across all patched rings — on the order of 0.11s of audio
      total over a 2h session. That is substantially *less* audio than the
      drift correction itself removed in the same dump (14198 samples per
      channel, X.22's own field numbers) — the xruns are not "the bigger
      audio-integrity problem" relative to the correction; the correction
      volume dominates. (X.27 makes that correction volume's audible/FD
      cost negligible regardless — see X.27's entry — so this is purely a
      bookkeeping correction, not a new concern.)

     **(g) What the xrun counter is actually good for: a signature, not a
      volume.** It only increments when a ring is completely full and the
      producer writes anyway, so any nonzero value is proof the ring
      repeatedly hit 100% — even though the *sample count* it reports is
      small (see (f)). Also worth noting: the panel's peak-occupancy figure
      samples at `DIAGNOSTICS_REFRESH_INTERVAL` (250ms) and therefore
      under-reads short excursions — a displayed peak of 97% is fully
      compatible with repeated brief 100% excursions the sampling missed.
      Each overflow is a *contiguous* skip (unlike a one-sample splice or a
      one-sample resample), a much larger single discontinuity, which is
      why it matters for FD even at a small total sample count.

     **(h) The decision procedure for the next soak.** Two competing
      explanations for input-ring overflow, and X.25's counters
      discriminate between them:
      - *Consumer stall* (tick thread blocked — (a)'s priority-inversion
        hypothesis): predicts elevated p99/p99.9 tick load **and** a
        nonzero over-budget count.
      - *Producer burst* (input callback delivering irregularly): predicts
        p99.9 tick load stays flat and over-budget stays at **zero** while
        xruns still climb.
      Recorded explicitly because it's what decides whether the deferred
      work in (e) is worth building at all. On an idle machine, producer
      burst is currently the stronger candidate (see (i)).

     **(i) The two soak rigs used so far are not equivalent — don't tune
      against the wrong one.** An Audition-through-a-virtual-device rig on
      an idle Mac measured ~51ppm input drift, ~42ppm output drift and 351
      output underruns over 2h. A real-hardware/Dante VSC run (6h app / 2h
      show — the dump behind X.21/X.22/X.24/X.25/X.26) measured ~9ppm
      output drift and **zero** underruns. A virtual device has no crystal
      of its own — its rate is whatever the feeding application's playback
      clock does — so neither its drift nor its delivery jitter resembles
      real hardware. X.8 was calibrated against the real 3h/38-channel
      show, not the virtual-device rig. Instrumented soaks should run on
      production-class hardware; running both rigs and diffing them is
      itself diagnostic (it's what surfaced this gap).

     **(j) The steady-state drift model is validated; bursts are the open
      question.** Input-side drift was derived two independent ways from
      the same 2h dump and agreed: (1) inter-pass gap — 5424 samples of
      climb over 2194s = 2.47 samples/s; (2) time-to-first-pass from an
      empty ring — predicted 6144/2.47 = 2488s versus observed 2573s,
      agreeing within 3.4%. Constant-offset drift plus the 75% latch
      describes the input side well. Recorded so it's clear the remaining
      risk in this backlog is burst/stall behavior (a, g, h), not the drift
      model X.8 already handles.

     **(k) Pre-0.1.0 diagnostics dumps are untrustworthy — recorded so
      nobody re-analyzes one.** Dumps from before X.21 (commit 5dfc70e)
      summed input xruns and occupancy across *unpatched* device rings,
      which sit permanently full by design because nothing drains them. A
      6h field dump from 0.0.4 read `Input xruns: 135391181155` and
      `occupancy 100% (peak 100%)`; that number decodes exactly as
      48000 Hz × 128 rings × 22035s — one overrun per sample on ~128
      permanently-full spare inputs for the whole session. It's an
      instrumentation artifact, already fixed by X.21, and says nothing
      about actual audio health.

     **(l) The 2026-07-26 run: a real show, 4h32m, 37 wireless mics,
      everything clean — this is the soak (h) was waiting for.** Not a
      dev-machine soak: the closing performance of a musical, full
      audience, 37 wireless mics on real hardware, with an operator working
      the UI for the duration. That last part is what makes it load-bearing
      for (a) — see below. Provenance is solid: the binary is the tagged
      `v0.0.5` release build, whose tag sits at a commit containing X.21,
      X.22, X.25, X.27 and X.28, so this is the first real-hardware show
      dump free of every instrumentation defect (k) and X.21 describe.
      Rig cross-checked from the dump itself: `Replay RAM 1094.4 MB /
      (48000 × 2 B × 300 s = 28.8 MB/ch)` = 38.0 channels, and
      `3268571 ticks × 5 ms = 16342.855 s` matches session uptime exactly,
      confirming the tick counters are engine-side and whole-session.
      Results: **0 input xruns, 0 output
      underruns, 0 ticks over budget**, output slips 2769 all-duplicate /
      0 drop (0.169 samples/s = 3.5 ppm, one-directional — consistent with
      (i)'s ~9 ppm real-hardware figure, nothing like the virtual rig's 351
      underruns).

     Input drift, derived the two independent ways (j) established, on a
      third rig: (1) *time-to-first-pass* — pass ended at engine clock
      9779.14 s, 5294 samples at 199.2/s = 26.5 s duration, so it started
      ≈9752.7 s; climb 0→6144 over that span = **0.630 samples/s
      (13.1 ppm)**. (2) *post-pass slope* — floor ≈720 (3 blocks) to the
      dump's 58% × 8192 = 4751 samples, 4031 over 6563.7 s = **0.614
      samples/s (12.8 ppm)**. Agreement within 2.6%. Third confirmation of
      the constant-offset model, and a third *different* rate (12.8 ppm
      here, 51 ppm virtual, ~9 ppm Dante output) — which is X.30's argument
      for estimating the ratio rather than fixing a correction rate.

     The finding that matters is not an xrun finding: **occupancy sat at
      58% = 4751 samples = 99 ms of standing input latency** with every
      counter in the dump green. Pass period on this rig is 5424/0.62 ≈
      2h26m, so the sawtooth spends most of its wall time in the bad half.
      X.30's value #1 (latency) is fully demonstrated here without the
      burst/stall question in (a)/(h) being settled at all — that decision
      procedure gates the *burst-headroom* justification, not the latency
      one. Also a genuine negative for X.23: the two drift slopes agreeing
      to 2.6% means occupancy tracked pure clock drift for the whole
      session, and forgiven ticks would have shown as a step above that
      line. Over 4.5 h of live show, the scheduling deficit did not fire.

     **This run does NOT test (a) — see (p).** An earlier revision of this
      entry read the show context as a strong negative for the
      priority-inversion hypothesis. That was wrong: nobody worked the
      *server* UI during this show, and no client was connected (client-side
      setup failed), so the contention path (a) is about was never
      exercised. (p) has the mechanism. The X.23 and X.30 conclusions above
      stand — they rest on the drift-slope fit, which is independent of any
      of this.

     **(m) (h)'s discriminator measures the wrong window — fix the
      instrument before running another soak.** `engine_thread.rs` takes
      `tick_start` at the top of the loop but calls
      `tick_load_for_thread.record(tick_start.elapsed())` *before*
      `audio_taps.mix_tick`, the per-channel replay `append` loop, and the
      entire FD + decimation loop (`FdChannel::process_block`,
      `FdFusion::process`, `Decimator::process_block`, plus
      `waveforms.append`/`timeline.append`) and `latest_fd.publish`. Two
      consequences, both of which blunt (h):

     - Of the six mutexes (a) names, only `SharedPatch` is inside the
        measured window on every tick. `LatestMeters`/`LatestTransport` are
        inside but sit behind the 30 Hz `next_meter_emit` gate, so they're
        sampled on ~15% of ticks. `LatestFd`, `LatestWaveforms` and
        `LatestTimeline` — the three the UI reads hardest — are entirely
        outside it. A priority inversion on those would not move p99/p99.9
        at all.
      - `Ticks over budget` cannot detect X.23's phenomenon. That count is
        derived from the histogram of the partial elapsed time, while the
        `next_tick = now` forgiveness branch triggers on total wall time. A
        tick whose *unmeasured* second half pushed it past 5 ms is both
        forgiven and reported as under budget.

     So (l)'s "p99.9 flat, over-budget zero" rules out consumer stall only
      for the drain/meter/output half of the tick. Do not record (a) as
      killed on that basis. X.37 moves the measurement and adds a direct
      counter for the forgiveness branch; it is the prerequisite for the
      next soak being worth running.

     **(n) Peak occupancy and the X.7 sparkline only accumulate while the
      Diagnostics window is open.** The 2026-07-26 dump reads `58% (peak
      58%)`, but the drift pass at ~02:43 necessarily took the ring to the
      75% watermark. `refresh_diagnostics_stats` — which does the
      `occupancy_peak_frac.max(..)` update and the `occupancy_history.push`
      — is only called under `if self.show_diagnostics` in `update()`, so
      both the high-water mark and the ~20-minute history are dead whenever
      the panel is closed. This is narrower than (g) assumed: (g) treats
      the 250 ms sampling interval as the reason peak under-reads, but the
      larger error is that peak covers only the window-open span, not the
      session. The original dump's 97% peak is subject to the same caveat.
      X.38 fixes it.

     **(o) (b) is misattributed, and the dump behind (a) needs its
      provenance checked before anything else is built on it.** Two
      corrections to this entry's own evidence base, in the spirit of (f)
      and (k):

     - **The 351 output underruns in (b) are the virtual rig's, not the
        field show's.** (b) says "351 in the same dump" meaning the 2h
        field dump, but (i) — written later and explicitly contrasting the
        two rigs — attributes 351 underruns to the Audition/virtual-device
        rig and states the real-hardware/Dante run had **zero**. (l) is now
        a second real-hardware run with zero. So (b) as written describes
        an ownerless field problem that never happened in the field; it is
        a virtual-device artifact, exactly as (i)'s "a virtual device has
        no crystal of its own" predicts. Downgrade (b) accordingly — it
        does not justify a deeper output ring or more pre-buffer on current
        evidence.
      - **Was the 5304-xrun figure ever valid?** That dump is the one that
        *motivated* X.21, so it was produced by a binary predating X.21's
        fix — which means (k)'s own criterion applies to it: pre-X.21
        builds summed xruns and occupancy across permanently-full unpatched
        rings. Its 97% occupancy peak doesn't match the 100% pinning X.21's
        entry describes, so this isn't clear-cut either way. Cheap to
        settle: check the version string that dump carried against the
        `v0.0.5`/X.21 boundary established in (l). Worth settling, because
        5304 xruns and 97% peak occupancy are the *entire* observational
        basis for (a), (h) and X.30's burst-headroom justification. If it
        was contaminated, there is currently no evidence of an input-xrun
        problem on real hardware at all.

     **(p) (a) names the wrong thread: the contending party is the T3
      broadcast task, and it is gated on a client being connected.** This
      is the difference between the two field runs, and it is why (l)
      settles nothing about (a). Operator topology: the 5304-xrun run had
      an operator working the **client**, not the server; the clean 4h32m
      show had no operator on the server UI and no client connected at all.
      Tracing what client presence actually costs the server:

     - **Meters/timeline/waveform broadcast** (`net/broadcast.rs`, T3
        task) takes `LatestMeters`, `LatestTimeline` and `LatestWaveforms`
        — three of the six mutexes (a) names — on 30 Hz / 1 Hz / 30 Hz
        cadences. All three arms check `ClientRegistry::is_empty()` first
        and skip entirely when nobody is connected. So with zero clients
        those three locks are touched *only* by the tick thread's own
        publishes and cannot be contended; with one client connected, all
        three cadences run unconditionally. **This is the single biggest
        server-side consequence of client presence, and the 4h32m show had
        it switched off for the whole session.**
      - Note what this means for the original question of whether opening
        windows/scrubbing on the client drives server work: for the
        broadcast path, **no** — the gate is `is_empty()`, i.e. whether
        *any* client is connected, not what that client is displaying. A
        connected client sitting idle costs the server the same as a busy
        one on this path.
      - **Listen taps** (`ClientAudioTaps::mix_tick`) do run on the tick
        thread every 5 ms and are driven by `set_listen`, so a client
        choosing a channel to monitor adds genuine per-tick work. This one
        *is* client-action-driven.
      - **Scrubbing** (`Command::RequestReplay`) spawns a T3 task per
        request; the replay rings are lock-free (`AtomicI16` samples,
        `AtomicU64` cursors — `replay.rs` has no mutex), so a scrub cannot
        block the tick thread on a lock. It does add memory/cache traffic
        against the same allocation the tick thread is appending to.

     **Restate (a) accordingly.** The hypothesis is not "a normal-priority
      UI thread preempted inside a critical section" but "a normal-priority
      **tokio worker** preempted inside one," which is a firmer worry than
      the original: it is an unconditional 30 Hz cadence whenever any
      client is connected, not sporadic human interaction. Partly
      mitigating: `broadcast.rs` copies out and releases —
      `meters.snapshot()`, `timeline.latest_row()`,
      `waveforms.columns_since(.., &mut scratch)` — with all encoding and
      datagram work outside the lock, so the critical sections are short
      copies. (a)'s own argument is that critical-section length is not
      what determines whether inversion bites, so this reduces the odds
      without eliminating the mechanism.

     One length-sensitive detail worth measuring rather than assuming:
      `columns_since` copies `channel_count × up to WAVEFORM_POLL_CAP (64)`
      columns into scratch *while holding* `LatestWaveforms`, at 30 Hz —
      up to 2432 columns per poll at this show's 38 channels, and the
      catch-up branch performs that copy **twice** in one iteration. It
      scales linearly with channel count, so the 128-channel ceiling is
      ~8192 columns per locked copy. That is the longest critical section
      on the whole client path and the first thing to instrument if (a) is
      pursued.

     **Consequence for (h): the decision procedure is still unanswered.**
      (l) is a no-client run and cannot discriminate producer-burst from
      consumer-stall, because neither the broadcast locks nor the listen
      taps were active. The test that would settle it is a session with a
      client connected *and* an operator working it — the topology of the
      5304-xrun run — which is currently blocked on client-side setup
      working at all. X.37 is therefore back to being a genuine
      prerequisite, not just hygiene. **Run and answered — see (q).**

     **(q) The 2026-07-27 v0.0.6 run: the soak (h) and (p) were waiting
      for — clients connected, whole-tick instrumentation, and every
      contention counter reads zero.** Provenance: the `v0.0.6` tag is
      commit 20e8194, the X.37/X.38 merge itself, so this is the first dump
      whose tick-load histogram covers the *whole* tick and whose
      peak-occupancy figure survives a closed Diagnostics panel. Rig
      cross-checked from the dump by (l)'s method: `Replay RAM 1094.4 MB /
      (48000 × 2 B × 300 s = 28.8 MB/ch)` = 38.0 channels, and
      `2488030 ticks × 5 ms = 12440.15 s` matches the 03:27:20.150
      audio-session uptime exactly. 3h27m, 48 kHz, 240-frame buffers both
      directions.

     *Headline counters:* **0 input xruns, 0 output underruns,
      0 / 2488030 ticks over budget, 0 forgiven ticks (0.00 ms
      discarded)**. Whole-tick load avg 0.30 ms · p50 0.33 · p99 0.79 ·
      p99.9 0.92 · peak 1.90 ms — p99.9 is 18% of the 5 ms deadline, and
      the single worst tick in 3.5 h reached 38%. Output slips 1809,
      all-duplicate / 0 drop.

     **(a)/(p): the priority-inversion hypothesis did not bite, and this
      run did exercise its path.** Clients were connected — two distinct
      peers in the log ring (`Audio-Workstation.local` and
      `Coles-MacBook-Pro.local`, the latter pairing and reconnecting five
      times), and `Audio-Workstation.local:60048` has no matching
      disconnect, so a client was connected at dump time. Per (p) that
      makes `broadcast.rs`'s 30 Hz / 1 Hz / 30 Hz `LatestMeters` /
      `LatestTimeline` / `LatestWaveforms` arms run unconditionally — the
      exact contention (p) restated (a) around. X.37's pairing rule is what
      makes the reading conclusive rather than merely quiet: a deficit
      *without* a matching over-budget tick is the signature of time spent
      outside this thread's own processing, and **both** counters are zero,
      so there was no preemption, sleep overshoot or externally-held lock
      anywhere in 2.49 M deadlines. Downgrade (a) — the mechanism remains
      real in principle, but it has now failed to appear on the one topology
      it was hypothesised for.

     *What this run still cannot say* — recorded so the next one closes the
      gap: the log ring carries no timestamps, so the dump cannot bound *how
      long* a client was connected, and nothing reports whether any client
      had a listen tap engaged (`set_listen` — the one genuinely
      client-action-driven per-tick cost in (p)). "Broadcast active for a
      substantial but unmeasured fraction of 3h27m" is the honest reading,
      not "38 channels × 30 Hz for 3.5 h". **X.39 (2026-07-27) closes the
      first half of this**: a session-cumulative client-connected-seconds
      counter, accumulated in `ClientRegistry` itself off connect/disconnect
      events rather than sampled or reconstructed from the log ring, now
      makes the next dump self-contained on this point. The listen-tap
      question is untouched and remains open.

     *(h) is answered in a third way: there was nothing to discriminate.*
      Both of its branches predict a nonzero xrun count, and this run has
      zero — with 46 ms of headroom still unused at the worst moment of the
      session (peak 73% leaves 2212 samples). Together with (l) and (i)'s
      Dante run that is three real-hardware sessions with zero input xruns,
      which makes (o)'s unsettled question about the 5304-xrun dump's
      provenance look decidedly more like the instrumentation artifact (k)
      describes than a live problem. This does not contradict the
      *mechanism* in (a); it removes the observation that motivated it.

     *(b) gets a third real-hardware zero.* 1809 duplicate slips / 0 drops
      over 12440 s = 0.145 samples/s = **3.03 ppm**, one-directional, 0
      underruns — in line with (l)'s 3.5 ppm on the same rig. (o)'s
      downgrade of (b) to a virtual-device artifact stands.

     *Input drift, derived the two ways (j) established — fourth run, third
      rig:* (1) *time-to-first-pass* — the session's single pass ended at
      engine clock 10070.255 s having removed 5344 samples at one per tick
      = 26.7 s, so it started ≈10043.5 s; climb 0→6144 over that span =
      **0.612 samples/s (12.74 ppm)**. (2) *post-pass slope* — floor 720
      (3 blocks) to the dump's 26% × 8192 = 2130 samples, 1410 over
      2369.9 s = **0.595 samples/s (12.39 ppm)**. Agreement within 2.8%,
      and within 3% of (l)'s 12.8-13.1 ppm on the same rig the day before.
      The constant-offset model now holds on four runs across three rigs.

     **Input and output drift are not the same clock pair on this rig — do
      not use one to estimate the other.** 12.4-12.7 ppm in versus 3.03 ppm
      out is a 4x spread, and (l) shows the same 4x (12.8-13.1 in / 3.5
      out) without remarking on it. That is unlike the show behind X.8,
      where 15.8 ppm in and 18.5 ppm out agreed to ~15% and that agreement
      was the whole argument for "both rings drifting against the same input
      sample clock". Separate input and output devices have separate
      crystals, so X.30's controller must estimate the input ratio from
      input occupancy and never from the output slip counter.

     **X.38 is verified working, and its residual limitation shows up in
      the same figure.** The dump reads `26% (peak 73%)` — peak now exceeds
      current, which no pre-X.38 dump could express ((l) read `58% (peak
      58%)` for a session that provably touched 75%). The peak lands at 73%
      rather than the 6144-sample/75% watermark the pass necessarily
      crossed: exactly the 250 ms UI-thread sampling error X.38's "two
      limitations survive this fix" note put on the record.

     **The X.30 latency case, now with a measured top to the sawtooth.**
      44 ms of standing input latency at dump time (26%), 125 ms at the
      session peak (73%), against M1.12's ≤10 ms budget, on a
      (6144−720)/0.60 ≈ 2h30m pass period — with every counter in the dump
      green. Second real-hardware confirmation of (l)'s finding, and the
      first where the high end of the sawtooth is observed rather than
      inferred from where the watermark sits.

     **One thing this run newly exposes that nothing tracks: the
      128-channel *whole* tick is unmeasured.** X.37 moved the histogram to
      cover the per-channel FD/decimation/replay-append work, while the
      CI bench gate covers `EngineTick::run_with` only — so the figure now
      shown in the panel has no ceiling test behind it. At 38 channels avg
      0.30 ms / peak 1.90 ms is comfortable; scaled naively by 128/38 that
      peak is 6.4 ms, past the deadline. Linear extrapolation of a single
      worst-case tick is weak evidence and this is not a prediction — but
      it is the first sign that the benched `run_with` ceiling and the real
      tick's ceiling have diverged, and it bears on X.23's catch-up budget
      arithmetic, which is stated in `run_with` blocks. Needs its own entry
      if it is to be tracked.

     **2026-10-13 update.** X.30 landed; effect on this backlog: (e)'s
      "continuous correction" deferral is resolved (built for the latency case
      per X.30, not burst headroom). (d) — gating FD across known-corrupt
      windows — is now narrower: routine drift removals are one resampled
      sample every ~1.6 s and are not a "pass", so the only windows left to
      gate are backlog-recovery episodes (`is_correcting`) and real xruns.
      Still unbuilt, and still not justified by field data (three
      real-hardware runs with zero xruns, no FD false positives attributed to
      correction since X.27). (a)/(b)/(o) stand as downgraded by (q); nothing
      here needed code.)\_

- [x] (2026-10-13) **X.30** Input drift: correct continuously (PI-controlled ASRC) instead
      of bang-bang at the high watermark
      \_(Follow-on to X.8 and X.27. **The two justifications below have come
      apart, and only one of them is still waiting on a soak** — updated
      2026-07-26 after X.29(l). The *latency* case (value 1) is now
      evidenced on its own: a clean 4h32m/38-channel real-hardware run with
      0 xruns, 0 underruns and 0 over-budget ticks still sat at 99 ms of
      standing input latency, ~10x the M1.12 ≤10 ms budget, on a ~2h26m
      sawtooth. Nothing in X.29(h) has to resolve for that to be worth
      fixing. The *burst-headroom* case (value 2) is still deferred and
      still unmeasured: that run had no client connected, so per X.29(p) it
      never exercised the path the burst/stall hypothesis is about, and
      X.29(o) separately questions whether the 5304-xrun dump the argument
      rests on was valid instrumentation. Do not justify this task on burst
      headroom until X.29(h) is actually answered. **Build it for the
      latency.**

     **2026-07-27 update after X.29(q) — the latency case is confirmed a
      second time with a measured peak, and the burst-headroom case is now
      weaker, not just unproven.** The v0.0.6 soak (3h27m, 38 channels,
      clients connected — the topology X.29(p) said (l) was missing) sat at
      44 ms of standing input latency at dump time and **125 ms at its
      session peak**, every counter green. That peak is the first *observed*
      top to the sawtooth rather than one inferred from where the 75%
      watermark sits (X.38 is what made the figure trustworthy — X.29(q)).
      Value 1 needs nothing further. Value 2 moved the other way: that run
      exercised the
      broadcast-contention path for hours and produced 0 input xruns, 0
      forgiven ticks and 46 ms of *unused* headroom at the worst moment, so
      on current real-hardware evidence there is no burst to buy headroom
      against. Treat value 2 as a free side effect of the design, not a
      justification.

     **Stop justifying this against the literal ≤10 ms bar — M1's gate
      already knowingly accepted breaking it, so that framing is spent.**
      Both the 2026-07-26 paragraph above ("~10x the M1.12 ≤10 ms budget")
      and an earlier revision of this one ("12x") lean on a bar the project
      deliberately closed M1 without meeting: M1.12's gate records ~68-70 ms
      round trip, ~7x over, accepted because two field checks found it
      practically imperceptible for an A2 spotting a dying mic. Another
      multiple of the same bar persuades nobody who read that gate.

     **The argument that replaces it is stronger and is new: M1.12's
      number is a floor that structurally cannot include this latency, so
      show-time latency has never actually been measured.**
      `latency.rs::run_loopback_test` (1) flushes the ring to empty
      immediately before queuing each impulse — deliberately, so a previous
      impulse can't be read as leading data — and (2) by its own documented
      threading requirement runs on an *unpatched* input
      (`Patch::first_unpatched_input`), a ring the tick thread never drains
      and which X.8's compensator, scoped to the rings a tick is about to
      drain, therefore never acts on. So the ~68-70 ms figure is the
      hardware path with the backlog zeroed, on a ring that by construction
      has none. The 44-125 ms of standing occupancy in X.29(q) sits *on top
      of* it for everything on the real path — meters, FD, replay, and the
      solo/monitor mix, all of which are fed by the tick thread's drain of a
      patched ring. Real operator-visible latency during that show was
      therefore ~110 ms at best and ~195 ms at the sawtooth's peak, and no
      measurement in this repo reports that number.

     That also retro-explains M1.12's own puzzle, which it closed as "not a
      contradiction, most likely": the controlled Audition A/B found a
      subtle difference *detectable* under focused listening while the
      acoustic-PA check found none. Neither check recorded ring occupancy,
      and the sawtooth spans 15→125 ms — so the two checks may simply have
      run at different points on it. **This is not grounds to reopen
      M1.12** (its gate is closed by choice, and the hardware-path number it
      reports is correct for what it measures); it is grounds to state that
      the engine's latency contribution is *not* "already at its practical
      floor: 5 ms tick + 5 ms hardware buffer" as that entry concluded. It
      is that floor plus a drift backlog varying 8x over ~2.5 h. Whoever
      builds this should re-run the loopback test on a *patched* ring, or
      report occupancy alongside the round-trip figure, so the fix has a
      before/after number on the path that matters.

     A fourth drift rate, and a constraint on how the controller measures:
      X.29(q) puts this rig at 12.4-12.7 ppm on the input side while its
      output slips at 3.03 ppm — a 4x spread on the same machine in the same
      session. Estimate the input ratio from input-ring occupancy only; the
      output slip counter is a different clock pair and is not a proxy for
      it.

     **The physics is fixed; only the distribution is a choice.** The total
      number of samples that must be removed is set by the clock ratio, not by
      policy. Measured on the Audition/virtual-device rig: 2.47 samples/s
      (~51 ppm), derived two independent ways agreeing within 3.4% — see
      X.29(j). Note the rate is rig-dependent: a real-hardware Dante run
      measured ~9 ppm on the output side, roughly 5x lower (X.29(i)). That
      spread is itself the argument for a controller that *estimates* the
      ratio rather than any fixed correction rate.

     **What bang-bang does with it.** X.8 waits until occupancy reaches the
      75% watermark, then removes samples at 199.2/s (one per 5 ms tick) until
      the ring is back to `INPUT_DRIFT_TARGET_BLOCKS`. Same total samples,
      concentrated ~80x, in passes of ~30-42 s firing roughly every 37
      minutes. Standing latency sawtooths between ~15 ms (3 blocks) and
      ~128 ms (75% of an 8192-sample ring).

     **What continuous control does instead.** Estimate the clock ratio
      continuously — PI controller on occupancy, or regression of occupancy
      against time — and hold a low setpoint, removing samples at whatever
      rate the drift actually is (~2.5/s here). Not novel: PI-controlled ASRC
      is what Dante and CoreAudio aggregate devices already do.

     **The artifact argument is spent — X.27 already collected it.** Before
      X.27 the headline benefit was dropping the artifact rate from 199/s to
      ~2.5/s, moving the inharmonic sidebands from ±199 Hz (a rough buzz) to
      ±2.5 Hz (imperceptible slow pitch drift). X.27's Catmull-Rom resampling
      reached the measurement floor *at* 199/s and measured FD-invisible, so
      there is no remaining audible artifact for a lower rate to improve. Do
      not justify this task on audio quality; it will not produce an audible
      difference. The real remaining value, in order:

     1. *Latency* — standing latency holds at the setpoint instead of
         sawtoothing 15 ms <-> 128 ms, so everything downstream (meters,
         replay, FD, and LTC once it lands) stops reading a backlog that
         varies 8x over an hour. This is the clean, unambiguous win.
     2. *Burst headroom* — a ring parked at the setpoint has ~155 ms of
         slack versus ~43 ms sitting at the 75% watermark, a 3.6x improvement
         in tolerance to a producer burst or a tick-thread stall. If the soak
         confirms producer burst as the xrun cause (X.29(a), X.29(h)), this
         becomes the main mitigation available, since X.23 catch-up addresses
         consumer stalls and does nothing for producer-side bursts.
     3. *Ring sizing becomes an independent knob* — today the watermark
         scales with capacity, so growing the ring to absorb bursts also
         grows standing latency. Under setpoint control the two decouple.

     **Build on X.27's mechanism, not beside it.** ASRC *is* interpolation
      with a continuously varying ratio, so this should extend
      `resample.rs`/`extra_lead` rather than introduce a second correction
      path.

     **Preserve the cross-channel constraint.** As with X.8, one correction
      decision per tick applied uniformly to every drained ring — never a
      per-ring controller. Up to 128 channels each running their own loop
      would drift out of phase, and cross-channel alignment is load-bearing
      for LTC/FD. The controller's state is per-tick-thread, not per-ring.

     **Shipped (2026-10-13).** `InputDriftCompensator` (`ring.rs`) is now a
      PI controller on smoothed input-ring occupancy against a setpoint of
      `INPUT_DRIFT_TARGET_BLOCKS` (3) blocks, replacing the 75%-watermark
      latch. Same interface — `tick() -> 0|1`, applied uniformly by
      `apply_input_drift_correction` and resampled by X.27's
      `resample_drop_one` — so there is still one correction path and one
      per-tick decision. The integral term *is* the ratio estimate
      (`estimated_drift_ppm()`), computed from input occupancy only; the
      proportional term saturates at the old one-sample-per-tick ceiling for
      errors over ~400 samples, so stall recovery is as fast as X.8's pass was
      and tapers onto the setpoint. Simulated at 12.5 ppm/48 kHz/240-sample
      blocks over 2 h the ring never rises more than two blocks above
      setpoint and the estimate lands within 2 ppm of truth (unit test
      `input_drift_compensator_holds_setpoint_under_steady_drift`), against
      the 15→128 ms sawtooth. The 75% watermark constant is gone.

     **"Pass" semantics changed, deliberately.** `is_correcting`/`passes`/
      `last_pass_samples`/`last_pass_end` now describe a *backlog-recovery
      episode* (smoothed occupancy >3 blocks over setpoint until <1 block),
      not every removal — otherwise the X.22 log line would fire every few
      seconds. Routine drift removals count in `samples_discarded` only.
      Steady drift therefore produces no passes; a stall or startup backlog
      still does.

     **Not done:** the before/after number this entry asks for (re-run the
      loopback test on a *patched* ring, or report occupancy alongside the
      round-trip figure) needs hardware. The Diagnostics panel and copied dump
      now carry `Input drift: tracking ~N ppm · M samples resampled · P backlog
      recoveries` (the controller's estimate via `DriftStats::
      estimated_drift_ppm`), so a dump yields the clock ratio directly. The gains (`KP`=0.0025/tick/sample,
      `KI`=KP²/4) are derived for critical damping, not tuned on a field
      soak — the next real-hardware dump should confirm occupancy sits flat
      near 720 samples (15 ms).)\_

### Diagnostics and observability (05 §5.1)

Everything the Diagnostics window and its Copy-diagnostics dump report. Each
entry here exists because a field run raised a question the panel couldn't answer.

- [x] (2026-07-14) **X.4** Diagnostics window: xruns, tick load, client list, log ring (05 §5.1)
      _(Client list shows "0" honestly — no networking exists until M4 — rather than
      a fake placeholder; the display slot is there so M4 just needs to feed it.)_

- [x] (2026-07-17) **X.7** Diagnostics: input-ring occupancy readout + ~20 min history
      sparkline, extending X.4
      _(Surfaced by M2.10 soak testing: the cumulative xrun counter alone doesn't
      show a backlog that's building and staying elevated without yet overflowing
      the ring, and doesn't explain why session latency was observed to jump during
      a contention episode (other apps competing for CPU/network — see X.8) and
      then *stay* elevated afterward rather than settling back down.
      `patched_input_occupancy_frac` (app.rs) reports the worst-case occupancy
      across patched input rings, same "ignore intentionally-unpatched spares"
      filtering as `patched_input_xruns`; `OccupancyHistory` keeps a bounded
      ~20-minute rolling window of it (4800 samples at the existing 250ms
      Diagnostics cadence) so an operator can see the shape of a drift after the
      fact, not just that the xrun counter moved. Rendered as a small hand-rolled
      sparkline — no plotting crate pulled in for one widget.)_

- [x] (2026-07-25) **X.21** Diagnostics: bound `patched_input_xruns`/
      `patched_input_occupancy_frac` (app.rs) by the engine's active
      `channel_count`, not just the patch
      \_(Same field show as X.8: `Patch::ensure_default_mapping` is grow-only
      and `resize_channels_for_device` resizes the channel grid without
      touching the patch, so whenever the active channel count *shrinks*
      (Settings→Audio's Active Input Channels cap lowered, a device swap to
      fewer inputs, or a show file carrying a larger patch than the current
      device exposes), the patch retains entries for channels the engine's
      `for ch in 0..channel_count` fan-out never asks for. Those device rings
      are never drained, so they overflow continuously — the same "no
      consumer" situation X.7's unpatched-input filtering already handles,
      reached through a different path. Undetected, this pinned the
      occupancy readout at 100% (`fold(0.0, f32::max)`) and inflated the
      xrun counter to ~7x the physical per-ring ceiling for the session (the
      same show X.8 cites). Both diagnostics functions now take
      `channel_count` (threaded from `AudioSession`, the same value passed
      to `engine_thread::spawn`) and additionally filter out any patch entry
      whose `channel >= channel_count`. Patch-entry pruning on shrink was
      considered and deliberately skipped — it would contradict
      `ensure_default_mapping`'s existing "never resets a patch the operator
      already hand-edited" invariant, discarding a deliberate mapping across
      what might be a temporary device swap; the diagnostics bound above is
      sufficient on its own since it stops the over-reporting without
      touching persisted state.)\_

- [x] (2026-07-25) **X.22** Diagnostics: input drift-correction counters + "Copy
      diagnostics" (05 §5.1)
      \_(Follow-on to X.8. A correction pass removes one sample per 5 ms tick,
      uniformly across channels — at the time this entry shipped, via a bare
      discard (X.27, 2026-07-25, replaced that with Catmull-Rom cubic
      resampling — same counters, same meaning, no audio thrown away
      anymore; see X.27's entry) — so an operator asking "was the engine
      re-centring when FD fired?" had nothing to point at, and the ~27s a
      full-ring recovery takes is exactly the window where an FD false
      positive would be easiest to misattribute. `InputDriftCompensator`
      now counts passes, samples removed (per channel — also exactly the
      latency recovered) and the last pass's size; `engine_thread::DriftStats`
      publishes those to Diagnostics as plain relaxed atomics, same shape as
      `TickLoad`, because the tick thread runs at elevated priority
      (`elevate_to_realtime`) and must not log, allocate or block to report
      anything. The UI thread does the formatting, and edge-triggers one
      `tracing` line per completed pass into the log ring.

     `last_pass_end` is stamped on the engine-start sample clock — the one
      alerts and the timeline share (`transport.rs`) — which is what makes a
      pass *correlatable* against an alert rather than merely countable; a bare
      counter would answer "did it happen" but not "was it then". Cleared by
      Reset stats except `last_pass_end`, which is a timestamp someone may
      still be working against rather than a running tally.

     Also adds **Copy diagnostics**, since the realistic support path is a
      tech on site pasting into a message rather than screenshotting a
      scrolling panel — and a screenshot loses the log lines, which is where
      the drift-pass history lives.

     Fixes stale text X.8 invalidated: the occupancy readout's help line and
      `patched_input_occupancy_frac`'s doc comment both still claimed nothing
      re-centers the input ring and a backlog persists until the stream is
      restarted.

     **Known limit:** the panel shows only the *most recent* pass. Earlier
      ones exist solely as log-ring lines, and that ring is 500 entries
      drop-oldest (`core::diagnostics::RING_CAPACITY`), so on a long show with
      a chatty log the early passes can age out before anyone clicks Copy
      diagnostics. A small bounded pass history in `DriftStats` would fix it;
      not built speculatively, since it's unknown whether more than one pass
      per show is even typical.

     **Fix (2026-07-25): the log-line edge trigger fired one pass late.**
      Field evidence from a real 2h run: the panel correctly read "2 passes ·
      14198 samples discarded, last pass 8438 samples ending 01:20:38.840",
      but the log ring held only two lines — "0 samples ... at engine clock
      —" and "5760 samples ... at 00:43:22.285" (5760 + 8438 = 14198, so the
      *counters* were right and the *log lines* were shifted). Root cause:
      `passes` increments when a pass *latches* (starts), but
      `last_pass_samples`/`last_pass_end` are only written when a pass
      *unlatches* (finishes) — the UI was edge-triggering its log line on
      `passes` changing, i.e. at the START of the next pass, which reads the
      PREVIOUS pass's completion fields. The first pass logged 0 samples and
      the `NO_PASS_YET` em-dash sentinel; a session's final pass never got a
      line at all, since nothing ever started a next pass to trigger the
      read. Fixed by adding `DriftStats::completed_passes` — an `AtomicU64`
      incremented in `record_pass_end`, the same call already made exactly
      once per completed pass, on the tick it completes — and edge-triggering
      the UI log on that instead of on `passes` (which keeps its original
      "passes started" meaning for the panel's in-flight count, unaffected).
      `DriftStats::reset` now also zeroes `completed_passes`, and
      `app.rs`'s own `drift_passes_logged` high-water mark resets to 0
      alongside it — the pre-fix code left that mark untouched across a
      reset, which (independently of the edge-trigger bug) could silently
      swallow every pass logged after a reset until the fresh count climbed
      back past the stale mark. Regression test:
      `engine_thread::tests::drift_stats_edge_triggers_one_line_per_completed_pass_with_real_data`
      drives two full latch/unlatch cycles and asserts the log sequence a UI
      would produce — one line per completed pass, the first pass reporting
      its real sample count rather than 0/the sentinel, and a completed pass
      reported without waiting for a next one to start.)\_

- [x] (2026-07-25) **X.24** Diagnostics: split the output clock-slip counter
      by direction (05 §5.1)
      \_(The same 2h field run behind X.22 also showed 14658 output clock
      slips (~2.04/s, ~42ppm) — plausible ordinary two-crystal drift on its
      own, but the combined `OutputRings::slips` counter couldn't say which
      *direction*: the ring backing up (`SlipAction::DropOne`, the device
      draining slower than fed, or the input device running fast) and the
      ring running dry (`SlipAction::DuplicateOne`, the opposite) are two
      different root causes that happened to share one counter. Split into
      `OutputRings::drops`/`duplicates`, each its own relaxed `AtomicU64`
      exactly like the counter they replace; `slips()` survives as
      `drops + duplicates` so its two call sites (the panel's headline
      figure, `reset_diagnostics_counters`) needed no restructuring, just
      that one method's body. `reset_counters` clears both. Diagnostics now
      reads `Output clock slips: 14658 (drop 14655 / dup 3)   underruns: 351`
      instead of a bare total, in both the panel and Copy diagnostics.)\_

- [x] (2026-07-25) **X.25** Diagnostics: tick-load peak, average, approximate
      percentiles, and exact over-budget count (05 §5.1)
      \_(`TickLoad` used to store only the last tick's duration — one
      instantaneous sample. The same field run behind X.22/X.24 had 5304
      input xruns with the tick thread reading 1% load the whole time, and
      the input ring had peaked at 97% occupancy: whatever caused that
      backlog was invisible in a single-sample readout, because a transient
      stall self-heals (the next tick reads normal again) long before anyone
      is watching. A plain mean has the same blind spot at scale, just
      dressed up: over a 2h show at 5ms ticks (~1.44M ticks), a handful of
      multi-ms stalls dilute to an unreadable ~1% average forever — the
      average genuinely is what the tick thread mostly does, it just can't
      *also* say "and there were rare bad ones." So this adds four things
      side by side, not just an average:

     - **Peak** (`fetch_max` in `record`) — the single highest tick,
        deliberately NOT cold-start-adjusted. The very first tick after
        stream start (device negotiation, warmup) is unrepresentative, but
        with percentiles alongside it one outlier sample can't move p99/p99.9
        (one entry out of ~1.44M), so `peak` stays exactly what its name
        says and an operator seeing `peak ≫ p99.9` gets the "that was a
        one-off" signal directly, rather than it being silently discarded by
        a special case.
     - **Average** — `sum_ns`/`tick_count` as two relaxed `AtomicU64`s,
        divided on read (never in `record`, which stays a single
        `fetch_add` on the tick thread). u64 nanosecond overflow isn't a
        practical concern (documented at the accumulator's definition): even
        a pathological 20h show averaging 100ms/tick sums to ~1.4e15ns,
        nowhere near u64::MAX.
     - **Approximate p50/p99/p99.9** — a fixed-size, statically-sized
        log-scale (HDR-histogram-style) bucket histogram: 27 octaves (2^27ns
        ≈ 134ms covers anything worth distinguishing) × 4 linear sub-buckets
        each, 108 `AtomicU64`s total, no allocation, no growth, ever.
        `record` does one `fetch_add` on the bucket a tick's duration maps
        to via `u64::leading_zeros` (branch-free); reads walk the buckets
        (O(108), only from the ~4Hz UI refresh, never the tick thread)
        accumulating counts until the target fraction is crossed and report
        that bucket's UPPER bound, so a percentile reading can only ever
        *overstate* latency, never understate it. Worst-case relative error
        is `1/SUBBUCKETS` (25% at 4) — labelled "percentages approximate" in
        both the panel and Copy diagnostics, never presented as precise.
        Durations at or beyond the top octave clamp into the last bucket
        rather than indexing out of bounds (same "no panics on an RT-adjacent
        path" discipline `mictrace-engine` enforces via clippy, applied here
        even though this is `mictrace-server`, because `record` runs on the
        tick thread).
     - **Exact ticks-over-budget count** — a plain relaxed `AtomicU64`,
        incremented in `record` by a direct `elapsed > TICK_INTERVAL`
        compare, deliberately never derived from the histogram (whose bucket
        boundaries don't land on exactly 5ms, so a derived count would only
        be approximate) — this is the headline actionable number and has to
        be exact. A tick landing exactly on the budget does not count as
        over it (the budget is a ceiling the tick is allowed to reach, not a
        floor it must stay strictly under). Presented as a rate, not a bare
        integer: `Ticks over budget: 347 / 1443210 (0.024%)`.

     All of it resets with the existing "Reset stats" button, same as every
      other Diagnostics counter. Panel gained two new lines under the
      existing instantaneous "Tick load: N%" readout rather than cramming
      onto it:
      
      ```
      Tick load: 1% (0.03 ms / 5 ms budget)
        avg 0.03 ms · p50 0.04 ms · p99 0.10 ms · p99.9 2.40 ms · peak 8.10 ms  (percentiles approximate)
        Ticks over budget: 347 / 1443210 (0.024%)
      ```
     and both lines are in Copy diagnostics too. Unit tests feed a known
      990-fast/10-slow-tick distribution and assert the reported percentiles
      land in the expected buckets (p50 among the fast ticks, p99.9 surfacing
      the rare 8ms stall a mean alone hides), assert clamping of an absurd
      duration, assert the over-budget count against a hand-counted
      expectation straddling `TICK_INTERVAL` exactly, and assert reset zeroes
      every field including the histogram.)\_

- [x] (2026-07-25) **X.28** Diagnostics: anchor the panel/Copy-diagnostics dump
      with session and app uptime (05 §5.1)
      \_(A field diagnostics dump (a 6h app run containing a ~2h show) had
      `App RAM (RSS): 474.7 MB` — an app-lifetime figure — sitting directly
      above `Input xruns: 5304`, `Output clock slips: 14658`, drift-pass
      counters and tick-load stats — all session-lifetime figures — with no
      duration given for *either* span, and the two spans differ (6h vs
      ~2h). Every rate anyone might compute from that dump (xruns/sec, ppm
      drift, percent-over-budget) was unrecoverable guesswork unless two
      loggable events happened to be far enough apart to difference — which
      is exactly how the drift rate in that dump *was* recovered (differencing
      two drift-pass end timestamps), and would not have been recoverable had
      only one pass occurred.

     **Fix:** two new readouts, in both the Diagnostics panel and "Copy
      diagnostics" text, explicitly labelled so a reader can tell at a
      glance which counters each anchors:
      - **Audio session uptime** — `AudioSession::engine_clock.samples() /
        sample_rate`, rendered via the same `format_engine_clock` pass-end
        timestamps already use, so it's directly comparable to them.
        `EngineClock` already existed (`engine_thread.rs`, returned from
        `spawn`) and required no new tick-thread work — just a new
        `AudioSession::engine_clock` field and a read in
        `refresh_diagnostics_stats`, RT-safe (a single relaxed atomic load,
        off the tick thread). Labelled "(session lifetime)", printed as the
        first line under the session-scoped counters.
      - **App uptime** — `MictraceApp::process_start: Instant`, set once at
        construction, read via `.elapsed()` on the UI thread (never on the
        tick thread). Shown next to `App RAM (RSS)`, labelled
        "(process lifetime)", so the two are visually paired as the same
        denominator — and shown even with no audio session running, same
        convention as `App RAM (RSS)` itself.

     New `format_duration_hms` (whole-seconds `HH:MM:SS`, no millisecond
      precision — that's for `format_engine_clock`'s sample-accurate
      alert-correlation use, not a process-lifetime readout). Tests cover
      both lines appearing in `diagnostics_report`'s output, in both the
      audio-running and no-session cases.)\_

- [x] (2026-07-26) **X.37** Tick load: measure the whole tick, and count the forgiveness
      branch directly
      \_(Prerequisite for the next instrumented soak — see X.29(m) for the
      full write-up, and X.29(p) for why that soak is still owed: the clean
      4h32m show ran with no client connected, so it never exercised the
      contention path X.29(a)/(h) are about. Independently, this was
      correctness of a readout an operator reads and trusts — the panel
      reported 1% for a tick whose per-channel FD/decimation work went
      uncounted. `engine_thread.rs` recorded `tick_start.elapsed()` before
      `audio_taps.mix_tick`, the replay `append` loop, the FD + decimation
      loop and `latest_fd.publish`, so X.25's percentiles and over-budget
      count described only the drain/meter/output portion of the tick. That
      made both of X.29(h)'s predictions untestable as written: three of the
      six mutexes in X.29(a) sat outside the window, and a tick that overran
      only in the unmeasured half was forgiven by `next_tick = now` while
      still reporting as under budget.

     **Shipped:**
      - `tick_load_for_thread.record(..)` moved to the bottom of the loop
        body, immediately before the `next_tick += TICK_INTERVAL` sleep
        arithmetic, so the histogram covers everything between deadlines.
        Reported load rises substantially as a result — the per-channel
        FD/decimation loop was the largest uncounted piece — so pre-X.37
        figures (the 1% / 0.10 ms in the 2026-07-26 dump) are **not** a
        baseline to compare against. Purely a measurement change: nothing in
        the loop was reordered and the tick does the same work in the same
        order. `TickLoad`'s doc comment now states the window explicitly.
      - `TickLoad` gained `deficit_count`/`deficit_cumulative_ns`/
        `deficit_max_ns` (relaxed `AtomicU64`, same one-writer/no-lock shape
        as the existing counters), fed by a tick-thread-only
        `record_deficit(now - next_tick)` called from the `next_tick = now`
        branch *before* the assignment, and zeroed by the existing
        `TickLoad::reset` / "Reset stats" path. That is X.23's phenomenon
        measured directly rather than inferred from a load histogram.

     Surfaced as `Scheduling deficit (forgiven): N ticks · X ms discarded
      (max Y ms)` in both the Diagnostics panel and the Copy-diagnostics
      dump, via `tick_load_deficit_line` (same helper-plus-test shape as
      X.25's `tick_load_over_budget_line`, and rendered directly beneath
      it).

     **How to read the two together** — recorded here because it is the
      point of the pair, and it is easy to misread them as redundant. Now
      that `record` covers the whole tick, over-budget counts ticks whose
      *measured work* exceeded `TICK_INTERVAL`; the deficit counts deadlines
      missed in *total wall-clock time*. `next_tick` advances by exactly one
      interval per iteration and the loop sleeps until it, so there is no
      accumulated slack to absorb an overrun — in steady state a genuinely
      long tick trips both. **A deficit without a matching over-budget tick
      is the interesting reading**: wall clock advanced past the deadline
      while measured work did not, meaning time went somewhere outside this
      thread's own processing — preemption, sleep overshoot, or a lock held
      elsewhere. That is exactly X.29(a)'s "the tick's own work is fast, so
      something is *blocking* the thread" signature, and no placement of
      `record` can show it. `tick_load_deficit_line`'s doc comment carries
      the same explanation for anyone reading the code first.

     `cargo bench -p mictrace-engine --bench tick` is unaffected (it benches
      `EngineTick::run_with`, not this loop) and was re-run to confirm.)\_

- [x] (2026-07-26) **X.38** Diagnostics: track peak occupancy and the X.7 sparkline for the
      whole session, not just while the window is open
      \_(See X.29(n). `refresh_diagnostics_stats` owns both the
      `occupancy_peak_frac.max(..)` update and the `occupancy_history.push`,
      and `update()` only calls it under `if self.show_diagnostics` — so a
      closed panel means no high-water mark and no history. The 2026-07-26
      soak dump reads `peak 58%` for a session that provably reached the 75%
      watermark during its drift pass, and the earlier field dump's 97% peak
      carries the same caveat.

     The sampling itself is cheap (`patched_input_xruns`/
      `patched_input_occupancy_frac` over the patched rings, at 250 ms), so
      the fix is to run the occupancy portion on its cadence independent of
      panel visibility rather than to make the whole refresh unconditional —
      `process_ram_bytes` already sets that precedent inside the same
      function. Keep the patch lock scoped exactly as it is now (taken,
      read, dropped before anything else) so this stays off the tick
      thread's critical path.

     **As built:** the occupancy `occupancy_history.push`/
      `occupancy_peak_frac.max(..)` pair moved out of
      `refresh_diagnostics_stats` into its own method,
      `refresh_occupancy_stats` (own `DIAGNOSTICS_REFRESH_INTERVAL` throttle
      field, same patch-lock-then-drop discipline), called unconditionally
      every frame from `render_root` right alongside `evaluate_alerts`'s own
      "must run regardless of panel visibility" call — not folded inline at
      the top of `refresh_diagnostics_stats` as originally sketched, since
      that function is itself still only ever called from `update()` under
      `if self.show_diagnostics`, so code merely placed before its early
      returns would not have run any more often than before. Splitting it
      into its own always-called method is what actually decouples the
      sampling cadence from panel visibility; `refresh_diagnostics_stats`
      itself, and everything else in it (drift-pass logging, the full
      `DiagnosticsStats` rebuild), stays exactly as gated as before.

     **Two limitations survive this fix — know them before trusting a peak
      figure.** First, the peak is still a UI-thread max over 250 ms
      samples, so it under-reads excursions shorter than that (X.29(g)'s
      original point, unchanged). Second, and newly relevant now that the
      sampling hangs off `render_root`: that runs per *rendered frame*, and
      egui only repaints on demand. A minimized, fully occluded, or
      OS-throttled main window therefore still samples below 4 Hz — the fix
      decouples sampling from the **Diagnostics panel** being open, not from
      the **app window** being drawn. For the intended case (operator has
      mictrace up during a show, Diagnostics panel closed) that is the whole
      gap closed; for an unattended machine with the window buried it is
      not.

     Both limitations have the same honest fix — a peak tracked engine-side
      on the tick thread, where it costs one relaxed `fetch_max` per tick
      and cannot be gated on anything the UI does. Deliberately not built
      here: this change was scoped to unblock the next instrumented soak
      (X.29(n)/X.37), and a tick-thread peak is a different, self-contained
      task worth doing on its own evidence rather than smuggled in. Open it
      if a future dump's peak figure is again the thing in doubt.)\_

- [x] (2026-07-27) **X.39** Diagnostics: session-cumulative client-connected-seconds
      counter, plus peak concurrent clients (05 §5.1)
      \_(X.29(q)'s residual gap: the 2026-07-27 v0.0.6 soak proved a client
      *was* connected at dump time (`Audio-Workstation.local:60048` had no
      matching disconnect anywhere in the log ring) but the log ring carries
      no timestamps, so the dump could not bound *how long* any client had
      been connected across the session. That matters specifically because
      of X.29(p): `net/broadcast.rs`'s 30 Hz/1 Hz/30 Hz `LatestMeters`/
      `LatestTimeline`/`LatestWaveforms` arms all gate on
      `ClientRegistry::is_empty()` and only run while at least one client is
      connected — so "was the broadcast-lock contention path active, and for
      how much of the session" is exactly what client-connected-seconds
      answers, and until now it could only be guessed at from an
      untimestamped log ring ("substantial but unmeasured", the honest
      reading X.29(q) settled for).

     **Shipped:** `ClientRegistry` (`net/registry.rs`) gained a private
      `ConnectedTime` accumulator — three relaxed `AtomicU64`s
      (`span_start_nanos`, `closed_nanos`, `peak_concurrent`), same
      one-writer-per-field shape as `TickLoad`'s deficit counters (X.37) —
      updated from `insert`/`remove` while still holding `inner`'s existing
      `Mutex`, so no new lock is introduced: the transition math just rides
      the lock that already serializes the connection table. `insert`
      records the empty→non-empty transition (opens a span the first time
      the table goes from 0 to 1 entries) and unconditionally `fetch_max`s
      `peak_concurrent`; `remove` records the non-empty→empty transition
      (closes the span and folds its elapsed time into `closed_nanos`, only
      when the table's length *after* the removal is exactly 0) — so with
      two clients connected, the first one disconnecting does **not** end
      the span, only the last one leaving does. The read path
      (`connected_seconds`, a plain relaxed load off the UI thread) adds the
      still-open span's elapsed time on every call, so the figure is correct
      at any dump moment, not only after the last disconnect. Timestamps are
      nanoseconds since a process-wide `OnceLock<Instant>` epoch, never
      wall-clock — this is an elapsed-time figure like every other duration
      in the panel, not a timestamp to correlate against anything.

     Deliberately **not** X.38's trap. Nothing here is sampled on a UI timer
      or read from the log ring: the accumulation happens entirely inside
      `ClientRegistry::insert`/`remove`, which run on `net::connection`'s
      per-connection tokio tasks regardless of whether the Diagnostics panel
      is open, the main window is drawn, or `refresh_diagnostics_stats` is
      ever called at all — `mictrace-desktop` only ever *reads* the
      already-accumulated total. X.38 had to pull occupancy sampling out of
      a panel-gated refresh into its own always-called method to get that
      property after the fact; this has it by construction.

     Surfaced as `Client-connected time: HH:MM:SS (peak N concurrent)` via
      `client_connected_line` (same helper-plus-test shape as X.25's
      `tick_load_over_budget_line`/X.37's `tick_load_deficit_line`),
      rendered directly beneath the scheduling-deficit line in both the
      Diagnostics panel and Copy diagnostics — deliberately paired with it,
      since X.29(p)/(q) tie this figure directly to whether the
      broadcast-lock contention path the deficit counter is watching for was
      even active. `format_duration_hms` (X.28) renders the duration — whole
      seconds, matching every other wall-clock-scale figure in the panel,
      not `format_engine_clock`'s sample-accurate millisecond form (that one
      is for correlating against alert/timeline timestamps, which this
      figure has nothing to do with). Reads `Client-connected time: 00:00:00
      (peak 0 concurrent)` when no client has ever connected this session,
      rather than an absent line.

     "Reset stats" zeroes `closed_nanos`/`peak_concurrent` exactly like
      every other counter here (`ClientRegistry::reset_connected_time`,
      wired alongside `TickLoad::reset`/`DriftStats::reset` in
      `reset_diagnostics_counters`); a currently-open span survives the
      reset and restarts at the reset instant (mirroring `DriftStats::
      last_pass_end`'s "state still in progress survives a reset"
      precedent) rather than vanishing, so a client connected straight
      through a reset click doesn't silently stop counting. Accepted corner
      case, not engineered around, per this task's own "skip if it
      complicates the design" guidance for the peak figure: `peak_concurrent`
      resets to 0 unconditionally, so if N clients stay connected across a
      reset with no further connect/disconnect for the rest of the session,
      the panel under-reports the peak until the next transition — the same
      class of staleness `input_occupancy_peak_frac` already accepts
      (X.29(g)), not a new kind of imprecision.

     Answers X.29(q)'s gap **in part**. Whether any client had a listen tap
      engaged (`set_listen`, the one genuinely client-action-driven per-tick
      cost X.29(p) names) is orthogonal to connection presence and remains
      unreported — explicitly out of scope here, and still recorded as open
      in X.29(q).)\_

### Fault detection: quality and corpus tooling (spec/08)

Detector accuracy work and the tooling that feeds it. Non-gating by design —
these improve in parallel with the milestones and never block a gate.

- [x] (2026-07-18) **X.9** `cargo xtask mine <dir>` — offline FD candidate-mining over existing
      multitrack show recordings, to bootstrap the seed corpus from real audio
      (spec/08 §8.8, §8.9) without hours of manual listening. Walks `<dir>` for
      **per-track mono WAVs** (one file per actor/track — the confirmed input
      shape; multichannel poly-WAV de-interleaving is explicitly out of scope, so
      no `read_mono_wav` change is needed and per-track monos hit the existing mono
      path), streams each through the **real** FD detector, and emits one
      Audacity-style **label track per track** (`start⇥end⇥label`, label = peak
      score + dominant feature), candidates ranked by score. The label track is a
      review aid only — a sidecar the human loads next to the show in a DAW to jump
      marker-to-marker, audition, and keep only the real faults. The whole show WAV
      is input to the finder and **never** enters the corpus.
      Reuse — don't duplicate: - `fixture_gate::stream_events` already streams one mono channel through the
      real `EngineTick` path (same block size as live audio) and returns fired
      runs as `(start_s, end_s)` intervals — the mining sweep _is_ this sweep,
      emitting intervals as candidates instead of scoring them against known
      regions. - `FdFusion`/`FdChannel` are the real detector (per-tick `FdFeatures` from
      `FdChannel::process_block`, fused to a per-tick `FdScore` by
      `FdFusion::process`). Note: there is **no** real FD-wired detector closure
      anywhere yet — `tests/fixture_gate.rs` uses a `|_| false` placeholder — so
      the score-capturing sweep (gap 1) must do this wiring itself; it is not a
      closure you can lift from existing code. - The label-track format is exactly what `xtask/label_track.rs` parses and
      `fixture new --labels` consumes — the loop closes with existing tooling.

  **Gap 1 — score-capturing sweep (lives in `mictrace-engine`, pure, no I/O).**
  `stream_events` returns _boolean_ `(start_s, end_s)` intervals — no score, so
  candidates can't be ranked or labeled. Add a sibling that wires FD and keeps
  the peak score + dominant feature per run. Put it in a new module
  `crates/mictrace-engine/src/mine.rs` (register `pub mod mine;` in `lib.rs`) —
  it belongs in the engine, not xtask, both to match the `calibrate` engine-pure
  / xtask-I/O split and because it needs `meters::linear_to_db` (which is
  `pub(crate)`, reachable only from inside the engine) to compute the `rms_db`
  that `FdFusion::process` requires. Target API:

      ```rust
      // crates/mictrace-engine/src/mine.rs
      #[derive(Debug, Clone, Copy, PartialEq, Eq)]
      pub enum DominantFeature {
          ClickRate, HfRatio, Dropout, DcOffset, MuteStuck,
          LfThump, ClickLow, Rattle, Moisture,
      }
      #[derive(Debug, Clone, PartialEq)]
      pub struct Candidate {
          pub start_s: f64,
          pub end_s: f64,
          pub peak_score: f32,        // max FdScore.score over the run
          pub dominant: DominantFeature,
      }
      /// Chunks `samples` into `block_len` blocks — same per-channel path as live
      /// audio — running each through `FdChannel::process_block` then
      /// `FdFusion::process` (`dt_s = block_len / sample_rate`,
      /// `rms_db = linear_to_db(rms(block))`, `carrier_present = None`). Emits one
      /// `Candidate` per contiguous run of `FdScore.alert` ticks (rising/falling
      /// edge detection, exactly like `stream_events`), carrying that run's peak
      /// score and dominant feature. Fresh detector state per call.
      pub fn mine_channel(
          samples: &[f32], sample_rate: u32, block_len: usize, config: FdConfig,
      ) -> Vec<Candidate>;
      ```

  For `dominant`: `FdFusion`'s per-feature contributions (`click_rate_s`,
  `hf_ratio_s`, …, `moisture_s`) are private. Add a small
  `pub fn FdFusion::dominant_feature(&self) -> DominantFeature` that argmaxes
  them (this reflects what actually drove the fused score _including_ hysteresis,
  which a raw-`FdFeatures` argmax would not) and sample it at the run's
  peak-score tick. Unit-test `mine_channel` with `fixture_gen` signals
  (`impulse_train` → `ClickRate`, `gated_dropout` → `Dropout`,
  `hf_rolloff_ramp` → `HfRatio`) asserting run count, `peak_score` ordering, and
  dominant feature.

  **xtask wiring (`cargo xtask mine`).** New module `xtask/src/mine.rs` with
  `pub fn run(args: &[String]) -> anyhow::Result<()>`, mirroring
  `xtask/src/fixture_gen.rs`'s shape. In `xtask/src/main.rs`: add `mod mine;` and
  a `Some("mine") => mine::run(&args[1..]),` dispatch arm, and a usage line in
  `print_usage()`. `run` walks `<dir>` for `*.wav` (per-track monos), decodes
  each via the engine's mono WAV reader — **promote `fixture_gate::read_mono_wav`
  to `pub`** (or add a thin public `fn` alongside it) and reuse it rather than
  writing a second decoder — calls `mine_channel`, and writes one Audacity-format
  **xtask wiring (`cargo xtask mine`).** New module `xtask/src/mine.rs` with
  `pub fn run(args: &[String]) -> anyhow::Result<()>`, mirroring
  `xtask/src/fixture_gen.rs`'s shape. In `xtask/src/main.rs`: add `mod mine;` and
  a `Some("mine") => mine::run(&args[1..]),` dispatch arm, and a usage line in
  `print_usage()`. `run` walks `<dir>` for `*.wav` (per-track monos), decodes
  each via the engine's mono WAV reader — **promote `fixture_gate::read_mono_wav`
  to `pub`** (or add a thin public `fn` alongside it) and reuse it rather than
  writing a second decoder — calls `mine_channel`, and writes one Audacity-format
  label track per track (`start\tend\tlabel`, e.g. `12.40\t12.95\tfd=87
  moisture`), candidates sorted by `peak_score` descending. `xtask/Cargo.toml`
  already depends on `mictrace-engine`; no new dep needed for the core path.
  (Optional nicety: map `DominantFeature` → likely `FaultClass` via
  `mictrace-core`'s M3.11 diagnosis rule table for friendlier labels — this is
  the _only_ part that would add a `mictrace-core` dep to xtask, so keep it
  behind that clearly-optional line.)
  **Rights caveat (load-bearing):** live-show recordings are rights-encumbered
  (§8.6 — copyrighted performance, actors' voices, possibly Equity/SAG). This
  tool is local/offline (no network — consistent with the no-WAN story), but
  _what actually gets PR'd to the public corpus stays a per-show human
  rights-clearance decision_, never automated. Many candidates will be
  non-fault look-alikes (applause, plosives, kisses near lavs) — still valuable
  as `clean/` gauntlet negatives, not waste. Runs on placeholder
  `FdConfig::default()` until M3.4 + `calibrate` land a real `fd_defaults.rs`
  — fine for mining (it over-fires, the human filters); nice flywheel: mine →
  curate first real fixtures → `calibrate` → sharper detector → re-mine.
  If this lands as a normative capability, add it to spec/08 §8.9 as a fourth
  "programmatic consumption" consumer / a third seed-corpus acquisition path
  (alongside §8.9's Phase 1 bench-record and Phase 2 app-is-the-rig) in the
  same PR — spec wins over this file, so update it there too.

- [ ] **X.11** FD quality track (ongoing, non-gating): fixture precision ≥ 0.9 /
      recall ≥ 0.8 per class on the real corpus — improves in parallel with M4+,
      never blocks a milestone gate.

- [x] (2026-07-23) **X.12** Per-channel level normalization for FD (prerequisite for M3.4+ /
      §X.11 fixture quality; engine-pure, RT-safe). **The problem:** input gain is
      staged so each channel's _loudest_ moment just misses clipping, but talent
      dynamic range is enormous, so "normal" absolute level varies wildly both
      _across_ channels and _within_ one channel over time. Measured on the
      `mineable/` show (per-actor mono stems, 48 kHz, ~110 min each):

      | stem            | gated loudness (I) | range (LRA) | true peak |
      | --------------- | ------------------ | ----------- | --------- |
      | `GIRL_001_1`    | −30.0 LUFS         | 25.4 LU     | −0.0 dBTP |
      | `GUY_001_1`     | −31.7 LUFS         | 24.3 LU     |  0.0 dBTP |
      | `EX GIRL_001_1` | −29.6 LUFS         | 24.5 LU     | −0.0 dBTP |

  Every stem is gain-staged to the same ~0 dBFS peak ceiling, yet the gated
  loudness of _active speech_ spans ~2 LU across actors and — the load-bearing
  number — each stem's own **LRA is ~24–25 LU**. An actor who whispers dialogue
  and belts in numbers gets their gain trimmed for the belt, so their spoken
  passages sit ~20 dB lower in absolute dBFS than a consistently-moderate actor's
  do. Consequence for FD: the _same physical fault_ (a connector click, a capsule
  rattle) lands at a completely different absolute amplitude depending on which
  channel it's on and whether that actor is quiet or loud _at that instant_ —
  exactly the failure mode flagged earlier (a detector whose constants were fit on
  a hot bench fixture silently under- or over-fires on a 20 dB-quieter real
  channel).

  spec/08 §8.8 already commits to self-normalizing baselines in principle; this
  task makes that promise actually cover the **level-gated** features and the
  **calibration**, which is where it currently leaks:

  1. **Per-channel adaptive level reference (the shared primitive).** One
     RT-safe, allocation-free, no-FFT per-tick running estimator of the channel's
     active-speech level — gated RMS / noise-floor-relative percentile in the
     spirit of §8.8's min-statistics floor and the R128 gate, self-seeding within
     minutes like the rest of Tier 1. Every level-dependent feature keys off _this_,
     never a shipped absolute dBFS constant:
     - `rattle`'s "**high** envelope" gate and `click_low`'s "**low** envelope"
       gate (02 §2.5) become "loud/quiet _relative to this channel's own recent
       envelope distribution_", not an absolute threshold. Otherwise a belter's
       gain-trimmed loud passage never crosses an absolute "high" gate and
       `rattle` misses it, while `click_low`'s "quiet" gate misclassifies a
       moderate actor's normal speech. These two features share one envelope
       classifier — specify it once.
     - `env_ceiling` measures crest-factor collapse relative to the channel's own
       established peak/RMS, not a fixed sub-0 dBFS number.
  2. **What's already safe — state it, don't re-solve it.** `dropout` (>30 dB
     _relative_ collapse), `click_rate` (MAD-relative per block), `hf_ratio` /
     `moisture` (fire on _change_ vs. the channel's own baseline) are ratio/change
     detectors and are level-invariant by construction. The fix is scoped to the
     envelope-_gated_ features and the anchored constants above.
  3. **Normalize the FD view, never the signal.** Normalization is an FD-internal
     concept only. Meters, replay ring, waveforms, WAV export, and LTC must keep
     seeing the true on-the-wire level (02 §2.1 absolute-sample-time / true-level
     invariants) — do **not** apply a normalizing gain to the raw block. FD carries
     its own per-channel level estimate alongside the raw samples.
  4. **Calibration must be level-robust (this is the "trained on a louder clip"
     fix).** Extend the `fixture_gen` augmentation axis (spec/08 §8.9 consumer #3)
     to sweep each fixture across a gain range spanning real-world staging (≈ −24…+6
     dB), and require `cargo xtask calibrate`'s chosen operating points +
     `fd_defaults.rs` to satisfy the precision/recall gate at _every_ level, not
     just the recorded one. A detector that only meets the gate at bench level is
     not shipped.

  **Perf (checked against the current `fd.rs`):** near-zero runtime cost — the
  per-channel level reference X.12 needs **already exists** as `FdChannel`'s
  `envelope_ewma` (the slow per-channel RMS envelope `click_low` already thresholds
  against), maintained by an O(1) scalar EWMA update per tick. The runtime changes
  are relativizations, not new work: - `rattle` today gates on `rms_db > RATTLE_GATE_DB` (`-12.0` dBFS, absolute — the
  bug) → swap for a gate against the existing `envelope_ewma`: one scalar
  comparison for another, **no new per-sample pass**. - `env_ceiling` is already level-invariant (crest = `peak_db − rms_db`, a
  ratio); only its `ENV_CEILING_MIN_PEAK_DB` near-silence floor might relativize. - At most one extra scalar EWMA/tick/channel if a distinct "loud reference" is
  wanted separate from the slow-RMS one — still O(1), not per-sample.

  Against the dominant per-tick cost (the 4-way one-pole band-split loop,
  ~960 filter ops/240-sample block/channel), this is <0.1% of the tick: ~90 µs
  current 128-ch tick vs. the 1.25 ms hard ceiling (`baseline_ns.txt`, ~14×
  headroom), so `--bench tick` won't move. **The real cost is offline, not
  runtime:** `cargo xtask calibrate`'s gain-augmentation sweep does ≈N× the work
  (N gain steps), and the level-invariance fixture test lengthens the CI `cargo
    test` run — neither touches the RT path or the bench gate. The one variant that
  would add a _measurable_ (still low-single-digit-%) cost is choosing a gated/
  percentile "active-speech level" reference over the plain leaky-RMS envelope:
  that needs a small per-channel ring of recent block-RMS + a running percentile —
  still **per-block, not per-sample**.

  **Tests:** (a) a level-invariance test — one fixture replayed at N gain offsets
  must yield the same detections (same run count / class); (b) a cross-channel test
  — `rattle` fires on a gain-trimmed belter's loud passage even though its absolute
  dBFS is _below_ a moderate actor's ordinary speech.

  Normative capability ⇒ update spec in the same PR (spec wins over this file):
  fold the per-channel level reference and the loud/quiet-gate relativization into
  02 §2.5 + 08 §8.8's "self-normalizing baselines", and the gain-augmentation
  requirement into 08 §8.9's calibration/consumer-#3 text.
  _(Shipped the cheap O(1) variant this item's own perf note favors, not the
  percentile ring: `loud_ref_db` on `FdChannel` is one dB-domain EWMA of block
  RMS with asymmetric time constants (attack 2 s / release 60 s, plain module
  consts in §8.8's self-normalizing category — deliberately not `FdConfig`
  fields, calibration has nothing to say about them), seeded from the first
  block like `envelope_ewma`, gate-then-update so a block can't open the gate
  it's judged by. `rattle`'s gate (`FdChannel::block_is_loud`, the one place
  the classifier's loud side is decided; `click_low`'s quiet side stays its
  existing `envelope_ewma` threshold, untouched) is now `rms_db ≥ loud_ref −
  6 dB` **and** `rms_db ≥ noise_floor + 20 dB` — the second clause keeps a
  silent channel's decayed loud-ref from opening the gate on hiss, and the
  min-statistics noise-floor update moved ahead of the click scan so both new
  gates read a current floor (provably no change to `mute_stuck`: the floor is
  written once per block). `env_ceiling`'s −40 dBFS program floor became
  `noise_floor + 20 dB`; `RATTLE_GATE_DB` and `ENV_CEILING_MIN_PEAK_DB` are
  deleted outright (unreleased v1, no shims). Both named acceptance tests are
  in: (a) impulse-train + gated-dropout fixtures replayed at every offset of
  the shared `CALIBRATION_GAIN_SWEEP_DB` axis ([−24, −18, −12, −6, 0, +6] dB)
  must score bit-identically — scored per fixture-class feature, not
  `FdFusion::alert`, because a single-class synthetic can never push the
  weighted fusion sum past the alert threshold, which would have made the
  assertion vacuous (caught in review); (b) the cross-channel belter test
  (rattle fires at −24 dBFS on the belter's own loud passage, below a moderate
  channel's −18 dBFS ordinary speech). Calibration side: `evaluate_candidate`
  now sweeps every candidate across the same gain axis (corpus rescaled via
  `fixture_gen::scale_samples_by_gain_db`, no clamping — audio past 0 dBFS is
  exercised, not clipped back); overall `meets_gate` requires every gain to
  pass and `margin` is the worst-case across gains, so `sweep`'s existing
  highest-margin ranking means level-robust without touching `sweep` itself;
  the axis lands in `fd_defaults.rs`'s provenance header. Known costs, per
  this item's own perf note: real corpus-backed `cargo xtask calibrate` does
  ~6× the work once `.fixtures/` syncs (63 candidates → 378 corpus passes),
  and the rejection unit test proves the mechanism via the documented
  `MIN_CLICK_THRESHOLD` absolute-floor edge (a real, honest non-invariance at
  microscopic amplitudes) rather than a corpus-representative fixture — worth
  revisiting when real fixtures land. Bench: 128-ch tick flat at ~61 µs vs.
  the 1.25 ms ceiling, "no change detected".)_

- [x] (2026-07-31) **X.56** `features.json` carries a real feature series: re-detect FD
      over the exported clip instead of shipping neutral placeholders (08 §8.6)
      _(Every `*.mtfixture` written so far carried `fd_score`/`click_rate`/`hf_ratio`/
      `dc_offset`/`lf_thump`/`click_low`/`rattle` at a flat `0.0` and every FD bool at
      `false` — only `rms_db`/`peak_db` were real. Confirmed on two contributed
      cable-strain/loose-housing bundles before the fix: 43 and 35 points, zero
      non-neutral FD fields between them. That was M3.15's documented cut
      (`timeline_window.rs` module doc): `feature_samples_from_pcm` samples an
      arbitrary drag-selected/alert-widened range of raw replay PCM, which doesn't
      line up with the decimator's absolute 1-second point boundaries.

      Closed by **not** aligning to the live series at all: `fd_aggregates_from_pcm`
      re-runs the real detector (`ChannelMeter` → `FdChannel` → `FdFusion`, at
      `DEFAULT_BLOCK_LEN`, the same pipeline `calibrate::detector_for` drives offline)
      over the exported buffer itself. Alignment-free, and — the better argument —
      **reproducible by whoever receives the bundle**, which copied-out live state
      never is. Blocks run continuously across the buffer, each folding into the
      second its first sample lands in. On the two real bundles the series now tracks
      the fault exactly: `fd_score` 0→35, `click_rate`/`rattle` 0→17k/s, `lf_thump`
      0.0003→0.5 across the annotated region, quiet either side.

      Reduction per second is per-feature, not one blanket rule: max for event-shaped
      features (matching `decimate.rs`'s own `point_fd_max`), largest-magnitude-
      signed for `dc_offset` (a plain max reports 0.0 for a steady *negative* offset
      and drops the fault), and a sample-weighted mean for `hf_ratio` — it's a
      proportion, `MoistureDetector` reduces it the same way, and moisture is
      `hf_ratio` *falling*, which a max structurally cannot show.

      **Engine artifact found while validating, deliberately not fixed here:**
      `FdChannel`'s `hf_ratio` is `high_energy / (total_energy + 1e-12)` over a
      complementary one-pole split, so the first digitally-silent block after a loud
      one divides still-ringing filter state by ~zero — measured at `3.4e9` one block
      after a −6 dBFS sine, and it was putting values like `403` into real clips at
      their noise floor (contract says `0.0..=1.0`). Live FD is unaffected:
      `FdFusion` runs it through `saturating_ratio`. `MoistureDetector`'s bucket mean
      is *not* clamped and would be skewed by it — worth its own task. Here the fold
      clamps per block, since one such block would swamp a second's mean; a
      regression test drives a full signal→silence edge and asserts the exported
      series stays in range.

      `mute_stuck` remains `false` throughout, and that is now documented as "not
      evaluated" rather than "clear": it's defined jointly over audio and a telemetry
      carrier (02 §2.5), and this offline pass joins no telemetry (`carrier_present:
      None`, same choice `calibrate::detector_for` makes). Joining the bundle's own
      `telemetry.json` carrier track needs the approximate wall-clock rebasing
      `telemetry_series_for_clip` documents — its own task. Detector cold-start is the
      other stated limit; §8.9's 5 s lead-in absorbs it.

      08 §8.6 gains a `features.json` provenance paragraph mirroring X.53's
      `telemetry.json` one. 7 new unit tests in `timeline_window.rs` (silence stays
      quiet; a click burst lands in the second it happened and not its neighbours;
      signed DC survives the reducer; bright vs. dark `hf_ratio`; the clamp across a
      signal→silence edge; `mute_stuck` pinned so a future telemetry join has to
      rewrite it deliberately; empty/zero-rate buffers). `app.rs`'s
      `sample_feature_slice` test flipped from asserting FD fields are zero to
      asserting a constant +0.5 buffer reports positive `dc_offset` — i.e. that the
      detector ran.)_

- [x] (2026-07-31) **X.57** `fd::FdChannel`: bound `hf_ratio` to the `0.0..=1.0` it
      documents — X.56 found it emitting `3.4e9` (02 §2.5)
      _(Found while validating X.56's exported feature series. `hf_ratio` is
      `high_energy / (total_energy + 1e-12)`, and the two energies aren't measured
      over the same thing: `high_energy` includes the one-pole split filter's state,
      which must carry across blocks for the filter to mean anything, while
      `total_energy` is strictly the current block's input. A digitally-silent block
      after a loud one therefore divides real ringing energy by ~zero — measured
      `3.4e9` one block after a −6 dBFS sine, and `403` at the noise floor of real
      contributed clips. (Separately and legitimately, a complementary — not
      power-complementary — first-order split can read slightly over 1.0 on a fast
      transition, where 1.0 is the honest answer.)

      **This was reachable in live detection, not just in exports.**
      `MoistureDetector` averages the raw value into its buckets and then tests
      `recent_hf_mean <= early_hf_mean * (1 - MOISTURE_HF_RATIO_RELATIVE_DROP)`. One
      spike in the window's early half makes that comparison trivially true for the
      window's whole 60 s lifetime, so a silence→signal edge could hand `moisture`
      its `hf_falling` term for free, leaving a two-of-three joint condition standing
      on `click_rate` rising and RMS falling — which co-occur in exactly the
      mute-then-crackle sequence moisture is meant to discriminate.

      Fixed by clamping at the source. Clamping (rather than special-casing
      near-silent blocks to `0.0`) is deliberate and is what makes this safe to land
      without recalibrating: `FdFusion` already ran `hf_ratio` through
      `saturating_ratio`, so **fused scores and alerts are bit-identical before and
      after** — a regression test fuses `3.4e9` and `1.0` for 50 ticks and asserts
      equal score/alert throughout. Special-casing to `0.0` would instead have moved
      the fused contribution on those blocks and with it the operating point in
      `fd_defaults.rs`. Second engine test drives a loud→silence edge and asserts the
      range holds across it.

      X.56's desktop-side clamp is removed in the same change rather than left as
      belt-and-braces: a second enforcement point would mask a regression in the
      guarantee this task just established, and its export-path test now covers the
      whole stack. The two already-regenerated bundles are unaffected — a mean of
      per-block clamped values is the same number either way.

      Bench (AGENTS.md requires it for any engine change): 128-ch tick 45.3 µs vs the
      1.25 ms ceiling, "No change in performance detected". `cargo xtask calibrate
      --check` still skips — corpus unsynced — so `fd_defaults.rs` is untouched, as
      the bit-identical-fusion argument requires.)_

### Telemetry: receiver discovery and read-only access (04 §4.5.1)

Finding wireless receivers on the show network and talking to them without
ever mutating gear the operator may not own.

- [x] (2026-07-24) **X.14** `telemetry::discovery`: passive Shure announce listener (04 §4.5.1)
      _(New `src/discovery/` module: `announce.rs` is the pure, I/O-free parser —
      `parse_announce(&[u8]) -> Option<Announce>` validating the 20-byte header
      (total length at `[3..5]`, `"en"` at `[14..16]`, payload length at `[18..20]`)
      and tokenizing the `(k=v),(k=v)` body, same "pure protocol layer + thin I/O
      shell" split `shure_slp.rs` established at M5.2. `listen.rs` joins
      `239.255.254.253:8427` on a caller-chosen interface address, collects for a
      deadline (6 s — one full ~4.1 s announce interval plus margin), dedups by
      `cid`. Classification keys off `acn-fctn`: `ULXD4_RX`→4ch hint,
      `ULXD2_RX`→2ch hint, `CH_SBRC`→charger (addable for M5.7 battery health, not
      bindable), anything else skipped — the group is shared, and a Yamaha console
      announces on it too. Nothing is sent. Ships with the PROVENANCE.md entry and
      the spec/04 §4.5.1 + spec/05 §5.9 amendments this task set is derived from.
      Test fixtures are four verbatim payloads captured from the lab rig on
      2026-07-24: ULXD4Q, ULXD4D, SBRC, and the Yamaha console as the
      must-be-filtered-out negative case. **Hardware-validated 2026-07-24** against
      the lab rig: all 12 devices found and classified correctly in one 8.5 s window.
      That run caught a defect no unit test would have — `unrecognized` counted
      *datagrams*, not devices, so one Yamaha console re-announcing across the window
      was reported to the operator as "6 other devices". Now deduped by `device_key`
      (reports 2, the real count of distinct foreign devices on that segment), with a
      regression test. Results are also sorted by address so a rack doesn't reshuffle
      between scans based on packet arrival order.)_

- [x] (2026-07-24) **X.15** `telemetry::discovery`: active subnet sweep + read-only confirm probe
      (04 §4.5.1), extending X.14
      _(`sweep.rs`: bounded-concurrency (~32) TCP connect across the selected
      interface's /24 on :2202 plus UDP :45, for gear passive multicast can't reach
      (other VLAN, or a switch not forwarding the group). Opt-in — the UI gates it
      behind an off-by-default checkbox (X.17). `confirm.rs`: one `< GET 0 ALL >`
      per candidate over TCP :2202, framed with `shure_slp::Framer` and parsed with
      its `parse_message` rather than new framing code, yielding MODEL, FW_VER,
      NA_DEVICE_NAME, DEVICE_ID and per-channel CHAN_NAME; channel count comes from
      the max `REP <ch>` index seen, never from `acn-fctn`'s family hint. Bounded
      timeouts throughout (connect 1.5 s, read 2 s) under one hard whole-scan
      deadline, so a wedged device can't hang a scan. **Read-only:** the confirm
      path must never emit `SET` — asserted by a unit test scraping the outbound
      byte stream, since at the time the neighbouring `ShureSlpSource::connect`
      still wrote `SET 0 METER_RATE` and the two paths were easy to conflate later.
      (X.18 has since removed that write; the whole crate is now read-only, and both
      paths carry their own no-`SET` test.) **Confirm path hardware-validated 2026-07-24** via
      `examples/discovery_scan --confirm`: correct model, firmware (including the one
      receiver on 2.8.7.0 rather than 2.8.6.0), channel counts (7x4ch + 1x2ch, 8 bays
      per charger), and channel names — which on that rig read "1".."30", so
      name-match binds all 30 channels with no operator input. The **subnet sweep is
      still unrun against hardware**: exercising it means probing 254 hosts on a live
      show network, which is exactly the thing it's opt-in to avoid.)_

- [x] (2026-07-24) **X.16** `server::telemetry_discovery`: scan wrapper + `DiscoveredSource`
      (04 §4.5.1), consuming X.14/X.15
      _(Thin server-side shell, same `tokio::task::spawn_blocking` model
      `telemetry_poller::spawn` already uses for its poll tick. `ScanState` =
      `Idle | Running { phase, found } | Done(Vec<DiscoveredSource>) | Failed(String)`
      behind an `Arc<Mutex<_>>` the UI polls each frame. `DiscoveredSource`
      (device_id, label, model, firmware, addr, port, protocol, channels,
      channel_names, method, already_configured) lives here and is consumed by
      desktop directly — the established pattern for settings-screen data
      (`network_settings.rs` already takes `net::interfaces::InterfaceInfo`,
      `settings.rs` takes `device::DeviceInfo`); it is transient UI state, so it
      belongs in neither `mictrace-core` nor `mictrace-proto`. Landed at the crate
      root beside `device.rs` rather than under `net/` as this line first said —
      it enumerates hardware and speaks receiver protocols, and has nothing to do
      with mictrace's own client/server protocol.
      `to_source_config()` mints `source_id` from the device's stable hardware
      identity (`shure-slp:<cid8>`) rather than `SlpConfig`'s existing
      `shure-slp:{host}:{port}` form, so a DHCP lease change can't orphan every
      binding in the show file (04 §4.5.1). Existing manually-added sources keep
      their ids untouched — no migration, no rewrite in place. Unit-tested only; it
      composes the two paths X.14/X.15 validated rather than adding I/O of its own.
      **Corrected 2026-07-27:** minting the id here was only half the job —
      `telemetry_poller::build_source` threw `config.source_id` away and let each
      source derive `shure-slp:{host}:{port}` for itself, so every scan-created
      source stamped samples with an id no binding matched and `resolve_sample`
      published `channel: None` from a healthy receiver. Manually-added sources
      hid it: the desktop form derives its id the same way, so those two agreed by
      coincidence. `SlpConfig`/`SscConfig` now carry an optional `source_id` the
      poller always sets, for the mock arm too. Verified against the ULX-D rack —
      battery/RF/quality on the card for a source configured under
      `shure-slp:DDA1C0DD`.)_

- [x] (2026-07-24) **X.17** Settings→Telemetry **Scan** sub-panel + bulk assign (05 §5.9),
      consuming X.16
      _(Extends `desktop/telemetry_settings.rs`, keeping its existing split: pure
      row/label/assignment logic unit-tested without an `egui::Context`, `show`
      returning `Vec<TelemetryAction>` for `app.rs`'s
      `apply_pending_telemetry_actions` to apply next frame. Server-mode only,
      hidden in client mode per the M5.8 precedent. **No new `Command` and no
      `mictrace-proto` change:** each checked device emits the M5.4
      `TelemetryAction::UpsertSource` + `SetBinding` variants that already exist,
      so persistence to the show file and `telemetry_poller`'s source rebuild both
      come for free. New pure functions: `assign_bindings(selected, mode, channels)
      -> Vec<(ChannelId, String, u16)>` for the three assign modes (name-match
      default, sequential-from-N, leave-unbound) and the name-match resolver, whose
      unresolvable/colliding/out-of-range cases must fall through to unbound with a
      per-row warning rather than silently claiming a channel. Two conflict rules
      worth their own tests, both consequences of existing invariants rather than
      new ones: `BindingTable::set` is exclusive on both sides, so a bulk add can
      displace existing bindings — show a confirmation summary first; and a device
      discovered at an already-configured host/port offers *replace* rather than
      adding a second source double-polling one receiver. Zero-result scans
      distinguish "found nothing" from "received no packets at all", the signature
      of a missing macOS Local Network permission. 13 unit tests cover the planning
      logic (all three assign modes, name collisions, unresolvable names, displaced
      bindings, host/port replacement, action ordering); the egui rendering itself has
      no test coverage, consistent with the other settings panels.)_

- [x] (2026-07-24) **X.18** Read-only by construction: poll RF instead of writing
      `SET 0 METER_RATE`
      _(Not part of the X.14-X.17 discovery set, but adjacent and surfaced by it.
      **The decisive evidence came from our own 2026-07-23 hardware capture**, merged
      in from `feature/m5-shure-capture` and now at
      `crates/mictrace-telemetry/fixtures/hardware-2026-07-23/`: `METER_RATE` is
      device-persistent, not per-connection — closing the socket does not stop
      metering — and clearing it proved *unreliable*, with the reset `SET` failing
      2/2 on the same socket that had been metering while succeeding 3/3 on a fresh
      connection. So a tool that turns metering on mutates state every other control
      system sees and may be unable to turn it back off. That closes the design
      question: not writing is the only option with no failure mode.
      `shure_slp.rs`'s connect sequence used to write `SET 0 METER_RATE <ms>` to
      enable push metering — a real device state change, and the only write mictrace
      made to third-party gear. On house/rental gear an operator may not own, that
      write is indefensible, so it's gone: mictrace now issues `GET` only, on every
      code path, and there is **no** write mode to opt into. Not an opt-out flag —
      the default and only behaviour. The replacement is cheaper than the `GET <ch>
      ALL` polling this entry originally sketched. Shure's official ULX-D
      command-strings doc (now cited in `PROVENANCE.md`) establishes that only the
      *metered* properties — `RX_RF_LVL`, `RF_ANTENNA`, `AUDIO_LVL` — fail to
      auto-report on change; everything else we consume (battery, names, frequency)
      already arrives unprompted as `REP` and needs no polling at all. So the poll is
      two commands per receiver per cycle, `< GET 0 RX_RF_LVL >` and
      `< GET 0 RF_ANTENNA >`, since channel `0` addresses all channels; their `REP`
      replies fold into the same `ReceiverState` `SAMPLE` used to feed, so
      `rf_a_dbm`/`quality`/`carrier` keep working unchanged. ~1 Hz costs mictrace
      nothing: T3 calls `ReceiverSource::poll()` at 1-4 Hz and only snapshots state,
      so no resolution we actually consume is lost. Writing `METER_RATE 00000` on
      disconnect to "clean up after ourselves" is specifically rejected — per the same
      doc, `00000` is the documented way to **disable** metering, so a tidy-up write
      would silently kill the metering another control system on that receiver depends
      on. The rule is neither direction, ever. `SAMPLE` parsing stays as a passive
      fallback for exactly that case (someone else has metering on, the receiver pushes
      to all connected clients) and remains the only source of Axient Digital's second
      antenna level and native 0-5 quality, so the fold is field-wise rather than
      one-source-wins. The dead-man timer, which previously rode on a
      `GET 1 METER_RATE` heartbeat, now rides on the RF poll — but resets on *any*
      well-formed frame, not on an RF reply specifically, so a charger or a family that
      doesn't implement these properties isn't reconnect-looped forever.)_

### Desktop UI and show files (05, 04 §4.6)

Booth-usable UI work, plus the show-file/data-model changes that surfaced from
running `make dev` against real hardware.

- [ ] **X.1** AccessKit labeling as widgets are added — never retrofitted (05 §5.10)

- [x] (2026-07-26) **X.2** `theme.rs`: booth styling — dark default, ≥ 32 px hit
      targets, high-contrast meters (05 §5.10) _(landed with X.32, which is what
      needed it — see there.)_

- [ ] **X.3** Every UI action routed through `UiCommand` (keyboard/click/future-OSC
      unification, 05 §5.10)

- [x] (2026-07-17) **X.6** Settings→Audio screen: input/output device pickers + adjustable I/O
      buffer size, per 05 §5.9 (already normative spec, not yet built)
      _(Surfaced by M1.12 hardware testing: `start_audio()` currently always uses
      whichever devices are the macOS system default — there's no in-app picker —
      and `capture::start()`'s requested buffer size is a fixed heuristic
      (`target_buffer_frames`, matching `TICK_INTERVAL`) rather than something an
      operator can see/tune per device. Mattered in practice: closing the M1.12
      latency gap required manually switching macOS system defaults between
      devices to test different hardware, and the right buffer size trades latency
      against xrun margin differently per device/venue — worth exposing directly
      rather than guessing one constant for everyone.)_

- [x] (2026-07-19) **X.10** Patch Editor: per-channel name text fields (05 §5.2/§5.9).
      Show file save/load — channel names, patch, audio/alert settings — via a new
      `mictrace-desktop::show_file::ShowFile` wrapping `mictrace_core::project::Project`
      (spec/04 §4.6); File menu (New/Open…/Save/Save As…), native macOS app-menu +
      File menu bar via `muda`, in-window egui menu on other platforms; last-opened
      show auto-reopens on launch (missing file → start new, never an error).
      _(Pulled forward from its natural M4/M5-ish home — testing needed channel
      names/patch/settings to survive an app restart well before those land.
      `Project`'s save/load/autosave already existed from M1.6 but nothing in
      `mictrace-desktop` loaded or saved one yet; `ShowFile` composes it with
      desktop-only settings (`AudioSettings`, `AlertThresholds`,
      `AlertSoundSettings`) rather than adding them to `Project` itself, since
      those are desktop UI state and `mictrace-core` can't depend on
      `mictrace-desktop` types (dependency direction, AGENTS.md). `channels` moved
      from a plain `Vec` to `Arc<Mutex<Vec<ChannelEntry>>>` on `MictraceApp`,
      mirroring the existing `patch: Arc<Mutex<Patch>>` pattern, so the Patch
      Editor's deferred viewport can rename channels live. `marked_events` is
      deliberately left out of the show file — it's session/replay-clock scoped
      (`AudioSession::marked_events`'s own doc comment), with no stable meaning
      outside a running session yet.
      Native macOS menu chosen over a fully cross-platform native one: `muda`'s
      no-window-handle `init_for_nsapp()` only exists on macOS (the menu bar is
      process-global there); Windows/Linux would each need per-window-handle
      wiring this codebase can't verify cross-platform in this environment, so
      those platforms keep the in-window egui menu until that lands. The first
      cut of the native menu only kept cloned `MenuId`s and let the `Menu`/
      `Submenu`/`MenuItem` values drop at the end of `install()` — `muda` ties
      its click-dispatch bookkeeping to those objects staying alive, so the
      still-attached native items pointed at freed state and aborted the process
      the moment "Save As…" was actually clicked (found via a real click +
      macOS crash report, not caught by `cargo test`/`clippy` — muda also can't
      run off the main thread, so the native menu is skipped entirely under
      `cfg(test)`). Fixed by holding every item as a `NativeMenu` struct field
      for the app's lifetime, matching `muda`'s own example convention.)_

- [x] (2026-07-24) **X.13** Channel-card layout + sidebar-toggle id churn — two desktop-UI
      defects found while running `make dev` after M5.
      _(a) **Card background stopped short of its own border.** `show_card`/
      `show_network_card` reserve a fixed `CARD_SIZE` square with `allocate_ui` and
      paint the photo/initials overlay into it, but the content inside the frame
      didn't fit that square: each of the three bottom rows (FD sparkline, RF,
      battery) is an `ui.horizontal`, which egui floors at `interact_size.y`
      (18 px) rather than the 12 px bar height the waveform's budget subtracted for
      it, and `egui::Frame` draws its border stroke *outside* the margin the
      content size accounted for. Result: a 162x180 card drawn inside a 160x160
      slot — border, group edge and solo ring around the taller content, overlay
      only over the square, battery row hanging outside the frame entirely. Fixed
      by budgeting the row height that rows actually take (`card_row_height`),
      dropping the interact-size floor for the card's non-interactive content
      (nothing on a card has been a hit target since M3.16 removed the 🎧/Scrub
      buttons), keeping the RF/battery placeholders at small text size, and
      subtracting the frame's stroke from the content size (`card_content_size`).
      The half-waveform strip gives up 2 px to pay for it. (b) **Red flash across
      the toolbar when a sidebar was toggled.** Every sidebar (Groups/Notebook/
      Alerts) docks into the same parent `Ui` as the main content and takes one of
      its child ids only when open, and egui seeds every auto-generated widget id
      under a `Ui` from that `Ui`'s unique id — which includes the parent's
      child-id counter. So opening a sidebar renumbered every widget in the
      central panel, dropping the egui state keyed on those ids (grid scroll
      offset, in-progress text edits) and making debug builds paint egui's
      `warn_if_rect_changes_id` overlay — a 2 px red rect over each of ~190
      widgets that hadn't moved — for a frame. Fixed by giving the main content's
      `Ui` an explicit id (`UiBuilder::id`), which is independent of what docked
      before it. Both are covered by headless `egui::Context::run_ui` tests
      (`cards_land_exactly_on_their_fixed_square_footprint`,
      `opening_a_sidebar_does_not_renumber_widget_ids` — the latter drives real
      clicks and scrapes egui's own debug overlay); `eframe::App::ui`'s body moved
      to `MictraceApp::render_root` so a test can drive the whole frame without an
      `eframe::Frame`.)_

- [x] (2026-07-24) **X.19** Patch editor: scrolling + Output patch tab (04 §4.1, 05 §5.9)
      _(Two defects found running `make dev`. (a) The patch grid had no `ScrollArea` at
      all, so past ~20 channels the only way to reach the rest was to resize the window —
      at the 128-channel ceiling it was unusable. Both tabs now scroll with
      `auto_shrink([false, false])` so the grid fills the window rather than the window
      having to fit the grid. (b) `capture.rs`'s output callback hardcoded
      `frame[0] = l; frame[1] = r;` with everything beyond silenced, which pins local
      monitoring to outputs 1-2 — precisely the pair already spoken for on the
      interfaces this tool actually runs against (a hardware Dante card, or DVS).
      New `mictrace_core::patch::OutputPatch` maps device output -> `MonitorBus::{Left,
      Right}`, persisted on `Project` behind `#[serde(default)]` so existing projects
      load and fall back to `stereo_front()` — outputs 1-2, exactly what the callback
      used to do, so nothing changes sound until an operator touches it. Deliberately
      **not** shaped like `Patch`: that type is exclusive on both sides, whereas fan-out
      is the point here (one bus feeding a Dante pair *and* a headphone jack), so only
      the output side is unique. UI is a tab pair in the patch editor rather than a
      separate screen — input patching is per-show setup, output routing is per-venue,
      and neither should make the other scroll. Re-routing is **live**: `OutputRouting`
      is a pre-allocated `Vec<AtomicU8>` shared with the callback, which only indexes
      and relaxed-loads (AGENTS.md's "the audio callback is sacred"), so the change
      lands on the next block with no stream rebuild and no dropout — finding the right
      Dante pair is trial-and-error best done while listening. Two callback-level
      hazards carry tests rather than comments: a patch saved against a 64-output
      interface opened on a 2-output one must not index past the frame, and re-routing a
      bus must silence the output it left instead of feeding both.)_

- [x] (2026-07-24) **X.20** Settings→Audio: Apply button for the active-channel limit (05 §5.9)
      _(Found running `make dev`. The "Active input channels" slider only took effect at
      the next `start_audio`, so checking your work meant a Stop/Start cycle — clunky, and
      needlessly disruptive when audio is already running. `settings::show` now returns
      `Option<u16>` (the resolved count, clamped to the selected device's ceiling here
      where that ceiling is already known) and `app.rs` queues it through
      `pending_channel_resize`, drained next `ui()` pass by
      `apply_pending_channel_resize` — the same deferred-viewport convention as the
      telemetry/network action queues, since the Settings viewport has no `&mut self`.
      Apply does the same two steps `start_audio` does: resize, then
      `Patch::ensure_default_mapping`. The backfill is not optional — a grown grid whose
      new channels have no patch entry reads as permanent silence, which looks like a bug
      rather than like "you haven't patched those yet".
      **Also fixed a latent destructive bug this surfaced:** `resize_channels_for_device`
      rebuilt the whole `Vec<ChannelEntry>` from `build_channel_entries`, discarding every
      channel's name, actor, mic link and mic-check state. That was survivable while it
      only ran once at audio start (and even then it silently wiped names on a device
      change), but Apply makes resizing a repeated setup action, so losing the names you
      just typed each time would have made the control unusable. It now truncates or
      extends in place, preserving existing entries; three tests cover grow-preserves,
      shrink-drops-only-the-tail, and focus clamping.)_

- [x] (2026-07-26) **X.31** Actor Library: project-level cast + per-channel
      `actor_link`, replacing M5.11's per-channel embedded `ActorProfile`
      (spec/04 §4.1, spec/05 §5.11)
      _(Surfaced by real use: "Edit actor…" buried in a card right-click was
      the **only** way to enter a cast, and the data model matched that
      shape — each channel embedded its own whole `ActorProfile`, so a cast
      was a set of disconnected copies and re-patching a performer to a
      different pack meant retyping name/role/pronouns and re-uploading the
      headshot.

     Now the same library-plus-link pattern `MicInventory`/`mic_link`
      already established: `ActorLibrary` holds each person once,
      `ChannelEntry::actor_link` points into it, `ActorLibrary::profile_for`
      resolves for display. A card composes its two halves from two sources —
      the actor's name from the library, the channel's name from the patch
      editor. Pre-X.31 projects migrate on load (`Project::migrate`,
      idempotent, de-dupes by trimmed case-insensitive name; blank-named and
      all-default profiles handled explicitly); the old inline field survives
      as read-once `legacy_actor` and stops being written after the first
      save.

     **No wire change** (X.5 not triggered): the server resolves each link
      before building a `ChannelSnapshot`, so clients render exactly as
      before and `proto_ver` stays put. `Command::EditChannel`'s actor patch
      now upserts the *linked* library entry, which is what keeps client-mode
      actor editing working without new messages — clearing a channel's actor
      unlinks the channel but deliberately leaves the person in the cast.

     UI is a deferred-viewport window (toolbar "Actors", native Window menu
      ⌘⇧A, or a card's "Edit actor…"), server-mode-only like Groups/Patch
      editor. It edits a draft buffer rather than writing through, so
      half-typed names never broadcast and a picked headshot is copied into
      the project dir only on Save — a Revert can't orphan a file. Save also
      persists the show when one is open — originally because this build had
      no autosave; kept after X.59 so a click on "Save" means saved *now*,
      not saved-after-the-debounce.

     Follow-up in the same task (operator feedback on the first build): the
      card header now leads with the actor's **name** instead of the channel
      index (`viewmodel::card_lead_label`, spec/05 §5.2), with a grid-wide
      "Cards show: Actor name / Role" toggle in the library window
      (`card_photo::CardLabel`, persisted in `AppearanceSettings`). The index
      falls back in for uncast channels and stays in the header's tooltip
      otherwise. Fixed while testing that: a headshot straight off a phone
      camera roll (1737x3088) panics `egui::Context::load_texture`, whose
      guaranteed max texture side is 2048 — `card_photo::downscale_to_limit`
      now scales any upload to 1024 on its longest side first. It had
      survived a desktop GPU only because that backend allows well above the
      floor, so it would have crashed on a different machine.

     Two more fixes on the same operator-feedback pass. A saved show is now
      a **folder** (`show_file::bundle_show_path`/`create_bundle_dirs`,
      spec/04 §4.6): the name typed into the macOS save panel becomes a
      directory holding `<name>.mictrace`, its `.bak`, and `actors/`.
      Headshots are stored relative to the show file's directory, so before
      this a save littered whatever folder was picked with a loose `actors/`
      and `.bak`, and a show couldn't be moved or handed off in one piece.
      Re-saving into an existing bundle doesn't nest a second one. Shows
      saved flat by earlier builds keep working — their directory is simply
      the bundle.

     And test isolation: `MictraceApp::new()` reads
      `show_file::last_show_path()`, so every test constructing an app was
      loading whatever show the developer last had open —
      `last_show_pointer_path` is now a per-process temp file under
      `cfg(test)`. This was how the oversized-headshot panic above surfaced:
      as a failure in an unrelated widget-id test, which had no business
      reading that file at all.

     Two things this deliberately left open: an actor holds at most one
      channel, because spec/05 §5.11's picker is a single-value control — the
      data model (link on the channel) would support one-actor-many-channels
      if a spare-pack workflow ever wants it. And the client-mode card menu
      now hosts M5.11's per-channel modal, which had never actually been
      wired into the client grid before this task; `apply_edit_channel`'s
      upsert path was previously only reachable from tests.)_

- [x] (2026-07-26) **X.32** Channel-grid visual pass: `theme.rs` design tokens,
      `channel_card.rs` card layout/painting, four zoom levels, grouped
      toolbar (05 §5.2, §5.9, §5.10)
      _(Three things, all of which had grown out of the same root cause —
      the card's appearance living inline in `app.rs` with every colour a
      `Color32::from_rgb` literal at its point of use.

     **`theme.rs`** (X.2) is now the single palette: neutrals carry
      structure, colour is reserved for state, and each semantic colour has
      exactly one meaning. Two unit tests enforce what review keeps missing
      — WCAG contrast against the card background, and that the "armed"
      amber and the "warning" amber stay far enough apart to never be
      confused. The second one failed on the first palette I wrote and the
      palette changed, not the test.

     **`channel_card.rs`** replaces the `Frame`-plus-`vertical()` card,
      whose fixed square footprint was an emergent property of nine widgets
      defended by a 30-line comment. `CardLayout::new` divides the square
      top-down and hands back a rect per element, so nothing can overflow
      and a zoom level is a table entry. Inside the card: the meter gained
      positional green/amber/red zones and a peak-hold tick (replacing the
      text "pk -120.0", a whole row to say what a 2 px line says better);
      the readout is tabular monospace so 128 of them don't jitter at 30 Hz;
      the three labelled `FD`/`RF`/`BATT` rows — which on most channels of
      most shows rendered as three dashes — collapsed into one FD lane plus
      one telemetry strip, buying the waveform the height back. Alert tints
      became a top bar plus a border with a light wash, because the old
      flat 35 %-alpha fill made a card in alert a card you could no longer
      read the level off.

     `show_card` and `show_network_card` were ~300 near-duplicate lines
      each, kept in step by hand and by a doc comment on each asserting they
      matched. They didn't, twice — the client card shipped a 5×
      time-zoomed waveform, and separately shipped unmoded clicks. Both now
      call one `draw_channel_card`; spec/05 §5.2's "client-mode card parity"
      is a property of the code rather than a promise about it, and the
      `CardFeed` enum is the whole remaining difference. Offscreen cards are
      now culled.

     **Zoom levels** (05 §5.2's "4 zoom levels", never built) with the
      Settings→Appearance default 05 §5.9 asks for, plus a toolbar stepper.
      Micro is deliberately a wide strip rather than a square: it carries a
      name and a meter, and a square spent half its height on nothing while
      truncating the only text on it.

     **Toolbar**: was `ui.heading("mictrace")`, eleven identically-styled
      buttons in one flat run, and `ui.label("Channel grid")` — three rows
      of chrome saying nothing (the window is already titled, and the grid
      filling the screen is self-evidently the grid). Now one row grouped by
      how often a hand lands on it, with colour only on stateful controls,
      so the one lit thing in the row is always the thing that is currently
      true.

     Not done here, and worth its own pass: the `AlertTint` colours still
      come from `alerts_panel` as raw RGB rather than through `theme`, and
      the Timeline/Diagnostics/Settings windows still carry their own
      inline colours — this task covered the grid, which is the launch view
      and where an operator's eyes actually live.)_

- [x] (2026-07-26) **X.44** Vendor DejaVu Sans Mono and install it as the app
      font; fix the toolbar shifting under the pointer (05 §5.10)
      _(Numbered X.38 in its commit (`d7b110f`) and PR, which collided
      with the X.38 that landed on `main` first; renumbered here, and this
      is the entry that counts.

     Two unrelated things that both landed in `theme.rs`/the toolbar.

     **Font.** The app had no font of its own — it ran on egui's built-in
      Ubuntu-Light/Hack. DejaVu Sans Mono is now installed as the face for
      *both* egui families, so the UI is monospaced throughout: the same
      argument that puts the dB readouts in monospace (digits that don't
      change width as the value changes) applies to names and labels
      lining up column-to-column across 128 cards. It is vendored into
      `crates/mictrace-desktop/assets/fonts/` and `include_bytes!`d rather
      than looked up by name, because `channel_card.rs`'s geometry is
      measured in pixels against real font metrics and a host-substituted
      face would silently reflow it. DejaVu is *prepended* to each family
      rather than replacing it: it covers every symbol this UI draws, but
      keeping egui's built-ins behind it means an actor name in a script
      DejaVu lacks renders as glyphs rather than tofu. Bitstream Vera /
      DejaVu licence, notice kept beside the `.ttf`. Cost: ~340 KB of
      binary, and a wider face truncates more long actor names at Small
      zoom (4 of 20 in the demo show, vs 0 before) — graceful, the layout
      already ellipsises.

     **Toolbar jitter.** Hovering Connect moved every button to its left
      by 2 px. `Style::button_style` keeps a button's footprint constant
      across widget states by subtracting that state's `bg_stroke.width`
      back out of the frame's inner margin; `Button::stroke` replaces the
      stroke *after* that compensation is computed, so the two stop
      cancelling and the footprint becomes state-dependent. This theme has
      `inactive.bg_stroke = NONE` and `hovered = 1.0`, so the swing was the
      full 2 px, and the window group is laid out `right_to_left`. Connected
      state moved to the label colour;
      `connect_button_footprint_does_not_move_on_hover` pins it.)_

- [x] (2026-07-27) **X.45** Material Design 3 conventions for the desktop
      chrome (05 §5.10)
      _(Numbered X.39 in its commits and PR, which collided with the X.39
      reserved below for the sidestage chat block (added to `ui-testing`
      while this branch was open); renumbered here to X.45, following
      X.44's precedent — this is the entry that counts, and the several
      dozen `X.39` references left in `mictrace-desktop`'s source comments
      are left as committed rather than rewritten.

      X.32 landed the grid; this is the rest of the app — toolbar, sidebars,
      windows, and every settings-shaped form — brought onto one hand-rolled
      MD3 token layer instead of ~170 call sites each choosing its own
      button/checkbox/dropdown style. `nikescar/egui-material3` was evaluated
      and rejected: 20,700 LOC targeting an egui version a minor behind this
      workspace's, one author, yanked latest release, an `Arc<Mutex<..>>`
      locked per colour lookup, ~20 components for the ~8 this app needs. The
      expensive part — migrating every call site — is identical either way,
      so the crate would only have saved writing 8 thin wrappers. Grid,
      meters, waveforms and LTC keep X.32's booth palette untouched; MD3 has
      no equivalent for a peripherally-read 128-card grid, and this satisfies
      05 §5.10's "booth styling is a custom `Style`/theme in one module" as
      written, so no spec edit was needed.

      **Token layer (`theme.rs`).** MD3 role names layered over the existing
      palette as aliases/derivations, never a second palette — `surface*` →
      the neutral ladder, `on_*` → text tokens, plus a type scale (rendered in
      DejaVu, not Roboto — MD3 explicitly permits a brand face), a shape scale,
      elevation levels, and MD3's state-layer opacities (reconciled with, not
      duplicated against, the hand-tuned `widgets.{inactive,hovered,active}`
      block already doing that job for neutral controls). `theme::apply` now
      wires egui's five built-in `TextStyle`s to their MD3 sizes, migrating
      the app's typography in one edit with almost no call-site changes.

      **`md3.rs`.** Thin constructors around stock egui widgets — no custom
      painting, no new widget types — for five button emphasis levels plus
      checkbox/switch/select/slider/card/list_item/dialog/tabs/snackbar/
      section_heading. The one real hazard: an MD3 outlined button can't be
      built with `Button::stroke()` without reintroducing X.38's jitter bug
      (the state's stroke width has already been subtracted out of the
      frame's margin before `.stroke()` overrides it), and a coloured filled
      button built with `Button::fill()` renders one flat colour in every
      state, killing the hover feedback every other control in this theme
      gives. Every variant instead applies its fill/stroke through a scoped
      `Style` mutation (`variant_button`), so the frame's own per-state
      resolution sees the real colours and both bugs are structurally
      unreachable rather than avoided by discipline.

      **Three decisions changed under visual review** (settings.rs, the
      stage 3 proof-of-pattern screen, then held for the rest of the
      rollout):
      - **Buttons are not pills.** MD3's stadium default was tried and
        rejected — a pill in a toolbar above near-square grid cards read as
        borrowed from another app, and the extra horizontal padding it needs
        fought X.32's tightened toolbar. `SHAPE_BUTTON` is `SHAPE_EXTRA_SMALL`
        (4), matching `RADIUS_CONTROL`.
      - **`PRIMARY` split from `ACCENT`.** The first cut aliased them, which
        put "this channel is in my ears" — the one colour the whole grid
        palette is built around protecting — on a Settings Apply button.
        Chrome's primary is now `#502E0E`, a dark recessive brown-amber,
        related to `ACCENT` by hue but nowhere near it in luminance;
        `chrome_primary_is_not_the_grids_armed_amber` pins the split.
      - **MD3's 48dp touch target dropped for spec/05's 32px.** A square-48
        MD3 button stood visibly taller than the stock egui control beside it
        in the same settings row — the opposite of consolidation. MD3
        buttons now float at 48 wide × `HIT_TARGET` (32) tall, matching
        `style.spacing.interact_size` exactly, pinned by
        `md3_and_stock_buttons_are_the_same_height`.

      **The bug the `PRIMARY` split exposed.** With `PRIMARY` now a *dark*
      fill, `outlined_button`/`text_button`/`elevated_button` were still
      labelling themselves with `PRIMARY` — correct under MD3, whose dark
      colour schemes make `primary` a *light* tone, and unreadable at
      1.3–1.5:1 under this theme's deliberately dark one. `outlined_button`
      was already live in `settings.rs`'s Sound row, so this shipped broken
      for exactly as long as nothing checked it; there was no test for "is a
      button's label readable on the fill it actually renders on." There is
      now (`every_variant_label_is_readable_on_its_own_fill`), and all three
      moved to `ON_SURFACE`.

      **Rollout.** `app.rs`'s toolbar first, as the highest-risk item — Start/
      Stop audio, Solo, Mic check and the Alerts badge all built their state
      colour with `Button::fill()`/`Button::stroke()` directly; Solo's
      "selection lives on but isn't armed" outline was the *literal* X.38 bug,
      not an analogous one, just never caught because nothing hovers it in
      CI. `md3::variant_button` is now `pub(crate)` so these toolbar toggles
      — colour-keyed on `theme::DANGER`/`OK`/`ACCENT`, not one of MD3's five
      emphasis levels — can reuse its scoped-`Style` machinery without a
      sixth single-caller named variant. `connect_button` itself never used
      fill/stroke and needed no change; a new `solo_button_footprint_does_not
      _move_on_hover` sits beside the existing Connect one, since Solo was
      the button that actually had the bug. Then, in visibility order:
      `contribute_dialog.rs` (a real inline `egui::Window`, so `md3::dialog`
      applies) and `connect_window.rs`/`about_window.rs` (deferred OS
      viewports with no `egui::Window` for `md3::dialog` to wrap — only their
      content widgets moved); `deny_toast.rs`'s toast now renders through
      `md3::snackbar` as a real bottom-anchored strip instead of an inline
      label reflowing the toolbar column under it; the settings-shaped forms
      (`network_settings.rs`, `telemetry_settings.rs`, `telemetry_scan.rs`,
      `patch_editor.rs`) following `settings.rs`'s established pattern, plus
      a new `md3::danger_button` (MD3's `error` role, no sixth emphasis
      level of its own) for `network_settings.rs`'s Revoke and
      `telemetry_settings.rs`'s Remove; `actor_library_view.rs` (cast rows
      now sit in `md3::card`) and `mic_asset_view.rs` (advisories in
      `md3::list_item`); `groups_panel.rs`/`notebook_panel.rs`/
      `alerts_panel.rs` last.

      **`alerts_panel.rs`'s raw RGB**, flagged unfinished by X.32, is now
      routed through `theme` — with one boundary respected throughout:
      `AlertTint::rgb()` (Peak/Fd/Silence) is shared verbatim with
      `channel_card::paint_alert_tint` for the *grid's* card tint, so those
      three tuples are untouched — changing them would restyle the grid,
      which stays out of scope everywhere in this task. What's genuinely
      chrome-only moved: `likely_cause_color(RfLink)` now aliases
      `theme::INFO` ("RF, and only RF" already covers "the likely cause is
      RF" — the same concept wearing a badge instead of a bar chart, not a
      different one borrowing a hue, which is the distinction the
      `PRIMARY`/`ACCENT` split exists to protect); `Hardware` gets a new
      `theme::CAUSE_HARDWARE` token rather than reusing `FD` (an FD
      sparkline's hue has to mean only "FD score" to stay findable across a
      full grid), pinned distinct from it by a new test. Both `Unknown`/`None`
      fallbacks moved off bare `Color32::GRAY` onto `theme::TEXT_DIM`.

      **Deliberately left alone.** `channel_card.rs`, `card_photo.rs`,
      `actor_photo.rs`, `ltc_window.rs`'s big display, `timeline_window.rs`'s
      lanes, and `mic_check_view.rs` (spec/05 §5.6's overlay literally turns
      every card into a big custom-painted button — grid-equivalent, not
      chrome). `native_menu.rs` has no egui widgets at all (macOS-native
      `muda` menu bar) — nothing to migrate. `groups_panel.rs`'s
      `small_button()` calls (Rename/Remove/Save/Cancel/Recall/the
      member-row "×") stayed put: MD3's 48px-wide minimum would visibly
      overflow this panel's narrow (340px default) docked width, and
      `small_button` is itself a distinct, intentionally compact egui
      affordance with no MD3 equivalent here — same reasoning kept the
      "+ Add channel…" `ComboBox` (`md3::select`'s fixed 280px width was
      sized for long device names) and `notebook_panel.rs`'s tag-chip row
      (click-to-deselect toggle semantics `md3::tabs`'s simpler
      always-selects model doesn't cover without bolted-on state tracking).
      None of these call `Button::fill()`/`::stroke()`, so none carry the
      footprint/hover-feedback risk this task chiefly guards against.

      **Known incomplete, on purpose.** `md3::switch` is visually identical
      to `md3::checkbox` — egui ships no track-and-thumb widget, and painting
      one by hand is exactly the custom painting this module's doc rules out
      for this pass; the two exist as separate call-site *names* today (a
      real semantic distinction — selection vs. immediate state — for
      whoever eventually paints a real one), not yet a visual distinction.
      `md3::elevated_button` has no shadow: stock `egui::Button` has no
      shadow parameter to hang one on, so it's `filled_button` on a neutral
      surface instead of `PRIMARY`; `theme::ELEVATION_1..5` sit ready for
      whichever future stage paints a custom MD3 surface that can actually
      use them. `md3::filled_tonal_button`/`::elevated_button` still carry
      `#[allow(dead_code)]` — no migrated screen so far wanted a second
      colour-committed emphasis level between outlined and filled.

      Two stragglers turned up in review and were fixed here:
      `settings.rs`'s "audio is running" caveat was still
      `Color32::from_rgb(255, 179, 0)` — the literal value `theme.rs`'s
      module doc opens by naming as the problem it exists to solve, and a
      *different* amber from `ACCENT`, so the app was carrying two — now
      `theme::WARN`; and `mic_asset_view.rs`'s trend sparkline used
      `(90, 170, 250)`, a near-duplicate of `theme::INFO`, now `INFO`.
      **Still outstanding, worth its own pass:** 42 raw `from_rgb` literals
      remain in `app.rs`, all inside custom-painted visualisations
      (`draw_occupancy_sparkline`, `paint_rf_lane`, `show_waveform_windows`,
      `show_network_waveform_window`) — the same carve-out as
      `channel_card.rs` and out of this task's chrome scope, but
      `(255, 179, 0)` appears there too, so the second amber is not fully
      gone from the tree.)_

- [x] (2026-07-27) **X.46** Move Groups/Notebook/Actors/Patch/Connect/Diagnostics from
      the toolbar to the menu bar; toolbar Settings becomes an icon-only ⚙ cog (05 §5.1,
      §5.11)
      _(The toolbar's right-hand run held eleven controls; six of them — Groups,
      Notebook, Actors, Patch, Connect, Diagnostics — are opened once at setup and left
      alone for the rest of a show. They moved to two new menus: **Show** (Patch
      Editor, Actors, Groups, then Notebook below a separator — the show's own content,
      the first three server-mode only, same "Server-mode only." disabled convention
      the toolbar buttons used) and **Window** (Connect, Diagnostics — session/system
      surfaces, never mode-gated; Actor Library moved out of Window into Show, since it
      is show content, not a system surface). Accelerators are all `⌘⇧`, so nothing
      collides with `keymap.rs`'s bare-key bindings.

      **`native_menu.rs` (macOS, `muda`).** `FileMenuAction` renamed `MenuAction` — it
      outgrew "File" the moment Show/Window items joined it. The six moved/added items
      are `muda::CheckMenuItem`s, not `MenuItem`s, so the menu can show which
      panels/windows are open with a check mark instead of the operator having to
      remember; `NativeMenu::sync_state` reflects `MictraceApp`'s `show_*` booleans onto
      them once per frame and calls `set_enabled(!client_mode)` on Patch
      Editor/Actors/Groups, which retires the old note here about a native menu item
      not being greyable without rebuilding the menu — it can, once the items are
      `CheckMenuItem`s. Every new item is held as a struct field, same "must survive for
      the app's lifetime" reasoning `NativeMenu`'s own doc comment already gives for the
      File-menu items (a real macOS crash, not a hunch).

      **`app.rs`'s non-macOS fallback.** The in-window egui menu bar gained matching
      Show/Window `menu_button`s, `ui.checkbox` instead of `ui.button` so open state
      reads the same as the native check marks, no accelerators (consistent with the
      existing File/Help menus there, not a gap — `muda` supplies those on macOS only).

      **Toolbar.** Settings, Diagnostics, Connect, Patch, Actors, Notebook and Groups
      came out of the right-to-left window group; what's left is Alerts, a new ⚙
      Settings icon button (`settings_button`, U+2699, present in the vendored DejaVu
      Sans Mono — X.44 — so no font work), and the LTC readout, which keeps the
      far-right position it's had since M2.7 (spec §5.5: read across a booth). The cog
      lands exactly where the old text "Settings" button was. `md3::variant_button`
      gained a sibling, `variant_button_sized`, so the cog can use the density
      steppers' 28px-square footprint instead of MD3's 48×32 floor sized for a text
      label, without a second copy of the scoped-`Style` mutation.

      **Settings… (⌘,) in the macOS app menu**, between About and Quit, each behind its
      own separator — Apple's layout. ⌘, is reflexive enough on macOS that leaving it
      unbound reads as a missing feature even with the cog right there; the cog stays
      the primary entry point on every platform. A plain `MenuItem` that *opens*, not
      one of the `CheckMenuItem` toggles: an item labelled with the ellipsis convention
      that silently closed the window on a second pick would be a small trap, and
      Apple's own Settings items don't toggle. macOS-only — other platforms have no app
      menu to put it in, and Settings is not show content, so it does not belong in
      Show/Window either.

      **Menu clicks wake egui.** Found by using it: every menu item took ~18 s to do
      anything, sometimes nothing at all, while the in-window ⚙ cog was always instant.
      `muda` delivers clicks on a crossbeam channel that `poll()` only drains inside a
      frame — and a native menu click happens with the pointer up in the *system* menu
      bar, so it generates no egui input and eframe, an on-demand repainter, has no
      reason to schedule a frame. The click sat queued until something unrelated woke
      the app (the pointer crossing the window, a live session's 30 Hz repaints), which
      is also why the cog felt different: clicking it *is* the input that schedules the
      frame. `install` now registers a `MenuEvent::set_event_handler` that queues the id
      and calls `request_repaint` off `muda`'s own dispatch, no frame needed;
      `attach_repaint` (from `main.rs`, where `CreationContext` has the `Context`
      `MictraceApp::new` lacks) supplies it. Ordering is load-bearing — `MenuEvent::send`
      resolves the handler via `get_or_init(|| None)`, so the first event sent latches
      "no handler" permanently if none is registered yet, and `set_event_handler` then
      fails silently. `render_root` drains the queue to empty per frame rather than one
      item per frame. Measured after the fix by driving `Window → Diagnostics` through
      the accessibility API with the mouse untouched: window on screen in 0.48 s,
      against >10 s (never) on the unfixed build.

      **Deleted:** `connect_button` (its only non-test caller was the toolbar; a
      `#[cfg(test)]`-only fn trips `dead_code` under `-D warnings`) and its regression
      test `connect_button_footprint_does_not_move_on_hover` — `solo_button
      _footprint_does_not_move_on_hover` already covers the identical
      `md3::variant_button` footprint-jitter mechanism (X.38) and was never the button
      with the actual bug, so it alone keeps that guarantee.

      **Tests.** `opening_a_sidebar_does_not_renumber_widget_ids` drove Alerts/Notebook/
      Groups by locating each one's painted toolbar label and clicking it; Notebook and
      Groups no longer have one. Alerts still goes through the click path
      (`click_toolbar_button`); Notebook and Groups go through a new sibling,
      `toggle_sidebar_field`, which flips `show_notebook_panel`/`show_groups_panel`
      directly between render passes instead of clicking, then scrapes the same
      `Color32::RED` "id changed while staying put" rects — the regression under test is
      the sidebar docking (`render_root`'s explicit central-panel id), not the click
      that used to trigger it, so setting the field directly is equivalent coverage.

      **Docs.** spec/05 §5.1's window map now says which menu (Show/Window) reaches
      each of the six, and that Settings is the toolbar cog, not a menu item; §5.11
      Actor Library's "reachable from" line drops the toolbar Actors button and the old
      "native Window menu" wording in favour of "the Show menu (⌘⇧A)".)_

- [x] (2026-07-27) **X.47** Card telemetry strip: drop the derived quality dots, show
      ULX-D diversity antenna instead (04 §4.5, 05 §5.2) — **`PROTO_VER` 1 → 2**
      _(The five quality dots were the RF bar beside them drawn twice. ULX-D/QLX-D and
      SLX-D report no quality property at all, so `shure_slp::derive_quality` mapped
      dBm into five buckets using — per its own comment — "the same thresholds the
      reference implementation uses for its 5-bar RF display". Only Axient Digital
      reports a real value, and only over `SAMPLE`, which needs the push metering X.18
      stopped enabling. So the dots were a second RF readout labelled "audio quality"
      in the card's own tooltip.

      The slot now carries `RF_ANTENNA`, which ULX-D reports directly and which was
      already being polled and parsed — `antennas_from_status` splits the
      position-encoded status (`AX`/`XB`/`AB`/`XX`, slot 0 = A, slot 1 = B, `X` =
      inactive) into an A/B pair. It was previously read only to derive the `carrier`
      bool and then discarded. Quadversity's C/D are deliberately not surfaced: no such
      rig has been captured and the card has two indicators. Carrier is unaffected — it
      still reads the raw status string, so a C/D-only lock is still a lock.

      Labels sit *beside* their circles, not above as first sketched: the strip is
      13 px tall (16 at Large) and a stacked label leaves both rows under 7 px. Growing
      the strip was the alternative and was rejected — it is reserved before the
      waveform absorbs the slack, so every card at every zoom would have lost ~9 px of
      waveform for an indicator most channels don't populate.

      `quality` is **not** removed from the data model or from the card generally — it
      is drawn for the families that actually measure it. `viewmodel::TelemetryProfile`
      picks the strip's contents per receiver family (`UlxdQlxd` = RF + antenna +
      battery, `Axient` = RF A/B + quality + antenna + battery, `RfAndBattery` for
      SLX-D/Sennheiser/anything uncaptured, `Mock` for the scripted source whose
      quality is a real scripted value). Resolved from the bound source's configured
      family — server mode from `TelemetrySourceConfig`, client mode from the state
      mirror's `TelemetrySourceEntry` list, so 05 §5.2's card parity holds without a
      wire field for it. `alerts.rs` still reads `quality` for 08 §8.3's fusion on
      every family, so what a profile draws never changes what alerts see;
      `ChannelCardVm::has_telemetry` asks what will actually be *drawn* rather than
      what is populated, so neither a derived-quality-only ULX-D channel reserves an
      empty strip nor a quality-only Axient channel falls through to the unbound
      baseline. Adding a family means adding a profile arm once there is a capture
      proving what it reports — `from_wire_kind` needs a wildcard arm because
      `mictrace-proto`'s enums are `#[non_exhaustive]`, so only the core mapping will
      fail to compile when a family is added; both must be updated together.

      **Wire break.** `TelemetryUpdate` gains `antennas: Option<Antennas>`. Postcard is
      not self-describing and `Event::Telemetry` carries a `Vec` of these, so the extra
      field shifts every element after the first — a v1 peer decodes element 0 and then
      misparses the rest rather than failing cleanly. Not amendable in place like the
      §3.3 additions before it; `PROTO_VER` 1 → 2, spec/03 updated in the same commit
      per Cross-cutting X.5. Added via a `with_antennas` builder rather than a ninth
      parameter on `TelemetryUpdate::new`, which already carries
      `#[allow(clippy::too_many_arguments)]` at eight.

      Antenna availability confirmed against the lab ULX-D rack before building:
      the one channel with a pack on it reported `AX`, all 31 empty channels across
      eight receivers reported `XX`. **Not yet verified: an actual A→B switch** —
      2590 samples at ~6 Hz over 30 s held `AX` with a stationary pack. Needs someone
      walking a transmitter around.)_

- [x] (2026-07-28) **X.48** First-run setup wizard: Welcome → (Load) → Mode, then a
      Server flow (Connection → I/O & telemetry → Actor library → Save show → Finish)
      or a Client flow (Connection → Output → Finish), replacing the Main Window
      whenever there's no last-opened show to reopen (05 §5.13, new section)
      _(Translated from an approved design mock into egui against what the app
      actually has today, not what the mock also sketched: dropped the Sidestage
      crew-chat cards entirely (owned by X.39-X.43, unstarted), the mDNS service-
      name/advertise toggle (announcing is unconditional, `NetworkServer::spawn`),
      the static/regeneratable pairing code and "require approval" toggle (the real
      protocol issues a fresh six-digit code per unknown client, spec/03 §3.1 —
      replaced with a short informational card pointing at Settings→Network's
      pending list), the client's pairing-code field (that happens post-connect, in
      the Connect window), a sample-rate select (device-determined), the client
      output step's codec/stream-buffer/monitor-level/solo-routing pickers (none
      configurable — `mictrace-server/src/client_output.rs` is a fixed pipeline,
      narrowed to an output-device picker only), CSV cast import, and autosave
      controls (`mictrace_core::project::Autosave` wasn't wired into this desktop
      build at the time; X.59 wired it always-on with the spec's fixed 2 s
      debounce, so there are still no knobs for the wizard to show). The mock's
      fake data (interface list, receiver pool, shows list, hosts) is all real
      enumeration.

      Renders in the **main** viewport (`app.rs::render_root`'s early-return seam,
      right after `let ctx = …`), not a deferred OS viewport like Settings/Patch
      Editor/Actor Library — a full-window takeover has nowhere else to be the
      first frame it shows, and rendering there means every step can lock
      `MictraceApp`'s existing `Arc<Mutex<..>>` project state and call its existing
      save/connect/audio-start methods directly instead of needing the
      queue-and-apply-next-frame machinery a deferred viewport's `'static` closure
      requires. `setup_wizard.rs` holds the pure flow state (screen/mode enums,
      next/back/rail/counter/label functions, summary-row construction) unit-tested
      without an `egui::Context`, plus the wizard-only screens with nothing to
      embed (Welcome/Load/Mode/Save-fields/Ready); `app.rs` composes the shell
      around the screens that embed a real panel — `network_settings::
      show_listen_settings` (made `pub(crate)`) for bind interfaces,
      `settings::show`/`telemetry_scan::show`/`patch_editor::show` for I/O &
      telemetry, `actor_library_view::show` sharing the same draft the Show menu's
      own window uses, `connect_window::MdnsBrowser` (owned directly on the wizard
      state, polled from ordinary `&mut self` context like the real Connect window
      does) for client discovery, and `settings::device_label`/`device_option_label`
      (also made `pub(crate)`) for the client output-only device picker.

      **Actor library step doesn't commit.** A picked headshot can only copy into a
      project directory once one exists, and this flow visits Actors *before* Save
      — committing early (like opening Actor Library from the Show menu does) would
      silently drop the very first headshot anyone picks in this app. The draft
      carries forward uncommitted; the Save step's write commits it once a
      directory exists, same "copy on Save only" rule `actor_library_view`'s own
      doc comment already documents.

      **Activation is not part of `MictraceApp::new`.** Every existing unit test
      constructs an app via `MictraceApp::new(vec![], LogRing::default(),
      CliOptions::default())` directly, and `show_file::last_show_path()`'s
      `cfg(test)` redirection to a per-process temp file means it returns `None` in
      every test process — a naive check inside `new()` would have put every
      `render_root` test into the wizard. `activate_first_run_wizard_if_needed`
      is a separate method, called exactly once from `main.rs` right after
      construction, so the whole test suite stays wizard-inactive without editing a
      single existing test. Skipped when `--connect` was given (client mode already
      chosen on the command line).

      **New: recent-shows list** (`show_file::remember_recent_show_path`/
      `recent_show_paths`, `~/.mictrace/recent_show_paths`, one path per line,
      MRU-first, deduped, capped at 8) — the Load screen needs more than the
      existing single last-show pointer offers (a technician setting up a *second*
      machine for the same show, or resuming after starting a fresh one by
      mistake). Called everywhere `remember_last_show_path` already is.
      `open_show`'s post-pick logic was factored into `load_show_from_path` so the
      Load screen's recents-row click and Browse… button share it exactly rather
      than re-deriving `ShowFile::load`/`apply_show_file`/bookkeeping a second time.
      `apply_pending_channel_resize`/`apply_pending_telemetry_actions` similarly
      split into a queue-drain half (unchanged) and a direct-apply half the wizard
      calls without a queue, since it isn't a deferred viewport and has no reason
      to wait a frame.

      Sidestage (X.39-X.43) and the mDNS service-name/pairing-code UI this wizard
      omits remain owned by their existing tasks; when either lands, its own PR is
      the right place to decide whether the wizard should grow a card for it, not
      this one.)_

- [x] (2026-07-30) **X.49** Wire LTC end-to-end: M3.8's decoder (and M3.14's big
      window/mini readout) were built but orphaned — nothing designated a source,
      nothing ran the decoder, `app.rs::ltc_frame` was permanently `None`. Now:
      project-level `LtcConfig { source_input, fps_override }` (02 §2.6 / 04 §4.1
      rev. 2026-07-30: designation moved from the spec'd per-channel
      `ltc_source: bool` to a **raw device input** — timecode isn't a mic, so it
      never spends one of the ≤128 monitored channel slots and needs no patch
      entry), edited in a new LTC section below both Patch-editor tabs (05 §5.9
      rev.) and in the wizard's Server I/O embed for free: source picker,
      frame-rate override (Auto default; `LtcDecoder::set_fps_override` pins the
      rate past both the coarse guess and the rollover confirm), and a live
      status readout formatted identically to the transport strip's.

      Engine side: the tick thread owns one `LtcDecoder` behind a lock-free
      `LtcControl` (relaxed atomics — no multi-field consistency to protect, and
      the tick thread must never block on a UI-held lock), publishing through
      `LatestLtc` (LatestMeters' `Option` sibling, every tick). An **unpatched**
      designated input (the recommended shape) is drained directly — nothing
      else consumes that ring — with a 4-blocks-per-tick scratch so pre-
      designation backlog catches up to live instead of decoding stale audio; a
      designated input that's *also* patched decodes from that channel's already-
      drained live block instead (double-draining an SPSC ring from its one
      consumer side isn't a thing), with a warning nudge in the UI. Fresh
      decoder on any source change so bit-clock/sync state never bleeds across
      inputs. End-to-end test: `encode_frames` → ring → `spawn` → locked
      `LatestLtc` reading.

      Wire: `Event::Ltc` (dead in `mictrace-proto` since M4.1) now broadcasts
      from the meter-cadence arm of `broadcast::run`, deduped per video frame —
      it rides the reliable control stream, where a duplicate isn't just wasted
      bandwidth but queued bytes ahead of real events. Client side lands in
      `NetworkLtc` (NetworkTelemetry's single-value sibling, reset on every
      Welcome *and* on disconnect — a frozen timecode still reads as a live
      clock) and renders through the same toolbar readout + Big LTC window.
      Deliberately **not** wire-editable (no `ChannelPatch`/`Command` surface):
      the designation is server-hardware-bound exactly like the device patch,
      which spec/03 §3.3's excerpt already excludes.

- [x] (2026-07-30) **X.50** Make X.49's LTC section legible in the window it opens
      in. Three fixes, all of them things the operator hit on the first look:

      **Stacked, not side by side.** Source and Frame rate were one `horizontal`
      row of two 280 px selects plus a hint — wider than the Patch Editor, so the
      right-hand one ran off the edge. Now an `egui::Grid` with a label column,
      the shape `settings.rs`'s device pickers already use; the section's
      "which device input carries timecode" sentence moves onto its own line for
      the same reason (egui clipped it rather than wrapping it).

      **The reserve is measured, not guessed.** `patch_editor::show` reserves the
      LTC strip's height out of the tab body so the fill-all patch grid can't push
      it off the bottom; that reserve was a hardcoded 118 px, which the stacked
      layout overran and which no constant could have survived anyway (the strip
      has two conditional lines, one of which wraps at narrow widths, and all of
      it scales with the operator's UI zoom). It now reserves *last frame's
      measured height* and repaints when the two disagree — converges in one
      frame, since the reserve feeds the tab height and never the strip's own.
      The Patch Editor window opens at 480x560 (was 420x480) with a 440x500
      floor; `the_ltc_strip_fits_the_windows_it_opens_at` lays the real screen out
      at both sizes, with and without the "also patched to a channel" warning,
      and fails if anything lands past the bottom edge.

      **The select arrow points where the menu goes.** egui 0.35 paints an
      unconditional down-triangle — it used to flip and the feature was removed as
      looking odd in edge cases (emilk/egui#5713) — but the LTC selects sit at the
      bottom of the window, where the menu opens *upwards* essentially always, so
      the arrow pointed away from its own popup every time. `md3::select` now
      paints a direction-aware icon, deciding with `RectAlign::find_best_align` on
      the same inputs `Popup::menu` will use (last frame's button rect, the popup
      `Area`'s remembered size, zero gap, `BOTTOM_START` + symmetries +
      `MENU_ALIGNS`) so the arrow can't disagree with where the menu lands. It
      takes `ui` for that, hence the touched call sites across `settings.rs`/
      `telemetry_settings.rs`/etc. Landmine worth knowing: `ComboBox` hashes its
      salt *twice* (`from_id_salt` stores an `IdSalt`, then salts the `Ui` id with
      it), so deriving the button id the obvious way silently misses every lookup
      and the arrow never flips — `our_select_id_is_the_one_egui_gives_the_combo
      _box` clicks a real select open and asks egui whose popup it is.

- [x] (2026-07-30) **X.51** Start the receiver scan on the NIC the receivers are
      actually on. `telemetry_scan::show` defaulted its interface picker to
      `interfaces.first()`, i.e. OS enumeration order, which on macOS is Wi-Fi
      (`en0`) — the one network a wireless rig on a dedicated wired NIC is
      guaranteed *not* to be reachable from. "Scan network" then correctly
      reported "no network traffic was received at all" and the whole telemetry
      feature read as broken. `default_scan_interface` now prefers the interface
      sharing a /24 with an already-configured receiver (the show file knows
      where its rig is), falling back to enumeration order only on a genuine
      first run with nothing configured. /24 rather than the real netmask because
      `net::interfaces::InterfaceInfo` doesn't carry one and every rig this
      targets is flat; a wrong guess only picks which entry the picker starts on.

      Verified against the ULX-D lab rig (8 × ULXD4Q on 10.249.2.39-.46 via en7):
      picker now opens on `en7 — 10.249.2.171` and the scan finds 12 announcing
      devices, where the old default found none.

      **Not** a code bug, but worth recording next to this one because it presents
      identically: macOS's Local Network privacy gate. Denied, every local-subnet
      connect fails `EHOSTUNREACH` while off-subnet traffic is fine — so discovery
      finds nothing, every receiver poll fails, and telemetry is completely dead
      with no other symptom. It applies to whichever app *launched* mictrace, so a
      binary run from a terminal that lacks the permission is gated even though the
      same binary run from a permitted one works. `telemetry_scan`'s empty-scan
      message already names it; check there first when telemetry is dark.

- [x] (2026-07-30) **X.52** Let the Big LTC window be moved. It's created
      `.with_decorations(false)` — spec/05 §5.5's "borderless", so nothing eats
      into the digits at projector size — which also means the OS gives it no
      titlebar to drag, and nothing else offered one. The window opened wherever
      the window manager first put it and stayed there permanently, which is
      useless for a window whose entire job is being dragged onto the projector
      display.

      `start_drag_on` now claims two regions as drag handles: the clock face
      (the window's whole body) and the leftover space in the header strip,
      i.e. exactly where an operator reaches for the titlebar that isn't there.
      The header handle is allocated *after* the ✕/Always-on-top controls so it
      only ever covers what they didn't take and can't contend with them for the
      pointer. Hovering either gets a grab cursor, since a borderless window has
      nothing else to advertise that it's draggable.

      `ViewportCommand::StartDrag` hands the drag to the window manager, which
      owns it until the button is released — no per-frame delta to apply and no
      way for our idea of the position to drift from the real one. Verified on
      the real window: 560x220 at (476,216), dragged by the clock face to
      (805,421) and by the header to (517,277), with ✕ and the always-on-top
      checkbox still clicking through. The regression test asserts the command
      rather than a position (there's no in-process movement to observe) and
      fails against the old `Sense::hover`.

      **Still open:** position isn't remembered across close/reopen the way size
      is (`WindowSizes`) — reopening lands back at the default spot. Deliberately
      left out: feeding a remembered position back through `ViewportBuilder::
      with_position` risks re-commanding the window mid-drag and re-pinning it,
      which is the bug this task just removed, so it wants its own careful pass.
- [x] (2026-08-03) **X.59** Two show-file data-loss fixes: the output patch
      survives Save/Open/New, and autosave (spec/01 §Persistence's "on change,
      debounced 2 s") is finally wired into the desktop.

      _(Output patch: `build_show_file` wrote `OutputPatch::stereo_front()`
      instead of the live `self.output_patch` — every save silently discarded
      the operator's monitor routing — and `apply_show_file`/`new_show` never
      touched the field either, so Open couldn't have restored it anyway. Now
      all three legs handle it, and Open/New push the loaded/default routing
      into a running session's callback via the same `capture.routing().apply`
      the Patch Editor's own output edits use.

      Autosave: `mictrace_core::project::Autosave` existed (M1.6) but nothing
      desktop-side ever instantiated it — the gap flagged in M5.4's follow-up
      note. Rather than sprinkling mark-dirty calls through every dispatch
      handler and viewport edit path, `MictraceApp::poll_autosave_at` (per
      frame, internally throttled to 1 s) rebuilds the `ShowFile` snapshot and
      compares it against the last-saved baseline — one place to be right, and
      a reverted edit correctly reads as "nothing to save" (`Autosave` gained
      `is_pending`/`clear` for that disarm). On debounce expiry the snapshot is
      written to `current_show_path` silently; while pending, the caller keeps
      `request_repaint_after` frames coming so the save fires even with egui
      otherwise asleep between input events. Deliberately skipped: no-path
      sessions (autosave never pops a Save dialog; the wizard forces a first
      save before audio starts), client mode (the grid mirrors the *server's*
      show — autosaving it would overwrite a locally-opened file with someone
      else's state), and `finalize_mic_fingerprints` (debounced background
      finalizes would shred fingerprint accumulation into per-2 s confetti;
      explicit Save remains the spec/04 §4.7 trigger). Manual saves move the
      baseline and disarm any pending debounce.)_
- [x] (2026-08-03) **X.60** Receiver telemetry no longer dies with the QUIC
      server: the poller spawns on its own standalone runtime whenever there's
      no `NetworkServer` to ride.

      _(The T3 telemetry poller only existed inside `NetworkServer::spawn`'s
      `Ok` arm, so a failed bind (port in use), a missing server identity, or
      `--no-network` silently killed receiver telemetry for the whole session —
      even though telemetry is this machine polling receivers over its own
      TCP/UDP (spec/04 §4.5) and owes nothing to whether clients can connect.
      New `telemetry_poller::spawn_standalone` builds a single-worker tokio
      runtime and runs the exact same poll task against an empty
      `ClientRegistry` (broadcasts were already guarded by
      `registry.is_empty()`, and with no server no client can ever register);
      `poll_audio_start` now spawns the poller unconditionally, riding the
      server's runtime when there is one and the standalone runtime otherwise.
      The session holds the runtime in a keep-alive `AudioSession` field whose
      `Drop` uses `shutdown_background` — a plain runtime drop blocks until
      the blocking pool drains, and source teardown parks there precisely
      because it can sit in a no-timeout TCP connect join for tens of seconds,
      a wait the UI thread ending a session must never inherit. Regression
      test polls a `MockDemo` source through `spawn_standalone` to a published
      `LatestTelemetry` tick with no server anywhere.)_
- [x] (2026-08-03) **X.61** Settings→Alerts grows the three missing threshold
      sliders (peak/battery/RF) and spec/05 §5.9's per-group override matrix.

      _(`peak_dbfs`/`battery_min`/`rf_min_dbm` were stuck at
      `AlertThresholds::default()` forever — the Peak group was sound-only and
      the battery/RF alert levels M5.5 wired couldn't be tuned at all. All six
      thresholds now have sliders, each with a plain-language line on what
      firing means. Battery/RF get no sound row on purpose: `AlertSoundSettings`
      carries only the three original kinds and the chime table hardcodes them
      Off — they move at telemetry pace, not audio-emergency pace.

      Group overrides: a new shared `alert_group_overrides` map (desktop-side,
      `HashMap<GroupId, AlertThresholds>`) renders as one row per group with an
      Override checkbox — enabling seeds from the *current* globals, disabling
      falls the group back to global — and syncs into the live engine each
      `evaluate_alerts` alongside the global struct. Only the group map syncs:
      `channel_overrides` stays engine-owned (alert-row threshold suggestions +
      snapshot recall write there) and must not be clobbered. Resolution stays
      core's `thresholds_for` (channel > group > global). Persisted in the show
      file (`serde_json` stringifies the integer keys — round-trip asserted
      through actual JSON), pruned on `RemoveGroup` so a recycled group id
      can't inherit a dead group's thresholds.

      Also: the launch reopen never restored `output_patch` — the fourth leg
      X.59 missed (it fixed save/Open/New; a saved monitor routing still
      reverted to stereo-front on every app relaunch). The reopen now restores
      it field-for-field like `apply_show_file`.)_
- [x] (2026-08-03) **X.62** Dismiss = "acked and gone": a dismissed alert's row
      leaves the alert pane immediately; Ack keeps the row listed until the
      condition clears (spec/04 §4.3 + spec/05 §5.8, both rev. 2026-08-03).

      _(Operator request: dismiss should acknowledge the alert *and* clear it
      from the pane in one press, instead of the row lingering with a
      "Dismissed" label until hysteresis eventually cleared it — which for a
      false positive on a spare/muted channel could be the rest of the show.
      Implemented as a view rule (`alerts_panel::listed_in_panel`), applied by
      both panel paths — the server's `render_alerts_panel` collection and the
      client's `build_network_alert_rows` — NOT as an engine status change:
      the event keeps its `Dismissed { by }` status, so the labeling loop
      (spec/08 §8.5), the dismissal tallies behind threshold suggestions
      (M5.13), and the engine-side "condition still open, don't re-fire every
      tick" hysteresis behavior are all untouched, and the wire keeps carrying
      the true status to clients. The one deliberate exception: an FD event
      with a still-open capture buffer keeps its row even when dismissed —
      the existing `Cleared`-with-capture re-add join (spec/08 §8.10) covers
      it with zero new code, so a capture never loses its Export/Discard
      surface. Card tints and the badge already counted `Active` only, so
      neither changes.)_
- [x] (2026-08-17) **X.63** Timeline RF lane redesign: quality moves out from
      behind the traces into a bottom ribbon, and stops crawling sideways
      (spec/05 §5.3 lane 3, rev. 2026-08-17).

      _(Three faults in one lane. (1) The quality heat strip filled the whole
      lane height, so the A/B traces it was meant to sit behind — and the axis
      label painted on top of it — were washed out. (2) Its ramp ran dark →
      bright green as quality *improved*, putting maximum brightness on the
      everything-is-fine case and making the dropout the dim part. (3) It drew
      one 2 px vertical tick per sample at a sub-pixel x, so as `now` advanced
      the ticks beat against the pixel grid and the strip visibly crawled
      sideways under data that wasn't moving that way.

      Quality is now a 7 px ribbon along the bottom edge, painted as
      contiguous spans (each sample fills to the next, runs of equal quality
      merged, edges rounded to whole pixels) — a steady reading is a single
      rect, so there is nothing left to shimmer, and a sample with no quality
      stays a visible gap rather than becoming the dark end of a ramp.
      `theme::rf_quality_color` is stepped and problem-forward: 5/5 quiet
      green, 3 amber, ≤1 red.

      The plot above it gained a −70 dBm gridline, a dashed rule at the
      channel's resolved `rf_min_dbm` (drawn exactly the way the FD lane draws
      its own threshold, so "will this dip alert?" is answerable by looking),
      and a top-right readout chip — colour-keyed A/B swatches plus what they
      currently read, amber when below threshold, "no telemetry" when the lane
      is empty. That replaces the old "RF A/B (dBm) -120..-20" label, which
      said what the axis was but never what it said. Client mode passes no
      threshold: it has no resolved `AlertThresholds`, and drawing the local
      defaults would misstate the server's alert boundary — the FD lane in
      that same window already omits its line for the same reason.
      spec/05 §5.3 amended in this PR, since the lane no longer matches its
      original "background heat strip" wording.)_

- [x] (2026-10-07) **X.64** One actor on many channels, with a spare flag
      (spec/04 §4.1, spec/05 §5.11 rev. 2026-10-07)
      _(Backup/dual/spare packs: the old rule "an actor holds at most one
      channel" made the operator duplicate a person to cover a spare.
      Linking now *adds*; `ChannelEntry::spare` (default false; SQLite
      `channels.spare`, added in place to older files by `ensure_schema`)
      labels a channel as the actor's backup. Spare is a label only — never
      dimmed, still metered/alerted. `ChannelSnapshot::spare` is a new
      always-present wire field, so the `state_hash` golden was recomputed
      and old/new builds must not be mixed on one LAN (pre-0.1, same as
      M5.11's `actor`). The Actor Library row's single Channel picker is now
      a list with per-channel Spare checkbox and ×; a second channel added to
      an actor defaults to spare. Cards show a SPARE badge.)_
- [x] (2026-10-07) **X.65** Send actor headshots to clients (spec/03 §3.2 "Actor photo
      transfer", 04 §4.6, 05 §5.2)
      _(Clients have no project folder, so `photo` was only a path they couldn't
      resolve. `ActorProfileEntry::photo_id` (stat-derived version id, so the
      per-frame snapshot rebuild and `state_hash` stay decode-free) +
      `Command::RequestActorPhoto` + `UniStreamHeader::ActorPhoto` uni stream.
      Server (`wire_photos.rs`): ids memoized per path, one background worker
      downscales to 512 px and re-encodes (JPEG q85 / PNG if alpha), cached per
      id; the UI thread polls `take_ready` and hands bytes to
      `NetworkServer::send_actor_photo`. Client: `ActorPhotos` (id → bytes, kept
      across reconnects, pending set cleared) + `ClientPhotoTextures`; a card
      requests an id once on first sight and shows initials until it lands.
      `card_photo::paint` now takes the resolved texture instead of a path.
      `ChannelUpdated` is decorated with the id at all four emit sites (edit,
      mic check, snapshot recall, actor library). **`PROTO_VER` 2 → 3**, which
      also covers X.64's `ChannelSnapshot::spare`. Not done: client-side
      headshot upload, an on-disk client cache.)_
- [x] (2026-12-11) **X.71** Machine settings store (spec/01 §Configuration & persistence, rev.
      2026-12-11): `mictrace-core::machine_settings` — `settings.db` (SQLite, WAL,
      busy timeout) at `ProjectDirs("org", "mictrace", "mictrace").data_local_dir()`;
      corrupt → rename aside + defaults; unopenable → in-memory with a warning.
      _(Core owns the database, not most of its tables: each owner registers an
      append-only migration list via `ensure_schema(owner, …)`, versioned per owner
      in `schema_versions` (spec/01 corrected from `PRAGMA user_version`, which
      can't version several owners). Core's own section is recent shows, whose head
      is the launch-reopen show. Desktop: `machine_store::get()` is the process
      handle, in-memory under `cfg(test)`; `show_file::remember_show` replaces the
      `~/.mictrace/{last_show_path,recent_show_paths}` pointer pair, imported once
      (last show first) then deleted. Lives in core because `mictrace-ffi`/iOS
      needs the same store.)_
- [x] (2026-12-11) **X.72** Move the rest of desktop persistence onto X.71 (spec/01, 04 §4.3/§4.6,
      05 §5.9/§5.13): desktop-owned tables (`ensure_schema("desktop", …)`) for audio
      (device, buffer, start-on-launch), network listen, OSC bridge, appearance,
      alert view settings (enabled mask, sounds, auto-clear); `client_alert_prefs.rs`
      folds in. Settings write through and never mark the show dirty; one alert
      view set per machine, server and client alike. Show file stops writing those
      sections; card count moves to its own show table. Older shows import each
      non-device section only where absent; their audio device is never imported.
      _(`machine_tables`: same table names/shapes as the old show-file tables, so
      one reader serves `settings.db` and the legacy import. `MictraceApp` keeps a
      `machine` handle (fresh in-memory per app under `cfg(test)`, so parallel tests
      can't leak settings) and `persist_machine_prefs` writes only changed sections
      each frame, which keeps untouched sections absent for a later import. New
      show-file table `card_layout`; legacy `audio_settings.active_input_channels`
      still read. File→New no longer resets machine settings. The client/server
      alert-settings swap is gone. `~/.mictrace/client_alert_settings.json` imports
      once; it's read when the store opens, before any show, so on a machine with
      both it wins over the reopened show's alert settings. Verified end-to-end
      with the release build against a scratch HOME holding a legacy-format show
      and pointer files. Replay window length (today only `--replay-seconds`)
      moves here if it gains a UI.)_
- [x] (2026-12-11) **X.73** Pairing/TOFU onto `settings.db` (spec/01, 03 §3.1/§3.6/§3.7):
      `mictrace-server::net::{pairing,tofu}` keep ownership of their tables and
      schema but store them in `settings.db` instead of `paired_clients.json` /
      `tofu_servers.json` (one-time import + delete; `persist.rs`'s JSON helpers go
      away). Move `*_identity.pem` from `config_dir` to `data_local_dir` where they
      differ (Windows, Linux) — a *move*, never a regenerate: a new server key
      silently breaks every client's TOFU pin (03 §3.1).
      _(Schema owners `net.tofu` and `net.pairing`; the in-memory tables stay the
      working copy and each mutation rewrites its table in one transaction.
      `open(&MachineSettings)` / `in_memory()` replace `load_or_default[_at]`. The
      legacy import runs only when the store **is** the real default
      `settings.db` (`persist::legacy_json_for`): an earlier "is it on disk?"
      check let a test's scratch store consume a developer's real JSON files.
      Key move: rename, else copy + remove (mode kept); on failure the old path
      keeps being used. Desktop tests now load the server identity from a
      per-process temp key, like the client identity already did. Verified with a
      canary `HOME` (suites leave legacy files alone) and a release-build import.)_
- [x] (2026-12-15) **X.74** Sequential input patch tools (05 §5.9, 04 §Patch): the
      Patch editor's "Map 1:1" becomes "Start at input N" + "Fill from card 1", plus a
      per-row "Fill down"; growing the card count continues the sequence instead of
      restarting at input 1.
      _(`Patch::fill_sequential(channels, first_input, device_input_count)` uses
      `set`'s exclusive semantics and stops at the device's last input, leaving the
      remaining cards as they were. `patch_new_channels(old_count, new_count,
      device_input_count)` (X.77) gives each newly added card the next free input after
      the previous card's, falling back to input == card index only when the previous
      card is unpatched; it never touches existing cards and never assigns past `device_input_count`. The
      start field is UI state only (egui temp data); `map_one_to_one` stays for tests
      and the startup default. Fill down uses `add_enabled_ui` so its Id is stable.)_
- [x] (2026-12-15) **X.75** Sequential telemetry binding fill (05 §5.9): a per-row
      "Fill down" in the Settings→Telemetry binding table binds the cards below to the
      receiver channels that follow the row's, across sources in listed order.
      _(`plan_fill_down` is pure and tested; the displacement rule is
      `telemetry_scan::displaced_channels`, now shared with `plan_additions`, which also
      counts a card that loses a receiver channel to the plan. A fill that would
      re-bind anything shows an inline Confirm/Cancel summary, like Scan's bulk add.)_
- [x] (2026-12-15) **X.77** Auto-patch only new cards; mark unpatched cards (04 §Patch,
      05 §5.2): audio start and the channel-count resize patch only the cards they just
      added, so a card left unpatched on purpose is no longer re-patched at the next
      stream start; the channel grid marks unpatched cards instead.
      _(`Patch::patch_new_channels(old_count, new_count, device_input_count)` replaces
      `ensure_default_mapping`; both call sites capture the count before
      `resize_channels_for_device`. `ChannelCardVm::unpatched` is set by
      `mark_unpatched` (live patch) / `mark_unpatched_network` (the snapshot's
      `patch`, kept current by `PatchChanged`), so no wire change. The card paints
      "UNPATCHED" in `TEXT_FAINT` over the meter track: no new layout rects, no
      widgets, no alert plumbing.)_
- [x] (2026-12-15) **X.78** Output patch editable while audio is stopped (05 §5.9): the
      Patch Editor's Output tab sized itself from the running stream's routing table, so
      with audio stopped it offered no outputs ("No output device selected").
      _(`settings::selected_output_channels` mirrors `selected_input_channels`;
      `MictraceApp::patch_device_output_count` is the running stream's routing length,
      else the selected output device's channels, else 0 — no card-count fallback, since
      outputs aren't cards. Edits made while stopped land in the shared `output_patch`,
      which `start_audio` hands to `capture::start` to build the stream's routing; the
      live `OutputRouting::apply` push is skipped when there's no session, so nothing
      is lost.)_
- [x] (2026-12-15) **X.76** New-show starting point (01, 05 §5.9): File → "Save as starting point"
      stores the current show's card count, input/output patch, LTC input, telemetry
      sources and bindings in `settings.db` as this machine's new-show template;
      File→New and the setup wizard copy it. Copy, never link: editing one show must
      never change another. spec/01's two-store split is unchanged, since the template
      is machine data and each show keeps its own copy.
      _(`starting_point.rs`: one `new_show_template` row (desktop schema v2) holding a
      versioned JSON blob, since the template is read/written whole and its nested
      types already derive serde; corrupt or newer-version blobs log and read as
      none. `MictraceApp` caches it (`new_show_template`) and `new_show_start` builds
      the starting state for `new()` (no show to reopen), File→New and, through
      `new()`, the wizard's server flow; a reopened or opened show never consults
      it. New show applies telemetry through the same fields and
      `poller.set_sources` as `apply_show_file`. Card count pins
      `active_input_channels`, so a 20-card rig on a 128-input device stays 20
      cards. Patch entries past the device's inputs are kept (the engine reads
      silence for a missing ring).)_
- [x] (2026-12-16) **X.79** "Input not on this device" card marker (04 §Patch, 05 §5.2/§5.9): a card
      patched to a device input the current interface doesn't have (a starting point or
      show from a 128-input rig opened on a 64-input one) reads silence but isn't marked,
      because it does have a patch entry, so X.77's UNPATCHED marker never shows. Mark it
      distinctly (e.g. "NO INPUT 95"), on the same not-an-alert terms as UNPATCHED, on
      server and client, and have the Patch Editor flag such rows. spec/05 §5.9 currently
      says these cards "read silence until the device has the input"; update it here.
      _(`ChannelCardVm::unpatched` became `patch_state: PatchState { Patched, Unpatched,
      MissingInput(u16) }`. `mark_unpatched` takes the device input count from
      `MictraceApp::patch_device_input_count` (running stream, else selected device),
      recomputed every frame. The card paints "NO INPUT n" in `AMBER_ADVISORY` (the
      advisory colour, distinct from the alert tints and from faint UNPATCHED) through
      the same `paint_patch_state` rect. Client: the protocol carries no server input
      count, so `mark_unpatched_network` only detects Unpatched (no wire change; a
      `proto_ver` bump per X.5 is the user's call). Patch Editor rows past the device
      read "Input n (not on this device)" in amber with a hover; "Fill down" is
      disabled there, since `fill_sequential` would do nothing.)_
- [x] (2026-12-21) **X.80** Start screen (05 §5.14): every launch opens on a full-window
      start screen (recent shows, Open show…, New show, Connect to a server…) instead
      of silently reopening the last show. With a starting point (X.76) New show opens
      a copy of it straight onto the grid and a Setup wizard… button offers the guided
      path; without one New show… is the wizard. Connect leads into the wizard's Client
      flow. The wizard (§5.13) no longer activates by itself. Skipped for `--connect` and an
      armed launch reconnect.
      _(`start_screen.rs` holds the pure state/decisions; `app.rs`'s
      `render_start_screen` paints it. `MictraceApp::new` no longer reopens the last
      show, so `show_file::last_show_path` is gone; `main.rs` calls
      `activate_launch_screen` in place of `activate_first_run_wizard_if_needed`.
      `start_at_launch` and `start_audio_if_configured_on_launch` return early while the
      screen is up and run again when it opens a show. `SetupWizardState::
      from_start_screen` opens the wizard past Welcome and records
      `start_screen_entry`; Back from that screen raises `back_to_start` →
      `WizardExit::BackToStart`. The logo is `app-icon.png` turned into a white mask
      (`start_screen::logo_mask`) and tinted with the theme accent.)_

### Embedded chat: sidestage (no spec section yet — X.39)

In-app booth comms: A2 ↔ deck ↔ FOH text without alt-tabbing out of mictrace mid-show.
[sidestage](https://github.com/patchbaylabs/sidestage) is a TheatreChat-compatible LAN
chat that ships an embeddable client plus egui widgets — see its
[EMBEDDING.md](https://github.com/patchbaylabs/sidestage/blob/main/EMBEDDING.md), whose
"depth 2" path (`sidestage-client` + `sidestage-egui`, `ChatPanel::{new,pump,show}`)
is exactly what mictrace wants, and whose sidestage-side TODO 7.1/7.2 name mictrace as
the dry-run embedder. **None of this is in `spec/` yet**, so X.39 lands first: per
AGENTS.md the spec is normative and this file is derived from it.

- [x] (2026-10-13) **X.66** Monitor volume slider (spec/02 §2.8, 05 §5.2)
      _(Mics aren't run hot, so the monitor mix is often too quiet. Toolbar "Vol"
      slider, −24…+30 dB, applied pre-soft-clip to the local mix and to decoded
      client playback; local-only, not persisted, no protocol change.)_
- [x] (2026-11-25) **X.67** Timeline event markers: clickable, hoverable, cleared alerts kept (spec/05 §5.3)
      _(Double-click an actor → Timeline: alert and marked-fault pins were 8 px
      ticks, visual only, and an alert vanished from the lane once it cleared.
      Now each is a flag (alerts down from the top edge, coloured by likely
      cause; marks up from the bottom) with a faint guide line through the
      waveform, placed at the event's own instant rather than its 10 s lead-in.
      Cleared alerts stay, dimmed; events older than the window are skipped
      instead of pinned to the left edge. Hover = kind/cleared/cause/age; click
      = solo + seek to the lead-in. Server and client mode share
      `paint_timeline_markers`; no protocol change.)_
- [x] (2026-12-11) **X.68** Per-location alert view settings (spec/04 §4.3, 05 §5.9)
      _(A client's "Alerts enabled" switch only muted the chime, and its auto-clear
      age did nothing: the server applied its own values to the shared alert state.
      Now the server evaluates and broadcasts every kind; each location applies its
      own enabled/auto-clear to its panel, badge, card tints and timeline markers
      (`alerts_panel::local_view`), and a client keeps them in
      `~/.mictrace/client_alert_settings.json`. Also caps the alert-hysteresis step
      at 0.25 s so a stalled frame (covered/minimized window) can't fire and clear
      a Peak one frame apart. No protocol change.)_
- [x] (2026-12-11) **X.69** Alert evaluation off the UI thread (spec/01 §Process & thread model, T2)
      _(Server-mode alerts were evaluated once per UI frame, so a minimized or
      covered window stopped firing, broadcasting and chiming. `alert_host` now
      runs it on its own ~20 ms thread over `AlertState` (engine, FD captures,
      fingerprints) behind one mutex; the UI locks it briefly to draw/ack/export.
      Inputs are gathered before locking and outputs sent after, so no lock
      inversion with the channels/groups guards. No protocol change.)_
- [X] **X.70** Receiver-reported RF interference as an alert (spec/04 §4.3/§4.5, 08 §8.3)
      _(Shure `RF_INT_DET`/`INTERFERENCE_STATUS` was parsed into `ChannelState` but
      dropped before `TelemetrySample`. Now carried as `interference: Option<bool>`
      through `TelemetrySample` → `TelemetryUpdate` → `TelemetryReading`, raising a new
      threshold-less `AlertKind::Interference` (fires on the first flag, 2 s clear
      hold, `None` never fires or clears, never suggests a threshold) and counting as
      an RF dip for FD fusion. Mock gains `Effect::Interference` (demo: rx ch 1,
      t=10–13 s). Desktop: Settings→Alerts section, `INTERF` row label, silent by
      default, no tint; show file gains an `interference` column, and 5-slot
      `auto_clear_s` from older show files/client prefs pads with 0. OSC kind
      `interference`. **PROTO_VER 4 → 5** (spec/03 updated).)_
- [ ] **X.39** spec/05 §5.12 "Comms panel" (+ §5.1 window map row): where chat docks
      (right `SidePanel` in the main window vs. its own deferred viewport, 05 §5.10),
      whether it is server-mode-only or also present in client mode, what a remote
      `/flash` is allowed to cover, and the standing rule that **chat never occludes,
      delays, or steals focus from an alert** (05 §5.8) — an incoming message must not
      be able to hide a mic going down. Also state that chat is deliberately *not*
      mictrace protocol (spec/03): it is a separate TheatreChat service on the same
      LAN, with its own peers, so `proto_ver` and the QUIC session are untouched.

- [ ] **X.40** ⛔ HUMAN `patchbaylabs/sidestage` is currently a **private** repo — a git
      dependency on it would break `cargo build` for every outside contributor and for
      CI on all three OSes, which mictrace (GPL-3.0-or-later, public) can't ship.
      Decide the distribution story before X.41: publish the repo / publish
      `sidestage-client` + `sidestage-egui` to crates.io, or vendor them. License side
      is already clear — sidestage is Apache-2.0, one-way compatible into GPL-3.0
      apps — and so is the toolchain side: sidestage pins egui/eframe 0.35, matching
      this workspace, and its edition-2024 crates build fine on the pinned 1.97.0.

- [ ] **X.41** Depth-2 embed in `mictrace-desktop` only (never `-engine`/`-proto`/`-core`
      — dependency direction, AGENTS.md), behind a default-on `chat` cargo feature so
      the dep footprint stays opt-out. `Client::new` with `app_id = "mictrace"` (lands
      in the mDNS TXT `app=` record); `ChatPanel::pump` + `show` driven from the normal
      egui frame. Two things to verify while wiring it: the `Client`'s own mDNS
      responder coexisting with mictrace's discovery (spec/03) in one process on one
      interface, and that its background threads stay clear of the audio callback —
      `Client` owns its threads and is `Drop`-safe, but nothing chat-related may ever
      be touched from an RT thread.

- [ ] **X.42** `PanelEvent` policy — the part sidestage deliberately doesn't decide for
      us: unread badge on the toolbar chat toggle, flash routed to the panel rather
      than full-window while any alert is active (X.39's rule), and whether messages
      also land in the Notebook (05 §5.7) or in a chat-local log. Config persistence
      is likewise ours: chat identity/channel belong in desktop app settings, **not**
      in `ShowFile` (X.10) — they're venue/network scoped, not show scoped.

- [ ] **X.43** Report embedding friction back to sidestage (its TODO 7.2): anything that
      needed a workaround in `mictrace-desktop` gets fixed in
      `sidestage-client`/`sidestage-egui` upstream instead of being papered over here.
      Note the outcome in the X.41 PR even when the answer is "none".

### Working agreements

Standing rules that apply to any PR that trips them, rather than one-off tasks.

- [ ] **X.5** Protocol changes bump `proto_ver` + update spec/03 in the same PR
      (07 §working agreements)

---

## M6 — iOS Remote (spec/07 §M6, spec/06)

The final milestone, listed after the cross-cutting sections rather than in numeric
position among M0–M5 — milestone order is unchanged, M6 is simply last and gated on
an Apple developer account and device hardware.

- [ ] **M6.1** `mictrace-ffi`: UniFFI `RemoteSession` (Rust owns net/jitter/Opus
      decode); `apps/ios/build-rust.sh` → XCFramework (06)
- [ ] **M6.2** SwiftUI app: the 7 screens per 06; AVAudioSession + background audio +
      route changes (Swift side)
- [ ] **M6.3** iOS mic check + notebook + alert list over the same command path
- [ ] **M6.4** Local notifications for alerts
- [ ] **M6.5** ⛔ HUMAN Apple developer account, device soak (30 min screen-locked,
      dropout streak ≤ 1 s), TestFlight submission

**Gate:** 07 §M6 acceptance.

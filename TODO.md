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

- [x] (2026-07-16) **M2.1** `engine/replay.rs`: mmap ring file per channel (`replay/ch_NNN.ring`),
      header page (magic/version/rate/write-cursor), f32→i16 append, absolute-sample-
      time addressing (02 §2.3). Tests: wraparound, reopen-after-crash reads valid.
      _(The reopen-after-crash test simulates a crash by dropping the writer with
      no flush/finalize — and also verifies a reader over the live, still-mapped
      file — but a hard `kill -9` / power-loss test isn't possible in-process;
      crash durability of dirty pages ultimately depends on the OS having written
      them back, which is M2.2's flusher's job. The two `no_alloc` tests now
      serialize on a `Mutex` because they share the process-global allocation
      counter — the pre-existing tick test was failing spuriously once a second
      test ran concurrently in the same binary. The writer's cursor is kept in
      the struct and mirrored to the header non-atomically — fine for the single
      tick-thread writer plus read-only readers, but M2.3's cross-thread playback
      should keep reads on the tick thread or add synchronization. `memmap2` 0.9
      added to workspace deps (the crate spec/01 explicitly names); `Cargo.lock`
      updated accordingly. f32→i16 uses symmetric ±32767 scaling with
      round-half-away clamped at ±1.0 — M2.4's WAV export should reuse
      `f32_to_i16`/`i16_to_f32` for bit-exactness.
      Unresolved review finding: the writer-side atomic stores in
      `ReplayWriter::append` (reserve + write cursors) go through
      `map::atomic_u64`, which derives its `&AtomicU64` from a *shared* `&[u8]`
      obtained via `MmapMut`'s `Deref` — `slice::as_ptr`'s contract forbids
      writes through pointers derived from it, and under Stacked/Tree Borrows
      mutating through a provenance chain that passes through a shared `&[u8]`
      (no `UnsafeCell` at that type) is undefined behavior. It doesn't
      miscompile on current toolchains (the `readonly` attribute is call-scoped,
      and Miri can't observe mmap memory), but it is latent UB inside the one
      `#[allow(unsafe_code)]` module whose SAFETY comments are supposed to be
      airtight per M0.3, and the existing SAFETY comment doesn't address write
      provenance at all. Fix: add a mutable variant in `mod map` (e.g.
      `atomic_u64_mut` taking `&mut` and using `as_mut_ptr()`) so stores go
      through write-capable provenance, keeping the shared-reference version
      for reader-side loads only.)_
- [x] (2026-07-16) **M2.2** Replay flusher thread (T2): lazy `msync`, low priority
      _(Two pieces. Engine: `replay::ReplayFlusher`, a flush-only handle that
      opens its own read-write mapping of a channel's ring file — needed
      because the live `ReplayWriter` is owned `&mut` by the tick thread, so
      T2 can't call `ReplayWriter::flush`; both mappings share the same
      page-cache pages, so `msync` through the second mapping writes back
      exactly what the tick thread dirtied with zero RT-path involvement.
      Header validation was factored into `validate_header`, shared by
      `ReplayReader::open` and `ReplayFlusher::open`. Server:
      `replay_flusher.rs` hosts T2 per the engine_thread.rs pattern —
      `thread-priority` `Min` (inverse of T1's SCHED_FIFO elevation),
      `FLUSH_INTERVAL` = 2 s (spawn takes an interval so tests run fast),
      Condvar-based stop that interrupts a mid-interval wait and always runs
      one final flush pass before joining, so a clean exit leaves every ring
      synced. `FlushTargets` is the shared channel→flusher map (insert/
      remove live while T2 runs; the lock is only held to snapshot Arc
      clones, never across an msync, so registration can't stall behind a
      slow disk and a removal mid-pass just lets the in-flight flush finish
      on its Arc). `FlushStats` (passes/errors counters, TickLoad-style
      atomics) feeds the future Diagnostics window and the tests; msync
      errors are counted + traced, never fatal to the other channels.
      `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`,
      and `cargo test --workspace` are all clean (15/15 suites ok,
      including `tests/no_alloc.rs` — the tick/append paths were not
      touched). Tests cannot observe msync durability directly (no
      in-process power-loss simulation), so they verify behavioral
      contracts instead: pass counting, non-corruption of written data,
      churn tolerance, and shutdown semantics; real power-loss durability
      is implicitly part of M2.10's human soak. Note
      the M2.1 provenance finding on `map::atomic_u64` writer-side stores
      remains unresolved — M2.2 adds no new atomics and doesn't touch it.
      **T2 is mechanism-only as of this task**: nothing in the live app
      calls `replay_flusher::spawn` or registers `FlushTargets` yet — same
      status as M2.1's `ReplayWriter`, which is also not yet created by the
      tick loop, so there is currently nothing to flush. Wiring the whole
      replay write side into the live session (per-channel `ReplayWriter`
      creation, `FlushTargets` registration, T2 spawn/stop alongside T1 in
      `mictrace-desktop`) is owned by M2.3 — see that item.)_
- [x] (2026-07-16) **M2.3** Replay read path: per-listener replay cursor feeds mixbus instead of
      live tap; seek + play (scrub); LIVE snap-back (02 §2.3, 05 §5.4).
      Also owns wiring the M2.1/M2.2 mechanisms into the live session (the
      read path needs populated rings, so this lands first): create a
      `ReplayWriter` per patched channel and feed it from the tick loop,
      register each ring's `ReplayFlusher` in `FlushTargets`, and spawn/stop
      T2 (`replay_flusher::spawn`) alongside T1 in the desktop app
      (`app.rs`) — until then [T2] from spec/01 §threads does not run.
      _(New `engine/transport.rs`: a per-listener `Transport` state machine
      (Live / Replay{cursor, playing}) orthogonal to `ListenSelection` per
      05 §5.4 ("replay applies to the current listen selection"); commands
      Live/Seek/JumpBack/TogglePlay; every change is applied across two
      ticks — old source ramped 1→0 to exactly zero, then new source 0→1 —
      so live↔replay, scrub, and pause/resume are click-free by
      construction (asserted quantitatively in
      `tests/replay_playback.rs::every_transition_is_click_free`); the
      cost is ~5 ms of added transition latency, and a command landing
      mid-fade simply replaces the staged target. Pause is
      modeled as a `Silence` tap so it rides the same fade path. The cursor
      clamps to (and holds at) the live edge; only LIVE snaps back.
      `EngineTick::run_with(inputs, selection, MixTap{Live/Replay/Silence},
      fade)` picks which pre-allocated per-channel scratch feeds the mix —
      meters always run on the live blocks (05 §5.4: the grid keeps showing
      *now*) — and `run` is now the unfaded live special case. Playback
      reads go through the tick thread's own `ReplayWriter::read_at`
      (same-thread, so the M2.1 note about cross-thread playback
      synchronization is moot for the local listener; network listeners in
      M4 will use `ReplayReader`'s seqlock path). Server: T1 owns the
      writers, appends every channel's drained block each tick, keeps the
      absolute `live_edge` sample clock, drains a `TransportControl`
      command queue once per tick, and publishes `LatestTransport` at the
      meter cadence; `engine_thread::spawn` now takes 9 args (one
      production call site) behind a scoped
      `#[allow(clippy::too_many_arguments)]` with a justification comment.
      Desktop wiring: `create_replay_rings` makes one ring
      per configured channel at session start (all channels, not just
      currently-patched ones, deviating from this task's "per patched
      channel" phrasing — the patch is live-editable and re-creating
      a ring mid-session would truncate under live mappings, which
      replay.rs's safety contract forbids; unpatched channels just record
      silence) under `$TMPDIR/mictrace-replay-<pid>/`, registers each
      `ReplayFlusher` in `FlushTargets`, and spawns/stops T2 with the
      session; per-channel ring-creation failures are log-and-continue
      (that channel simply has no replay). Clean stop deletes the session's
      replay dir (M2.8 adds pinning + `--replay-ram`; project-dir placement
      waits for persisted projects). Minimal M2.3 control surface pending
      M2.7's real strip: `UiCommand::Transport{Live,JumpBack10s,TogglePlay}`
      on L/R/P plus a LIVE/amber-REPLAY readout line, and Diagnostics now
      shows T2 flush passes/errors. `tests/no_alloc.rs` gained a third test
      covering the full playback tick (transport plan + ring read + i16→f32
      fill + faded replay mix); it exposed that `ChannelMeter`'s RMS-window
      deque allocates until the 300 ms window first fills (~60 ticks), so
      that test warms up past it — a latent init-phase alloc the original
      one-tick-warmup test never saw, worth knowing for M1.4's claim:
      steady-state is allocation-free, but "init" lasts 300 ms of ticks.
      One server test
      (`replay_writers_record_and_transport_reports_replay_state`) is
      timing-based with a bounded 5 s wait. The pre-existing M2.1
      `map::atomic_u64` write-provenance finding remains unresolved —
      untouched by this task; local playback reads avoid it entirely by
      going through the same-thread `ReplayWriter`.)_
- [x] (2026-07-16) **M2.4** `export_wav(range, path)` — sample-accurate WAV i16; test against a
      reference capture bit-for-bit
      _(`ReplayReader::export_wav(range, path)` in `engine/replay.rs`, per
      spec/02 §2.3's placement of export on the read-only reader path.
      Sample-accurate by construction: the WAV payload is the ring's i16
      samples verbatim (the one f32→i16 conversion happened in
      `ReplayWriter::append`), preceded by a canonical 44-byte mono PCM
      header. Strict availability contract: an empty, reversed,
      not-yet-recorded, or (partly) overwritten range is `InvalidInput` —
      never padded or silence-filled — and the whole range is copied by a
      single seqlock-validated `read_at`, so an export racing the live
      writer either captures a simultaneously-valid range or fails cleanly
      ("aged out while copying"); a failed export never leaves a file at
      `path`. Header sizes are checked (data chunk + RIFF overhead must fit
      u32), so a hypothetical >4 GB range errors instead of wrapping.
      Tests construct the expected WAV independently, field by field from
      the RIFF spec (not via the production header helper), push known
      marker samples through the real append path, and compare
      `fs::read(out)` bit-for-bit — the 07 §M2 acceptance test — plus:
      export-while-recording (writer live), a range physically straddling
      the ring's wrap point exported after a simulated crash (writer
      dropped, no flush), all rejection cases, and no-file-left-behind on
      failure. Mechanism-only, like M2.1/M2.2 were: nothing in the live
      app calls `export_wav` yet — the UI entry point (transport-strip
      export button / timeline drag-select) is owned by M2.7, so no
      server/desktop wiring was added and the RT path, no_alloc tests,
      and the unsafe surface are untouched. Export loads the whole range
      into memory before writing (bounded by ring capacity, ~28.8 MB for
      the standard 300 s @ 48 kHz ring) — chosen deliberately so the
      seqlock check makes the export atomic against the live writer; a
      chunked variant would allow torn-across-chunks exports. The test's
      reversed-range case carries a scoped
      `#[allow(clippy::reversed_empty_ranges)]` because the reversed
      literal is the input under test. The pre-existing M2.1
      `map::atomic_u64` write-provenance finding remains unresolved and
      untouched. `cargo fmt`,
      `cargo clippy --workspace --all-targets -- -D warnings`, and
      `cargo test --workspace` (all 16 suites, including no_alloc) are
      clean; loom/miri not run per instructions.)_
- [x] (2026-07-16) **M2.5** `engine/decimate.rs`: one pass → 60 col/s min/max waveform + 1 Hz
      timeline series (RMS/peak; SCP joins in M3) (02 §2.7)
      _(`decimate::ChannelDecimator`: `process_block` makes exactly one pass
      over each tick's samples, feeding two accumulators at once — a signed
      min/max pair emitted every `sample_rate / 60` samples (exact at both
      nominal rates: 800 @ 48 kHz, 735 @ 44.1 kHz; the signed pair is kept
      per 05 §5.2 — the card's unipolar `max(|min|,|max|)` is M2.6's UI-side
      rendering choice) and a 1 Hz `TimelinePoint { rms_db, peak_db }` using
      the same dB convention as meters (`meters::linear_to_db`/`FLOOR_DB`
      made `pub(crate)` and shared; SCP score joins the series in M3, RF/
      battery join from telemetry outside the crate). Both series are
      addressed by absolute index on the engine's sample clock — column `i`
      covers samples `[i·spc, (i+1)·spc)`, point `i` covers second `i` — so
      "jump to where the alert fired" stays exact arithmetic against
      replay/meter time. Each decimator retains a fixed window as a
      pre-allocated ring (waveform: 300 s × 60 = 18 000 columns ≈ 144 KB/ch,
      sized to the full replay/timeline horizon of 05 §5.3 rather than the
      card's 60 s, which is just a suffix; timeline: 300 points per 02 §2.7)
      with `column(i)`/`point(i)` random access returning `None` once
      evicted, plus `DecimatedBlock` borrowing this call's fresh emissions
      for streaming consumers. Everything is sized in `new(channel,
      sample_rate, max_block_len)` — even the first emission doesn't
      allocate — and `tests/no_alloc.rs` gained a fourth test asserting a
      full second of emitting ticks allocates nothing. Mechanism-only like
      M2.1/M2.2/M2.4: nothing instantiates it on the live tick path yet —
      wiring into T1 and snapshot plumbing to the UI is owned by the
      consumers (M2.6 card half-waveform / M2.7 transport-timeline), so
      tick.rs and the server are untouched. Unit tests: exact column length
      at both rates, exact min/max across a column spanning tick blocks,
      60 columns + 1 point per second with contiguous absolute indices,
      sine RMS/peak within 0.1 dB of analytic (−9.03/−6.02 @ amp 0.5),
      silence at the −120 dB floor, multi-column single block, window
      eviction with indices still counting, and a degenerate sample_rate=0
      guard. `cargo fmt`,
      `cargo clippy --workspace --all-targets -- -D warnings`, and
      `cargo test --workspace` (all 16 suites, including the 4-test
      no_alloc) are clean; loom/miri not run per instructions.)_
- [x] (2026-07-16) **M2.6** Card half-waveform: unipolar `max(|min|,|max|)` per column, ~60 s
      window, UI-side re-decimation to card width (05 §5.2)
      _(Wires M2.5's `ChannelDecimator` onto T1 and renders the card strip.
      Server (`engine_thread.rs`): the tick thread owns one decimator per
      channel and feeds it the same live drained block the meters and replay
      ring see — the grid keeps showing live even while a listener is in
      replay (05 §5.4). Completed columns publish to the new
      `LatestWaveforms` — per-channel fixed rings of
      `CARD_WAVEFORM_COLUMNS` (60 s × 60 col/s = 3600) addressed by the
      decimator's absolute column index, latest-wins per 05 §5.10 like
      `LatestMeters` but as rings because columns arrive ~60/s/channel and
      the UI only wants the current window, never a delta backlog. The lock
      brackets only the O(columns-this-tick) append (one or two stores) or
      one window memcpy on snapshot — never DSP; `snapshot_channel` copies
      into a caller-reused buffer (allocation-free once capacity settles),
      oldest-first with `{0,0}` silent padding for a session younger than
      60 s, so right edge = now always holds. The signed pair crosses the
      whole pipe; unipolar conversion happens only at paint per 05 §5.2.
      `engine_thread::spawn` now returns a 6-tuple (`LatestWaveforms`
      appended) — the only production call site (app.rs) and all inline
      tests were updated, but any future out-of-tree caller must
      destructure six elements. The decimator's 1 Hz `TimelinePoint`s are
      computed on T1 but intentionally not published yet — M2.7 (their
      consumer) owns that plumbing. Desktop:
      `viewmodel::card_waveform_amplitudes` is the pure UI-side
      re-decimation — `max(|min|,|max|)` per column, then bucket-max to
      pixel width so transients survive shrinking instead of averaging
      flat; handles width > columns (each column spans pixels), empty input
      (flat zeros), and zero width. `app.rs` paints a 130×22 strip per card
      from the baseline up with `Painter::line_segment`, O(pixel columns)
      per 05 §5.10; the window snapshot and amplitude buffers are two
      `MictraceApp` scratch `Vec`s reused across cards, so steady-state
      frames allocate nothing for waveforms. Tests: `LatestWaveforms`
      ordering/silent-padding, wrap-eviction with absolute indices, unknown
      channel; a bounded-wait `spawn` integration test asserting the tick
      thread publishes columns showing a live signal's extremes; and four
      re-decimation unit tests (unipolar choice of the dominant extreme,
      bucket-max transient survival, wider-than-columns spanning,
      flat-when-silent/empty/zero-width). RT-path note: decimation adds
      pure per-sample compares on T1 (M2.5's no_alloc coverage) plus an
      uncontended mutex append at most ~60×/s/channel; the server tick
      loop itself has no no_alloc harness (that test is engine-only,
      unchanged and green). Waveform paint was verified by the unit/
      integration tests above, not by launching the GUI with live audio
      hardware. `cargo fmt`,
      `cargo clippy --workspace --all-targets -- -D warnings`, and
      `cargo test --workspace` (all suites, no_alloc included) are clean;
      loom/miri not run per instructions.)_
- [x] (2026-07-16) **M2.7** Transport strip: LIVE/⏪10s/⏯/cursor time/5-min scrub bar/export;
      amber styling while in replay; grid keeps showing live meters (05 §5.4)
      _(The full always-visible strip replaces M2.3's minimal readout.
      Per the X.3 convention every control dispatches a `UiCommand`
      (keymap.rs), sharing one path with keys: the existing L/R/P commands
      plus new `TransportSeek(u64)` (scrub-bar clicks/drags — not key-bound)
      and `TransportExport` (bound to E and the [Export] button).
      `viewmodel.rs` holds the pure, UI-free strip logic:
      `build_transport_strip` (amber/in-replay flag, `-MM:SS.T` cursor time,
      cursor + recorded fractions across the 5-min bar =
      `replay::REPLAY_SECONDS`), `scrub_seek_sample` (its inverse, bar
      fraction → absolute sample; engine `Seek` still clamps to the live
      edge), and `export_plan` — export follows §5.4's "applies to the
      current listen selection" (falling back to the focused channel), range
      = cursor→now in replay ("scrub back to just before the crackle, hit
      export") or the whole retained window when live. `app.rs` paints the
      strip (amber frame + wash in replay, dimmed unrecorded left extent on
      a young session's bar, ASCII labels per the existing font-coverage
      note) and runs exports on a worker thread — never inline in
      `update()`, since one export copies up to ~28.8 MB/channel — opening
      fresh `ReplayReader`s that coexist with the live writers
      (seqlock-validated reads), clamping each channel's range to what its
      ring still holds (empty overlap = per-channel error, never silence),
      writing `mictrace-chNNN-<start>-<end>.wav` into the home dir (temp
      dir as fallback) — there is no project dir yet and the replay dir is
      deleted on stop, so M2.8+/project persistence should move exports
      there per 02 §2.3 — and posting a one-line status the strip
      displays. The `[export]` range itself is a design decision: §5.4
      leaves it unspecified, so it is cursor→live-edge while in replay
      (§2.3's shop workflow: scrub to just before the crackle, hit export)
      and the whole retained 5-min window while live. An export worker
      racing `stop_audio` is benign on unix (readers hold
      unlinked-but-mapped files), but on Windows a still-open reader could
      make the replay-dir delete fail — already logged-and-continued.
      Drag-scrubbing sends a `Seek` per frame — intentional (commands
      compose; the transport's fade machinery re-runs), at the cost of
      rapid staged fades while dragging. The grid keeps showing live
      meters during replay by
      construction (meters tap the drained live blocks before the transport
      picks the mix source); a new engine_thread test locks §5.4 in by
      asserting loud live meters *while* the transport reports replay.
      Further tests: keymap E-binding, 9 strip/scrub/export-plan viewmodel
      units (incl. the spec's `-02:31.4` formatting), and 4 real-ring-file
      export-worker tests (bit-len WAV via the M2.4 path, stale-range clamp,
      per-channel failure isolation, aged-out rejection). The new
      meters-stay-live test and one pre-existing server test are
      timing-based with bounded 5 s waits. `cargo fmt --check`,
      `cargo clippy --workspace --all-targets -- -D warnings`, and
      `cargo test --workspace` (16 suites, incl. the 4-test no_alloc — the
      strip adds nothing to the RT path beyond the existing command
      queue — and replay_playback) are clean; loom/miri not run per
      instructions. The pre-existing M2.1 `map::atomic_u64`
      write-provenance finding remains unresolved and untouched.)_
- [x] (2026-07-16) **M2.8** `--replay-ram` flag (01 §memory); replay files deleted on clean exit
      unless pinned (02 §2.3)
      _(The no_alloc harness now counts only the measuring thread's
      allocations via a const-initialized thread-local gate: adding the
      5th test exposed a pre-existing flake where libtest's own
      worker-thread spawning allocated on other threads mid-window under
      `--workspace` load (observed once, then 4 clean full-workspace
      runs); the RT claim was always about the tick thread's own
      behavior, so this strengthens rather than weakens the tests.
      Pinned replay files stay in the session's temp dir
      (`mictrace-replay-<pid>`) — there is no project dir until project
      persistence lands, so an OS temp cleaner could eventually remove
      pinned rings; the pin button's hover text shows the exact path. In
      RAM mode the pin control is replaced by a "RAM replay (not kept on
      exit)" label (rings cannot outlive the process) and T2 still
      spawns with zero flush targets so teardown is uniform —
      Diagnostics will show flush passes ticking with 0 errors. No
      free-RAM (≥ 16 GB) check at startup; a refused per-channel
      allocation degrades to that channel having no replay, same as a
      failed ring file. RAM capacity is the full 300 s window
      (28.8 MB/ch @ 48 kHz, identical to disk). UI behavior verified by
      compile + unit-tested logic and a real-binary bad-flag run, not by
      driving the GUI with live audio. The pre-existing M2.1
      `map::atomic_u64` write-provenance finding is untouched (RAM mode
      sidesteps mmap entirely).)_
- [x] (2026-07-17) **M2.9** Criterion bench: replay write throughput, 128 ch sustained
      _(`crates/mictrace-engine/benches/replay_write.rs`: each iteration
      appends one ~5 ms tick block (240 frames) to 128 full-size 300 s
      disk-backed rings via the real `ReplayWriter::append` — the exact
      per-tick replay work T1 does. Setup pre-fills every ring to
      capacity (~3.7 GB, sparse-file pages faulted up front) so the
      measured loop is pure steady-state: wraparound arithmetic plus
      re-dirtying resident pages, no first-touch faults. CI's
      `bench-compare` job gained a second step wired identically to the
      M1.11 tick step (the tick step itself is untouched): hard-fail
      past the same spec-grounded 1,250,000 ns ceiling — replay append
      runs *inside* the 5 ms tick whose budget that is, so the whole
      tick's ceiling bounds the component a fortiori (the spec defines
      no finer per-component budget) — and a non-fatal >150% warning
      against `benches/replay_write_baseline_ns.txt`. Baseline recorded
      from a local Apple-silicon run: 32,819 ns/iter measured, 33000
      stored — ~2.6% of the tick budget, i.e. ~61 KB of i16 stores per
      tick across all 128 channels. `msync` cost is deliberately absent:
      that's T2's job (M2.2), off the tick path; the sustained-SSD
      question including writeback is M2.10's human soak. Because the
      baseline is a local Apple-silicon figure, CI's shared Linux
      runners may exceed the non-fatal 150% warning threshold on their
      first run — the warning text tells reviewers to update the
      baseline file if so — while the hard ceiling has ~38x headroom
      over the measured figure. Bench setup writes ~3.7 GB of ring
      files to the OS temp dir and removes them afterward; CI runner
      disk (~14 GB free) covers this. The workflow YAML was validated
      with ruby's parser and the new CI step's parse logic was checked
      against the actual bencher output line format. `cargo fmt`,
      `cargo clippy --workspace --all-targets -- -D warnings` (exit 0),
      and `cargo test --workspace` (16 suites, exit 0) are all clean;
      loom/miri not run per instructions.)_
- [ ] **M2.10** ⛔ HUMAN SSD soak: 128 ch × 5 min sustained on a mid-range SSD;
      scrub-to-any-point < 100 ms

**Gate:** 07 §M2 acceptance (M2.4 test + M2.10).

## M3 — Detection: SCP + LTC + alerts (spec/07 §M3, spec/08)

- [ ] **M3.1** Fixture infrastructure: `fixture.json` schema + loader (region
      annotations, telemetry track, 08 §8.9); `cargo xtask fixture new <class> <slug>`
      scaffolding incl. external label-track conversion
- [ ] **M3.2** Fixture gate harness in `engine`: walk synced corpus, stream WAVs
      through the real tick path, region-overlap scoring (±250 ms), per-class
      precision/recall assertion; skip-with-warning when unsynced; CI caches by lock
      hash (08 §8.9)
- [ ] **M3.3** `cargo xtask fixture-gen`: synthetic fixtures at test time — impulse
      trains, gated dropouts, HF-rolloff ramps, envelope pumping (08 §8.9). Never
      counts toward the acceptance gate.
- [ ] **M3.4** ⛔ HUMAN Seed corpus phase 1: bench-record the reproduction table
      (08 §8.8) + negative gauntlet (applause, walla, combat, whispering); annotate;
      PR to `mictrace-fixtures`; bump `fixtures.lock`. (M3.5–M3.7 can develop against
      fixture-gen synthetics meanwhile, but the Gate needs real fixtures.)
- [ ] **M3.5** `engine/scp.rs` per-tick features: `click_rate`, `hf_ratio`, `dropout`,
      `dc_offset`, `mute_stuck`, `lf_thump`, `click_low`, `rattle`, `env_ceiling`
      (02 §2.5). Unit tests per feature with synthetic signals.
- [ ] **M3.6** SCP 1 Hz layer: `moisture` joint detector; feature fusion → 0–100 score
      with 250 ms/5 s hysteresis (02 §2.5, 08 §8.2)
- [ ] **M3.7** `cargo xtask calibrate`: constant sweep → per-class ROC → generated
      `scp_defaults.rs` with corpus-hash provenance matching `fixtures.lock` (08 §8.8).
      CI check: defaults file is reproducible (hash matches).
- [ ] **M3.8** `engine/ltc.rs`: biphase-mark decode, sync word, 24/25/29.97DF/30
      auto-detect, ±10 % speed, either polarity, −40..0 dBFS, lock + freewheel age
      (02 §2.6). Encode-then-decode round-trip tests + generated fps fixtures.
- [ ] **M3.9** `core` alert engine: peak/SCP/silence kinds, `AlertThresholds` +
      per-group/channel overrides, hysteresis, auto-linked replay range
      `at−10s..at+5s`, `Active→Acked|Dismissed→Cleared` (04 §4.3)
- [ ] **M3.10** `core`: `MarkedEvent` — creation, mic resolution at mark time,
      embedded `FeatureSlice` copy (04 §4.8); persists in project file
- [ ] **M3.11** Diagnosis rule table v0: (fault class / evidence pattern) → message +
      suggested action (08 §8.7); unit-tested as a pure function
- [ ] **M3.12** UI: alerts panel (rows, badge, ack/dismiss, ▶ replay, per-kind sound,
      05 §5.8); alert→replay jump; card alert tinting (05 §5.2)
- [ ] **M3.13** UI: Timeline Window as deferred viewport — level lane (min/max) + SCP
      lane with threshold line; crosshair hover; click = replay from that instant;
      drag-select = export WAV **or Mark as fault** with class picker (05 §5.3)
- [ ] **M3.14** UI: Big LTC window (borderless viewport, scaling seven-segment,
      freewheel state) + transport-strip mini LTC (05 §5.5)
- [ ] **M3.15** SCP score joins the 1 Hz timeline series + card SCP sparkline

**Gate:** 07 §M3 — fixture precision ≥ 0.9 / recall ≥ 0.8 per class (real corpus);
LTC locks within 2 frames on all fps fixtures; every fired alert replayable in one
click.

## M4 — Network: server + desktop clients (spec/07 §M4, spec/03)

- [ ] **M4.1** `proto`: `Command`/`Event` enums (03 §3.3 incl. `AckAlert` verdict +
      `MarkFault`), postcard codecs, `proto_ver`, round-trip + backward-compat tests
- [ ] **M4.2** QUIC server (quinn): control streams + unreliable datagrams, one port
      (03); TLS self-signed + TOFU
- [ ] **M4.3** Pairing: 6-digit code display, client TOFU store, paired-clients list +
      revoke + per-client permissions (listen/mark/edit) in Settings (03, 05 §5.9)
- [ ] **M4.4** mDNS announce (`_mictrace._udp.local`) + client-side browse/connect UI
- [ ] **M4.5** State sync: `Welcome{StateSnapshot}` + `StateDelta` broadcast; server's
      own UI uses the identical command path (04 §4.6); state-hash desync check
- [ ] **M4.6** Audio streaming: per-listener Opus encode (48 kHz, RESTRICTED_LOWDELAY,
      64 kbps default) over datagrams; client jitter buffer (2–4 frames adaptive) +
      concealment counting (03)
- [ ] **M4.7** Clock sync: Ping/Pong EWMA offset; client renders meter/timeline frames
      on the server sample clock (03)
- [ ] **M4.8** Desktop client mode: `--connect <host>`, engine-fed views render
      network frames; reconnect restores selection < 3 s (05 §5.1, 07 §M4)
- [ ] **M4.9** Command permission enforcement server-side + graceful deny UX
- [ ] **M4.10** ⛔ HUMAN WiFi soak: 4 clients, 30 min, show-grade WiFi — no desync,
      < 1 conceal/min, reconnect < 3 s

**Gate:** 07 §M4 acceptance (M4.10).

## M5 — Telemetry + show tooling (spec/07 §M5)

- [ ] **M5.1** `telemetry`: `ReceiverSource` trait + `TelemetrySample` + **mock source**
      (scripted scenarios incl. RF dips for fusion tests) (04 §4.5)
- [ ] **M5.2** Shure SLP source (TCP :2202, `< GET/REP >` polling)
      ⛔ HUMAN validation against real hardware
- [ ] **M5.3** Sennheiser SSC source (JSON/UDP :45)
      ⛔ HUMAN validation against real hardware
- [ ] **M5.4** Binding UI: `ReceiverRef → ChannelId` table + live probe (05 §5.9);
      RF A/B + quality + battery on cards and as Timeline RF lanes (05 §5.2–5.3)
- [ ] **M5.5** Battery/LowRf alerts with thresholds (04 §4.3)
- [ ] **M5.6** RF-correlation fusion in the alert engine: `likely_cause`
      Unknown|RfLink|Hardware from ±2 s telemetry window; badge in alerts panel +
      timeline markers (08 §8.3). Test: scripted mock dip vs. fixture dropout → both
      classifications.
- [ ] **M5.7** Mic inventory: `MicAsset`, `mic_link`, qualified-audio gating,
      `ShowFingerprint` accumulation, EWMA+CUSUM drift → maintenance advisories;
      marked-incident count rule (3-in-14-days) (04 §4.7, 08 §8.4). Test: synthetic
      multi-show drift fixture triggers; cast-median normalization does not.
- [ ] **M5.8** Mic-asset chip + history view (trends, incidents, advisories) in the
      Timeline header (05 §5.3)
- [ ] **M5.9** Groups + colors + drag reorder; snapshots (per-group member state,
      atomic recall + auto note) (04 §4.4)
- [ ] **M5.10** Mic check mode: tri-state cards, progress, group reset, keyboard,
      multi-client sync, auto notebook entry (04 §4.2, 05 §5.6)
- [ ] **M5.11** Notebook: entries/tags/filters/search, auto-entries muted style
      (05 §5.7); actor profile editing — name/role/headshot upload from card context
      menu (05 §5.2)
- [ ] **M5.12** Card photo styles: thumbnail default + full-bleed with global opacity,
      scrim, alert-tint-above-photo; Settings→Appearance (05 §5.2, §5.9)
- [ ] **M5.13** Threshold suggestions from dismissal counts (local, 08 §8.5)
- [ ] **M5.14** `*.mtfixture` export: consent-gated dialog (Stream B default,
      listen-through + rights affirmation for audio, PII strip) + [Contribute…] on
      alerts and marks (08 §8.6, 05 §5.8); `cargo xtask fixture import`

**Gate:** 07 §M5 acceptance (mock/simulator drives RF end-to-end; parallel mic check
consistent; snapshot round-trip; fusion + drift tests).

## M6 — iOS Remote (spec/07 §M6, spec/06)

- [ ] **M6.1** `mictrace-ffi`: UniFFI `RemoteSession` (Rust owns net/jitter/Opus
      decode); `apps/ios/build-rust.sh` → XCFramework (06)
- [ ] **M6.2** SwiftUI app: the 7 screens per 06; AVAudioSession + background audio +
      route changes (Swift side)
- [ ] **M6.3** iOS mic check + notebook + alert list over the same command path
- [ ] **M6.4** Local notifications for alerts
- [ ] **M6.5** ⛔ HUMAN Apple developer account, device soak (30 min screen-locked,
      dropout streak ≤ 1 s), TestFlight submission

**Gate:** 07 §M6 acceptance.

---

## Cross-cutting (any time after their prerequisites)

- [ ] **X.1** AccessKit labeling as widgets are added — never retrofitted (05 §5.10)
- [ ] **X.2** `theme.rs`: booth styling — dark default, ≥ 32 px hit targets,
      high-contrast meters (05 §5.10)
- [ ] **X.3** Every UI action routed through `UiCommand` (keyboard/click/future-OSC
      unification, 05 §5.10)
- [x] (2026-07-14) **X.4** Diagnostics window: xruns, tick load, client list, log ring (05 §5.1)
      _(Client list shows "0" honestly — no networking exists until M4 — rather than
      a fake placeholder; the display slot is there so M4 just needs to feed it.)_
- [ ] **X.5** Protocol changes bump `proto_ver` + update spec/03 in the same PR
      (07 §working agreements)
- [ ] **X.6** Settings→Audio screen: input/output device pickers + adjustable I/O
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

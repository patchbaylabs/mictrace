# 02 — Audio Engine (`mictrace-engine`)

Everything in this crate is pure DSP + buffer management: deterministic, allocation-free
after init, unit-tested against fixture WAVs, benchmarked with criterion. It knows
nothing about cpal, QUIC, or egui.

## 2.1 Sample path

```
device input (interleaved f32, N ch)
  └─[RT callback]─► deinterleave → per-channel SPSC ring (f32, 8192 frames)
        └─[engine tick, ~5 ms]─► for each channel:
              ├─ meters      (RMS window + true-peak + peak-hold)
              ├─ FD         (feature extraction + fault score)
              ├─ LTC decode  (only on the designated LTC device input)
              ├─ decimator   (min/max pairs for waveform + timeline)
              ├─ replay ring (f32 → i16, write to in-RAM ring)
              └─ monitor mix (if channel is in any local listen selection)
                    └─► output SPSC ring ─[RT callback]─► device output
```

Input and output are **independent devices** — two separate cpal streams (e.g. Dante
VSC in, the laptop headphone jack out), decoupled by the SPSC rings; using one duplex
device is just the special case. Both streams must run the **same nominal sample
rate**: the engine follows the input device (44.1 or 48 kHz) and the output stream is
opened at that rate — the UI only offers matching output configs. No resampling in v1
except for network streams (Opus is 48 kHz internally and handles that itself).

Same nominal rate ≠ same clock: two devices have two crystals, drifting tens of ppm
relative to each other (a few samples/s at 48 kHz), which would slowly fill or drain
the output ring over a show. v1 compensation: when output-ring occupancy crosses a
high/low watermark, drop or duplicate a single sample per channel (monitor-grade;
inaudible in practice). Every slip increments a counter surfaced in Diagnostics, so a
badly drifting device pair is visible rather than mysterious.

## 2.2 Ring buffers (`ring.rs`)

- SPSC, lock-free, power-of-two capacity, cache-line-padded indices
  (`crossbeam-utils::CachePadded` or hand-rolled atomics).
- One input ring per channel + one stereo output ring, all pre-allocated at stream
  start for the device's max channel count.
- Overrun policy: input ring overwrite-oldest with a counter (`xruns` surfaced in the
  diagnostics window). Underrun on output: emit silence, count it.

## 2.3 Instant Replay (`replay.rs`)

Rolling **300 s** per channel, always recording, playback while recording continues.

- Storage: one in-RAM ring buffer per channel, int16 native-rate, 28.8 MB @ 48 kHz
  (3.7 GB @ 128 ch). Replay is deliberately RAM-resident: no disk
  I/O in the audio path, no SSD wear, no file lifecycle to manage. The write cursor
  is a u64 monotonic sample count.
- Writer: engine tick appends converted i16 blocks. Readers (playback/scrub/export)
  read behind the write cursor — no flusher thread, no files.
- Budget: the UI surfaces current replay RAM usage; the window length is configurable
  so smaller machines can trade duration for memory (01 §memory).
- Addressing is by **absolute sample time** (`u64` samples since engine start), the
  same clock used by meters/timeline/alerts, so "jump to where the alert fired" is
  exact arithmetic.
- Playback: a replay cursor per listener feeds the monitor mix _instead of_ the live
  tap for that channel. Speed 1.0 only in v1; scrubbing = seek + play.
- Export: any time range → WAV (i16) via `export_wav(range, path)`. Used by "save this
  crackle for the shop" workflow.
- Safety: replay is transient — gone when the app exits. Anything worth keeping is
  exported to WAV ("pin" = export); nothing replay-related is ever written to disk
  otherwise.
- A second, independent buffer — the **FD event capture buffer** (`fd_capture.rs`,
  [08-fault-detection.md](08-fault-detection.md) §8.10) — copies a channel's audio out
  of this ring starting 5 s before an FD alert fires, so the fault onset survives even
  after this 300 s ring has rolled past it.

## 2.4 Meters (`meters.rs`)

Per channel, per tick:

- **RMS**: 300 ms sliding window (running sum of squares over ring of per-tick sums).
- **Peak**: max |sample| per tick; **peak-hold** 1.5 s with 20 dB/s decay.
- **True clip**: ≥ 3 consecutive samples at ≥ 0 dBFS-ε sets a clip flag, held for 3 s
  after the last clipped sample and then auto-cleared (also clearable early via
  `ChannelMeter::clear_clip`).
- Output: `MeterFrame { channel, rms_db, peak_db, clip }` at UI rate (30 Hz is enough;
  decouple from tick rate).

## 2.5 FD — fault detector (`fd.rs`) (formerly SCP)

Goal: flag the acoustic signatures of hardware failure — connector crackle,
intermittent shorts, dropouts, capsule rubbing — while ignoring normal program audio
(speech, singing, silence, applause).

Per channel, computed on each tick from the raw block:

| Feature       | Detects                                | Method                                                                                                                                                 |
| ------------- | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `click_rate`  | connector crackle, static bursts       | count of samples where 2nd-order difference exceeds `k · MAD` of the block (impulsive discontinuities); normal audio has near-zero rate                |
| `hf_ratio`    | broken element hiss/fizz               | energy above 8 kHz ÷ total energy (2-band one-pole split, no FFT needed)                                                                               |
| `dropout`     | intermittent cable/shorts              | envelope collapse: RMS falls > 30 dB within < 20 ms then recovers — distinct from natural decay                                                        |
| `dc_offset`   | damaged capsule/bias                   | mean of block, slow-averaged                                                                                                                           |
| `mute_stuck`  | dead channel                           | RMS below noise floor while receiver reports carrier present (needs telemetry; optional input)                                                         |
| `lf_thump`    | lav cable microphonics, handling noise | impulsive energy < 150 Hz while speech-band (300 Hz–3 kHz) energy stays low                                                                            |
| `click_low`   | connector oxidation                    | `click_rate` relative to the local envelope instead of block MAD, so quiet scratchiness isn't masked on low-level channels                             |
| `rattle`      | loose capsule housing                  | impulsive discontinuities gated to a **high** envelope — loud _relative to this channel's own recent envelope distribution_, never an absolute dBFS threshold — clicks only on loud passages (polarity opposite of `click_low`) |
| `env_ceiling` | TX limiter engagement / hot gain       | crest-factor collapse at a consistent ceiling sustained over seconds, gated to a program-present floor _relative to this channel's own tracked noise floor_ ([08-fault-detection.md](08-fault-detection.md) §8.8) — feeds a gain advisory, not the fault score |
| `moisture`    | sweat-out in progress                  | joint 60 s-window condition: `hf_ratio` falling **and** `click_rate` rising **and** slow RMS drop — runs at 1 Hz on the decimated series, not per-tick |

**Normalize the FD view, never the signal.** `rattle` and `click_low`'s shared
loud/quiet envelope classifier and `env_ceiling`'s noise-floor-relative candidate
floor are FD-internal concepts only — a per-channel level estimate (a leaky envelope,
a slower loud reference, a tracked noise floor) that FD carries alongside the raw
block purely to decide what "loud" or "quiet" means for _this_ channel right now. None
of it is ever used to apply gain to that block: meters (§2.4), the replay ring (§2.3)
and its WAV export, the waveform/timeline decimator (§2.7), and the LTC decoder (§2.6)
all fan out from the same raw samples shown in §2.1's per-tick pipeline and always see
the true on-the-wire level, regardless of what FD normalized its own view against.

The full failure taxonomy, RF-correlation fusion (which classifies events as RF-link
vs. hardware faults — it lives in `mictrace-core`, not here), longitudinal per-mic
drift tracking, and the post-v1 learned classifier are specified in
[08-fault-detection.md](08-fault-detection.md). This crate only ever computes
per-channel features and scores from samples.

Fusion: exponentially-weighted score per feature → combined **fault score 0–100** with
hysteresis (attack fast ~250 ms, release slow ~5 s so momentary hits stay visible).
Score > threshold (default 60, adjustable) ⇒ FD alert; the score history is a timeline
series so the tech can see _when_ it happened and replay it.

Tuning strategy: ship with fixture recordings (the `mictrace-fixtures` corpus, pinned
by `fixtures.lock` — [08-fault-detection.md](08-fault-detection.md) §8.9) of real faults
(crackling TA4F, flexing broken cable, dying element) and clean program material;
detector changes must keep precision/recall on the fixture set (asserted in tests).

## 2.6 LTC decoder (`ltc.rs`)

- Input: any designated **device input** (rev. 2026-07-30; originally "any
  designated channel"). Timecode isn't a mic: designating the raw capture-device
  input — persisted at the project level next to the patch, edited in the Patch
  editor's LTC section — keeps LTC out of the ≤128 monitored channels entirely
  (no meters/FD/replay spent on a square wave) and needs no patch entry. An input
  that *is* also patched to a channel still decodes (the engine reads that
  channel's drained block); it just spends the channel slot. SMPTE 12M linear
  timecode, biphase-mark-coded, 80-bit frames, 24/25/29.97DF/30 fps auto-detected,
  with a manual frame-rate override (default Auto) for feeds auto-detection might
  mis-lock on.
- Decoder: zero-crossing period tracking → bit clock recovery → sync-word alignment
  (`0011 1111 1111 1101`) → field extraction (HH:MM:SS:FF, drop-frame flag, user bits).
- Robustness: tolerate ±10 % speed deviation, either polarity, and levels from
  −40 dBFS to 0 dBFS. Report `lock: bool` and last-good timecode with age; UI shows
  freewheeling state distinctly (dimmed + "FREE" badge).
- Output: `LtcFrame { hms_f, fps, drop_frame, locked, user_bits }` per video frame.

## 2.7 Decimator (`decimate.rs`)

Two consumers, one pass:

1. **Live waveform** — min/max pairs per channel at ~60 columns/s for the scrolling
   channel-strip waveform.
2. **Timeline series** — 1 value/s per channel of: RMS dB, peak dB, FD score. RF A/B,
   quality, and battery join the same series from telemetry (not this crate). 300 s
   window ⇒ 300 points per series; trivially small.

## 2.8 Monitor mix (`mixbus.rs`)

Each _listener_ (local operator, each network client) owns a `ListenSelection`:

- Modes: **solo** (one channel), **multi** (sum of selected channels, each with a
  per-listener trim), **replay** (channel + cursor).
- Mix: sum → soft clip (tanh knee above −3 dBFS) → stereo out (v1: dual-mono; per-
  channel pan is a v2 nicety).
- **Monitor volume** (operator-facing, per machine): a single gain, −24…+30 dB
  (default 0 dB, clamped at `MONITOR_GAIN_MAX_DB`; ≤ −60 dB = mute), applied
  **before** the soft clip so boost saturates softly instead of hard clipping. Wireless
  mics are deliberately not run hot (dynamic range), so the raw mix is often too quiet
  to monitor and real boost is a requirement, not a nicety. It is one process-wide
  atomic (`mixbus::set_monitor_gain_db` / `monitor_gain`), read with a single relaxed
  load per tick / output callback — RT-safe. It scales the local server mix
  (`EngineTick::run_with`) and, in client mode, the decoded stream just before the
  output callback's soft clip (alert chimes keep their own level). It changes only what
  *this* machine's operator hears: it is never sent over the wire, and a server's
  setting does not affect any client's Opus stream (each client has its own). Not
  persisted; resets to 0 dB on launch.
- Selections are fully independent — a client soloing ch 47 never affects anyone else.
- For network listeners the mixed (or single-channel) result is what gets Opus-encoded,
  so a client costs one encoder regardless of how many channels it sums.

## 2.9 Testing

- Unit tests with synthetic signals (sine, impulses, shaped noise) for meters, LTC
  (encode-then-decode round-trip), decimator, rings (loom for the atomics if hand-rolled).
- **The FD fixture gate**: a `cargo test` harness walks the synced fixture corpus
  (separate `mictrace-fixtures` repo, pinned by `fixtures.lock`), streams each WAV
  through the real engine tick path (same block size as live audio), scores fired
  events against the labeled fault regions (± ~250 ms tolerance), and asserts
  per-class precision ≥ 0.9 / recall ≥ 0.8. Skips with a loud warning if the corpus
  isn't synced (`cargo xtask fixture sync`); CI restores it from a hash-keyed cache.
  Corpus format and recording workflow:
  [08-fault-detection.md](08-fault-detection.md) §8.9.
- FD's free constants (`k`, fusion weights, thresholds, hysteresis) are **generated**
  by `cargo xtask calibrate` from the same corpus into a checked-in `fd_defaults.rs`
  with corpus-hash provenance — never hand-edited
  ([08-fault-detection.md](08-fault-detection.md) §8.8).
- Criterion benches: full 128-ch tick, FD per-channel cost, replay write throughput —
  run against fixture audio for realistic load. CI compares against stored baselines.

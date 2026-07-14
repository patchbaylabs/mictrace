# 00 — Overview

## Problem

On a musical, opera, or broadcast production, one person (the A2 / RF tech) is
responsible for dozens of wireless microphones. Failures are gradual and sneaky: a
sweated-out lav crackles for two seconds during a quiet scene, an antenna drops, a
battery dies mid-act. The tech needs to _hear any channel instantly_, _see the recent
past_ (levels, RF, dropouts), and _replay the last few minutes_ of any mic to confirm a
fault — all without touching the FOH console.

mictrace is an open-source tool built for exactly that job.

## Product shape

Three deliverables built from one codebase:

1. **mictrace Server** (macOS, Windows, Linux) — owns the audio interface, captures up
   to 128 channels, runs detection/metering/replay, serves clients.
2. **mictrace Client** (macOS, Windows, Linux) — same desktop app in client mode:
   connects to a server over the LAN, full UI, independent listening.
3. **mictrace Remote** (iOS, iPadOS) — SwiftUI app over the shared Rust core: meters,
   alerts, mic check, notebook, and per-channel audio listening over WiFi.

A server supports **4 simultaneous clients** (desktop or iOS) — five monitoring
locations in total. This is a soft limit chosen for WiFi bandwidth sanity, not a
protocol constant — make it a config value.

## Core features (v1 scope)

| Feature               | Summary                                                                                                                                                                                                                                      |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Multichannel capture  | Up to 128 ch from any OS audio device (Dante VSC, MADI, USB interfaces) at 44.1/48 kHz                                                                                                                                                       |
| Independent listening | Every location (server + clients) solos/mixes channels independently; PFL never affects other listeners                                                                                                                                      |
| Instant Replay        | Rolling 5-minute buffer per channel; scrub and replay while recording continues                                                                                                                                                              |
| Metering              | RMS + peak per channel at UI rate; peak-hold; clip detection                                                                                                                                                                                 |
| SCP detector          | Continuous per-channel fault scoring that flags crackles, dropouts, handling noise, and moisture ingress typical of failing elements/cables; alerts are cross-checked against RF telemetry to separate mic-side faults from RF-link problems |
| Mic health tracking   | Physical-mic inventory; per-asset fingerprints across shows surface slow failures (capsule aging, resonance drift) as maintenance advisories                                                                                                 |
| LTC                   | Decode SMPTE linear timecode from any designated channel; show inline and in a resizable big window                                                                                                                                          |
| Timeline              | 5-minute scrolling history per channel: audio level, quality score, RF A/B levels; actor photo + notes                                                                                                                                       |
| Receiver telemetry    | Battery, RF A/B, audio level, quality from wireless receivers over the network (Shure and Sennheiser protocols, pluggable)                                                                                                                   |
| Alerts                | Peak, SCP, silence, low battery, low RF — each with adjustable threshold, per channel or per group                                                                                                                                           |
| Mic Check mode        | One-tap checked/unchecked state per channel, reset-all, progress indicator                                                                                                                                                                   |
| Notebook              | Free-text notes attached to channels/actors, timestamped entries                                                                                                                                                                             |
| Channel groups        | Named, colored groups; snapshots save/recall member state                                                                                                                                                                                    |
| Input patch           | Free mapping of physical device inputs → logical channels                                                                                                                                                                                    |

## Non-goals (v1)

- **Not a mixer or recorder replacement.** No bussing, EQ, or multitrack recording to
  disk beyond the replay buffer (exporting a replay clip to WAV _is_ in scope).
- **No plugin hosting** (VST/AU).
- **No WAN/cloud operation.** LAN only; no accounts, no telemetry, no licensing.
- **No Windows/Android remote app in v1.** Desktop client covers Windows; Android
  remote is a candidate for v2 (the Rust core ports; only the UI shell is new).
- **No control of receivers** (gain, squelch). Read-only telemetry in v1.

## Design principles

1. **The audio callback is sacred.** No allocation, no locks, no syscalls, no logging on
   the real-time thread. Everything crossing in/out goes through pre-allocated lock-free
   rings.
2. **The server is the source of truth.** Clients render state; they do not compute it.
   Any client (with permission) may _edit_ shared state (notes, mic-check marks) via
   commands to the server.
3. **Everything user-facing is observable from history.** If an alert fired, the
   timeline must show why, five minutes later.
4. **Degrade gracefully.** 8-channel USB interface on a laptop must work as well as
   128-channel Dante on a tower. Channel count, buffer sizes, and stream quality all
   scale.

## Glossary

- **A2** — audio assistant responsible for microphones on a production.
- **PFL** — pre-fade listen; soloing a channel for the operator only.
- **Dante VSC** — Dante Virtual Soundcard; presents a Dante network audio stream as a
  local 64/128-ch audio device. mictrace treats it as a normal OS device.
- **LTC** — Linear Timecode; SMPTE timecode transmitted as an audio signal
  (biphase-mark-coded, 80 bits/frame).
- **SCP** — Signal Continuity Probe: mictrace's per-channel fault detector that flags
  crackles, dropouts, and handling noise typical of broken mic elements or cables
  (spec in [02-audio-engine.md](02-audio-engine.md)).
- **RF A/B** — the two diversity antenna levels reported by a wireless receiver.
- **Quality** — receiver-reported link quality metric (Shure "quality", Sennheiser
  equivalent), normalized 0–5 in mictrace.

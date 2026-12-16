# 04 — Data Model (`mictrace-core`)

The server owns one `Project`; clients hold a replicated read model of it. All types
are plain serde structs, persisted relationally (one table per entity below) in the
`*.mictrace` SQLite project file.

## 4.1 Entities

```
Project
 ├─ Patch            physical input → logical channel mapping
 ├─ OutputPatch      monitor mix → physical device output routing
 ├─ Ltc              { source_input: u16?, fps_override: Fps? } — which raw device
 │                   input carries LTC + manual rate (rev. 2026-07-30: was a
 │                   per-channel `ltc_source: bool`; device-level so timecode
 │                   never spends a monitored channel slot, 02 §2.6)
 ├─ Channel[≤128]
 │    ├─ id, index, name ("Lav 12"), color-inherit-from-group
 │    ├─ actor_link: ActorId?      (which ActorLibrary entry is on this channel)
 │    ├─ spare: bool               (default false; this channel is the actor's backup pack)
 │    ├─ receiver_link: ReceiverRef?  (telemetry source binding)
 │    ├─ mic_link: MicAssetId?      (physical mic on this channel; see 4.7)
 │    ├─ mic_check: Unchecked | Checked { by, at } | Attention
 │    └─ alert_overrides: AlertThresholds?   (else group/global)
 ├─ ActorLibrary      the show's cast — each person held once (see below)
 ├─ Group[]           name, color (RGBA), ordered member channel ids
 ├─ Snapshot[]        per-group saved member state (see 4.4)
 ├─ MicInventory      physical mic assets + health fingerprints (see 4.7)
 ├─ MarkedEvent[]     manual fault labels from the timeline (see 4.8)
 ├─ Notebook          entries: { id, at, author, target: Channel|Actor|Show, text }
 ├─ AlertConfig       global thresholds + per-group/channel overrides
 └─ Settings          sample-rate expectations, client permissions, stream bitrate
```

### Patch

`Vec<PatchEntry { device_input: u16, channel: ChannelId }>` — freely reorderable so
logical channel 1 can be physical input 37. Unpatched device inputs are ignored;
channels without a patch entry show "unpatched" and produce silence + no alerts.
Editing the patch is safe live: rings are indexed by device input, the patch is applied
at the engine-tick fan-out. Growing the card count patches only the newly added cards, each to the next free
input after the previous card's (so a patch on inputs 81-100 grows to 101, 102, …,
bounded by the device's input count); existing cards, including ones left unpatched on
purpose, are never re-patched (rev. 2026-12-15).

### OutputPatch

`Vec<OutputPatchEntry { device_output: u16, bus: Left | Right }>` — where the stereo
monitor mix lands on the output device. Any output with no entry is driven to silence.

Unlike `Patch`, this is exclusive on **one** side only: a physical output carries at
most one signal, but a bus may feed as many outputs as the operator wants (a Dante pair
plus a local headphone jack). Defaults to outputs 1-2, which is what the output callback
hardcoded before this existed, so an upgraded project sounds unchanged.

Editing is safe live and takes effect on the next audio callback block: the routing
reaches the callback as a pre-allocated, lock-free table indexed by output number, sized
at stream-build time from the device's real channel count. A patch saved against a
64-output interface and opened on a 2-output one silently ignores the outputs that don't
exist rather than routing past the end of the buffer.

### ActorLibrary / ActorProfile

`ActorLibrary` is `Vec<ActorEntry { id: ActorId, profile: ActorProfile }>` — the
show's cast, **each person held once**, exactly the library-plus-link shape
`MicInventory` + `Channel.mic_link` uses (§4.7). A channel points into it with
`actor_link: ActorId?`; UIs resolve that to a profile for display, and the server
resolves it *before* building a `ChannelSnapshot`, so what crosses the wire is the
rendered identity, never a library-local id a client has no table for. The library
itself is project-only state and is not wire-synced.

`ActorProfile` is `{ name, photo: Option<PathBuf /* copied into project dir */>,
role, pronouns?, notes: Vec<NotebookEntryId> }`. The timeline window header renders
photo + name + latest note. On the wire the photo is a `photo_id` plus an on-demand
image transfer, not the path (03 §3.2 "Actor photo transfer").

Assignment rules (rev. 2026-10-07: was "an actor holds at most one channel"): a
channel holds at most one actor (it is one field), but **an actor may be linked from
any number of channels** — a primary pack plus a backup, a dual-mic setup, a spare
that gets swapped in at intermission. Assigning an actor to a channel *adds* a link;
it never moves or clears the actor's other channels. Removing an actor from the
library clears every link pointing at it, so a channel can never hold a dangling id;
a link that somehow doesn't resolve renders as "no actor" rather than failing.

**Spare flag.** `Channel.spare` marks a linked channel as the actor's backup rather
than the one currently on stage. It is a label for operators, not a behaviour switch:
a spare channel is metered, alerted, recorded and monitored exactly like any other,
and is **not dimmed or de-emphasised** — a spare that develops a fault is precisely
the one the operator needs to see before it is swapped in. `spare` is meaningful only
while `actor_link` is set (clearing the link resets it to `false`), and nothing
enforces "exactly one primary": an actor with two non-spare channels is a valid dual
setup, and an actor with only spare channels is allowed (the primary is simply
unpatched today). Swapping primary and spare is a flip of the two `spare` flags, not a
re-link.

Where an actor's channels are listed together (Actor Library row, §5.11), non-spare
channels come first, then spares, each in channel-index order. Editing an actor
reaches every channel they are on, spares included. Notebook entries targeting the
`Actor` appear on all of that actor's channels' timelines; entries targeting a
`Channel` stay on that channel (so a note about one pack's battery doesn't read as a
note about the person).

Projects predating the library (which embedded an `ActorProfile` per channel) migrate
on load: each inline profile is folded into the library and replaced by a link, with
same-named profiles collapsing to one entry. Editing an actor therefore reaches every
channel they are on, which is the point — re-patching a performer to a different pack
is a one-field change, not a retype.

## 4.2 Mic Check

- States: `Unchecked` → `Checked { by: ClientName, at: SampleTime }`; a third state
  `Attention` marks "checked but has an issue".
- "Start mic check" resets all (or one group) to `Unchecked`; a progress bar shows
  checked/total. Any client with `mark` permission can check; state syncs live.
- History: last N mic-check sessions with timestamps land in the Notebook
  automatically ("Mic check complete 18/18 — 19:42:05").

## 4.3 Alerts

```rust
enum AlertKind { Peak, Fd, Silence, Battery, LowRf, Interference }

struct AlertThresholds {
    peak_dbfs: f32,        // default -1.0
    fd_score: u8,         // default 60
    silence_dbfs: f32,     // default -60.0
    silence_hold_s: u16,   // default 10   (silence must persist)
    battery_min: u8,       // default 20 %  (or bars, per receiver scale)
    rf_min_dbm: i16,       // default -85
}
```

- Evaluated on the server (alert engine on T3) against meter frames, FD scores, and
  telemetry. Hysteresis on every kind so alerts don't flap.
- **Interference** (rev. 2026-12-11) has no threshold: it is the bound receiver's own
  interference flag (`TelemetrySample::interference`, §4.5). It fires on the first
  `Some(true)` and clears once the receiver reports `Some(false)` for a short hold;
  `None` (the family doesn't report it) neither fires nor clears. Having no threshold,
  it never produces a dismissal-driven threshold suggestion
  ([08-fault-detection.md](08-fault-detection.md) §8.5). Like Battery/LowRf it carries
  `likely_cause: Unknown`, takes a badge rather than a card tint, and is silent by
  default.
- An `AlertEvent` carries kind, channel, sample-time, peak value, and auto-links the
  matching replay range (`at - 10 s .. at + 5 s`) — one tap in any UI jumps to replay.
- FD-family alerts also carry `likely_cause: Unknown | RfLink | Hardware`, set by the
  RF-correlation fusion in the alert engine (an FD event coincident with an RF dip on
  the bound receiver is an RF problem; the same event with solid RF is a mic-side
  hardware problem — see [08-fault-detection.md](08-fault-detection.md) §8.3). UIs
  render it as a badge.
- A separate non-urgent class, **advisories** — maintenance (fingerprint drift, 4.7)
  and gain (`env_ceiling`, TX limiter riding its ceiling) — never tints strips or
  plays sounds: it lands in the alerts panel and as an auto Notebook entry only.
- Lifecycle: `Active → Acked { by } | Dismissed { by } → Cleared`. **Ack** means "real,
  handled" — the row stays in the alert list with its Acked label until the condition
  clears. **Dismiss** means "not a real fault" — it acknowledges *and removes*: the row
  leaves the alert list immediately (rev. 2026-08-03; previously a dismissed row
  lingered until hysteresis cleared it). Both outcomes persist as labeled events for
  the labeling loop ([08-fault-detection.md](08-fault-detection.md) §8.5) — removal is
  a view rule, not a status change.
  **Per-location view settings** (rev. 2026-12-11): each location (the server's own
  window and every client) has its own per-kind **Alerts enabled** switch and
  **auto-clear age** (seconds, default 0 = never). The server evaluates and broadcasts
  every kind regardless of its own settings; each location hides the kinds it has
  switched off and shows an open alert older than its age as `Cleared` even if the
  condition persists. Both are view rules, like Dismiss's removal: the alert's real
  status is untouched, so it still clears only when the condition resolves and does
  not re-fire until it has resolved and re-triggered. Every location — the server
  included — keeps these, and each kind's sound, in its machine settings (01
  §Configuration & persistence), never in the show file; thresholds and per-group
  overrides, by contrast, are show data (they're tuned to the show's mics and cast,
  and group overrides reference the show's groups). The server's OSC alert tap (03 §3.8) is an
  output configured on the server, so it follows the server's own Alerts enabled.
  Active alerts tint the channel strip; the alert list is a shared, synced view.
  Optional sound + iOS local notification.

## 4.4 Snapshots

Scoped to a **group**. A snapshot stores, per member channel: name, actor binding,
alert overrides, mic-check reset policy, color, listen trim. Recall applies atomically
and writes a Notebook entry. (Audio/DSP has no state to snapshot in v1; this is
show-management state, e.g. "Act 1 cast" vs "Act 2 cast" on shared beltpacks.)

## 4.5 Telemetry binding (`mictrace-telemetry`)

```rust
trait ReceiverSource: Send {
    fn poll(&mut self) -> Vec<TelemetrySample>;   // called on T3 at 1–4 Hz
    fn describe(&self) -> SourceInfo;
}
struct TelemetrySample {
    receiver: ReceiverRef,          // (source_id, rx_channel)
    battery: Option<u8>,            // percent, normalized
    rf_a_dbm: Option<i16>, rf_b_dbm: Option<i16>,
    quality: Option<u8>,            // 0–5 normalized
    carrier: bool,
    interference: Option<bool>,     // receiver-flagged RF interference; None = not reported
}
```

`interference` is read, never polled: Shure ULX-D/QLX-D report `RF_INT_DET`
(`NONE`/`CRITICAL`) and Axient Digital `INTERFERENCE_STATUS` (`NONE`/`DETECTED`) in
the connect-time `GET 0 ALL` and push a `REP` whenever it changes. Sennheiser SSC
reports `None`; the mock source scripts it.

v1 implementations:

- **Shure** (`shure_slp.rs`): ASCII command protocol over TCP :2202 (ULX-D, QLX-D,
  AD/Axient) — `< GET … >` / `< REP … >` polling.
- **Sennheiser** (`sennheiser_ssc.rs`): SSC, JSON over UDP :45 (EW-DX, 6000 series).
- **Mock** (`mock.rs`): scripted values for dev/demo mode.

Every source is **read-only with respect to device state**: it may query and listen, but
never writes a setting to a receiver, on any code path. Receivers are routinely house or
rental gear the operator does not own, and any setting mictrace changed could be one
another control system on the same rack depends on. Anything a source needs must be
obtained by reading — polling if the protocol doesn't push it.

Binding UI maps `ReceiverRef → ChannelId`. Unbound channels simply have no
RF/battery/quality/interference series or alerts.

### 4.5.1 Source discovery

Receiver sources may be found by scanning the network instead of typed in by hand
(05 §5.9). Discovery is a **UI-time convenience that produces `TelemetrySourceConfig`
entries** — it introduces no new persisted entity and no new wire message. Scan results
live only in the Settings screen's transient state; nothing reaches the project file
until the operator checks a device and confirms.

Two mechanisms, both read-only with respect to device state — a scan never writes a
setting to a receiver, per §4.5's invariant:

- **Passive** (default, sends nothing): Shure devices announce themselves unprompted on
  UDP multicast `239.255.254.253:8427` roughly every 4 s, carrying a stable device id,
  device function, model/band string, and IP. Listening for one announce interval finds
  every Shure device on the link.
- **Active** (opt-in, off by default): a bounded-concurrency sweep of the selected
  interface's subnet for TCP :2202 (Shure) and UDP :45 (Sennheiser), for gear the
  multicast can't reach — a different VLAN, or a switch not forwarding the group. The
  UI must state that this sends packets to every host on the show network before it runs.

Either way, a candidate is **confirmed** by one read-only query on its own protocol
(Shure: `< GET 0 ALL >`) to establish model, firmware, channel count, and per-channel
names. Channel count is taken from that reply, never inferred from the announce alone.

`source_id` for a discovered source is derived from the device's own stable hardware
identity (Shure: its announce `cid`), **not** from `host:port` — an operator's DHCP
lease change must not orphan every binding in the show file. Manually-added sources
keep whatever `source_id` they were created with; ids are never rewritten in place.

Scanning is server-mode only. It is not exposed over the client protocol in v1.

## 4.6 Persistence & sync rules

- **Server**: project autosaved to SQLite (2 s debounce) + `.bak` rotation; actor
  photos live beside it in the project directory. Replay rings are RAM-only and never
  persisted (02 §2.3).
- A saved show is a **folder**, not a loose file — named for whatever the operator
  typed into the save dialog, and holding the `.mictrace`, its `.bak`, and `actors/`:

  ```text
  Tuesday Rehearsal/
    Tuesday Rehearsal.mictrace
    Tuesday Rehearsal.mictrace.bak
    actors/                          headshot uploads
  ```

  Because photos are stored relative to the show file's own directory, the bundle is
  what makes a show portable in one piece: copy the folder and every headshot goes
  with it. Without it, `actors/` and the `.bak` land as loose siblings in whatever
  directory was picked. `actors/` is created with the bundle, so the shape is the same
  before any headshot exists. Re-saving over an existing show writes into its folder
  rather than nesting a second one.
- A brand-new show starts from a copy of this machine's new-show starting point when
  one exists (01 §Configuration & persistence, 05 §5.1); opening a show file never
  consults it.
- **Clients**: no show file. Only machine settings persist (01 §Configuration &
  persistence: known servers/auto-connect, view settings, output device) plus window
  layout. On reconnect
  the `StateSnapshot` is authoritative; local optimistic edits (a mic-check tap made
  while offline) are dropped, not merged — simplicity beats CRDTs at this scale.
- Every mutation flows: client `Command` → server validates permission → applies →
  broadcasts `StateDelta`. The server's own UI uses the identical command path.

## 4.7 Mic inventory & health fingerprints

Slow failures (capsule aging, resonance drift, oxidation — see
[08-fault-detection.md](08-fault-detection.md) §8.4) are only visible as trends across
shows, and they belong to the _physical mic_, not the channel it happens to be patched
to tonight. Hence:

```rust
struct MicAsset {
    id: MicAssetId,
    label: String,            // "H-14", asset tag, serial — whatever the shop uses
    kind: String,             // free text: "DPA 4061", "TA4F lav", …
    notes: Vec<NotebookEntryId>,
    fingerprint: Vec<ShowFingerprint>,   // one entry per show, rolling window
}

struct ShowFingerprint {
    date: Date,
    spectral_tilt: f32,       // long-averaged 2-band ratio during qualified audio
    hf_ratio: f32,
    noise_floor_dbfs: f32,    // RMS during carrier-present silence
    rel_sensitivity_db: f32,  // vs. the cast median that show (gain-structure-proof)
    clicks_per_hour: f32,
    qualified_secs: u32,      // how much audio actually met the accumulation gate
}
```

- Channels link via `mic_link: MicAssetId?`; unlinked channels simply accrue no
  fingerprint. Swapping a mic mid-show is a one-field edit (and auto-notes it).
- Fingerprints accumulate only during **qualified audio**: RMS above the noise floor,
  carrier present, no active FD event — so silence and faults don't pollute baselines.
- Drift detection (EWMA + CUSUM per stat) runs on the server at show end / project
  save and raises maintenance advisories (4.3).
- Marked incidents count too: N `MarkedEvent`s resolving to one asset within a window
  (default 3 within 14 days, configurable) raises the same advisory — repeat offenders
  surface even when each individual incident looked minor.
- The inventory persists in the project file like everything else; a mic asset's
  fingerprint history is small (one struct per show).

## 4.8 Marked events (manual fault labels)

The tech hears something the detector missed and marks it — the false-negative label
the detector can never produce about itself. Created from the Timeline window
(drag-select → **Mark as fault**) by anyone with `mark` permission.

```rust
struct MarkedEvent {
    id: MarkedEventId,
    channel: ChannelId,
    mic: Option<MicAssetId>,   // resolved from the channel's mic_link AT MARK TIME,
                               // so later re-patching never rewrites history
    range: SampleRange,        // absolute sample time — replay lookup is exact
    class: Option<FaultClass>, // taxonomy class from 08 §8.1, or None ("just bad")
    features: FeatureSlice,    // copy of the 1 Hz feature/telemetry series over the
                               // range — replay rings are transient, marks are not
    author: ClientName,
    at: SampleTime,
    note: Option<NotebookEntryId>,
}
```

- The embedded `features` copy is deliberate: the replay ring holding the audio is
  gone hours later, but the mark must still be reviewable (and exportable as a
  Stream B fixture) weeks later. Audio export is only possible while the range is
  still inside the replay window.
- Consumers: mic-asset incident advisories (4.7), per-channel threshold suggestions,
  and the local labeled dataset / contribution pipeline
  ([08-fault-detection.md](08-fault-detection.md) §8.5–8.6).
- **v1 never retrains anything from marks** — they feed statistics and accumulate as
  training data; a model that learns from them is post-v1 (08 §8.5).

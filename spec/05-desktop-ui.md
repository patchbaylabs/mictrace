# 05 — Desktop UI (`mictrace-desktop`, egui)

One binary, two modes chosen at launch (or via `--server` / `--connect <host>`):
**Server** (embeds capture + engine + QUIC server) and **Client** (connects out).
The UI is identical in both; in client mode, engine-fed views render network frames.

Design language: dark theme default (booth-friendly), high-contrast meters, hit
targets ≥ 32 px (techs wear gloves, use touchscreens), every action reachable by
keyboard.

## 5.1 Window map

```
Start Screen           (full-window takeover every launch opens on: recent shows, new show; §5.14)
Setup Wizard           (full-window takeover reached from the Start Screen or Window menu; §5.13)
Main Window
 ├─ Channel Grid (primary view)
 ├─ Sidebar: Alerts (badge count)
 └─ Transport strip: listen mode, replay scrubber, output device, LTC mini-display
Groups Window          (own window, not docked — create/rename/color/reorder, per-group snapshots)
Notebook Window        (own window, not docked — reverse-chronological entries, filters, composer)
Timeline Window        (per channel, at most one open at a time)
Big LTC Window         (borderless, resizable to projector-size)
Mic Check Overlay      (modal mode over the grid)
Actor Library          (the show's cast — add/edit actors, assign them to channels; §5.11)
Settings               (device, patch editor, network, alerts, telemetry sources)
Diagnostics            (xruns, tick load, client list, log ring, mDNS announce status)
Connect                (mDNS browse + manual host:port, client-mode connect — 03 §3.1, M4.4)
Contribute             (consent-gated *.mtfixture export — 08 §8.6; opened from an alert
                        row or a mark row in the alerts panel)
```

Reached from the menu bar's **Show** menu (Patch Editor, Actors, Groups, then Notebook
below a separator — the show's own content; the first three are server-mode only,
disabled rather than hidden in client mode) and **Window** menu (Connect, Diagnostics —
session/system surfaces, never mode-gated). The **File** menu (New, Open, Save, Save
As, then **Save as starting point** and **Clear starting point**) is likewise disabled
in client mode: the show file belongs to the server, a
client's state only mirrors it, and a client's per-location settings must never be
written into one (04 §4.3). The app menu (About, Settings…, Quit) stays live in both
modes — Settings hides its own server-only parts (§5.9): macOS gets a native (`muda`) menu bar,
other platforms an in-window egui fallback carrying the same items. Groups and Notebook
each open as their own OS window (a deferred viewport, same shape as Actor Library)
rather than a docked sidebar tab — only Alerts stays docked in the sidebar. Settings is
the one exception — it stays a toolbar control (the ⚙ cog, beside Alerts) rather than a menu
item, since device swaps and alert-threshold tweaks happen mid-show as often as the
transport controls next to it, unlike the other six. macOS additionally carries
**Settings… (⌘,)** in the app menu, the platform-conventional home for it — an *open*,
not a toggle, unlike the Show/Window items; the cog and the window's close button are
what close it. Other platforms have no app menu to put it in and get the cog only.

**Contribute** has no menu entry at all — it opens only from a `[Contribute…]` click and
closes when it's done. It gets its own window rather than being an inline modal in the
Main Window, which is a deliberate exception to the "small dialogs stay inline" rule
above: it is a multi-stage consent form whose listen-through drives replay of the exact
clip, which the technician follows in that channel's Timeline Window — itself a separate
window. Inline, the consent gate sat *behind* the window being watched, and on a second
display potentially on another screen entirely. A consent gate that can be missed is
worse than one that is merely inconvenient, so this dialog goes where the work is.

Launch opens on the Start Screen (§5.14), in place of the Main Window, rather than
silently reopening the last show. Its new-show and **Connect to a server…** buttons lead
into the Setup Wizard; the wizard is also reachable like the app menu's Settings item:
a plain, non-toggling **Setup wizard…** entry in the Window menu, which always
(re)starts the flow at Welcome rather than reopening wherever an earlier run left off.

**New-show starting point** (01 §Configuration & persistence, rev. 2026-12-15). File →
**Save as starting point** stores the live show's card count, input and output patch,
LTC designation, telemetry sources and bindings as this machine's template (nothing
else: no names, actors, groups, thresholds or notebook), replacing any earlier one,
with a brief snackbar and without marking the show dirty. **Clear starting point** is
enabled only while one exists. A new show starts from a copy of it when it exists —
File → New and the Start Screen's New show (§5.14), and therefore the setup wizard's Server
flow (§5.13) — and from the stock default (OS-default-device 1:1 patch, no telemetry)
otherwise. Patch entries pointing past the current device's inputs are kept, as when a
show opens on a smaller interface: those cards read silence until the device has the
input, and are marked meanwhile: the grid card shows "NO INPUT n" (§5.2) and the Patch
Editor flags the row "Input n (not on this device)" in the advisory amber, with its
"Fill down" disabled. Opening an existing show never applies it.

## 5.2 Channel Grid

The heart of the app and the launch view: a responsive grid of **channel cards**,
1–128, **actor-first** — techs think "Anna's mic", not "input 37". Sized to fit
(4 zoom levels: micro = meter + name only … large = full card).

Full card contents:

```
┌────────────────────────────┐ ← Headshot/image fills entire card
│ ANNA — Lav 12        ● 12 ▌│ ← actor name (or role) + channel name
│                           ▌│ ← group color edge
│                           ▌│
│ ▐▐▐▐▐▐▐▍  -18.2   ▲ -6.1   │ ← live RMS bar, value, peak-hold
│ ▁▂▄▆▄▂▁▁▁▃▅▂▁▁▁▂▄▂▁▁▄▆▄▂▁  │ ← half-waveform: last ~60 s, flat when silent
│ RF A ▂▄▆  B ▂▃▁   A◯ B⬤   │ ← RF level per antenna + which one is active
│ 🔋 74%   FD ▁▁▂▁▆▁        │ ← battery, FD sparkline
└────────────────────────────┘
```

**Unpatched marker** (rev. 2026-12-15): a card with no patch entry (04 §Patch) shows
"UNPATCHED" in faint text on its meter track instead of an empty meter, in server and
client mode alike (clients get the patch in the state snapshot). It is a display
state, not an alert: no alert tint, no sound, nothing in the alert list. A card the
operator leaves unpatched on purpose is never silently re-patched later; the marker is
how it stays visible.

**No-input marker** (rev. 2026-12-16): a card patched to a device input the interface
doesn't have (a show or starting point from a 128-input rig opened on a 64-input one)
reads silence like an unpatched card, so it shows "NO INPUT n" (n is the 1-indexed
input) on the same meter track, in the advisory amber instead of faint text, on the
same terms: a display state, not an alert, with no tint, sound or alert-list entry and
no layout change. "Has the input" means the open stream's input count while audio runs,
else the selected input device's channel count. In client mode only the unpatched state
is detectable: the protocol doesn't carry the server's input count and the client's own
audio device says nothing about the server's interface, so a client shows such a card
as patched.

**Card telemetry strip: one layout per receiver family.** The strip is one row and
~100 px wide at Normal zoom, so it can't carry every field every family might report —
and it must not draw a field a family doesn't really have. Contents are therefore
chosen by a per-family *profile*, not by which fields happen to be populated:

| Profile | Families | Strip contents |
|---|---|---|
| `UlxdQlxd` | Shure ULX-D, QLX-D | RF · diversity antenna `A◯ B⬤` · battery |
| `Axient` | Shure Axient Digital | RF A/B · quality `●●●●○` · diversity antenna · battery |
| `RfAndBattery` | Shure SLX-D, Sennheiser EW-DX / D6000, anything uncaptured | RF · battery |
| `Mock` | scripted demo source | RF · quality · battery |

Quality is the field this exists for. ULX-D/QLX-D and SLX-D report no quality property
at all, so the value mictrace holds for them is derived from the same dBm the RF bar
already shows, using the reference implementation's own 5-bar RF thresholds — drawing
it would be the same number twice. Axient Digital *does* measure quality (0–5, in a
`SAMPLE` frame, so only when some other control system has push metering enabled), so
its profile keeps the dots. ULX-D spends that space on the diversity antenna instead:
`A◯ B⬤`, filled = the antenna currently carrying the transmitter, which ULX-D reports
directly (`RF_ANTENNA`, §4.5) and which Axient reports too.

`quality` remains part of the data model on every family and still feeds §8.3's
RF-correlation fusion — what a profile draws never changes what alerts see.

A new receiver family gets a profile once there is a capture proving what it reports;
until then it takes `RfAndBattery`, which draws only what every receiver has.

Sampled at the RF poll cadence (1 Hz), far slower than a receiver actually switches
antennas, so the indicator answers "which antenna is carrying this pack" rather than
tracing every flip.

- **Header**: the assigned actor's **name** leads, joined to the channel's own name
  — "Anna Reyes — Lav 12". A grid-wide toggle in the Actor Library (§5.11) switches
  that lead to the actor's **role** instead ("Lead — Lav 12") for shows whose
  operator thinks in parts rather than people. It falls back down a chain rather than
  ever rendering blank: the chosen field, then the other one if that actor left it
  empty, then the **channel index** for a channel with no actor at all — which is
  exactly what every card showed before a cast existed. The index stays reachable as
  the header's hover tooltip in every case, since it's still how a tech finds the
  strip on the console.
- **Headshot** comes from the actor the channel is linked to
  ([04-data-model.md](04-data-model.md) §4.1's `actor_link` → `ActorLibrary`).
  Actors are created, edited and cast in the **Actor Library** (§5.11); a card
  context menu → "Edit actor…" opens it focused on that channel (on a client, which
  has no library, that menu item opens a per-channel edit dialog instead and the
  server folds the result into its library). So a card reads as two joined halves:
  the **actor's name** from the library, the **channel's name** from the patch
  editor. Channels without an actor show an initials placeholder. In client mode the
  headshot is fetched from the server on first sight (03 §3.2 "Actor photo transfer"),
  so a client card shows the initials placeholder only until the image arrives. This is an overlay
  on the entire card that has a global adjustable opacity
- **Card photo style** (global appearance setting): **thumbnail** (default, as
  drawn above) or **full-bleed** — the headshot fills the whole card and every
  metric paints on top. Full-bleed rules: opacity/dim is one _global_ slider (never
  per-card, so the grid stays uniformly scannable); a dark scrim gradient sits
  between photo and content, strongest behind the meter/waveform/telemetry rows, so
  metric contrast is guaranteed regardless of photo brightness; alert tints
  composite _above_ the photo so a red flash reads over any image. Micro zoom drops
  the photo either way. (egui: Painter draws the texture alpha-tinted, then widgets
  on top — no extra machinery.)
- **Half-waveform**: a unipolar envelope — the top half of a waveform, baseline at
  the bottom — rendered from the decimator's min/max pairs as
  `max(|min|, |max|)` per column (a UI rendering choice; no engine change). It reads
  at a glance — flat line = silence, spikes = program — without the visual noise of
  a mirrored waveform at card size. Window ≈ last 60 s, re-decimated UI-side to the
  card's pixel width.
- **Client-mode card parity**: a client's card renders the same rows the server's
  does, from network frames — meters from `MeterBatch`, the half-waveform from
  `WAVEFORM` datagrams (03 §3.2, quantized columns), the FD sparkline from
  `TimelineBatch`. Every history row plots on a **fixed, index-aligned time
  window** identical to server mode's (waveform ≈ 60 s, FD = the timeline window):
  points/columns are placed by their absolute decimator index, and positions not
  (yet) received — a young connection, a lost datagram — read as silence/score 0.
  Never compact received points to the plot width: stretching whatever has arrived
  across the full row makes the same signal draw at a different time scale than
  the server shows, which misreads at a glance (a card must look the same on every
  screen in the booth). Staleness dims the row (same > 1 s-behind-server-clock
  rule as the meter bar).
- **Client-mode "audio not running" state**: a client can be connected, paired and
  browsing the show while the server's audio is stopped (`Welcome.audio_running` is
  false, 03 §3.3). The grid then shows a banner "audio not running on server", cards
  render empty meters and no history rows **without any error styling** (this is a
  normal state, not a fault: no stale-dimming, no red), and the session-bound controls
  — Solo/listen, the transport strip and Timeline scrub, Replay export, Mark, alert
  Ack/Dismiss — are disabled. Controls for state that lives outside the audio session
  (channel and actor edits, mic check, notes, groups) stay enabled. The connection,
  pairing and listen selection survive a stop/start cycle (03 §3.7): when the next
  `Welcome` with `audio_running` true arrives the client re-seeds from it and the
  banner clears on its own, with no operator action.
- **Client-mode interaction parity (TODO M4.13)**: the moded Solo toggle, count
  badge, `S`/`⇧S` bindings, first-click-exclusive-then-additive semantics,
  double-click revert, and the disarmed-click/double-click → Timeline Window
  behaviors above apply **identically in client mode** — the only difference is
  where the selection lands: every selection mutation (card click, keyboard,
  scrub-click pairing) flows through one mode-aware chokepoint that writes the
  engine's `SharedSelection` in server mode and sends `Command::Listen` in client
  mode. There must be no path that mutates the local selection without
  transmitting it in client mode (keyboard commands silently diverging from what
  the server hears is exactly the failure this rule exists to prevent).
- Colors: group color on the edge + name chip; alert states tint the whole card
  (peak = red flash, FD = amber, silence = blue-grey, battery/RF/interference = badge
  icons).
- **Card clicks are moded by a global Solo toggle** (lives in the transport strip,
  keyboard `S`) — there is no per-card solo button:
  - **Solo mode armed**: a single click on a card toggles that channel in the
    listen selection, drawn as a bright accent **highlight ring** around every
    solo'd card so the current listen set is legible across the whole grid at a
    glance. Clicking several cards builds a multi-listen sum (02 §monitor mix);
    clicking a solo'd card drops it back out. First click after arming replaces
    the selection (exclusive); subsequent clicks are additive toggles.
  - **The ring colour is a function of what the operator hears, never of how
    they got there**: amber (the armed/listening accent) means this channel is
    the *whole* selection, the second listen colour means it is one member of a
    sum. A selection that is down to one channel at unity gain is a solo and
    must paint amber — whether the operator arrived there by a first armed
    click, by the keyboard, from an alert jump, or by whittling a multi-listen
    mix back down one card at a time. Identical audio may not paint two
    different rings; a lone member at a *non-unity* trim is not unity-gain
    listen and keeps the sum colour.
  - **Solo mode off**: a single click on a card opens that channel's **Timeline
    Window** (5.3) — the replay buffer; rewind, playback, scrub, export live
    there. Clicks are "inspect", not "listen". Only one Timeline Window may be
    open at a time — clicking a different card's channel closes whichever one
    is already open and opens the new one in its place, rather than stacking
    a second window (cost: each is a live deferred viewport; intent: clicking
    another channel means the operator is done inspecting the last one).
  - **Double-click always opens the Timeline Window**, even while solo mode is
    armed — an escape hatch so the operator never has to disarm just to inspect
    a channel mid-listen. Same single-window rule applies.
  - The listen selection **persists when solo mode is toggled off** — the mode
    changes what clicks do, never what you hear. While solos are active the
    Solo toggle shows a count badge; ⌥-click the toggle (or `⇧S`) clears all
    solos.
  - **Vol slider** (toolbar, beside Clear solo, both modes): the monitor volume of
    02 §2.8, −24…+30 dB, 0 dB default, double-click resets to 0 dB. Local to this
    machine's listening; not saved with the show.
  - Armed state must be unmistakable (toggle lit amber, cursor/grid affordance):
    in a live-show context, an armed mode changes what a stray click does to the
    operator's ears.
- **OSC focus pin** (03 §3.8): an incoming `FocusChannel` delta — a show-control
  tool's "look at this channel" gesture, e.g. the A1 flagging a channel from
  the console side — flashes that card and holds a pin until
  superseded by the next focus or dismissed by clicking it. The pin uses a distinct
  color family from solo's amber accent ring so "attention" is never confusable
  with "audible": it is display-only, never touching the listen selection or what
  the operator hears.
- Drag to reorder within a group; layout persists in the project.

## 5.3 Timeline Window (per channel)

The channel detail view, opened by clicking a grid card (solo mode off) or
double-clicking one (any mode) — see 5.2. This is where rewind, playback,
scrubbing, marking, and export happen.

Header: actor photo, name, role, mic-check state, latest note, [Add note] button, and
a **mic-asset chip** (e.g. "H-14") when the channel has a `mic_link` — clicking it
opens the asset's history view: fingerprint trend graphs, marked-incident list, and
any open advisories.

Body: stacked, time-aligned lanes over the last **5 minutes**, right edge = now:

1. **Audio level** — min/max waveform from decimated series, with event markers
   pinned: every alert for the channel (cleared ones stay, dimmed) hangs from the top
   edge as a flag coloured by likely cause, every marked fault rises from the bottom
   edge, and a faint guide line carries each down through the waveform. Markers sit at
   the instant the event happened; hover shows kind, cause and age, click solos the
   channel and jumps the cursor to the event's replay lead-in.
2. **FD score** — 0–100 area chart with the threshold line.
3. **RF A / RF B** — two overlaid lines (dBm) over a −120..−20 scale, with the
   channel's `rf_min_dbm` drawn as a threshold rule (same treatment as lane 2's),
   plus quality as a **heat ribbon along the lane's bottom edge**. (The *card* strip
   drops the quality dots — see the note below — but the timeline lane keeps quality,
   where reading it against two dBm lines reads as correlation rather than as the
   same number twice.)

   Quality is a ribbon rather than the full-lane background this section originally
   specified: a background heat strip assumes quality is quiet, and it isn't — a
   healthy channel washed the entire lane in the strip's brightest colour and buried
   the two dBm lines it was supposed to sit behind. The ribbon keeps the correlation
   reading (same lane, same time axis, directly under the traces) while giving the
   two series disjoint space. Its colour ramp is **problem-forward**: a full-quality
   reading is quiet and only degradation gains visual weight, so the operator's eye
   is drawn to dropouts rather than to health.

Interactions: hover = crosshair with values at that instant; click = set replay cursor
and start replaying that channel from that moment (transport strip shows replay state);
drag-select = **export range to WAV** or **Mark as fault** — the mark action pops a
fault-class picker (taxonomy from [08-fault-detection.md](08-fault-detection.md) §8.1,
plus "unclassified") and an optional note, creating a `MarkedEvent`
([04-data-model.md](04-data-model.md) §4.8).

There is deliberately **no [Contribute…] here**. Contribution is an alerts-panel action
(§5.8): a fault FD never fired on gets marked here first, and that mark's row in the
panel's Marks section is where it is contributed from
([08-fault-detection.md](08-fault-detection.md) §8.6). One extra click buys a single
place to contribute from, and a local labeled record the tech keeps either way — which
a contribute-the-raw-selection path never left behind.

### Pausing the ring

⏸ in a Timeline Window **freezes that channel's replay ring**, not just the replay
cursor. Pausing the cursor alone leaves the ring rolling underneath, so a range being
annotated silently ages out of the 300 s window while the technician works on it —
which is precisely the workflow marking a fault for contribution depends on.

The ring itself never stops: it feeds fault detection, alerts, meters and every other
channel, so halting the writer would starve all of them. Instead the channel's whole
readable window is copied once into an immutable snapshot, and replay playback,
drag-select and "Create mark" all read that snapshot until it's released.

Freezing has to cover **both** the coordinates and the picture:

- Every measurement in the window counts backwards from the clip's fixed end instead of
  the advancing live edge, which is what keeps a dragged range pointing at the same
  audio a minute later.
- The lanes' own data is snapshotted at the same instant. The level and FD lanes read
  decimator history that the engine keeps filling regardless of the transport, and the
  RF lane positions samples as "elapsed behind now" — so pinning the coordinates alone
  left all three still scrolling under a paused cursor. The held lane data is painted
  verbatim, against a pinned clock, until release.
- The playhead and the REPLAY readout are re-derived against the pinned edge too. Both
  express the cursor as "how far behind the live edge" it sits, so measured against the
  advancing edge they drift steadily leftward while frozen even though the cursor sample
  never moves — which defeats the point, since pinpointing the fault against a held
  picture is exactly what the playhead is for while paused.

⏸ from LIVE enters replay paused at the live edge ("freeze now", [02-audio-engine.md](02-audio-engine.md) §2.3),
so the playhead sits at the right edge of the held window and the held audio extends
left from there. Scrubbing while frozen moves it within the clip and it stays put.

- **Scope**: one channel — the Timeline Window is per-channel, and a second freeze
  releases the first, so the cost is bounded at one snapshot (28.8 MB at 48 kHz/300 s,
  [01-architecture.md](01-architecture.md) §memory budget) regardless of how many
  windows have been opened. Every other channel keeps running live; FD and alerts are
  untouched.
- **Release**: ▶, LIVE, or closing the window. LIVE in particular must release — snapping
  to the live edge with a frozen ring still pinned would play held audio labelled LIVE.
- **Indicator**: the window shows `⏸ RING PAUSED — Ns held` beside the transport
  readout, since "the lanes stopped moving" is otherwise the only cue.
- Not key-bound: `P` stays a pure transport toggle, since freezing pins tens of MB and
  shouldn't happen from a keystroke aimed at the main transport.

### The focused Timeline is exclusively audible

Focusing a Timeline Window solos its channel; returning to the main window (or any
other) restores whatever was solo'd before. The Timeline is where a technician goes to
listen to *one* channel closely — scrub it, hear the fault, snip it out for a fixture —
and hearing three other soloed channels over the top defeats that. Anything that steals
the selection while a Timeline is focused (an alert row's "▶ replay", a card click) is
taken back on the next frame.

Focus is a **sticky** state reported by the Timeline viewport on both edges, plus the
main window's own focus as the authoritative release signal. A deferred viewport
repaints independently of the main window, so most main-window frames carry no fresh
report from it — treating "no report this frame" as "unfocused" makes the grid's solo
state flicker every frame and destroys the parked selection on the first flip.

**Client mode (TODO M4.14–M4.15)**: the Timeline Window opens and behaves
identically on a client. Data sources swap, behavior doesn't: lanes render from the
network history rings (waveform columns + 1 Hz points, sized to
`Event::ReplayConfig`'s `window_secs` and backfilled on connect per 03 §3.2's
`HistoryBackfill`, so a late joiner sees the full window immediately); alert/mark
markers join from the state mirror; the scrub click sends the same solo-then-seek
pairing over the wire (`Command::Listen` + `Command::Transport(Seek)`), and replay
audio arrives on the ordinary listen stream (03 §3.2 "Per-client replay
transport"); the transport strip renders from the client's local `Transport`
mirror against the estimated server clock. Drag-select Mark sends
`Command::MarkFault` (mark permission, deny toast on refusal); drag-select Export
pulls the range via `Command::RequestReplay` and writes the WAV locally. Marked events render as their own
markers alongside alert markers; both are clickable and jump the cursor (server mode too). Neither offers
[Contribute…] — that lives on the alerts panel's alert and mark rows (§5.8), which is
also server-mode only.

## 5.4 Instant Replay transport

Always-visible strip: `[SOLO ◉ 3] [LIVE ●] [⏪10 s] [⏯] [cursor time -02:31.4]
[scrub bar 5 min] [export]`. The SOLO toggle arms grid solo mode (5.2) and shows
the active-solo count. Replay applies to the current listen selection; hitting
LIVE snaps back.
While in replay, the grid keeps showing _live_ meters (you must never lose sight of
now) — only the audio you hear is historical, and the strip is prominently amber.
A live-cue readout (03 §3.8): the most recent `/mictrace/cue` name, rendered mini
beside the LTC readout, dimmed once stale (> 2 min since the last `CueFired`) — the
A2 always knows what cue is live without looking at the A1's desk.

## 5.5 Big LTC Window

- Giant seven-segment-style `HH:MM:SS:FF` + fps/DF badge, lock indicator; freewheel
  shows dimmed digits + "FREE" and the age of last lock.
- Also rendered mini in the transport strip. (Rev. 2026-07-30: the original "and
  on the LTC source channel's card" no longer applies in general — the source is
  designated at the *device input* level (02 §2.6) and the recommended designation
  leaves that input unpatched, so there is usually no card to host it.)
- Font scales to window; black background; optional always-on-top.

## 5.6 Mic Check mode

Entering mic check dims non-essential chrome and turns every card into a big
tri-state button (Unchecked / Checked / Attention). Header: progress `14/18`,
[Reset all], [Reset group ▾], [Done]. Keyboard: arrows move focus, space = check,
`a` = attention. All state syncs live to every client — two people can split the
stage and check in parallel.

## 5.7 Notebook

Own window (§5.1), not a docked sidebar tab. Reverse-chronological entries, each tagged to Show, Channel,
or Actor; filter chips by tag. Entry composer: target picker + text, ⌘↵ saves.
Auto-entries (mic-check sessions, snapshot recalls, alert acks, OSC cue/note
annotations from show-control tools — 03 §3.8) render in a muted
style, distinguishable from human notes. Search box filters live.

## 5.8 Alerts panel

Sidebar tab with badge count. Rows: kind icon, channel, age, peak value,
`likely_cause` badge, [▶ replay] [ack] [dismiss]. Ack keeps the row listed (labeled
Acked) until the condition clears; Dismiss acknowledges and removes the row from the
pane immediately (rev. 2026-08-03, 04 §4.3's lifecycle note — the `Dismissed` event
itself persists for the labeling loop). "Ack all" and "Dismiss all", each with
confirm; "Dismiss all" counts every open alert as a false positive (08 §8.5). Alert sound
configurable per kind (off / soft / loud) — sounds play locally on each location so
the booth can be loud while the mix position stays silent — is set from
Settings→Alerts (§5.9), not from this panel.

An `AlertKind::Fd` row additionally shows its event capture buffer's status
("capture 12.3 s" / "capture 65 s ⏹ truncated") and **[Export WAV]** / **[Discard
capture]** actions for as long as a capture is open for it — including a `Cleared`
row, which keeps its row for exactly this reason instead of disappearing the moment
the alert clears (see [08-fault-detection.md](08-fault-detection.md) §8.10 for the
buffer's lifecycle and bound).

Alert detail view shows the rule-table diagnosis text and offers **[Contribute…]**,
which opens the consent-gated fixture-export dialog (feature-only by default,
listen-through + rights affirmation to include audio) — see
[08-fault-detection.md](08-fault-detection.md) §8.6. It only ever writes an
`*.mtfixture` file to disk.

Below the alert rows, a **Marks** section lists the session's `MarkedEvent`s
([04-data-model.md](04-data-model.md) §4.8) — channel, fault class, age — each with its
own **[Contribute…]**. These two rows are the *only* places contribution starts: a fault
FD never fired on is drag-selected and marked in the Timeline Window (§5.3) and then
contributed from its row here, so every contributed clip also leaves a local labeled
record behind. Both are server-mode only (Stream A needs the local replay store).

## 5.9 Settings

**Client mode** shows only what a client actually uses. Anything that configures this
machine's own server or capture — neither runs in client mode — is hidden rather
than shown as inert controls: the Network and Telemetry sections leave the rail
entirely (a selection left on one falls back to the default section), and Audio and
Alerts shrink to their per-location parts, as noted on each bullet below.
Connecting and disconnecting live in the Connect window (§5.1, Window menu, never
mode-gated), not here, so they're unaffected.

**Where each setting lives** (rev. 2026-12-11, 01 §Configuration & persistence):
Appearance, the Audio device/buffer/startup controls, Network (including the OSC
bridge and paired clients) and the Alerts per-location switches/sounds/auto-clear are
**machine settings** — they write through to `settings.db` as they're changed, in
both modes, and never mark the show dirty. Card count, the patch editor, LTC,
alert thresholds and group overrides, and Telemetry are **show** data, saved with
the show file — which is why every one of them is server-mode only or hidden in
client mode. So a client never has anything to Save, consistent with the File menu
being disabled there (§5.1).

- **Appearance**: card photo style (thumbnail / full-bleed) + global photo opacity,
  grid zoom default.
- **Audio**: independent input and output device pickers (any pairing, e.g. Dante VSC
  in / headphone jack out); output choices are constrained to the input's sample rate,
  with mismatched devices shown greyed-out with the reason. Buffer size, measured
  round-trip display, clock-slip counter. A **card count** ("one per input", or
  N cards) so a big interface doesn't force 128 channel cards on screen. It limits
  *cards*, not inputs: the Patch Editor always offers every input the device has (also
  while audio is stopped), so any input can be assigned to any card — with an **Apply**
  button that resizes the channel grid immediately. Applying must not require starting
  or restarting audio: choosing the right count is trial-and-error against what the
  grid actually looks like, and a resize must preserve every channel's name, actor,
  mic link and mic-check state, since an operator will do it repeatedly while setting
  up. *Client mode*: the output device picker only — it's where the client plays the
  listen mix it receives (no sample-rate constraint: the stream's rate is the
  server's), and a change takes effect on the next connect. Input device, startup,
  buffer size and card count configure local capture and are hidden; the grid mirrors
  the server's card count.
- **Patch editor**: two tabs, **Input patch** and **Output patch**. Both scroll
  independently of the window — at 128 channels, or on a 64-output Dante card, the
  grid must never require resizing the window to reach the bottom of it.
  - *Input patch*: device inputs ↔ channels, with sequential bulk tools (rev.
    2026-12-15). A **Start at input N** field (1-indexed, clamped to the device's
    inputs) plus **Fill from card 1** patches every card in order from input N, so
    wireless mics on inputs 81-100 are card 1 ← 81, card 2 ← 82, and so on; starting at
    1 is the plain 1:1 patch. Each patched row has a **Fill down** button that patches
    the cards below it to the inputs after its own. Fills stop at the device's last
    input and leave remaining cards as they were. Cards added later (a larger card
    count, a bigger device) continue the sequence from the last patched card rather
    than restarting at input 1; only the newly added cards are patched, never a card
    that already existed (rev. 2026-12-15).
  - *Output patch*: where the stereo monitor mix lands on the output device (04
    §4.1). One row per physical output, each carrying monitor L, monitor R, or
    silence, plus an "outputs 1-2" shortcut for the conventional pair. Enumerating
    *outputs* rather than buses is what lets one bus feed several destinations — a
    Dante pair to the booth and a local headphone jack at once — while keeping each
    physical output unambiguous. Re-routing applies live, without restarting the
    audio stream: on the interfaces this tool is used with (Dante cards, DVS)
    outputs 1-2 are usually already spoken for, so finding the right pair is
    trial-and-error an operator should be able to do while listening.
    Like the Input tab, it offers every output of the selected output device while
    audio is stopped, and what is set then is what the stream opens with (rev.
    2026-12-15).
  - *LTC section* (rev. 2026-07-30, below both tabs — designating timecode is
    something an operator does while patching, same rationale as channel naming
    living here): a source picker over the capture device's raw inputs ("None"
    default — a *device input*, not a channel, 02 §2.6 / 04 §4.1), a frame-rate
    override select (Auto default, 24 / 25 / 29.97 DF / 30), and a live status
    readout (timecode, detected rate, LOCK/FREE/no-signal) formatted identically
    to the transport strip's mini readout. Designating an input that's also
    patched to a channel shows a warning nudge, not an error. Edits apply live
    to a running session, like the patch itself.
- **Network** (server mode only — everything in it configures this machine's own
  server, which client mode stops): server name, port, a "Listen on" interface picker (03 §3.1: an "All
  interfaces" toggle, on by default, that when unchecked reveals a checkbox per
  network interface — checking one or more restricts the QUIC server to binding just
  those), an **OSC bridge** sub-section (03 §3.8: enable toggle, port, optional
  source-IP allowlist, and the outbound alert-target list; the bridge is off until
  explicitly enabled), and an explicit **Apply** that restarts the server
  (03 §3.1) when port, interfaces or OSC settings changed: connected clients drop
  and reconnect through the normal reconnect path, and a bind failure is shown next
  to the button and never touches audio. The server itself runs from app launch
  rather than from Start audio, so none of these require audio to be stopped or
  started. Paired clients list (name,
  kind, fingerprint prefix, last seen) with permission toggles (`listen` shown
  always-on/disabled, 03 §3.6) + revoke, pending pairing requests with the live
  6-digit code + operator-side Cancel, and the server's own SPKI fingerprint (small,
  selectable — so a tech can cross-check a client's pin, 03 §3.1). mDNS announce
  landed at M4.4 (`_mictrace._udp.local`, TXT `ver`/`name`/`chn`/`cert`, plus `audio`
  and optional `osc`, 03 §3.1); the
  announced `name` is the machine hostname — no in-app editing of it yet, a scope cut
  for a later milestone; the port defaults from the `--port` CLI flag and is editable
  here, taking effect on Apply. The
  Connect window (§5.1) is the client side: mDNS browse list + manual `host:port`
  fallback, version-mismatch warning, pairing-code entry, one active connection at a
  time. Each discovered server also shows whether its audio is running (the `audio`
  TXT key, 03 §3.1; absent from an older server's announce, in which case nothing is
  shown). A manual **Disconnect** forgets the server for launch reconnect; the app
  quitting while connected or reconnecting does not (03 §3.7). At launch with a
  remembered server the main window shows a "Connecting to <name>…" screen with
  **Cancel** instead of the normal start screen: it keeps retrying until it connects,
  Cancel clears the remembered server and returns to the normal start screen, and an
  identity mismatch at the saved address stops the retrying and reports it (no
  pairing prompt).
- **Alerts**: per-kind alert sound (off / soft / loud — §5.8), Alerts enabled switch,
  and auto-clear age — all per-location view settings (04 §4.3): every location,
  server included, sets its own, kept on that machine, independent of the others; global thresholds with per-group
  override matrix. Interference has a section with the same per-location switches but
  no threshold (04 §4.3). *Client mode*: the per-location switches, sounds and
  auto-clear only. Thresholds and group overrides are hidden — alerts are evaluated on
  the server against its thresholds, and there is no wire command to change them.
- **Telemetry** (server mode only — sources and bindings are the server's project
  config and receivers are polled from the server; a client still sees live telemetry
  on its channel cards): add/edit receiver sources (type, IP), binding table, live
  probe, and a **Scan** sub-panel (04 §4.5.1).
  - The binding table has a per-row **Fill down** (rev. 2026-12-15): it binds the cards
    below to the receiver channels that follow that row's, in order (the rest of its
    source, then the next sources as listed). It follows the same displacement rule as
    Scan's bulk add: if it would re-bind any already-bound card, a summary ("re-binds 3
    channels") and Confirm/Cancel come first.
  - Interface picker (defaulting to the interface the server is bound to), a **Scan
    network** button, and an off-by-default "Also probe this subnet" checkbox carrying
    an explicit warning that it sends packets to every host on the show network.
    Progress shows the current phase and a running found-count.
  - Results table, one row per device: checkbox, name, model, IP, channel count,
    firmware, and status (*New*, or *Already added* — pre-checked and disabled).
    Non-receiver devices that answer the same protocol (e.g. networked chargers) are
    listed in a separate collapsed group: addable for battery health, not bindable.
  - Checking devices and pressing **Add selected** creates one telemetry source per
    device and, per the assign mode, its bindings:
    - **Name-match** (default) — bind each receiver channel to the logical channel its
      own channel name resolves to; unresolvable or colliding names fall through to
      unbound with a per-row warning rather than silently claiming a channel.
    - **Sequential from N** — fill upward from an operator-chosen channel in
      discovery order.
    - **Leave unbound** — add sources only.
  - Because a binding is exclusive on both sides, a bulk add that would displace
    existing bindings must first show a confirmation summarizing what changes
    ("adds 8 sources, re-binds 3 channels"). A device already configured at the same
    host/port offers *replace* rather than adding a second source polling the same
    receiver.
  - A scan that receives nothing distinguishes "scanned, found nothing" from "no
    packets received at all" — the latter is the signature of a missing OS
    local-network permission, and says so.

## 5.10 egui implementation notes

- **eframe** hosts the app; secondary windows (Timeline, Big LTC) are egui
  **viewports** (deferred viewports so they keep rendering while the main grid
  animates). Viewport behavior on all three OSes is the first thing M0 must validate —
  it is the one egui feature this design leans on that is still young.
- Custom-drawn elements (waveforms, timeline lanes, meters, sparklines) are painted
  directly with `Painter` each frame from the latest `MeterFrame`/`WaveformFrame`
  snapshots — no retained scene, no pixel-buffer indirection. Decimated data arrives
  pre-shaped (min/max column pairs), so painting is O(columns), never O(samples).
- Repaint pacing: the UI calls `request_repaint_after(33 ms)` while audio is running
  (30 Hz; 60 Hz when a Timeline window is scrubbing) and goes fully event-driven when
  the engine is stopped — no busy idle loop.
- One `ViewModel` layer snapshots `mictrace-core` state at frame start; widgets render
  from that snapshot only, so core locks are never held across painting. Frame
  channels are latest-wins: a busy UI drops frames instead of lagging.
- Forms (settings, patch editor, notebook) use stock egui widgets + `egui_extras`
  tables. Booth styling — dark theme, ≥ 32 px hit targets, high-contrast meters — is
  a custom `Style`/theme in one module (`theme.rs`).
- Keyboard map lives in one place (`keymap.rs`); every UI action is a `UiCommand` so
  keys, clicks, and (future) OSC/stream-deck control share one path.
- Accessibility comes via egui's built-in AccessKit integration; keep widgets labeled
  (`.labelled_by`) as they're added, not retrofitted.

## 5.11 Actor Library

The show's cast, in one place — **server mode only** (like Groups and the patch
editor: the library is project state a client holds no copy of). Reachable from the
**Show** menu (⌘⇧A) and a card's context menu → "Edit actor…".

- A **"+ Add new actor"** button at the top of the window; each row carries a
  headshot thumbnail (initials placeholder until one is uploaded) beside **Name**,
  **Role**, **Pronouns**, a headshot **Choose photo… / Remove photo** pair, and a
  **Channels** list binding that actor to one or more input channels, each with a
  **Spare** checkbox and a remove (×) button, plus an "Add channel" picker. A **Delete** button per
  row removes them from the cast.
- **Save** and **Revert** sit at the top beside "+", with an unsaved-changes marker.
  Unlike the rest of the app, edits here are buffered rather than written through: a
  cast entry is typed as one action, and its intermediate states ("Ann", "Anna R")
  should never reach connected clients' cards. Revert discards; closing the window
  keeps the draft, so a stray ⌘W costs nothing.
- A picked headshot is copied into the project directory ([04-data-model.md](04-data-model.md)
  §4.6) **only on Save**, so a cancelled edit never leaves an orphan image in the show
  folder. With no show saved yet there is no directory to copy into, and the window
  says so rather than silently dropping the image.
- Assignment follows §4.1's rules: an actor can hold any number of channels, a channel
  holds one actor, so picking a channel another actor already holds takes it from them
  (their other channels are untouched). **Spare** is the §4.1 `spare` flag; it is
  buffered with the rest of the row and applied on Save.
- A **spare** channel's card keeps its full-strength meter and colours (§4.1: never
  dimmed) and shows a small **SPARE** badge beside the name; the badge is the only
  visual difference. `spare` rides the wire on the channel snapshot so clients show it.
- A **"Cards show: Actor name / Role"** toggle sets what every card header leads with
  (§5.2). It lives here rather than in Settings→Appearance because this is where an
  operator is already deciding which of the two they read the show by, and — unlike
  everything else in this window — it is a display preference rather than cast data,
  so it applies to the grid immediately and needs no Save. Like the other appearance
  settings it is per-machine, not wire-synced: a client can label its own grid either
  way, since roles ride the wire on the channel snapshot even though headshots don't.

## 5.13 Setup wizard

§5.12 is reserved for the Sidestage crew-chat panel (TODO X.39-X.43, not yet built);
this section takes the next number rather than contesting that reservation.

**Activation.** The wizard never activates by itself (rev. 2026-12-15; it used to
replace the Main Window on any launch with no last-opened show). It opens from the
Start Screen (§5.14): **New show…** (no starting point) or **Setup wizard…** (with one)
opens it at Mode, and **Connect to a server…** at the Client flow's Connection step with
Client already chosen. Back from the screen the Start Screen opened it at returns to the
Start Screen, never to a screen that path skipped (Welcome; Mode, after Connect to a
server…). The Window
menu's **Setup wizard…** always starts the flow at Welcome, regardless of how far an
earlier run got or whether a session is currently live. While
active, the wizard enforces a minimum window size sized to its widest step (growing the
window once on open if it is currently smaller), so every step is fully visible without
horizontal scrolling; the floor is released when the wizard closes, and the Main Window
keeps its usual freedom to shrink. While
the wizard covers the window, the Main Window's per-frame UI processing (alert
evaluation, applying commands arriving from clients) is paused — the session's own
capture/engine/network threads keep running, and everything UI-applied resumes on the
first frame after the wizard closes. The one exception is patch and output-routing
edits made in the wizard's own embedded patch editor, which reach the live callback
and connected clients immediately, exactly as the Patch Editor window's would.

**Two flows**, chosen on the Mode screen (one Server per show; any number of Clients):

```
Welcome → (Load) → Mode →
  Server: Connection → I/O & telemetry → Actor library → Save show → Finish
  Client: Connection → Output → Finish
```

A left rail (only during the flow steps — Welcome/Load/Mode show none) numbers each
step, checks off visited ones, and lets an operator click back to anything already
visited; a bottom footer carries Back, a step counter, an optional Skip (Actor
library only — every other step either has nothing worth skipping or is already
optional in effect, e.g. an unscanned rig just shows no RF the same as skipping
would), and the one primary Next action, labeled "Continue"/"Open show"/"Finish"/
"Next →" depending on the step (§5.10's "at most one filled button per view").

**What each step edits** — every one is the same live app state the rest of the UI
edits, not a separate draft copied in at the end, so an operator can freely rail-click
backward and the grid (once opened) looks exactly like what was on screen:

- **Load** — recent show files on this machine (most-recently-used, capped, gone
  files silently skipped), or Browse… for any `.mictrace` file; picking one runs the
  identical open path File→Open does, then still asks for Mode and Connection, since
  hardware differs per machine even for the same show.
- **Connection (Server)** — the "Listen on" interface picker and port (§5.9's Network
  settings, persisted per-machine); a short informational card about pairing (the real
  protocol issues a fresh six-digit code per unknown client, confirmed from
  Settings→Network — there is no static/regenerable code to configure here, unlike an
  earlier design pass).
- **I/O & telemetry (Server)** — device pickers and I/O buffer (§5.9's Audio
  settings, applying immediately the way its own Apply button does), a receiver scan
  (§5.9's Telemetry Scan sub-panel), and the patch editor (§5.9, both Input and Output
  tabs).
- **Actor library (Server)** — the real Actor Library panel (§5.11), sharing its
  draft with the Show menu's own window. A picked headshot cannot be copied into a
  project directory yet (no show has been saved), so — unlike opening Actor Library
  directly — this step never commits the draft; it carries forward uncommitted until
  the Save step below runs.
- **Save show (Server)** — file name and destination folder (the same bundle-folder
  convention as Save As…, 04 §4.6), an informational summary of what rides in the show
  file, and the actual write: this is also where the Actor library step's still-
  pending draft (headshots included) finally commits, now that a project directory
  exists.
- **Connection (Client)** — mDNS browse plus manual `host:port` entry (§5.1's Connect
  window logic, reused directly); a row's version-mismatch warning shows before
  connecting. The wizard stores the chosen target but does not connect yet — pairing
  code entry, if a client is unrecognized, happens after connecting, in the Connect
  window itself, same as it always has.
- **Output (Client)** — an output-device picker only. Client output is a fixed
  pipeline (codec, buffer, monitor level and solo-bus routing are not operator-
  configurable), so this step is narrower than the mirrored Server I/O step.
- **Finish** — a summary (mode; for Server: bind+port, devices, telemetry receiver
  count or "not scanned", cast count or "skipped", show file name; for Client: server
  target, output device), each row carrying an **edit** link that jumps back to the
  screen that owns it. The one launch button is mode-specific: **"Open channel grid"**
  saves first if somehow still unsaved, then starts audio exactly like the toolbar's
  Start audio does (no separate "starting…" overlay — the wizard just closes and the
  Main Window's own async-start feedback takes over); **"Connect & open grid"**
  resolves and connects via the same path manual Connect-window entry uses, and opens
  the Connect window so pairing/status stays visible. If a session or connection is
  already live (the wizard was reopened mid-show), the launch button just closes the
  wizard rather than restarting anything. **"Run setup again"** discards the flow
  state and restarts at Welcome, touching nothing already saved or running.

**Per-machine vs. in the show file.** Every field this wizard edits lands exactly
where the equivalent Settings screen already puts it — nothing new (§5.9's "Where each
setting lives"). Device selection, I/O buffer, the "Listen on" interface picker, and
appearance are machine settings (rev. 2026-12-11; previously they were persisted in
the show file): they go to `settings.db`, not the show, so opening the same show on a
different machine brings the patch/telemetry map/actor library/alert thresholds and
leaves that machine's own devices and interfaces alone. A show file written before
this change still carries those tables. On load, each non-device section (buffer
size and startup, network/OSC, appearance, alert view settings) is imported into
`settings.db` once, only if this machine has no value for that section yet — so an
upgrade keeps an operator's existing setup, and a show never overwrites settings a
machine already has. The audio input/output device is never imported, applied or
offered as a suggestion: device names don't line up between machines.

**Deliberately out of scope**, all present in the original design mock but not in the
shipped wizard because the underlying feature doesn't exist yet: Sidestage crew-chat
hosting/joining (TODO X.39-X.43), an mDNS service-name field and advertise toggle
(announcing is unconditional today), a CSV cast importer (Actor library step keeps
only "Add actor"), and autosave controls (`mictrace_core::project::Autosave` is not
wired into the desktop build). Each lands in this wizard, if ever, as part of the task
that first builds the underlying feature — this wizard only ever surfaces what
already exists elsewhere in the app.

## 5.14 Start screen

**Activation.** Every launch opens on the Start Screen, a full-window takeover in place
of the Main Window, instead of silently reopening the last show. Behind it the app holds
a brand-new show (from this machine's starting point, §5.1); nothing is loaded from disk
until the operator picks. It does **not** activate when this launch already has a job:
`--connect=<host[:port]>` (04 §4.6, M4.8), or an armed last-server record (03 §3.7
"Launch reconnect (client)"), since the app quit while connected and reconnects on its
own. While it is up, launch-time startup waits: the QUIC server (03 §3.1 "Server
lifetime"), launch reconnect, and "Start audio on launch" (§5.9) run once a show is
opened, so they run on the show the operator picked. Like the wizard, it pauses the
Main Window's per-frame processing and discards menu-bar clicks while it covers the
window.

**Layout.** A left column carries the app mark and version and the ways to start. New
show depends on whether this machine has a starting point (§5.1), checked when the
screen opens:

- **With a starting point**, most of what the wizard asks (patch, telemetry, LTC) is
  already decided. **New show** opens a copy of it straight onto the Main Window, the
  same new show File → New makes, and **Setup wizard…** directly under it opens the
  wizard at Mode (§5.13) for the guided path.
- **Without one**, **New show…** is the guided path: the wizard at Mode, on either a
  Server or a Client. No separate Setup wizard… button.

Then **Open show…** (the same file picker as File → Open, for a `.mictrace` file not in
the list) and, set apart below, **Connect to a server…**, the wizard's Client flow at its
Connection step.

The rest of the window lists this machine's **recent shows** (the same most-recently-
used, capped list as the wizard's Load screen; gone or unreadable files are skipped
silently): name, path, card count, and when it was last saved. The most recent is
preselected, so Enter right after launch reopens what was open last time. A click
selects a row; double-click, Enter, or **Open** opens it through the identical path
File → Open uses and closes the Start Screen onto the Main Window. A show that fails to
load leaves the screen up with the error under the list. With no recent shows, the list
area says so and points at New show and Open show….

**Emphasis** (§5.10's "at most one filled button per view"): **Open** is the filled
button when there are recent shows; with none, **New show** is, and Open is not shown.
Every other button is outlined. Which one is filled is fixed when the screen opens.

**Keyboard.** ↑/↓ move the selection, Enter opens it, ⌘/Ctrl+N is New show, ⌘/Ctrl+O
is Open show….

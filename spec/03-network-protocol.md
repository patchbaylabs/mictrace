# 03 — Network Protocol (`mictrace-proto`)

One server, up to 4 clients (desktop or iOS), LAN only. Transport is **QUIC** (quinn)
on a single UDP port (default **48620**), TLS 1.3 with a self-signed server cert +
pairing-code trust (see § Security).

## 3.1 Discovery & pairing

- **Listen interface**: the server binds every network interface
  (`0.0.0.0`) by default. Settings→Network's "Listen on" picker (§5.9) lets
  an operator restrict this to one or more specific interfaces instead
  (e.g. LAN only, not a VPN/public NIC also present on the machine) — the
  server then binds one QUIC endpoint per selected interface, all on the
  same port, so clients on any of them connect identically.
- **Server lifetime**: the server (QUIC endpoints, mDNS announce, OSC bridge) is
  owned by the app, not by an audio session. It starts at app launch when networking
  is enabled, a server identity exists and the app is not in client mode; it stops
  when networking is disabled, when the app connects out as a client, and at exit.
  It does **not** start or stop with audio — a client can discover, connect and pair
  before the operator presses Start audio, and is told whether audio is running
  (`Welcome.audio_running`, §3.3). Changing the port, the listen interfaces or the
  OSC settings restarts the server through an explicit **Apply** in Settings→Network
  (§5.9): connected clients drop and come back through the normal reconnect path
  (§3.7). A bind failure is surfaced (Settings→Network and Diagnostics) and never
  affects audio.
- Server announces `_mictrace._udp.local` via mDNS with TXT records:
  `ver`, `name` (show name), `chn` (number of configured channel cards — the count
  the `StateSnapshot` carries, not the running session's channel count), `cert`
  (SPKI fingerprint), `audio` (`1` while audio is running, `0` otherwise) and — present
  only while the OSC bridge is enabled — `osc` (its UDP port, §3.8). The server
  re-registers the TXT record when audio starts or stops and when the card count
  changes. Browsers ignore TXT keys they do not know, so an older browser simply never
  sees `audio`.
- Client UI lists discovered servers; manual `host:port` entry as fallback (for VLANs
  that block mDNS — common on show networks).
- **Pairing**: first connection shows a 6-digit code on the server; client operator
  types it. Client then stores the server's cert fingerprint (TOFU). Subsequent
  connections are silent. Server keeps a revocable list of paired clients.
- **Client identity is a client-side TLS certificate** (mutual self-signed TLS).
  `Hello{proto_ver, name, kind}` deliberately carries no identifier — a name string is
  spoofable — so the revocable paired-clients list is keyed by the SHA-256 **SPKI
  fingerprint** of the client's cert. Each side persists only its keypair
  (`server_identity.pem` / `client_identity.pem`, beside `settings.db` in the machine
  settings dir — 01 §Configuration & persistence) and mints a
  fresh self-signed cert per start; the SPKI fingerprint is stable across restarts by
  construction. The server's TLS layer accepts *any* client cert (dangerous-verifier
  pattern) — trust is decided at the application layer against the paired store. The
  client's verifier pins the server's SPKI fingerprint once known (TOFU); a mismatch
  is a hard handshake failure before any application data.
- **Pairing exchange** (control stream, after the `proto_ver` check, before
  `Welcome`): unknown fingerprint ⇒ server sends `Event::PairRequired`, shows the
  6-digit code (Settings→Network), and parks the connection; client replies
  `Command::Pair{code}`. Correct code ⇒ persist to the paired store (name, kind,
  fingerprint, default permissions per §3.6, timestamps) ⇒ `Welcome`. 3 wrong
  attempts, a 60 s timeout, or operator-side cancel ⇒ close `PAIRING_FAILED` (3).
  Known fingerprint ⇒ straight to `Welcome` (silent reconnect; last-seen name/kind
  refreshed, permissions untouched).
- **Revocation** takes effect at next connect; the server also proactively closes a
  revoked client's live connection (close code `REVOKED` = 4) whenever the server is
  up.

## 3.2 Streams & datagrams

| Channel         | QUIC primitive              | Direction | Content                                                               |
| --------------- | ---------------------------- | --------- | --------------------------------------------------------------------- |
| Control         | bidi stream 0                | both      | handshake, commands, acks, `Welcome` + `StateDelta`s (postcard-encoded, length-prefixed) |
| Meters/timeline | datagrams                    | S→C       | `MeterBatch` 30 Hz, `TimelineBatch` 1 Hz — loss-tolerant, latest-wins |
| Waveform        | datagrams                    | S→C       | `WaveformBatch` ~60 col/s — quantized min/max columns, every channel  |
| Audio           | datagrams                    | S→C       | Opus frames for that client's listen selection                        |
| Replay audio    | uni stream per request       | S→C       | reliable bulk transfer for export + one-shot history backfill (not latency-sensitive) |
| Actor photo     | uni stream per request       | S→C       | one downscaled headshot image per `RequestActorPhoto` (not latency-sensitive) |

Datagram payloads carry a `u32` sequence + `u64` sample-clock timestamp; receivers
drop stale packets rather than reorder. `seq` stays monotonic per kind per
connection across audio stop/start on the same connection — it never restarts when a
new audio session attaches, so a receiver's staleness check keeps working. The sample
clock and the waveform/timeline indices **do** restart with each audio session, which
is why every `Welcome` is an epoch boundary for the client (§3.3, §3.7). While audio
is stopped no Meters/Timeline/Waveform/Audio datagrams are sent.

**State sync rides the control stream in v1** (TODO M4.5): `Welcome{StateSnapshot}`
and every subsequent `StateDelta` are just more control-stream traffic, sharing the
same length-prefixed framing as commands/acks, rather than the dedicated
server-initiated uni stream this table originally called for. Control-stream
traffic is small even with a full `StateSnapshot` at the 128-channel ceiling — a
handful of KB, negligible next to Meters/Audio's datagram volume — so splitting it
onto its own stream buys nothing in v1. Every `Event` a client receives, full stop,
flows through the same per-connection outbound queue (`ClientRegistry`'s bounded
`mpsc::Sender<Event>`, spec/03 §3.7). A dedicated uni stream for state sync remains
a plausible future optimization (e.g. once `StateSnapshot` grows enough — Groups,
Notebook, Mic inventory, spec/04 §4.1 — that isolating it from command/ack latency
actually matters) but isn't warranted yet.

**Waveform streaming (TODO M4.12)**: the card half-waveform (05 §5.2) renders from
the engine decimator's ~60 col/s signed min/max columns (02 §2.7); client mode gets
the same data via `WAVEFORM` datagrams so a remote card looks identical to the
server's. Design, chosen for the 128-channel ceiling:

- **Quantization**: each column's `min`/`max` (engine `f32`, bounded in −1..1) is
  sent as `i8` — `round(clamp(x, −1, 1) · 127)`, decoded as `q / 127.0`. At card
  size the ±1/127 error is invisible, and it cuts wire cost 4× vs. raw `f32`
  pairs (~130 kbps/client for all 128 channels vs. ~500 kbps — for comparison, the
  Opus listen stream is 64 kbps).
- **`WaveformBatch` payload** (bare struct, same no-`Event`-wrapper convention as
  `MeterBatch`/`TimelineBatch`): `{ first_column: u64, channels: u16, cols: u8,
  data: Vec<i8> }` — `data.len() == channels · cols · 2`, channel-major (channel
  0's `cols` min/max pairs, then channel 1's, …), channels dense `0..channels` so
  no per-channel ids are spent. `first_column` is the decimator's **absolute
  column index** (02 §2.7's same indexing `LatestWaveforms` uses); receivers place
  columns by index, never by arrival order.
- **Cadence / MTU**: the broadcast task polls newly completed columns at its
  existing ≥30 Hz cadence and sends them in batches of **at most 2 columns per
  datagram** — 128 ch × 2 cols × 2 B = 512 B payload, comfortably inside the
  ~1200 B QUIC datagram floor (chunk further, never fragment, if a future config
  would exceed the connection's `max_datagram_size`).
- **Loss tolerance**: per-kind `seq` staleness (§3.2) as usual; a lost datagram is
  a hole in the client's column ring that reads as silence `{0, 0}` — the card
  shows a one-column flat gap rather than a time-compacted or reordered plot.
  No retransmit, no backfill: a client that connects (or reconnects — any fresh
  `Welcome`, including one re-sent when audio starts, resets the ring, M4.8's epoch
  rule) starts flat and fills in real time
  over the card's ~60 s window. A one-shot reliable backfill over a uni stream is
  a plausible later nicety, not v1.
- **Always on, all channels**: like `METERS`, waveform is view-level data every
  client gets (§3.6's "listen (always)") — no subscription machinery in v1.

**Per-client replay transport (TODO M4.14)**: clients scrub the 300 s replay buffer
with the exact server-mode UX (05 §5.3–5.4). Design:

- **Wire**: `Command::Transport(TransportCommand)` (appended; `TransportCommand`
  mirrors `mictrace_engine::transport::TransportCommand` — `Live`, `Seek(u64)`,
  `JumpBack(u64)`, `JumpForward(u64)`, `TogglePlay` — the same
  engine-type-mirroring convention `ListenSelection` uses). Listen-level
  permission (§3.6 "listen (always)"): a client may only ever affect its own
  ears. `Event::ReplayConfig { window_secs: u32 }` (appended) is sent immediately
  after every `Welcome` (first or re-sent) so the client can size its history rings
  and scrub geometry to the server's actual `--replay-seconds` window (0 while audio
  is stopped — there is no replay store, §3.3) — retiring M4.7's
  doc'd "Welcome doesn't carry that value" scope cut without amending `Welcome`'s
  own bytes (existing goldens stay untouched).
- **Server side — no engine-tick involvement**: each client's per-tap Opus encode
  task (T3, 20 ms cadence, §3.4) owns a `mictrace_engine::transport::Transport`
  instance (already a pure per-listener state machine). Wire `Transport` commands
  are queued onto the tap (same drain-per-firing pattern as
  `engine_thread::TransportControl`); each 20 ms firing drains them, plans the
  frame (`Transport::tick`), and sources PCM accordingly: `Live` → the existing
  tap-ring pop; `Replay { start }` → `ReplayReader::read_at` per channel of that
  client's current `ListenSelection`, mixed with the same solo/multi-trim +
  `soft_clip` semantics as the live tap; `Silence`/fades per the plan. The engine
  tick thread is untouched — replay reads are the wait-free seqlock reads
  `ReplayReader` already provides cross-thread (a torn read returns 0 samples ⇒
  that frame reads silence, acceptable at the live edge).
- **Replay audio rides the existing AUDIO datagram path** — same Opus encoder,
  same seq space, same jitter buffer. Datagram `clock` stamping is unchanged
  (server live clock): the header timestamps *when* the frame was sent, not what
  transport position it plays; the client's scrub cursor comes from its mirror,
  below.
- **Client-side mirror, no server feedback in v1**: the client keeps its own
  `Transport` mirror, driven by the same commands it sends, using the
  `ClockEstimator`'s estimated server clock as `live_edge`; the scrub bar renders
  from the mirror (cursor extrapolates at `sample_rate` while playing). The
  server never reports transport state back — client and server can drift by at
  most clock-estimate error (cosmetic; the audio itself is authoritative). A
  `TransportState` event remains a plausible later addition if it ever matters.

**Replay bulk transfer + history backfill (TODO M4.15)** — the §3.2 table's
"Replay audio: uni stream per request" row, the first uni streams in the
protocol:

- **Framing**: every server→client uni stream starts with a 4-byte LE `u32`
  length prefix + postcard `UniStreamHeader` (new `#[non_exhaustive]` proto
  enum), then a raw payload the header describes. Two v1 kinds:
  - `ReplayAudio { channel: ChannelId, start: u64, samples: u64, sample_rate: u32 }`
    — payload is `samples` raw **i16 LE mono** samples (the replay ring's native
    format — lossless for export, unlike the Opus listen path). Sent in response
    to `Command::RequestReplay { channel, range }`: the server clamps the range
    to the ring's `valid_range`, reads via `ReplayReader` on a T3 task (never the
    tick thread), and streams it; the header's `start`/`samples` reflect the
    clamped truth. Worst case (full 300 s window) is ~28.8 MB — reliable,
    flow-controlled, not latency-sensitive, exactly what the stream row was
    reserved for. One in-flight request per channel per client; a newer request
    for the same channel supersedes (server may cancel the stale stream).
  - `HistoryBackfill { window_secs: u32 }` — payload is a postcard
    `HistoryBackfillBody`: every channel's retained waveform columns (quantized
    i8 pairs, §"Waveform streaming") and 1 Hz timeline points with their absolute
    indices. Server-initiated once per connection, right after its first
    `Welcome`/`ReplayConfig`, and only when that `Welcome` has `audio_running` true
    (none while audio is stopped; none after a `Welcome` re-sent at audio start — the
    session has just begun, so there is no history to send), so a late-joining client's cards/Timeline show
    the full retained history immediately instead of filling over real time (~4.6 MB at the 128-channel
    ceiling; retires M4.12's "starts flat" note). Client-side, backfill merges
    under the live datagrams already arriving: datagram columns/points win on
    index collision (they're newer or equal, and loss-tolerant freshness beats
    a one-shot snapshot).
- **Client receive**: one `accept_uni` loop per connection alongside the existing
  datagram loop; each stream is fully consumed, decoded by header kind, and
  routed (backfill → the network history rings; replay audio → the pending
  export/request table). Unknown header kinds are drained and dropped
  (forward-compat, same philosophy as `StateDelta`'s `Unknown`).
- `RequestReplay` keeps its listen-level permission (§3.6) — replay audio is the
  same monitoring data the client already hears live.

**Actor photo transfer** — a client has no copy of the server's project directory
(04 §4.6: headshots live beside the show file), so the `photo` path in
`ActorProfileEntry` is metadata only. Headshots reach clients on demand, keyed by a
version id rather than pushed:

- **`photo_id`**: `ActorProfileEntry` carries `photo_id: Option<u64>` — an opaque
  version id for the file `photo` names (`mictrace_core::wire::photo_version_id`:
  SHA-256 over the relative path, byte length and mtime, first 8 bytes LE). Equal ids
  mean "same image"; a replaced photo gets a new id. It is computed from a `stat`,
  never by decoding, because the snapshot is rebuilt every frame and its `state_hash`
  is compared by clients. Clients never interpret it and the server ignores any value
  a client sends back inside an `EditChannel` (it recomputes from the file it holds).
  `None` when the actor has no photo, the file is unreadable, or the show has not been
  saved yet.
- **Request**: `Command::RequestActorPhoto { photo_id }` (listen-level, §3.6 — it is
  the same view data the card grid already shows). A client sends it once per id per
  connection, the first time it renders a card whose `photo_id` it lacks; until the
  image arrives the card shows the initials placeholder (05 §5.2). An id the server
  does not recognize (stale snapshot, swapped show) is silently ignored — the next
  `ChannelUpdated` carries the current id.
- **Reply**: a server→client uni stream with `UniStreamHeader::ActorPhoto
  { photo_id, len }` followed by `len` bytes of an encoded image. The server never
  sends the operator's original: it decodes the file on a background worker (one
  decode at a time, so a client joining a 128-actor show doesn't spike CPU/memory),
  scales it down so neither side exceeds **512 px** (never upscaling), and re-encodes
  as **JPEG q85**, or **PNG** if the source has an alpha channel. Results are cached
  per id so a second client costs nothing. The client rejects a payload whose length
  differs from `len` or exceeds **4 MiB**; the receiver sniffs the image format.
- **Client cache**: downloaded images are keyed by `photo_id`, held in memory, and
  survive reconnects (ids are version keys, so they cannot go stale); only the set of
  *in-flight* requests is cleared on reconnect, so a request lost with the dead
  connection is re-sent.
- **Not covered**: clients cannot upload headshots. On a client, the Edit actor dialog
  has no project folder to copy a newly picked file into, so the pick is dropped (the
  existing `photo` path is passed through unchanged; *Remove photo* still works). The
  Actor Library window stays server-only (05 §5.11).

## 3.3 Message model (excerpt)

```rust
// mictrace-proto, postcard on the wire, #[non_exhaustive] everywhere
enum Command {                       // client → server
    Hello { proto_ver: u16, name: String, kind: ClientKind },        // desktop | ios
    Listen(ListenSelection),          // solo/multi + channel set (replay position rides Transport)
    Transport(TransportCommand),      // per-client scrub: Live/Seek/JumpBack/JumpForward/TogglePlay
    SetMicCheck { channel: ChannelId, state: CheckState },
    AddNote { target: NoteTarget, text: String },
    AckAlert { alert: AlertId, verdict: Ack | Dismiss },  // both persist as labels
    MarkFault { channel: ChannelId, range: TimeRange,     // manual fault label from
                class: Option<FaultClass>, note: Option<String> },  // the timeline;
                                                          // `mark` permission, 04 §4.8
    RecallSnapshot { snapshot: SnapshotId },
    EditChannel { channel: ChannelId, patch: ChannelPatch },          // permission-gated
    RequestReplay { channel: ChannelId, range: TimeRange },
    Ping { t: u64 },
    Pair { code: String },           // operator-typed 6-digit pairing code (§3.1)
}

enum Event {                         // server → client
    Welcome { snapshot: StateSnapshot, sample_rate: u32, clock: u64,
              audio_running: bool },  // sent after Hello/pairing, and again on every audio start/stop
    Delta(StateDelta),               // channels, groups, notes, mic-check, alerts…
    Meters(MeterBatch),              // datagram
    Timeline(TimelineBatch),         // datagram
    Waveform(WaveformBatch),         // datagram — quantized min/max columns (§3.2)
    ReplayConfig { window_secs: u32 }, // right after every Welcome: the server's replay window (0 = audio stopped)
    Ltc(LtcFrame),
    Alert(AlertEvent),
    Pong { t: u64, server_clock: u64 },
    PairRequired,                    // unpaired client: show the code prompt (§3.1)
    Denied { permission: DeniedPermission, detail: String },  // command refused, §3.6
}

enum DeniedPermission { Mark, Edit }  // no `Listen` — listen can never be denied (§3.6)
```

Versioning: `proto_ver` handshake; server refuses clients older than its minimum and
advertises its own version in mDNS so the client can warn before connecting. All enums
`#[non_exhaustive]`; unknown-variant tolerance via postcard's forward-compat pattern
(wrap deltas in tagged bytes).

**`PROTO_VER` is 5.** History:

- **1** — initial landing (M4).
- **2** — `TelemetryUpdate` gained `antennas: Option<Antennas>`, the diversity A/B
  pair a receiver reports per channel (§4.5, rendered per §5.2). Unlike the additive
  amendments listed below, this one is *not* forward-compatible and could not be made
  in place: postcard is not self-describing, `Event::Telemetry` carries a `Vec` of
  these, and an extra field per element shifts every element after the first. A v1
  peer decodes element 0 and then misparses the remainder rather than failing
  cleanly, which is precisely the silent-corruption case the version handshake
  exists to prevent.
- **3** — `ActorProfileEntry` gained `photo_id: Option<u64>` (client headshot transfer,
  "Actor photo transfer" under §3.2) and `ChannelSnapshot` gained `spare: bool`
  (§4.1). Same non-forward-compatible shape as v2: both fields sit inside
  `StateSnapshot`/`ChannelUpdated`, so a v2 peer misparses everything after them.
- **4** — `Event::Welcome` gained a trailing `audio_running: bool` (the server is up
  whether or not audio is, §3.1). Same non-forward-compatible shape as v2 and v3: the
  extra byte changes `Welcome`'s postcard encoding, so a v3 peer cannot decode it.
- **5** — `TelemetryUpdate` gained a trailing `interference: Option<bool>` and
  `AlertKind` gained `Interference` (04 §4.3/§4.5). Same non-forward-compatible shape
  as v2: the extra field shifts every later element of `Event::Telemetry`'s `Vec`, and
  a v4 peer has no variant for the new kind.

Wire details (v1, `mictrace-proto`):

- Control frames: 4-byte little-endian `u32` length prefix + postcard bytes; 16 MiB
  frame cap (a corrupt/hostile length prefix drops the connection, it can't resync).
- Datagram header: postcard-encoded `{ kind: u8, seq: u32, clock: u64 }` (varint on
  the wire) directly followed by the payload — no length prefix, QUIC datagrams
  self-frame. `kind` (TODO M4.6, additive — see below) discriminates which of §3.2's
  datagram rows a given packet belongs to: 1 `AUDIO`, 2 `METERS`, 3 `TIMELINE`
  (`METERS`/`TIMELINE` reserved, wired up at TODO M4.7), 4 `WAVEFORM` (TODO M4.12,
  same in-place-v1-amendment precedent as the additions below — `PROTO_VER` stays
  1 while v1 is unreleased). `seq` is scoped per `kind`
  per connection — a receiver's "last seen sequence" staleness check (§3.2: "receivers
  drop stale packets rather than reorder") must never compare sequence numbers across
  two different kinds.
- `StateDelta` is a tagged envelope `{ kind: u16, payload: bytes }` — the envelope
  always decodes; an unrecognized `kind` surfaces as a skippable `Unknown`, so old
  receivers survive new delta kinds without a stream error. `kind`s: 1
  `ChannelUpdated`, 2 `PatchChanged`, 3 `AlertUpdated`, 4 `MarkedEventAdded`, 5
  `MicCheckReset`, 6 `StateHash` (TODO M4.5, additive — see below).
- `StateSnapshot` v1 carries what exists today: channels (id/name/mic-check), patch
  entries, open alerts, marked events. Groups/snapshots/mic inventory/notebook join
  the struct (`#[non_exhaustive]`) as their M5.x tasks land.
- `Pair`/`PairRequired` were appended to the ends of their enums while v1 was still
  unreleased (M4, one branch, never shipped) — an in-place amendment, not a
  compatible-evolution event: all prior variant indices (and their golden-byte tests)
  are untouched, so `proto_ver` stays 1.
- **Datagram `kind` field (TODO M4.6)**: `DatagramHeader` gained `kind: u8` ahead of
  `seq`/`clock` — same "v1 has never shipped" in-place-amendment rationale as
  `Pair`/`PairRequired` above; `PROTO_VER` stays 1. `Command`/`Event` golden-byte
  tests (`tests/wire_compat.rs`) are unaffected — they don't touch `DatagramHeader`.
- **Meters/timeline datagram payload encoding (TODO M4.7)**: the payload following a
  `METERS`/`TIMELINE` `DatagramHeader` is the **bare** `MeterBatch`/`TimelineBatch`
  struct, postcard-encoded directly (`MeterBatch::encode`/`TimelineBatch::encode`) —
  *not* wrapped in `Event::Meters(...)`/`Event::Timeline(...)`. `DatagramHeader.kind`
  already discriminates which struct follows a given datagram, so an `Event` wrapper
  on a path sent up to ~30 times a second per client would only add its own enum-tag
  bytes to say something the header already said. `Event::Meters`/`Event::Timeline`
  stay defined (control-stream `Event` is still "the shared message vocabulary either
  transport carries," §3.3's excerpt) but nothing on the wire ever constructs one —
  the same bare-struct convention applies to both kinds, not just one.
- **State sync (TODO M4.5)**: `Welcome`'s `snapshot` field is the live,
  canonically-ordered `StateSnapshot` the server's UI thread last published (channels/
  patch/alerts/marked-events each sorted by id — `mictrace_core::wire::
  build_state_snapshot`) rather than an always-empty placeholder. Every mutation
  still flows client `Command` → server `dispatch_command` → applies → broadcasts
  `StateDelta` to every connected client via its own bounded outbound queue (04
  §4.6); the server's own UI (alerts panel, Timeline "Create mark," Patch Editor
  rename) calls the identical `dispatch_command` chokepoint instead of mutating
  state directly. Mutations with no `Command` (the Patch Editor's device-input ↔
  channel mapping — server-hardware-bound, little use for a remote client in v1)
  broadcast their delta (`PatchChanged`) directly.
- **State-hash desync check (TODO M4.5)**: the server broadcasts
  `DeltaPayload::StateHash(u64)` (`delta_kind` 6, purely additive) roughly every 5 s —
  the first 8 bytes (little-endian `u64`) of a SHA-256 over the postcard encoding of
  the current canonically-ordered `StateSnapshot` (`mictrace_core::wire::
  state_hash`). Truncated because this is a change detector, not a security
  boundary. A client maintains a mirror of server state (`Welcome`'s snapshot with
  every subsequent `StateDelta` applied, same canonical ordering) and compares its
  own computed hash on receipt; a mismatch sets a `desynced` flag + logs a warning.
  v1's remedy is a full reconnect (M4.8); nothing auto-recovers a desync in place.
- **Permission enforcement (TODO M4.9)**: `Event::Denied { permission, detail }` and
  `enum DeniedPermission { Mark, Edit }` were appended to the ends of their enums —
  same in-place-v1-amendment rationale as `Pair`/`PairRequired`/the datagram `kind`
  field above; `PROTO_VER` stays 1, `tests/wire_compat.rs`'s golden bytes are
  unaffected. `dispatch_command` checks a `Client`-origin command's *live*
  permissions (registry `ClientId` → TLS fingerprint → `PairedClientsStore`, looked
  up fresh on every command, never cached — an operator's Settings→Network edit
  takes effect on that client's very next command) against the pure
  `mictrace-server::net::permissions::required_permission`/`check` mapping below;
  denied → `Event::Denied` to just that client (not a close) and the command is
  dropped before it mutates anything. A client whose fingerprint has dropped out of
  the paired store entirely (revoked mid-session) is treated as denied for
  everything above listen-level. `Server`-origin commands (the operator's own local
  UI) bypass the gate entirely.
- **Audio state rides `Welcome` (v4)**: there is no separate audio-state event. The
  server sends `Welcome` once after `Hello`/pairing as before and **re-sends a fresh
  `Welcome` on the same live connection every time audio starts or stops**, built from
  the snapshot published in that same UI frame and enqueued on the client's outbound
  queue in the same frame, so it is ordered correctly against the `StateDelta`s around
  it. Every `Welcome`, first or re-sent, is a new **epoch**: the client re-seeds its
  state mirror from the snapshot and discards all session-scoped data (meters,
  timeline, waveforms, telemetry, LTC, the clock-sync estimate, the replay window,
  in-flight replay exports, permission-denial state), exactly as it does on a
  reconnect. `Event::ReplayConfig` follows every `Welcome`, and the client re-sends its
  listen selection after every `Welcome`. Reason it is a full `Welcome` and not a
  lighter event: alerts and marked events are session-scoped and leave the snapshot
  when audio stops, so a lighter event would leave the client's mirror stale and trip
  the `StateHash` desync check into a forced reconnect. A client whose outbound queue
  cannot take the `Welcome` is closed so that it reconnects (§3.7).
- **Values while audio is stopped**: `Welcome { sample_rate: 0, clock: 0,
  audio_running: false }`; `ReplayConfig { window_secs: 0 }`; no history backfill
  stream; no Meters/Timeline/Waveform/Audio datagrams; no `Event::Telemetry` (receiver
  telemetry polling is session-scoped and does not run while audio is stopped).
  `Pong.server_clock` is 0 and the client must not feed it to its `ClockEstimator`.
  Heartbeat Ping/Pong continues for link-loss detection (§3.7). `sample_rate` and
  `clock` are meaningless when `audio_running` is false; a client must never divide by
  that rate.
- **v4 client, v3 server**: the v3 server's `Welcome` lacks the trailing byte, so the
  v4 client fails to decode it. The client reports this as a non-retryable "server is
  older" error instead of retrying. A v4 server refuses a v3 client with close code 1
  like any older client.
- **Commands with no audio session**: nothing is queued and there is no new failure
  reply. State-editing commands whose state lives outside the audio session apply and
  broadcast normally: `EditChannel`, `SetMicCheck`, `ResetMicCheck`, `AddNote`, the
  group commands, `RequestActorPhoto`, and the server's own `SetReceiverBinding`,
  `UpsertTelemetrySource`, `RemoveTelemetrySource` (server-only, §3.6). Session-bound commands are dropped
  server-side with a debug log, and the client disables their controls while
  `audio_running` is false: `Listen` (re-sent by the client after every `Welcome`),
  `Transport`, `RequestReplay`, `MarkFault`, `AckAlert`. `SaveSnapshot`/
  `RecallSnapshot` are **also dropped** with a debug log while no audio session
  exists: they capture and restore each member's alert-threshold overrides, which live
  only in the session's alert engine, and applying just the name half would make the
  command mean something different from what it does with audio running.
- QUIC application close codes (server → refused client): 0 shutdown, 1 version too
  old, 2 protocol violation, 3 pairing failed, 4 revoked, 5 resync (the server could
  not enqueue an audio-state `Welcome`/`ReplayConfig` for this client; retryable — the
  client reconnects and gets a fresh handshake).

## 3.4 Audio streaming (server → client)

- Encoder: **Opus**, 48 kHz, mono (dual-mono selections downmix), **20 ms frames**,
  64 kbps default (adjustable 32–128 in settings), `OPUS_APPLICATION_RESTRICTED_LOWDELAY`.
- One encoder per connected client **while audio is running**, encoding that client's
  monitor mix; clients already connected when audio starts get theirs at that moment,
  and all are torn down when it stops. Encoding
  happens on T3 (tokio) from a per-client SPSC tap fed by the engine tick — never on
  the RT thread.
- Client side: adaptive jitter buffer, target 2 frames (40 ms), growing to 6 under
  measured jitter; Opus PLC conceals single losses. Underrun → concealment, never
  blocking.
- Bandwidth worst case: 4 clients × 128 kbps ≈ 0.5 Mbps plus ~100 kbps of
  meter/timeline datagrams — trivial for any show WiFi; the constraint is jitter, not
  throughput, hence QUIC datagrams and small frames.

**Implementation (TODO M4.6):**

- **Opus binding**: the `opus` crate — its `audiopus_sys` dependency vendors and
  builds libopus's C source via `cmake` when no system libopus is found via
  `pkg-config` (the common case), giving a build that works unattended on a fresh
  GitHub Actions runner or dev machine without a system package. `mictrace-server`
  isolates the dependency to `audio_codec.rs`; it's on `mictrace-engine`/
  `mictrace-proto`'s dependency ban list (AGENTS.md) but fine in `mictrace-server`.
- **Per-client tap**: `mictrace_server::audio_stream::ClientAudioTaps` — spec/01
  §threads' "per-client SPSC tap" is a `mictrace_engine::ring::SampleRing` (reused,
  not hand-rolled) plus a pre-allocated mono mix scratch buffer, created when a
  client connects while audio is running (right after `Welcome`), or for every
  already-connected client when audio starts, and destroyed on disconnect or when
  audio stops. Each engine tick, after draining that tick's input blocks, the tick thread briefly locks the
  tap table (the same "O(taps) work under a brief lock" precedent the M1.6 patch
  fan-out established) and, per tap, sums the tick's live per-channel blocks per that
  client's `ListenSelection` (identical solo/multi/trim semantics to §2.8's local
  monitor mix, reusing `mixbus::soft_clip`) into mono, then pushes it into the tap's
  ring. A `Command::Listen` selection is stored on the tap itself — the *only* copy,
  read directly by the tick thread — not duplicated onto the connection registry.
- **Encoder task cadence**: one tokio task per client, popping the tap's ring every
  20 ms. Fewer than 960 samples ready (engine not running yet, or the task fell
  briefly behind the ~5 ms tick thread) is padded with silence rather than skipped —
  simpler than a catch-up state machine, and correct (a silent frame is what a client
  should hear before its mix has anything real to say). **`clock` (TODO M4.7)**: the
  shared engine sample clock (§3.5) at encode time, backed off by exactly `FRAME_SAMPLES`
  (960) — a documented close approximation of "the sample-time of this frame's first
  sample," not exact per-connection buffer-depth accounting (`SampleRing` deliberately
  doesn't expose its own fill level, keeping its RT-safe surface minimal). The samples
  just popped were mixed into the tap's ring by the tick thread roughly one frame
  interval earlier, so the live clock reading overstates this frame's true sample-time
  by about one buffered frame's worth of samples; subtracting `FRAME_SAMPLES` corrects
  for that. Monotonic nondecreasing across frames either way (the shared clock only
  ever advances, and subtracting a fixed constant preserves that), which is what the
  jitter buffer's ordering actually depends on — precision beyond that doesn't matter
  in v1. A send failure (client gone, congested) is logged and dropped, never fatal to
  the task (§3.7).
- **Jitter buffer** (`net::jitter::JitterBuffer`, pure — no tokio/Opus inside):
  buffers arrivals keyed by sequence; once `target_depth` distinct frames are
  buffered it starts playing out from the oldest, advancing one sequence number per
  pop regardless of whether that slot is actually present. A pop reports `Frame`,
  `Missing` (a mid-stream gap — later frames are already buffered), or `Empty` (total
  underrun — nothing buffered at all, which also re-arms buffering so the next real
  arrival re-primes rather than free-running one concealment at a time). Depth grows
  by one, capped at 6, whenever an arriving frame's distance behind the newest
  sequence seen so far exceeds the current depth (that frame would have missed its
  play-out slot); it shrinks back by one, floored at 2, after 50 consecutive
  concealment-free pops (~1 s at the 20 ms cadence) — low latency by default,
  widening only as long as measured jitter demands it. Stale/duplicate arrivals are
  dropped in `push`. Counters: concealments (PLC invocations), late drops, current
  depth.
- **Client receive/decode**: one task per connection (`net::client_audio`) combines
  the QUIC datagram-receive loop and the 20 ms-paced jitter-buffer pop/Opus-decode
  step (PLC via `decode(None)` on `Missing`/`Empty`) — both need to touch the same
  `JitterBuffer`, and it isn't shared across tasks, so one task owns the whole
  pipeline rather than splitting it behind a lock. Decoded PCM lands in a
  pre-allocated `SampleRing`-backed `AudioOut`, exposed as a pull API; nothing plays
  it yet (TODO M4.8 wires it to `cpal` output). The same task's datagram loop also
  handles `METERS`/`TIMELINE` as of TODO M4.7 (see §3.5's implementation notes); a
  datagram whose `kind` this build still doesn't recognize at all is logged at most
  once per connection and dropped.

## 3.5 Clock & timeline alignment

The server's **sample clock** (u64 samples since engine start) is the universal
timestamp for meters, alerts, timeline, replay, and LTC. Clients maintain an offset
estimate via Ping/Pong (EWMA of RTT/2) — good to a few ms, which is ample for aligning
timeline displays and replay requests. No attempt at inter-device _audio_ sync in v1.

While audio is stopped there is no sample clock: `Pong.server_clock` is 0 and the
client ignores it for clock sync (§3.3).

**Implementation (TODO M4.7):**

- **Server clock**: `engine_thread::EngineClock`, an `Arc<AtomicU64>` the tick loop
  publishes every tick (`Relaxed` ordering — every reader only wants "roughly the
  current sample count for a timestamp," nothing here needs a happens-before
  relationship with any other memory the tick touches). Mirrors the exact same
  quantity the tick loop already tracks as `live_edge` for the replay cursor, so
  there's only one definition of "samples since engine start" — not a second,
  independently-incremented counter. `mictrace-server::net::ClockSource` is
  implemented for it directly; `mictrace-desktop`'s `poll_audio_start` hands it to the
  already-running server when audio starts, replacing the M4.2-era
  `PlaceholderClock` (which remains, for tests/dev use only, as a fixed wall-clock-elapsed stand-in).
- **Heartbeat / Ping cadence**: `net::client_session::ClientSession` sends
  `Command::Ping{t: local_monotonic_micros}` every 2 s — §3.7's heartbeat timer,
  reused for both purposes (failure detection *and* this clock-sync exchange) rather
  than running two separate timers for the same wire message.
- **`ClockEstimator`** (`net::clock_sync`, pure — no tokio/I/O): on each `Pong{t,
  server_clock}`, computes `rtt = now - t` and assumes (§3.5's symmetric-latency
  model) the server read `server_clock` at the exchange's midpoint, `now - rtt/2`.
  Keeps an EWMA-blended `(local_time, server_samples)` anchor — not a bare scalar
  offset — so `server_clock_now(local_now)` can extrapolate forward from it at the
  connection's `sample_rate` between heartbeats. EWMA smoothing factor **α = 1/8**
  for both the RTT estimate and the anchor (the same weight RFC 6298's TCP `SRTT`
  smoothing popularized) — responsive to a real link change without chasing every
  heartbeat's individual jitter. The very first sample is a **fast start**: taken
  outright, not damped toward zero by blending against a nonexistent prior estimate.
- **Missed-heartbeat tracking**: a `Ping` that gets no `Pong` before the next
  heartbeat fires counts as a miss; **3 consecutive misses** sets `link_lost` (both on
  `ClockEstimator` and mirrored onto the live `ClientSessionState::Connected.link_lost`
  field the UI polls) — §3.7's "3 misses ⇒ client shows reconnecting." A subsequent
  `Pong` resets the streak. The actual reconnect flow this is meant to trigger is TODO
  M4.8's job; v1 only tracks and surfaces the signal.
- **Client-side meter/timeline consumption**: `net::client_audio`'s datagram loop
  (already handling `AUDIO`) now also handles `METERS`/`TIMELINE` — each kind checked
  against its own last-seen sequence (`DatagramHeader::is_stale`, never compared
  across kinds) before decoding the bare batch payload into `NetworkMeters`
  (latest-wins) or `NetworkTimeline` (a bounded per-channel ring, 300 points/5 min at
  the 1 Hz cadence, mirroring `engine_thread::LatestTimeline`'s shape client-side).
  Every stored row carries the datagram header's server-clock timestamp, so
  `mictrace-desktop`'s eventual (TODO M4.8) rendering can map it onto local time via
  `ClockEstimator` — this is the whole point of a shared sample clock in the first
  place. No UI painting happens below M4.8; this crate only stores data plus the
  clock-mapping input the UI will need.

## 3.6 Permissions

Per paired client, set on the server: `listen` (always), `mark` (mic check, notes,
ack alerts), `edit` (patch, groups, snapshots). Defaults: desktop clients
get `listen+mark+edit`, iOS remotes `listen+mark`.

**Server-only** — never granted to any client, whatever its permissions: alert
thresholds and group threshold overrides (no `Command` changes them at all; a
snapshot recall restores the server's own saved overrides, it does not let a client
choose values), and telemetry source/binding config (`SetReceiverBinding`,
`UpsertTelemetrySource`, `RemoveTelemetrySource` — they exist only because the
server's own UI applies them through the same command path, 04 §4.6). The server
polls the receivers on its own show network, so their wiring is configured where
they're polled, and alerts are evaluated on the server against its own thresholds.

**Enforcement (TODO M4.9)**: `listen` is structurally unrevocable (never a stored
bit, always `true`) so it can never be denied. `mark` gates `SetMicCheck`/`AddNote`/
`AckAlert`/`MarkFault`; `edit` gates `EditChannel`/`RecallSnapshot`; the server-only
telemetry commands are denied from every client, reported as `edit` (the closest
existing `DeniedPermission` value — no wire change); everything else
(`Listen`/`RequestReplay`/`Ping`/`Hello`/`Pair`, plus any future `Command` this build
predates — fail-closed to `edit`) is listen-level and never denied. A denied command
never applies and never mutates state; the offending client alone receives
`Event::Denied` (§3.3's wire details) — client-side, the technician sees a brief,
auto-expiring (~5 s) toast with `detail`, and the affordance for that permission kind
grays out for the rest of that connection (optimistic-until-first-denial; a
mid-session permission grant is only picked back up on reconnect, not automatically —
documented v1 tradeoff, not a bug).

The OSC bridge (§3.8) is deliberately **outside** this model — it has no client
identity and no permissions, and its entire surface (focus, cue/note annotations) is
strictly smaller than what any paired client, even a listen-only one, can observe.

## 3.7 Failure behavior

- Heartbeat: control-stream ping every 2 s; 3 misses ⇒ client shows "reconnecting" and
  retries with backoff, preserving its listen selection to restore on reconnect.
- Server restart: clients rediscover via mDNS, re-handshake, receive fresh
  `StateSnapshot`; sample clock restarts and clients discard cached timeline history
  (epoch id in `Welcome` guards this).
- **Audio stop/start is not a disconnect**: the connection, pairing and the client's
  listen selection survive it. The server re-sends `Welcome` on the live connection
  (§3.3) and the same epoch rule as for a restart applies: the client discards
  session-scoped data and re-seeds its mirror, then re-sends its listen selection.
  Until a `Welcome` with `audio_running` true arrives the client shows the "audio not
  running" state (05 §5.2) and recovers by itself.
- **Launch reconnect (client)**: the client persists one "last server" record — the
  server's certificate fingerprint, the last `host:port` that worked and an
  auto-connect flag — alongside the TOFU known-server record. It is set when a
  connection reaches Connected, cleared when the operator disconnects by hand, and
  kept when the app quits while connected or reconnecting. At launch `--connect` wins
  if given; otherwise a flagged record means the app does not start the local server
  and starts a connect pinned to the saved fingerprint, dialing the saved address
  while browsing mDNS in parallel for a service whose `cert` TXT matches (covers a
  changed IP); whichever reaches the server first wins. A different identity at the
  saved address fails the handshake, never shows a pairing prompt, stops the retrying
  and is reported. A server that answers but asks for pairing (it no longer knows
  this client) also stops the launch reconnect, with a message to connect manually.
  Every such terminal outcome keeps the record, so the next launch tries again; only
  Cancel or a manual Disconnect clears it. A launch auto-connect retries on the reconnect backoff (250 ms,
  500 ms, then 1 s capped) until it connects or the operator cancels; a manually
  started connect keeps the rule above (a first attempt that never connects does not
  retry).
- A slow client only hurts itself: datagrams drop, its Opus stream pauses (per-client
  send queues are bounded).
- OSC peers can never degrade the QUIC clients: bridge sockets are logged-and-dropped
  on every error path (§3.8).

## 3.8 OSC bridge (external integrations)

Third-party show-control tools on the LAN — a cue engine driving the console (e.g.
RCPMix), a QLab/SCS bridge, a Stream Deck panel — annotate mictrace's timeline and
request the A2's attention on a channel without QUIC pairing ceremony, and mictrace
taps alerts back out to them. OSC 1.0 over UDP; a deliberately tiny, unauthenticated
**convenience tier**: it can focus and annotate, never control.

- **Transport**: UDP; the server listens on port **48621** by default — one above the
  QUIC port, so the bridge lives in the same number family — configurable, and bound
  per the same "Listen on" interface selection as the QUIC server (§3.1). **Disabled
  by default**; enabling it adds the `osc` TXT record to the mDNS announce (§3.1) so
  senders can discover the port.
- **Security posture**: no pairing, no auth — OSC here is a data/annotation plane,
  never a control plane. The three inbound addresses below are the entire surface:
  they cannot ack or dismiss alerts, edit the patch, thresholds, groups, transport,
  or pairing — strictly less reach than any paired client (§3.6). Optional
  source-IP allowlist (empty = accept from any peer on a bound interface — show-LAN
  convenience, documented in Settings). Per-peer guards: sustained traffic above
  20 msg/s is dropped + logged once; the annotation addresses are additionally
  capped at 10 entries/min per peer (a flooded notebook is worse than a flashed
  UI). Malformed packets and unknown addresses are dropped and logged at most
  once per peer — forward-compat, the `DeltaPayload::Unknown` philosophy applied
  to UDP.
- **Server-only**: the bridge exists exclusively in the server — `mictrace-server`,
  i.e. the desktop app running in server mode. A client-mode desktop never opens
  an OSC socket in either direction: focus/cue reach clients as ordinary
  control-stream deltas (below), and the alert tap is a server-side emitter. The
  same split as telemetry (04 §4.5) — all external I/O is server-owned.
- **Inbound** — mictrace owns the namespace, so any sender emits the same messages
  (the OSC convention that the receiver owns its address tree):

  | Address           | Args                                       | Semantics                                                                                                                                                                             |
  | ----------------- | ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | `/mictrace/focus` | `i32 ch`, optional `string source`          | "Look at this channel now." Stamped with the server sample clock at receipt and broadcast to all clients (server UI included) as a `FocusChannel` delta. Zero or out-of-range `ch` → drop + log. |
  | `/mictrace/cue`   | `string name`, optional `string source`    | Active cue changed. Persists a Notebook auto-entry (tag `cue`, author = `source` or `"osc"`, muted auto-entry style 05 §5.7) through the standard `AddNote` path, and broadcasts a `CueFired` delta for the live-cue readout (05 §5.4). |
  | `/mictrace/note`  | `string text`, optional `string source`    | Free-form note → Notebook entry, same path.                                                                                                                                             |

  Channel numbers on this wire are **mictrace's own 1-based channels**;
  translating console channel numbers to mictrace channels is the *sender's* job
  (v1 senders assume a straight patch: console input N = mictrace channel N; a
  mapping table is a non-goal until a real show needs one).

- **Outbound**: `/mictrace/alert/<kind>` — `kind` ∈ `peak|fd|silence|battery|low_rf|interference`
  (04 §4.3) — with args `i32 ch` (1-based), `f32 at` (seconds since engine start =
  sample clock ÷ sample rate; OSC has no `u64`), `string id` (decimal `AlertId`),
  sent on the **Active transition** of every alert to each configured target
  (`host:port` list, Settings→Network, default empty). Best-effort UDP: a dead
  target logs periodically, never blocks anything.

- **Wire — client distribution**: focus and cue-fire ride the control stream as two
  new additive `StateDelta` kinds — `FOCUS_CHANNEL = 10` (`DeltaPayload::
  FocusChannel { channel: ChannelId, source: String }`) and `CUE_FIRED = 11`
  (`DeltaPayload::CueFired { name: String, source: String }`) — purely additive
  per the reasoning every kind since `STATE_HASH` documents (old readers skip
  unknown kinds via `DeltaPayload::Unknown`), so no `PROTO_VER` bump and the
  `tests/wire_compat.rs` goldens stay untouched. Neither is mirrored state: both
  are consumed for display and never join `StateSnapshot` or affect `state_hash`
  — `STATE_HASH` already established that a delta need not be state.
- **Server-side application**: inbound cue/note go through the same
  `dispatch_command` chokepoint (04 §4.6) as `Command::AddNote`, under a new
  `CommandOrigin::Osc(peer)` — OSC annotations land in the same stores, the same
  autosave and broadcast machinery, and the same `state_hash` every other
  mutation uses; there is no second write path. The socket lives in
  `mictrace-server::osc` — server-owned external I/O, the same position in the
  crate graph as the telemetry pollers (`rosc` is a `-server`-only dependency;
  `mictrace-engine`/`-proto` untouched, so no bench/miri implications). OSC
  handling never touches the RT tick thread.
- **Failure behavior** (extends §3.7): bind failure is surfaced in Diagnostics and
  nonfatal (the mDNS/bind precedent); inbound and outbound socket errors are
  logged-and-dropped.

TODO M5.15. Presentation: the focus pin in the channel grid (05 §5.2), the live-cue
readout in the transport strip (05 §5.4), auto-entry styling (05 §5.7), and the
Settings section (05 §5.9).

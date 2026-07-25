# Protocol provenance — `mictrace-telemetry`

This crate talks to third-party wireless-microphone receivers (Shure, Sennheiser, and
others) over their control/telemetry protocols. **Every such integration must record here
how its protocol knowledge was obtained, before it merges.** This is a legal and
open-source-hygiene requirement, not paperwork: it documents that mictrace's
implementations come from clean, redistributable sources and never from material we had
no right to use.

## Why this file exists

- **Reverse engineering for interoperability is broadly protected** (US: _Sega v.
  Accolade_, _Sony v. Connectix_; EU: Software Directive Art. 6) — *when done cleanly*.
  A written provenance trail is what distinguishes a clean implementation from one that
  can't be defended.
- **What is not acceptable**, and must never enter this crate:
  - Anything learned under an NDA or from confidential/leaked manufacturer documents.
  - Anything obtained by circumventing a technical protection measure — e.g. decrypting
    or defeating protection on signed firmware or software (DMCA §1201 exposure).
  - Code copied from a source whose license is incompatible with this crate's
    **GPL-3.0-or-later** (notably **AGPL** — its network clause would attach). Copying
    protocol *facts* (message layouts, opcodes, ports) is fine; copying *code* pulls in
    its license.
- **License containment:** protocol code derived from GPL/AGPL reference implementations
  may live here (GPL crate) with attribution, but **must never** be lifted into
  `mictrace-engine` or `mictrace-proto`, which are MIT OR Apache-2.0. CI's `dep-direction`
  job does not check licenses — that boundary is on us.

## What to record for each integration

For every receiver source (`ReceiverSource` impl), add an entry below with:

1. **Protocol + manufacturer**, and the module implementing it.
2. **How the protocol was learned** — public spec (link/version), black-box packet
   capture on our own hardware, or a public open-source reference (name + URL + license).
3. **What was *not* used** — confirm no NDA material and no TPM circumvention.
4. **Copied code, if any** — source project, its license, and where attribution/notices
   are preserved. "None — reimplemented from facts" is the preferred answer.

Use the template at the bottom.

## Integrations

### Sennheiser SSC — Sennheiser (implemented M5.3, pending hardware validation)

- **Module:** src/sennheiser_ssc.rs
- **Protocol:** Sennheiser Sound Control Protocol (SSC v1), JSON-over-UDP :45,
  OSC-style hierarchical addressing with `null`-argument getters. Covers two
  receiver families with genuinely different address trees — modeled as
  `SscFamily::EwDx` and `SscFamily::Digital6000`:
  - **EW-DX** (e.g. EW-DX EM 2): numeric RF metering at `/m/rx<n>/{rssi,rsqi,divi}`,
    numeric transmitter battery percent at `/mates/tx<n>/battery/gauge`, warning
    arrays at `/rx<n>/warnings` and `/mates/tx<n>/warnings`.
  - **Digital 6000** (e.g. EM 6000): no numeric RF metering is exposed in the
    public dev guide at all — only `/rx<n>/active_warnings`, sync state at
    `/rx<n>/active_status`, and a coarse 4-value transmitter battery bucket at
    `/rx<n>/skx/battery` (`"100%"`/`"70%"`/`"30%"`/`"low"`).
- **Source:** two official, first-party Sennheiser developer guides, both freely
  downloadable with no login/NDA click-through:
  - *"Sound Control Protocol (SSC) — Developer's guide for EW-DX"* (covers EW-DX
    EM 2 firmware 1.1.3 and CHG 70N firmware 1.0.6), Sennheiser electronic GmbH &
    Co. KG, Publ. 03/2023.
    <https://www.sennheiser.com/globalassets/digizuite/40838-en-ew-dx_sound_control_protocol_03_2023_en.pdf>
  - *"Sound Control Protocol (SSC) — Developer's guide for Digital 6000"* (covers
    EM 6000 / L 6000), Sennheiser electronic GmbH & Co. KG, TI 1109 v2.2.
    <https://www.sennheiser.com/globalassets/digizuite/41931-en-ti_1109_v2.2_sennheiser_sound_control_protocol_digital_6000_en.pdf>

  Protocol facts only (transport, JSON message syntax, exact SSC address paths,
  field types/ranges, and the worked TX/RX examples reproduced verbatim in the
  module's unit tests) were read from these guides. UDP transport, port 45
  default, and one-datagram-per-message framing are documented in both guides'
  §6.1 "UDP/IP". No third-party OSS reference or reverse engineering was used
  for this integration — the manufacturer publishes SSC as an open developer API.
- **NDA / TPM:** none used — no confidential/NDA material, no circumvention of
  any technical protection measure. Both PDFs are public marketing-site
  downloads, not gated behind any developer program or agreement.
- **Copied code:** none — reimplemented from facts in `src/sennheiser_ssc.rs`,
  including a hand-rolled JSON parser (not derived from any third-party JSON
  library) to keep this crate dependency-light per `AGENTS.md`.
- **Deviation from the milestone's sketched `SscConfig` shape:** an explicit
  `family: SscFamily` field was added (mirroring `shure_slp::SlpFamily`) once
  the two device families' address trees turned out to differ this much — see
  above. Not knowable before reading the actual docs.
- **Fields pending ⛔ HUMAN hardware validation** (no EW-DX or Digital 6000
  hardware was available to confirm against; all of the below are documented
  choices/interpretations, not blind guesses, but are unverified against a real
  receiver):
  1. **EW-DX carrier-lock inference:** `carrier` is derived as "heard from this
     channel at all, and its most recent `warnings` array does not contain
     `NoLink`" — the dev guide doesn't state whether `NoLink` is guaranteed to
     appear promptly on link loss, or whether other warning combinations (e.g.
     `LowSignal` alone) should also suppress `carrier`.
  2. **EW-DX single RSSI value:** `/m/rx<n>/rssi` is a single post-diversity-
     combiner reading, not per-antenna A/B levels like Shure's SLP — mapped to
     `rf_a_dbm` with `rf_b_dbm` left `None`. The `divi` (active-antenna: none/A/B)
     indicator is tracked in `ChannelState` but has no field to land on in
     `TelemetrySample`. Unconfirmed whether real EW-DX hardware ever reports
     per-branch levels through some other undocumented path.
  3. **Digital 6000 `"low"` battery bucket → 10%:** the dev guide's
     `/rx<n>/skx/battery` only defines the four wire strings `"100%"`/`"70%"`/
     `"30%"`/`"low"` — `"low"` has no stated percent equivalent; `10` was chosen
     as a conservative placeholder (see `d6000_battery_percent` in the module).
  4. **Digital 6000 carrier-lock inference:** derived from
     `/rx<n>/active_status[0] == "SyncOK"`. Untested against real
     `SyncFail`→`SyncOK` reconnect transitions or timing.
  5. **Digital 6000 has no numeric RF-quality field** in this dev guide revision
     (TI 1109 v2.2), so `quality`/`rf_a_dbm`/`rf_b_dbm` are always `None` for that
     family. Flagging in case a firmware/protocol revision beyond v2.2 adds one
     that this guide doesn't cover.

### Shure SLP — Shure (implemented M5.2, pending hardware validation)

- **Module:** src/shure_slp.rs
- **Naming caveat (worth knowing before reading anything else here):** the module name,
  and `spec/`+`TODO.md`'s "SLP" label, conflate two different Shure protocols. Shure's
  *SLP* is the UDP-multicast **discovery** protocol (group `239.255.254.253:8427`) — the
  one implemented in `src/discovery/`, not here. What this module actually speaks is the
  **command-strings** interface: ASCII `< GET/REP >` over a raw TCP socket on port 2202,
  documented by Shure as its AMX/Crestron third-party-control interface. The names are
  backwards; renaming is deferred rather than done silently mid-milestone, but do not
  read `shure_slp.rs` expecting the discovery protocol.
- **Protocol:** Shure receiver telemetry protocol ("SLP"), plain-ASCII `< GET/REP >`
  polling over TCP port 2202, plus the device-pushed `< SAMPLE >` metering messages that
  the same connection may receive. Covers the ULX-D/QLX-D, Axient Digital (AD), and
  SLX-D receiver families. mictrace is **read-only** on this protocol — it issues `GET`
  only and never writes any property, `METER_RATE` included (X.18). `SAMPLE` is still
  parsed, because another control system on the network may have metering enabled and
  the receiver pushes to every connected client.
- **Source:** two independent sources — first-party command-strings documentation for
  ULX-D, and an OSS reference for the families that documentation does not cover:
  - *"ULX-D Command Strings"*, Shure Incorporated — official first-party protocol
    documentation, freely readable with no login, NDA, or click-through:
    <https://www.shure.com/en-US/docs/commandstrings/ULXD>. That page is client-rendered
    (the HTML it serves is a JavaScript shell); the readable content it fetches is at
    <https://pubs2-api.prod.shureweb.eu/documents/public/render/8338.html.twig>.
    Consulted 2026-07-24. Facts taken from it: TCP port 2202; the `< … >` message
    framing; the channel-`x` convention (`0` = all channels, `1`–`4` = individual
    channels); that with the exception of the metered properties a device sends a
    `REP` whenever a value changes, so most properties need no polling, while the
    metered ones (`RX_RF_LVL`, `RF_ANTENNA`, `AUDIO_LVL`) do *not* auto-report but
    remain readable with `GET`; `METER_RATE`'s `00100`–`99999` ms range and that
    `< SET x METER_RATE 00000 >` is the documented way to turn metering **off**; the
    `SAMPLE` layout `< SAMPLE x ALL nn aaa eee >` (`nn` the diversity LEDs, `aaa` the
    RF level on the in-use antenna, `eee` the audio level); the `RF_ANTENNA` value set
    `AX` / `XB` / `AB` (the latter "not possible on ULXD4") / `XX`; and the `RX_RF_LVL`
    encoding (see below). `REP ERR` is the documented response to a malformed or
    out-of-range command.
  - **Black-box capture on our own hardware**, 2026-07-23: 8 ULX-D receivers on fw
    2.8.6.0, read-only `GET` polling plus a metering subscription. Raw transcripts,
    RF-walk traces and analysis are committed under `fixtures/hardware-2026-07-23/`
    (see that directory's README). This is where the `METER_RATE` persistence finding
    below comes from, and it supplies the live `SAMPLE` metering format and the paired
    RF dropout/fade traces M5.6's fusion work builds against.
  - OSS reference: `bitfocus/companion-module-shure-wireless`
    <https://github.com/bitfocus/companion-module-shure-wireless> (MIT). Protocol facts
    only (message framing, `REP`/`SAMPLE` field layouts, byte offsets, RF-level/quality
    encodings) were read from that project's source to document the wire format; its code
    was not copied or translated line-by-line. This remains the **only** source for the
    Axient Digital and SLX-D field layouts.
- **Resolved by the official doc — the ULX/QLX RF dBm offset.** M5.2 flagged a
  discrepancy in the OSS reference: its code computes `dBm = raw - 128` while its own
  comment claims `-120`; we followed the code and flagged it for hardware validation.
  The Shure documentation settles it for ULX-D, verbatim under `RX_RF_LVL`: *"Numeric,
  3-character fixed output per antenna / Units: dBm / The actual value = the reported
  value - 128 / Value range as reported over command strings: 000 - 255 / Value range
  after conversion to the actual value: -128 - 127 dBm."* `-128` is correct for
  ULX-D/QLX-D; the reference's comment was wrong. This closes that one item only — it
  does **not** discharge the ⛔ HUMAN black-box hardware validation that is still the
  outstanding half of M5.2.
- **Scope of the official doc: ULX-D only.** It documents no other family. The AD and
  SLX-D parsers still use `dBm = raw - 120` from the OSS reference, still unvalidated
  and now the only remaining instance of that discrepancy class. Likewise, whether AD
  and SLX-D expose `RX_RF_LVL`/`RF_ANTENNA` as GET-able properties at all, and AD's
  native 0–5 quality and second-antenna field, have no first-party citation — do not
  assume they mirror ULX-D. Until our own hardware confirms them, treat all AD/SLX-D
  field offsets and sentinels as "believed correct per the reference implementation,
  not yet independently confirmed."

  Two consequences of that uncertainty are deliberate choices in the polled path, not
  oversights. (1) **AD never infers carrier from RF level.** SLX-D has no `RF_ANTENNA`
  property, so `parse_sample_slx` infers carrier from a level threshold; AD *does*
  report an antenna, and `parse_sample_ad` has always taken carrier only from it.
  Extending the SLX threshold to AD would silently change that family's carrier
  semantics — at AD's `-120` offset our own rig's noise floor (raw 026–034) already
  clears the threshold, so every idle channel would read carrier-present and suppress
  the `!carrier` low-RF branch. AD therefore publishes nothing until an antenna value
  arrives. (2) If AD or SLX-D turn out not to answer the RF `GET`s at all, those
  families lose RF entirely rather than reporting something invented; the `SAMPLE`
  parsers are retained intact as a passive fallback for a rack where another control
  system has metering enabled, and a one-shot `tracing::warn` records the absence.
- **`METER_RATE` is device-persistent — verified on our own hardware, 2026-07-23.**
  Setting it is not scoped to your connection: closing the socket does **not** stop
  metering, the device keeps generating it, and the value reads back over `GET` as
  authoritative device state. Worse, clearing it proved unreliable — issuing the reset
  `SET` on the *same* socket that had been metering through a long capture failed both
  times attempted (the device stayed at `00100`), while a **fresh** connection succeeded
  3/3. The mechanism was not characterised.

  This is the empirical basis for X.18's rule that mictrace never writes `METER_RATE` in
  either direction. A tool that enables metering mutates state every other control system
  on the network sees, may be unable to reliably undo it, and cannot turn it off on
  disconnect without risking killing metering something else depends on. Not writing it
  is the only option with no failure mode.
- **NDA / TPM:** none used — no confidential/NDA material, no circumvention of any
  technical protection measure. The reference project is itself a clean-room/public
  community integration, not derived from Shure NDA material as far as we could
  determine.
- **Copied code:** none — reimplemented from facts in `src/shure_slp.rs`. No code from
  `companion-module-shure-wireless` was copied, adapted, or translated; only the
  protocol facts enumerated above were used, per this file's "Copying protocol facts is
  fine; copying code pulls in its license" policy.

### Shure device announce (discovery) — Shure (implemented X.14, hardware-validated)

- **Module:** src/discovery/announce.rs
- **Protocol:** periodic unsolicited device announcement, UDP multicast
  `239.255.254.253:8427`, ~4.1 s interval (chargers ~4.24 s). Payload is an
  ESTA/ACN-style datagram: a 20-byte binary header (`u16` big-endian total length at
  `[3..5]`, ASCII language tag `"en"` at `[14..16]`, `u16` big-endian payload length at
  `[18..20]`) followed by a NUL-terminated ASCII `(key=value),(key=value),…` list. Keys
  consumed: `cid` (stable device id; its first 8 hex digits are octets 2–5 of the
  device's control MAC), `acn-fctn` (device function — `ULXD4_RX`, `ULXD2_RX`,
  `CH_SBRC`), `acn-uacn` (user/model string, e.g. `ULXD4Q G50 REV3`), and
  `csl-esta.dmp` (self-reported IP).
- **Source:** black-box packet capture on our own hardware, 2026-07-24 — a rig of 7×
  ULXD4Q + 1× ULXD4D receivers and 4× SBRC chargers on a network we control and are
  authorized to test. Capture was **passive**: the listener joined the multicast group
  and recorded announcements the devices send unprompted. No probe, poll, or crafted
  packet was needed or sent to elicit them, and no device setting was written. The
  header field offsets above were derived by observing that the two length fields hold
  self-consistent values across three device classes of differing payload length
  (321 / 316 / 317 bytes); the `(k=v)` body is plain ASCII and needed no derivation.
  The general ACN/ESTA framing convention this resembles is public
  (ANSI E1.17 / EPI-19), and no manufacturer document was consulted.
- **`METER_RATE` is device-persistent — verified on our own hardware, 2026-07-23.**
  Setting it is not scoped to your connection: closing the socket does **not** stop
  metering, the device keeps generating it, and the value reads back over `GET` as
  authoritative device state. Worse, clearing it proved unreliable — issuing the reset
  `SET` on the *same* socket that had been metering through a long capture failed both
  times attempted (the device stayed at `00100`), while a **fresh** connection succeeded
  3/3. The mechanism was not characterised.

  This is the empirical basis for X.18's rule that mictrace never writes `METER_RATE` in
  either direction. A tool that enables metering mutates state every other control system
  on the network sees, may be unable to reliably undo it, and cannot turn it off on
  disconnect without risking killing metering something else depends on. Not writing it
  is the only option with no failure mode.
- **NDA / TPM:** none used — no confidential/NDA material, no circumvention of any
  technical protection measure. Nothing was decrypted, unpacked, or defeated: the
  announcements are broadcast in cleartext to any listener on the segment.
- **Copied code:** none — reimplemented from facts in `src/discovery/announce.rs`.
- **Known non-exhaustiveness:** the observed device set covers ULX-D receivers and SBRC
  chargers only. `acn-fctn` values for Axient Digital, SLX-D, and Sennheiser gear are
  unknown; unrecognized values are skipped rather than guessed at. The group is
  explicitly **not** Shure-only — a Yamaha console on the same segment announces on it
  too — so classification keys off `acn-fctn`, never off group membership. Channel count
  is confirmed over TCP :2202 (`< GET 0 ALL >`) rather than inferred from `acn-fctn`,
  which is only a family hint.

---

## Entry template

```
### <Protocol> — <manufacturer> (<milestone/status>)

- **Module:** src/<file>.rs
- **Protocol:** <name/version>
- **Source:** <public spec (title+version+link) | black-box capture on our hardware |
  OSS reference: <name> <url> (<license>)>
- **NDA / TPM:** none used — no confidential/NDA material, no circumvention of any
  technical protection measure.
- **Copied code:** <none — reimplemented from facts | <source> (<license>), notices
  preserved in <path>>
```

## Module-header reminder

Each protocol module should carry a short header pointing back here, e.g.:

```rust
//! Shure SLP receiver telemetry (`ReceiverSource`).
//!
//! Protocol provenance: see this crate's PROVENANCE.md. Implemented from
//! <public spec / black-box capture / named OSS reference + license> — no
//! NDA material, no circumvention of any technical protection measure.
```

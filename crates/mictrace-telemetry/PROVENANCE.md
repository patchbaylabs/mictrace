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

### Sennheiser SSC — _planned (M5.1)_

- **Protocol:** Sennheiser Sound Control Protocol (SSC), OSC/JSON-based.
- **Source:** Sennheiser's publicly published SSC documentation. _(Fill in exact
  document title + version when implemented.)_
- **NDA / TPM:** none used.
- **Copied code:** none — reimplemented from the public spec.

### Shure SLP — Shure (implemented M5.2, pending hardware validation)

- **Module:** src/shure_slp.rs
- **Protocol:** Shure receiver telemetry protocol ("SLP"), plain-ASCII `< GET/SET/REP >`
  polling and `< SAMPLE >` push metering over TCP port 2202. Covers the ULX-D/QLX-D,
  Axient Digital (AD), and SLX-D receiver families.
- **Source:** OSS reference: `bitfocus/companion-module-shure-wireless`
  <https://github.com/bitfocus/companion-module-shure-wireless> (MIT). Protocol facts
  only (message framing, `REP`/`SAMPLE` field layouts, byte offsets, RF-level/quality
  encodings) were read from that project's source to document the wire format; its code
  was not copied or translated line-by-line. Black-box validation against our own
  ULXD4Q hardware is the outstanding ⛔ HUMAN half of M5.2 — until that lands, treat the
  field offsets/sentinels here as "believed correct per the reference implementation,
  not yet independently confirmed," most notably the ULX/QLX RF dBm offset (the
  reference computes `dBm = raw - 128` but its own comment claims `-120`; we followed
  the code, not the comment, and flagged the discrepancy for hardware validation).
- **NDA / TPM:** none used — no confidential/NDA material, no circumvention of any
  technical protection measure. The reference project is itself a clean-room/public
  community integration, not derived from Shure NDA material as far as we could
  determine.
- **Copied code:** none — reimplemented from facts in `src/shure_slp.rs`. No code from
  `companion-module-shure-wireless` was copied, adapted, or translated; only the
  protocol facts enumerated above were used, per this file's "Copying protocol facts is
  fine; copying code pulls in its license" policy.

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

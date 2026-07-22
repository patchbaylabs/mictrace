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

### Shure SLP — _planned (M5.1)_

- **Protocol:** Shure receiver telemetry protocol.
- **Source:** _(Fill in: public open-source reference project(s) — name, URL, license —
  and/or black-box packet capture on our own hardware.)_
- **NDA / TPM:** none used — no confidential docs, no firmware decryption/circumvention.
- **Copied code:** _(Fill in: "none — reimplemented from facts", or source project +
  license + where notices are preserved.)_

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

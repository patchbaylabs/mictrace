# Contributing to mictrace

Thanks for your interest in mictrace. This document covers the two things every
contribution needs — a Developer Certificate of Origin sign-off, and, for protocol
code, a provenance note — plus the usual build/test gates.

## Developer Certificate of Origin (DCO)

mictrace uses the [Developer Certificate of Origin](DCO) (DCO 1.1) rather than a CLA.
There is no copyright assignment: you keep the copyright to your contribution and license
it to the project under the crate's existing license (see [`README.md`](README.md#license)).

By signing off, you certify that you have the right to submit your contribution under that
license — the four points in the [`DCO`](DCO) file. This matters most for **protocol and
device-integration code**, where "I have the right to submit this" is exactly the question
that keeps the project clean (see below).

### How to sign off

Add a `Signed-off-by` line to every commit, using your real name and an email you can be
reached at:

```
Signed-off-by: Jane Developer <jane@example.com>
```

Git can add it for you:

```bash
git commit -s -m "your message"
```

The sign-off name/email must match the commit author. CI checks every commit in a PR for a
matching sign-off (see [`.github/workflows/dco.yml`](.github/workflows/dco.yml)). To fix a
PR whose commits are missing it, amend/rebase with `-s` and force-push.

## Protocol and device-integration contributions

If your change teaches mictrace to talk to a manufacturer's receiver (anything in
`crates/mictrace-telemetry/`), you **must** update that crate's
[`PROVENANCE.md`](crates/mictrace-telemetry/PROVENANCE.md) with how you learned the
protocol, and add the module-header note it describes. In short:

- **OK:** public/published protocol specs; black-box packet capture on hardware you own;
  protocol *facts* (message layouts, opcodes, ports) read from public open-source projects.
- **Not OK:** anything under NDA or from confidential/leaked docs; anything obtained by
  circumventing firmware/software protection; **code** copied from a license incompatible
  with the target crate (this crate is GPL-3.0-or-later — AGPL code and its network clause
  do not belong here, and no GPL-derived code may move into the MIT/Apache
  `mictrace-engine`/`mictrace-proto`).

PRs adding an integration without a provenance entry will not be merged. Your DCO sign-off
is your certification that the entry is accurate.

## Building, testing, and style

The full contributor workflow — toolchain, build/test commands, the CI gates, and code
style — lives in [`AGENTS.md`](AGENTS.md). Before opening a PR, make sure these pass:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

One task in [`TODO.md`](TODO.md) ≈ one PR. When a change contradicts `TODO.md`, update
`TODO.md` in the same PR — the [`spec/`](spec/) is the tie-breaker.

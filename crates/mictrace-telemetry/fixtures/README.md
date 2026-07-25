# `mictrace-telemetry` fixtures

Captured protocol data from real wireless-microphone hardware. All of it was recorded
on our own rig, read-only — see this crate's `PROVENANCE.md` for the full provenance
entries these directories back.

Three directories, three different jobs. The distinction matters when deciding where a
new capture belongs:

| Directory | What it is | Wired into tests? |
|---|---|---|
| `discovery/` | Byte-exact UDP announce datagrams | **Yes** — `include_bytes!` in `src/discovery/announce.rs` |
| `confirm/` | Byte-exact `< GET 0 ALL >` reply streams | **Yes** — `include_str!` in `src/discovery/confirm.rs` and `src/shure_slp.rs` |
| `hardware-2026-07-23/` | An annotated capture *session* — transcripts, RF-walk logs, timelines, analysis, the capture script | **No** — reference material |

## Test inputs vs. session records

`discovery/` and `confirm/` are **parser inputs**. Every file is one complete message or
stream exactly as it came off the wire, with nothing added, reordered, or annotated. A
test asserts against them, so editing one for readability breaks a test — and worse, a
"tidied" fixture silently stops representing what the hardware actually sends.

`hardware-2026-07-23/` is a **record of a capture session**: what we did, what came back,
and what we concluded. It contains human-written analysis alongside raw logs, which is
exactly what makes it unsuitable as a test input and valuable as documentation. Its
README carries the findings, including the `METER_RATE` device-persistence result that
X.18's read-only design rests on.

Some content is deliberately duplicated across the two kinds. `hardware-2026-07-23/
ulxd4q_39_getall.txt` and `confirm/y005_ulxd4q.txt` are both `GET 0 ALL` from the same
receiver — the first is the annotated transcript, the second is the byte-exact stream a
parser test consumes. Neither is redundant; they answer different questions.

## Adding a capture

- Is a test going to assert against it? → a new subdirectory alongside `discovery/` and
  `confirm/`, byte-exact, with a README recording provenance and per-file roles.
- Is it a session you want the reasoning from later? → a new `hardware-<date>/`
  directory, and add the findings to `PROVENANCE.md` if they change how we implement
  anything.

Either way, record how it was obtained before it merges — that requirement is
`PROVENANCE.md`'s, and it applies to captures as much as to code.

## Coverage limits

Everything here is ULX-D receivers and SBRC chargers. There is no Axient Digital,
SLX-D, or Sennheiser capture in this corpus, so any field layout for those families is
reference-derived and unvalidated. `PROVENANCE.md` says which.

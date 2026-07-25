# Discovery announce fixtures

Verbatim UDP payloads captured from the multicast device-announce group
`239.255.254.253:8427`, for `src/discovery/announce.rs`'s parser tests (TODO X.14).

**Provenance:** passive black-box capture on our own ULX-D lab rig, 2026-07-24. The
listener joined the multicast group and recorded announcements the devices send
unprompted — no probe, poll, or crafted packet was sent, and no device setting was
written. See this crate's `PROVENANCE.md` ("Shure device announce (discovery)") for the
full entry.

Each file is one complete datagram payload, exactly as received (no framing added,
no trailing NUL stripped).

| File | Device | `acn-fctn` | Bytes | Role in tests |
|---|---|---|---|---|
| `ulxd4q_receiver.bin` | Shure ULXD4Q (4-channel) | `ULXD4_RX` | 321 | 4-channel receiver |
| `ulxd4d_receiver.bin` | Shure ULXD4D (2-channel) | `ULXD2_RX` | 316 | 2-channel receiver |
| `sbrc_charger.bin` | Shure SBRC (8-bay charger) | `CH_SBRC` | 317 | non-receiver: addable, not bindable |
| `foreign_yamaha_console.bin` | Yamaha console | `Yamaha Console` | 278 | **negative case — must be skipped** |

## Why the Yamaha fixture matters

The announce group is not Shure-only. A Yamaha console on the same segment announces on
it with the same ESTA/ACN framing, so a parser that treats "arrived on this group" as
"is a Shure receiver" will happily invent a telemetry source for a mixing console.
Classification must key off `acn-fctn`, and unrecognized values must be skipped rather
than guessed at.

## Verified properties

These hold for all four files and are what the parser tests should assert:

- `u16` big-endian at `[3..5]` equals the total payload length.
- ASCII `"en"` at `[14..16]`.
- `u16` big-endian at `[18..20]` equals the `(k=v)` body length; the body starts at
  offset 20 and is followed by exactly one `0x00` terminator, so
  `20 + kv_len + 1 == len`.
- Each device's announce is **byte-identical across repeated announcements** — there is
  no timestamp, sequence number, or uptime counter in the payload. Hardcoding these
  bytes as fixtures is therefore stable, not a snapshot of one moment.

## `cid` caveat

Only the **first 8 hex digits** of `cid` are device-unique; the remainder
(`-0000-11DD-A000-000EDDCCCCCC`) is a constant vendor-namespace suffix, byte-identical
across all four devices here — including the Yamaha. Those 8 digits are octets 2–5 of
the device's own MAC, confirmed against ARP for every fixture (e.g. the Yamaha's
`ac:44:f2:6e:1f:54` → `F26E1F54`, the ULXD4Q's `00:0e:dd:a1:c0:dd` → `DDA1C0DD`).

Two consequences for X.16's stable `source_id`: the full `cid` string is a poor
uniqueness key (most of it is constant), and the 8-digit prefix is unique per *network
interface*, not per chassis — a ULXD4Q's Dante ports have their own MACs and would
yield different values. Only the control interface announces, so this is well-defined
in practice, but it is a property of the capture rather than a documented guarantee.

## Coverage limits

ULX-D receivers and SBRC chargers only. No Axient Digital, SLX-D, or Sennheiser device
was present, so their `acn-fctn` values are unknown and unrepresented here.

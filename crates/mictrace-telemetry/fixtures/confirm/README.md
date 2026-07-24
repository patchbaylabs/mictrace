# Confirm-probe fixtures (`< GET 0 ALL >` replies)

Verbatim TCP :2202 replies to a single `< GET 0 ALL >`, for the X.15 confirm probe's
parser tests and as a reference for the ULX-D/SBRC `REP` vocabulary.

**Provenance:** black-box capture on our own ULX-D lab rig, 2026-07-24. `GET` is a
read-only query — no `SET` was sent and no device setting was written. See this crate's
`PROVENANCE.md` ("Shure SLP") for the integration's full entry.

Each file is one complete reply stream exactly as received. Verified before commit:
every file ends on a closed `>` frame and contains zero bytes outside `< … >` framing,
so none was truncated by the capture's read timeout.

| File | Model | Device name | FW | Ch | Bytes |
|---|---|---|---|---|---|
| `sbrc1_all_bays_empty.txt` | SBRC | SBRC 1 | 1.1.6.0 | 8 | 3269 |
| `sbrc2_mixed.txt` | SBRC | SBRC 2 | 1.1.6.0 | 8 | 3263 |
| `sbrc3_all_bays_full.txt` | SBRC | SBRC 3 | 1.1.6.0 | 8 | 3253 |
| `sbrc4_all_bays_full.txt` | SBRC | SBRC 4 | 1.1.6.0 | 8 | 3253 |
| `y005_ulxd4q.txt` | ULXD4Q | Y005-ULXD1-4 | 2.8.6.0 | 4 | 4065 |
| `y006_ulxd4q.txt` | ULXD4Q | Y006-ULXD5-8 | 2.8.6.0 | 4 | 4065 |
| `y007_ulxd4q.txt` | ULXD4Q | Y007-ULXD9-12 | 2.8.6.0 | 4 | 4065 |
| `y008_ulxd4q.txt` | ULXD4Q | Y008-ULXD13-16 | 2.8.6.0 | 4 | 4065 |
| `y009_ulxd4q.txt` | ULXD4Q | Y009-ULXD17-20 | 2.8.6.0 | 4 | 4065 |
| `y010_ulxd4q.txt` | ULXD4Q | Y010-ULXD21-24 | 2.8.6.0 | 4 | 4065 |
| `y011_ulxd4q_h50.txt` | ULXD4Q | Y011-ULXD25-28 | 2.8.7.0 | 4 | 4065 |
| `y013_ulxd4d.txt` | ULXD4D | Y013-ULXD29-30 | 2.8.6.0 | 2 | 2393 |

The full set is kept because re-capturing needs physical access to the rig. For tests,
these five carry the distinct cases; the rest are near-identical siblings:

- **`y005_ulxd4q.txt`** — baseline 4-channel receiver.
- **`y013_ulxd4d.txt`** — 2-channel receiver. Channel count must come from the highest
  `REP <ch>` index in the reply, not from the announce's `acn-fctn` family hint.
- **`y011_ulxd4q_h50.txt`** — different band (H50 vs G50) and firmware (2.8.7.0 vs
  2.8.6.0), same field layout. Guards against over-fitting the parser to one firmware.
- **`sbrc2_mixed.txt`** — charger with bays 1–5 empty and 6–8 populated, so both
  `NO_BATT` and `FULL` states appear in one file.
- **`sbrc1_all_bays_empty.txt`** — every field at its sentinel; the all-absent edge case.

## Field-shape notes worth encoding as tests

- **Braced values are fixed-width, space-padded** — `{ULXD4Q                          }`.
  Parsers must trim; the padding width differs per field, so it can't be hardcoded.
- **Channel numbering is 1-based**, matching the receiver's front panel and
  `shure_slp.rs`'s existing convention.
- **Sentinels mean "no data", not a value.** With every transmitter powered off, these
  captures are dense in them: `BATT_CHARGE 255`, `BATT_BARS 255`, `BATT_RUN_TIME 65535`,
  `BATT_TIME_TO_FULL 65535`, `TX_TYPE UNKN`, `RF_ANTENNA XX`. `shure_slp.rs`'s
  `parse_known_u8(value, 255)` already handles the `255` case correctly — these fixtures
  are what confirms that against real hardware rather than against the OSS reference.
  `RF_ANTENNA XX` and `TX_TYPE UNKN` are *not* currently parsed.
- **`RX_RF_LVL` is present and non-zero even with no transmitter** (26–34 here) — it is
  the noise floor, not evidence of carrier. Carrier lock must not be inferred from it.
- **`NET_SETTINGS` appears three times per receiver** (`SC`, `D1`, `D2`) with the
  control and both Dante interfaces. Only `SC` answers on :2202. This is the mapping
  that correlates a receiver with its Dante audio channels.
- **`METER_RATE 00000`** on every channel — push metering is off on this rig, so these
  replies contain no `SAMPLE` lines. `SAMPLE` framing is covered by `shure_slp.rs`'s
  own unit tests, not here.

## Coverage limits

ULX-D receivers and SBRC chargers only, all transmitters powered off. No Axient
Digital or SLX-D device was present, and no live-transmitter reply (real battery, RF
link, `TX_TYPE`, `TX_DEVICE_ID`) was captured — that remains the outstanding ⛔ HUMAN
half of M5.2.

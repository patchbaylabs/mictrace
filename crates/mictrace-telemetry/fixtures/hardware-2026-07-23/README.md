# Shure ULXD command-strings capture — 2026-07-23

> **Provenance:** black-box capture on our own hardware + Shure's public command-strings
> docs. No NDA material, no TPM circumvention, no third-party code. See the crate's
> `PROVENANCE.md` ("Shure SLP" entry) before implementing the source.
>
> **Contains internal network detail** (real IPs/MACs/device names). Fine while the repo is
> private; **scrub before this goes public / into an open-source release.**

Read-only capture from live hardware for M5.1/M5.2 (`mictrace-telemetry` Shure source).
Captured via TCP command strings (AMX/Crestron raw socket, **port 2202**) on the
**Shure Control** network. No `SET` sent except a transient `METER_RATE` enable that was
reset to `00000` afterward (session-scoped; socket also closed).

## Network topology (IMPORTANT — two interfaces per receiver)

Each receiver exposes separate IPs for **Shure Control (SC)** and **Dante audio (D1/D2)**.
Command strings + SLP discovery live on **SC only**; the Dante IPs refuse 2202.
Confirmed from the device's own `NET_SETTINGS` reply on unit Y005:

```
< REP NET_SETTINGS SC MANUAL 010.249.002.039 255.255.255.000 010.249.002.001 00:0E:DD:A1:C0:DD >
< REP NET_SETTINGS D1 MANUAL 010.249.002.021 255.255.255.000 010.249.002.001 00:0E:DD:F3:B0:F3 >
< REP NET_SETTINGS D2 MANUAL 010.249.003.021 255.255.255.000 000.000.000.000 00:0E:DD:F3:B0:F4 >
```

So `.39 (SC) == .21 (D1)` are the same physical unit. The `.21–.28` list is the Dante
Primary side; **control is `.39–.46`.**

## Inventory (Shure Control subnet 10.249.2.0/24)

| SC IP | Model  | Device name    | Channels | Dante D1 |
|-------|--------|----------------|----------|----------|
| .39   | ULXD4Q | Y005-ULXD1-4   | 1–4      | .21      |
| .40   | ULXD4Q | Y006-ULXD5-8   | 5–8      | .22      |
| .41   | ULXD4Q | Y007-ULXD9-12  | 9–12     | .23      |
| .42   | ULXD4Q | Y008-ULXD13-16 | 13–16    | .24      |
| .43   | ULXD4Q | Y009-ULXD17-20 | 17–20    | .25      |
| .44   | ULXD4Q | Y010-ULXD21-24 | 21–24    | .26      |
| .45   | ULXD4Q | Y011-ULXD25-28 | 25–28    | .27      |
| .46   | ULXD4D | Y013-ULXD29-30 | 29–30    | .28      |

7× ULXD4Q + 1× ULXD4D = **30 wireless channels**. Firmware **2.8.6.0** on all.
Also on 2202: **4× SBRC** networked battery chargers (.133=SBRC 3, .135=SBRC 2,
.136=SBRC 4, .137=SBRC 1) — relevant to M5.7 battery-health, not RF monitoring.

## Protocol shape

- Framing: `< VERB [chan] PARAM [args] >`. ASCII, `<`/`>` delimited, space-separated.
  No newline needed; `>` terminates. Requests: `GET`/`SET`. Replies: `REP`. Metering push: `SAMPLE`.
- String values are **fixed-width, brace-delimited, space-padded**: `{ULXD4Q  }`,
  `{Y005-ULXD1-4                   }`. Parser must strip braces + trailing spaces.
- Channel index is 1-based; `0`/device-level params carry no channel token.
- `< GET n ALL >` dumps a channel; `< GET 0 ALL >` dumps device-level. A per-channel
  `ALL` reply is **prefixed by the full device-level block each time** — dedupe on parse.

### Sentinels = "no transmitter linked / unknown" (all TX were OFF at capture)
`BATT_BARS 255`, `BATT_CHARGE 255`, `BATT_HEALTH 255`, `BATT_TEMP_C/F 255`,
`BATT_RUN_TIME 65535`, `BATT_CYCLE 65535`, `TX_OFFSET 255`, `RF_ANTENNA XX`,
`TX_TYPE/BATT_TYPE/TX_RF_PWR/TX_*_LOCK/TX_MUTE_STATUS UNKN`, `TX_DEVICE_ID/TX_FW_VER {   }`.

### Metering (M5.4)
`< SET n METER_RATE 00100 >` (ms, 5-digit, `00000`=off) → device pushes:
```
< SAMPLE {chan} ALL {antenna} {rx_rf_lvl} {audio_lvl} >     e.g.  < SAMPLE 1 ALL XB 075 000 >
```
antenna is 2 chars, one per diversity branch: `X`=idle, `A`/`B`=receiving on that branch,
so `XB`/`AX`=diversity picking one branch, `XX`=neither locked (no/lost signal). rx_rf_lvl
and audio_lvl are 3-digit. One SAMPLE per channel per METER_RATE tick.

**GOTCHA (verified on hardware): `METER_RATE` is DEVICE-PERSISTENT, not per-connection.**
Closing the socket does NOT stop it — the setting persists and the device keeps generating
metering. A client MUST explicitly `SET ... METER_RATE 00000` to stop it, and **read back
`GET METER_RATE` to confirm** — the reply is authoritative device state.

Reliability finding (not fully mechanistically explained): sending the reset `SET` on the
SAME socket that had been flooding metering for a long capture **failed both times** here
(device kept ch1 at `00100`), whereas resetting on a **FRESH connection succeeded every
time (3/3)**. An isolated short flood-then-reset on the same socket worked, so the failure
needs the full long-capture state to reproduce and isn't characterized. **Practical rule for
the M5.2 client: disable metering (and verify) on a clean control connection, don't rely on
the streaming socket's teardown.** The `rf_walk_capture.py` teardown now does exactly this.

### Parameter vocabulary (from `GET ALL`, fw 2.8.6.0)
- Device: `MODEL FW_VER DEVICE_ID POWER_LOCK FREQUENCY_DIVERSITY_MODE AUDIO_SUMMING_MODE
  HIGH_DENSITY MENU_LOCK GAIN_LOCK SYNC_LOCK SCAN_LOCK ENCRYPTION ENCRYPTION_REGENERATE_KEY
  NA_DEVICE_NAME NET_SETTINGS`
- Per-channel: `CHAN_NAME NA_CHAN_NAME METER_RATE AUDIO_GAIN AUDIO_MUTE AUDIO_LVL GROUP_CHAN
  FREQUENCY RF_INT_DET RX_RF_LVL RF_ANTENNA BATT_BARS BATT_TYPE BATT_RUN_TIME BATT_HEALTH
  BATT_CHARGE BATT_CYCLE BATT_TEMP_C BATT_TEMP_F TX_OFFSET TX_RF_PWR TX_MUTE_STATUS TX_TYPE
  TX_DEVICE_ID TX_PWR_LOCK TX_MENU_LOCK TX_POWER_SOURCE TX_MUTE_BUTTON_STATUS TX_FW_VER
  ENCRYPTION_WARNING`
- `FREQUENCY` is kHz (e.g. `485100` = 485.100 MHz). `AUDIO_GAIN` 3-digit; live examples 015/016.

## RF walk capture (2026-07-23) — ch1, ULXD1 bodypack

`rf_walk.log` (JSONL, timestamped) + `rf_walk_timeline.csv` (1 s buckets). 241 s, 1846 SAMPLEs
at 100 ms + 1 Hz poll of battery/RF/TX fields. Live transmitter data confirmed working:
`TX_TYPE ULXD1`, `BATT_BARS 005` (full), `BATT_CHARGE 100`, real diversity switching.

Arc: link at t≈11 s (RF 30→82, `XX`→`XB`); strong 75–95 near rack; declined to a **deep
fade bottoming RF≈38** in the t=100–140 s window (basement), with 3 momentary `XX` branch
losses starting t≈120 s; then **recovered to ~85** by t≈210 s (walk back up). Battery healthy,
`RF_INT_DET NONE`, audio silent (mic not spoken into).

**This is a fade, not a full dropout** — the link never broke (`TX_TYPE` stayed `ULXD1`, no
sustained `XX`, RF stayed ~8+ above the ~30 noise floor). Good realistic diversity-fade data.

## RF dropout capture (2026-07-23) — ch1, TX powered off mid-walk  ← the M5.6 positive

`rf_walk2.log` + `rf_walk2_timeline.csv` + `rf_dropout_events.json`. Two clean TX power-off
events with a **textbook instantaneous RF collapse** (one 100 ms tick): antenna `AX`/`XB`→`XX`,
RF pinned at the ~28–29 noise floor, `TX_TYPE ULXD1`→`UNKN`:

| event | drop @ | RF before → floor | duration | recover @ |
|-------|--------|-------------------|----------|-----------|
| 1     | 73.2 s | 84 → 28           | 18.6 s   | 91.8 s    |
| 2     | 109.5 s| 86 → 28           | 12.5 s   | 122.0 s   |

Contrast with walk-1's fade (gradual, RF bottomed ~38, never hit floor, antenna kept
switching): together they give M5.6 a clean RfLink positive (abrupt floor collapse) vs a
near-miss (deep fade that held link). Some live mic audio present (`audio_lvl` up to ~22),
though not at the exact power-off instants.

## Still ⛔ HUMAN (needs a powered transmitter in RF range)
Everything TX-derived read as sentinels because all bodypacks/handhelds were off. To capture
live **battery %/health, RF antenna diversity A/B, and RF-dropout signatures** (the M5.5 battery
alerts and M5.6 RF-correlation fusion data), power on ≥1 transmitter, link it, and re-run the
`GET ALL` + metering capture — then walk it out of range to record a real dropout.

## Files
- `ulxd4q_39_getall.txt` — full device+4ch GET ALL dump (raw)
- `identity_sweep_39-46.txt` — identity/name for all 8 receivers
- `extra_hosts_133-137.txt` — SBRC chargers
- `ulxd4q_39_metering.txt` — raw metering session incl. SAMPLE stream + reset

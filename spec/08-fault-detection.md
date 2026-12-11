# 08 — Fault Detection & Diagnosis

One tech cannot listen to 128 channels. Detection is the product's triage system: it
decides _which_ channel the tech pulls up next, and — when possible — _what_ is wrong,
so the fix (swap element, reseat connector, check antenna) starts before the audience
hears anything.

Detection runs in three tiers with very different timescales and mechanisms. Tier 1 is
real-time DSP heuristics (v1, extends the FD detector (formerly SCP) in
[02-audio-engine.md](02-audio-engine.md) §2.5). Tier 2 is longitudinal per-mic
statistics (v1, ships with telemetry in M5). Tier 3 is a small learned classifier
(post-v1, once training data exists). **No tier uses an LLM for detection** — this is
signal classification and trend analysis; an optional natural-language layer appears
only at the reporting edge (§8.7), and even that is a rule table in v1.

## 8.1 Failure taxonomy

The failure modes mictrace targets, mapped to their observable signatures and the tier
that catches them:

| Failure mode                   | Timescale            | Acoustic / data signature                                                    | Detector                                                          |
| ------------------------------ | -------------------- | ---------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| Intermittent solder joint      | ms                   | impulsive clicks + micro-dropouts                                            | T1: `click_rate` + `dropout`                                      |
| Cable-strain failure           | ms–s                 | dropout bursts clustered in time                                             | T1: `dropout` + burst clustering                                  |
| Connector oxidation            | ms (+ weeks)         | low-level scratchy crackle + HF loss, worsening across shows                 | T1: level-relative `click_rate`; T2: clicks/hour + HF-ratio trend |
| Lav cable microphonics         | ms                   | LF thumps without corresponding speech energy                                | T1: `lf_thump`                                                    |
| Loose capsule housing          | ms, level-correlated | rattle / transient distortion that appears **only on loud passages**         | T1: `rattle`                                                      |
| Moisture ingress ("sweat-out") | minutes              | gradual HF collapse **and** rising crackle **and** sensitivity drop, jointly | T1: `moisture` joint signature                                    |
| Condensation                   | s–min                | sudden-onset dense sustained crackle ("frying bacon"), HF still intact       | T1: `click_rate` density + onset profile                          |
| RF compander artifacts         | s                    | pumping/breathing coincident with an RF dip                                  | T1: FD × telemetry fusion (§8.3)                                 |
| RF hits                        | ms                   | full-band impulsive "splat" coincident with an RF dip                        | T1: `click_rate` × telemetry fusion (§8.3)                        |
| TX limiter artifacts           | s                    | crest-factor collapse at a consistent ceiling _below_ 0 dBFS                 | T1: `env_ceiling` (usually a gain warning, not a fault)           |
| Pilot-tone loss → squelch mute | s                    | abrupt full mute while the carrier is still present                          | T1: `mute_stuck` + fusion                                         |
| Capsule aging                  | weeks                | gradual HF sensitivity decline                                               | T2: fingerprint drift                                             |
| Diaphragm fatigue              | weeks                | distortion rise, resonance shift                                             | T2: fingerprint drift                                             |
| Capsule resonance drift        | weeks                | resonance peak frequency moves                                               | T2: spectral fingerprint                                          |

Two consequences worth stating plainly:

- Several modes (aging, fatigue, resonance drift) are **invisible to any real-time
  detector** — they only exist as trends across shows. That is why Tier 2 and the mic
  inventory ([04-data-model.md](04-data-model.md) §4.7) exist.
- Several modes are **ambiguous on audio alone** (a dropout from a flexed cable and a
  dropout from an RF fade sound identical). Telemetry cross-correlation resolves them,
  which is why fusion lives where both signals meet (T3 alert engine), not in the
  audio engine.

## 8.2 Tier 1 — real-time heuristics (extends FD, M3)

Five features join the FD feature table in [02-audio-engine.md](02-audio-engine.md)
§2.5; same rules apply (per-tick, allocation-free, no FFT):

| Feature       | Detects                                  | Method                                                                                                                                                                                                  |
| ------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `lf_thump`    | lav cable microphonics, handling noise   | impulsive energy < 150 Hz while 300 Hz–3 kHz (speech band) energy stays low — thumps without voice                                                                                                      |
| `click_low`   | connector oxidation                      | `click_rate` computed relative to the _local_ envelope instead of the block MAD, so quiet scratchiness on a low-level channel isn't masked                                                              |
| `rattle`      | loose capsule housing                    | impulsive discontinuities gated to a **high** envelope — clicks that appear only when program is loud (the polarity opposite of `click_low`); clean loud audio has none                                 |
| `env_ceiling` | TX limiter engagement / gain set too hot | crest-factor collapse at a _consistent_ ceiling below 0 dBFS, sustained over seconds — a transmitter limiter clips before our converter ever sees 0 dBFS. Raises a **gain advisory**, not a fault alert |
| `moisture`    | sweat-out in progress                    | joint condition over a ~60 s window: `hf_ratio` falling **and** `click_rate` rising **and** slow RMS sensitivity drop. Any one alone is normal program; together they are the classic lav death pattern |

`moisture` is the first _multi-feature, multi-timescale_ detector; it consumes the
other features' histories rather than raw samples, so it runs at 1 Hz on the decimated
series, not in the per-tick hot path.

Two disambiguations handled at the score/diagnosis layer rather than as new features:

- **Condensation vs. sweat-out**: both are moisture, but condensation announces itself
  as a _sudden-onset, dense, sustained_ `click_rate` ("frying bacon") with `hf_ratio`
  still normal, while sweat-out is the gradual joint pattern above. The onset/density
  profile of `click_rate` — already a 1 Hz timeline series — separates them for the
  diagnosis text; both raise the same FD alert either way.
- **Pilot-tone loss / squelch mute**: the receiver mutes its audio output abruptly
  while RF telemetry still shows a carrier — exactly the `mute_stuck` condition, with
  an _abrupt_ transition to silence distinguishing it from a talent who stopped
  speaking. Fusion (§8.3) labels it `RfLink`; where a receiver protocol exposes squelch
  or pilot status directly, `mictrace-telemetry` should surface it and make the
  diagnosis explicit.

## 8.3 Tier 1½ — RF-correlation fusion (M3/M5 boundary)

The single highest-value disambiguator, and it is cheap: mictrace already ingests
receiver telemetry on the same sample clock as the audio.

- Lives in the **alert engine on T3** (`mictrace-core`), _not_ in `mictrace-engine` —
  the engine stays telemetry-blind and pure.
- Rule: when an FD event (dropout, click burst, pumping) fires on a channel with a
  bound receiver, look up RF A/B and quality over the surrounding ±2 s:
  - **RF dip coincident** (either antenna below `rf_min_dbm`, quality drop, lost
    carrier, or receiver-reported interference) →
    classify as `RfLink` — compander artifacts, fade, antenna problem. Point the tech
    at RF, not the mic.
  - **RF solid** → classify as `Hardware` — cable, connector, or element. The mic side
    needs hands on it.
  - **No telemetry bound** → `Unknown` (v1 behavior today).
- `AlertEvent` gains a field: `likely_cause: Unknown | RfLink | Hardware`
  ([04-data-model.md](04-data-model.md) §4.3). UIs render it as a badge on the alert
  row and in the timeline marker tooltip.
- Testable end-to-end with the mock telemetry source: script an RF dip against a
  fixture dropout and assert the classification.

## 8.4 Tier 2 — longitudinal mic fingerprints (M5)

Slow-drift failures require knowing _which physical mic_ is on a channel across shows —
element #14 might be Anna tonight and swing coverage tomorrow. Hence the **mic
inventory** ([04-data-model.md](04-data-model.md) §4.7): channels link to a `MicAsset`,
and health statistics accrue to the asset, not the channel.

Per show, per linked mic asset, accumulate a **fingerprint** — but only during
qualified audio (RMS above the noise floor, receiver carrier present, no active FD
event), so silence and faults don't pollute the baseline:

- spectral tilt (ratio of the existing 2-band split, long-averaged)
- `hf_ratio` during speech
- noise floor (RMS during carrier-present silence)
- sensitivity relative to the cast median (absolute level is meaningless — gain
  structures differ; the _median of all active lavs on the same show_ is the reference)
- clicks per hour

Drift detection is deliberately boring statistics: EWMA baseline per stat + CUSUM
change detection across shows. When cumulative drift crosses threshold, raise a
**maintenance advisory** (a new, non-urgent alert class: no strip flash, lands in the
alerts panel and Notebook — "Mic asset H-14: HF ratio down 15 % over last 4 shows").
Explainability is the feature: the advisory links to a per-asset trend graph, because
"show me the graph" is what convinces a tech to open up a connector.

Manual fault marks join the same per-asset record: a `MarkedEvent`
([04-data-model.md](04-data-model.md) §4.8) resolves to the mic asset _at mark time_,
and an incident-count rule (default: 3 marked events on one asset within 14 days)
raises the same maintenance advisory even when every individual incident looked
minor — repeat offenders surface before they die on stage.

No ML here. Per-mic sample counts are tiny (a handful of shows), and EWMA/CUSUM are
inspectable, testable with synthetic drift fixtures, and never mysteriously wrong.

## 8.5 Tier 3 — learned fault classifier (post-v1)

Once Tier 1 says _something_ is wrong, a small learned model can say _which_ failure
mode — the classes in §8.1 overlap in single-feature space (moisture vs. oxidation
both crackle) but separate well in joint feature space.

Design constraints, in priority order:

1. **Gated, never streaming.** Inference runs only when the FD score is elevated (or
   on explicit user request from the timeline). It never enters the per-tick loop; the
   RT-safety and CPU budgets in [01-architecture.md](01-architecture.md) are untouched.
2. **Tiny and local.** A small CNN or gradient-boosted trees over ~3 s of log-mel
   spectrogram + the FD feature vector + RF context. Order 10⁵–10⁶ parameters,
   CPU inference via `tract` or `ort` in a few ms on T3. No GPU, no cloud, no network —
   consistent with the no-WAN principle in [00-overview.md](00-overview.md).
3. **Data before model.** The scarce resource is labeled fault recordings, not
   architecture. The pipeline is:
   - **Fixture corpus** — the separate `mictrace-fixtures` repo (git-lfs), pinned in
     the main repo by `fixtures.lock` (§8.9) — real recordings, the ground truth.
     Grows from community contributions (a working agreement in
     [07-roadmap.md](07-roadmap.md)).
   - **Augmentation synthesis**: generate labeled training data by injecting faults
     into clean program material — clicks (impulse trains, varied density/level),
     gate-shaped dropouts, one-pole HF rolloff ramps (moisture), compander
     pumping (envelope modulation keyed to a synthetic RF fade). These faults are
     largely additive/multiplicative, which is why synthesis works; the fixture corpus
     validates that synthetic ≈ real.
   - **Labeling loop** — three label sources, all local, all persisted in the
     project ([04-data-model.md](04-data-model.md) §4.3, §4.8):
     1. **Ack** — detector fired, tech confirms: true positive.
     2. **Dismiss** — detector fired, tech says no: false positive. Dismissal counts
        also drive local per-channel/per-venue threshold suggestions ("12 silence
        alerts dismissed on ch 40–48 — raise the threshold?").
     3. **Manual mark** — the tech heard what the detector missed and marked it in
        the timeline: false negative, the most valuable label class, because the
        detector can never fire on — and so never learn about — faults it doesn't
        already know.

     **v1 never retrains anything from these labels.** They feed statistics
     (maintenance advisories, threshold suggestions) and accumulate as training
     data; a model that learns from them is this tier, post-v1. Getting labels
     (and, with consent, audio) from users' machines into the corpus is the
     contribution pipeline, §8.6.

4. **Heuristics stay.** The classifier refines Tier 1's "what", it never replaces
   Tier 1's "whether". If the model is unavailable or unsure (max softmax below
   threshold), the alert simply keeps its fusion-level `likely_cause`.

Acceptance gate for ever shipping it: per-class precision ≥ 0.9 on the held-out real
fixture set (never on synthetic data), evaluated in CI like every other FD change.

## 8.6 Contribution pipeline (how fixtures reach the corpus)

There is a tension to resolve head-on: the corpus needs real-world recordings, but
mictrace promises **no WAN, no accounts, no telemetry**
([00-overview.md](00-overview.md) non-goals). The resolution: **the app never
uploads anything, ever.** Contribution is a manual, deliberate, consent-gated export
to disk, followed by a submission step the _user_ performs outside the app.

### The rights problem shapes everything

An alert's replay range from a live show is a recording of a performance —
copyrighted material, actors' voices, possibly union-governed (Equity/SAG recording
rules), possibly a confidential production. mictrace must never make sharing that
easy to do accidentally. So contributions split into two streams:

- **Stream A — full-audio fixtures**, only from rights-safe sources. In practice the
  best training audio doesn't come from shows anyway: it comes from the bench
  (deliberately flexing a known-broken cable into an interface, a dying element on
  test) and from **mic checks** ("check one two" has no rights problem). Community
  "fault drives" — shops recording their junk drawer before it ships out for repair —
  are the intended growth engine.
- **Stream B — feature-only bundles**, safe from live shows. The 1 Hz feature series
  (click rate, HF ratio, RMS, FD score), RF/telemetry context, and the tech's
  verdict — **no raw audio**. This cannot reconstruct speech and carries no
  performance content. It can't train the spectrogram half of the Tier 3 classifier,
  but it tunes thresholds, validates fusion rules, and trains a feature-space
  classifier. Log-mel spectrograms count as _audio_ here (they are partially
  invertible to intelligible speech) and are Stream A material, never Stream B.

### Bundle format: `*.mtfixture`

A single zip written to a user-chosen location:

```
manifest.json    schema_ver, app_ver, stream: A|B,
                 source: alert (kind + ack/dismiss verdict) | manual mark,
                 fault class, mic kind (free text, e.g. "DPA 4061"), sample rate,
                 license grant (CC0 | CC-BY-4.0), contributor handle (optional),
                 regions: fault spans inside the clip, clip-relative seconds
features.json    1 Hz feature + FD-score series, alert time ± 60 s
telemetry.json   RF A/B, quality, battery, carrier over the same window (if bound)
audio.wav        Stream A only: the alert's replay range (i16, native rate)
```

**The clip is wider than the fault.** Exporting a mark or a drag-selection widens the
range by 5 s of clean lead-in/lead-out on each side (clamped to what the replay ring
still holds, and matching §8.10's own pre-roll), and carries the fault's own span
through as `regions` — so `cargo xtask fixture import` writes §8.9's real ground-truth
annotation instead of falling back to "the whole clip is the fault". That fallback
still applies when a bundle carries no regions: an alert nobody marked bounds no span
of its own, since FD fires on a rising edge. Every mark overlapping the widened clip
contributes its own region, clamped to the clip — a tech who marked three separate
crackles in one stretch annotated all three, and dropping the other two would relabel
them as clean context.

Channel names, actor names/photos, and notebook text are **stripped automatically** —
they never enter a bundle.

`features.json` is **re-detected from the exported clip**, not copied out of the live
1 Hz series. The exporter runs the real detector (§2.5's meter → `FdChannel` →
`FdFusion` pipeline, at the production block size) over the very samples the bundle
ships, and reduces it to one point per second. Two reasons: an exported range is an
arbitrary drag-selection or alert window that doesn't align to the decimator's own
absolute second boundaries, and — more importantly — re-detection makes the series
**reproducible by whoever receives the bundle**, which a copied-out snapshot of live
state is not. Event-shaped features (`fd_score`, click rates, `rattle`, `lf_thump`)
reduce by max within the second, matching the timeline decimator's own `fd_score`
reduction; `hf_ratio` reduces by mean, since it is a proportion whose fault signature
is a *fall*. Two consequences a consumer must read the series with: the detector
starts cold at the clip's first sample (the 5 s lead-in absorbs the warm-up), and
`mute_stuck` — defined jointly over audio and a telemetry carrier — is never evaluated,
so `false` there means "not evaluated", not "clear".

`telemetry.json` is a **series over the clip's own timebase**, not a single current
reading: `t_s` is seconds from the start of the exported range, so an RF dip lines up
with the audio artifact it caused. It is sourced from the desktop's per-channel
RF/quality history ring — the same accumulation the Timeline's RF lane paints
([05-desktop-ui.md](05-desktop-ui.md) §5.3) — which is a UI-side wall-clock
accumulation rather than a replay of a server-authoritative series, so alignment is
approximate: the two clocks are pinned at the live edge and drift across the gap back
to the clip. At the ring's 500 ms cadence and §8.10's 65 s capture cap that stays well
under one sample interval. A fixture whose fusion test needs tighter alignment than
that wants scripted telemetry (§8.9: "real or scripted"). Readings outside the clip
are dropped rather than clamped, and a channel with no bound telemetry source (or a
clip older than the ring's ~5 min retention) exports an empty `telemetry.json` —
never a backfilled fake reading.

### Where `[Contribute…]` appears

Two entry points, both in the alerts panel ([05-desktop-ui.md](05-desktop-ui.md) §5.8)
and both server-mode only (Stream A needs the local replay store):

- **An alert row** — its `features.json` is sampled off the replay ring over the
  alert's replay range.
- **A Marks row** — reuses the mark's own embedded `FeatureSlice` (§4.8), so it stays
  contributable long after the replay range itself aged out.

**A fault the detector missed entirely** — a labeled false negative, the single most
valuable thing the corpus can receive — reaches the corpus through the second of those:
the tech drag-selects it in the Timeline Window, marks it as a fault
([05-desktop-ui.md](05-desktop-ui.md) §5.3), and contributes that mark's row. The
Timeline's drag-select toolbar deliberately carries no `[Contribute…]` of its own.
Routing through a mark costs one extra click and buys two things: one place in the app
where contribution happens, and a local labeled record the tech keeps whether or not
the bundle is ever submitted (§8.6's "labels are valuable even if never submitted") —
which contributing a raw selection never left behind.

Nothing classifies a live alert's fault class automatically, so the export dialog
carries the §8.1 taxonomy picker itself, seeded from a mark's own class where there is
one. An unclassified bundle still exports, but `cargo xtask fixture import` cannot file
it — the corpus layout is keyed by class — so the dialog says so at export time rather
than leaving it for a maintainer to discover.

### Consent UX (the export dialog)

- Feature-only (Stream B) is the **default**; including audio is an extra, explicit
  step.
- Including audio forces a **listen-through of the exact clip** before export enables,
  plus an affirmative "I have the right to share this recording" checkbox.
- The final screen shows _how_ to contribute (fixtures-repo URL, instructions) — but
  the app itself only ever writes the file to disk. No network request leaves the LAN.

### Submission and curation

- Contributions arrive as **pull requests to the separate `mictrace-fixtures` repo**
  (git-lfs; convert a bundle to corpus layout via `cargo xtask fixture import`, §8.9).
  The PR template requires the license grant and the claimed fault class. The corpus
  repo carries its own per-file CC0/CC-BY licensing, cleanly separated from the app's
  license.
- Maintainers review before merge: listen, sanity-check the label against the
  features, and screen for anything sensitive that slipped through. Provenance and
  consent stay auditable in git history.
- A documented email/web-form fallback exists in CONTRIBUTING for non-GitHub users.
- **No project-run ingest server in v1**: it's infrastructure to operate, a moderation
  liability, and it erodes the no-cloud trust story for zero v1 benefit.

### Labels are valuable even if never submitted

The ack/dismiss history stays in the user's project file regardless. That local
labeled dataset is what enables per-venue threshold tuning and, later, local
fine-tuning on the user's own rig — contribution is a bonus on top of the loop, not
its only payoff.

## 8.7 Diagnosis reporting

Evidence → words. When an alert (or advisory) is presented, mictrace renders a short
diagnosis and suggested action:

> _Ch 12 — HF loss + rising crackle + level drop over 3 min, RF solid: pattern is
> consistent with moisture ingress. Swap element at next opportunity._

- **v1: a rule table**, keyed on (fault class or fusion result, feature evidence) →
  message template. ~9 classes × a handful of evidence patterns; deterministic,
  translatable, testable, works with zero connectivity — which matters in a basement
  booth during a show.
- Diagnosis text lands in the alert detail view and (for advisories) as an auto
  Notebook entry, so it is searchable next to the tech's own notes.
- **Post-v1, optional**: an LLM-backed summarizer for multi-event narratives ("what
  happened to ch 12 tonight?") — strictly offline/local-model or explicitly opt-in,
  never a dependency for any detection or alert path.

## 8.8 v1 calibration — how baselines are established

"Tune on the fixture corpus" quietly assumes a corpus exists before v1 ships. This
section closes that loop: where every detector's baseline actually comes from, so the
taxonomy is detectable _in v1_. The design principle: **most Tier 1 detectors need no
universal baseline at all — they are change detectors, calibrated against physics or
against the channel's own recent past.** Only a handful of free constants need real
data, and that seed data is manufactured on a bench (§8.9), not collected from users.

### Physics-derived constants (no tuning)

Normal audio _cannot_ produce these signatures, so the thresholds come from
acoustics and format specs, not data:

- **`dropout`** — a > 30 dB envelope collapse inside 20 ms. Even the hardest vocal
  stop rides out over hundreds of ms of room reverb; only electrical interruption is
  that fast.
- **`dc_offset`** — healthy audio is zero-mean; any sustained offset is a fault.
- **`env_ceiling`** — speech has a known crest factor (~12–20 dB peak-over-RMS); a
  sustained crest collapse pinned at one consistent sub-0 dBFS ceiling cannot be
  program material.
- **LTC** — entirely SMPTE-12M-defined; nothing to tune.

### Self-normalizing baselines (the channel measures itself)

Absolute feature values vary wildly by mic model, placement, and gain structure, so
these detectors compare a channel against _its own recent history_ — no shipped
baseline exists or is needed:

- **`click_rate`** is MAD-relative per block: an impulse is an outlier against that
  block's own statistics at any program level. Only the multiplier `k` is free.
- **`hf_ratio` / `moisture`** fire on _change_: the baseline is what this channel
  established during its first minutes of qualified speech tonight. A DPA on a
  forehead and a budget lav under a collar have very different absolute HF ratios;
  both sweat out the same way relative to themselves.
- **Noise floor** (feeding `mute_stuck` and silence alerts): minimum-statistics
  tracking during the show — "silence" is relative to this rig's measured floor.
- **Per-channel adaptive level reference** (X.12): one O(1) asymmetric-EWMA "loud"
  reference (fast attack, slow release — recognizes a genuinely louder passage
  within a couple of seconds, but doesn't let a single quiet aside drag it back down)
  plus the noise-floor min-statistics tracker above form a shared loud/quiet
  envelope classifier — `rattle` consumes the loud side; `click_low`'s quiet side is
  the slow per-channel RMS envelope it already thresholds against
  (§2.5) — so an actor's own loud passages qualify as "loud" even when their gain is
  trimmed well under another channel's ordinary speech level. Self-seeding within
  minutes like the rest of Tier 1; no shipped absolute dBFS constant involved.
- **Sensitivity**: relative to the cast median that show (§8.4).

Consequence worth stating: on a fresh install with zero history, Tier 1 is fully
functional within minutes of audio flowing.

### Bench-calibrated constants (the seed corpus)

What remains — `k`, the feature-fusion weights, the default score threshold (60),
attack/release hysteresis — is chosen by ROC analysis over the seed corpus. Every
failure in the taxonomy except long-term aging is deliberately reproducible on a
bench:

| Failure                            | How to manufacture it                                                                                           |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| Intermittent solder / cable strain | flex known-broken cables (dead lavs and worn TA4F leads are cheap secondhand) into an interface while recording |
| Connector oxidation                | recover oxidized connectors from shop junk drawers; accelerate with humidity exposure                           |
| Moisture / sweat-out               | saline drip onto a sacrificial capsule — sweat is salt water; the death arc records itself in real time         |
| Condensation                       | cold capsule into warm humid air ("frying bacon" on demand)                                                     |
| Loose housing (rattle)             | loosen a capsule housing, drive it with loud program                                                            |
| Lav microphonics                   | flick and rub the cable of a _healthy_ rig                                                                      |
| Compander pumping / RF hits        | wireless TX through a step attenuator to force the receiver to the fringe                                       |
| TX limiter artifacts               | set transmitter gain deliberately hot                                                                           |
| Pilot loss / squelch mute          | kill the TX mid-signal with receiver squelch active                                                             |

Equally important is the **negative corpus** — the false-positive gauntlet: applause
(impulsive, click-like!), stage combat, kisses and hugs near lavs, walla, singing,
whispering, and plain silence. Applause-vs-crackle is _the_ discrimination `k` and
the fusion weights must get right, so it is explicitly in the clean set.

### The calibration requirement

- `cargo xtask calibrate` sweeps the free constants over the corpus, computes ROC
  curves per fault class, selects operating points that satisfy the acceptance gate
  (precision ≥ 0.9 / recall ≥ 0.8), and **writes the result as a generated,
  checked-in defaults file** (`fd_defaults.rs`) with a provenance header: corpus
  content hash (matching the `fixtures.lock` pin, §8.9), date, chosen operating
  points.
- Shipped baselines are therefore a **reproducible build artifact** — re-derived
  whenever the corpus grows, code-reviewed like any change. Hand-edited constants
  are rejected in review; if a constant needs to move, the corpus (or the sweep)
  must justify it.
- CI enforces the gate on every engine change via the fixture test (§8.9); a
  detector "improvement" that regresses precision/recall fails the build.
- **Level-robust, not just bench-robust** (X.12): the sweep re-scores every
  candidate against the whole corpus re-scaled across a gain axis spanning
  real-world staging (≈ −24…+6 dB), and a candidate's chosen operating point must
  clear the acceptance gate at _every_ offset on that axis, not merely the corpus's
  own recorded (bench) level — a detector that only meets the gate at bench level
  is not shipped. The swept axis is recorded in `fd_defaults.rs`'s provenance
  header alongside the corpus hash, so it's visible what range a shipped default
  was actually proven robust across.
- Post-ship, the dismissal-driven threshold suggestions (§8.5) adapt the shipped
  defaults per venue — locally, without touching the generated file.

### The honest exclusion

Capsule aging, diaphragm fatigue, and resonance drift cannot be detected on day one
by any system — they are _defined_ as multi-show trends. Their baseline is each mic's
own first few fingerprints (EWMA seeds over shows 1–3); v1 detects them after a few
shows of history per mic asset. That is inherent to the failure class, not a gap.

## 8.9 Seed corpus — recording, format, and programmatic consumption

### Format: WAV + region annotations

A file-level label ("this WAV contains crackle") is too coarse — precision/recall is
computed per _event_, so a 60 s recording with three crackle bursts needs the bursts
time-marked.

The corpus lives in its own repository, **`mictrace-fixtures`** (git-lfs), with its
own per-file CC0/CC-BY licensing and its own PR/moderation queue — code contributors
never touch LFS, and the app's license never entangles the audio. The main repo pins
an exact corpus revision in **`fixtures.lock`** (revision + content hash);
`cargo xtask fixture sync` fetches that revision into a gitignored local cache
(`.fixtures/`). Layout inside the corpus repo:

```
mictrace-fixtures/
  faults/
    <class>/                       # taxonomy slug from §8.1
      NNN-short-slug/
        audio.wav                  # mono, 48 kHz, unprocessed (no EQ/comp in chain)
        fixture.json
  clean/
    applause/  walla/  stage-combat/  whisper/ …    # the false-positive gauntlet
```

```json
{
  "schema_ver": 2,
  "class": "solder-intermittent",
  "regions": [
    // where the fault actually manifests
    { "start_s": 4.2, "end_s": 4.95 },
    { "start_s": 12.1, "end_s": 13.4 }
  ],
  "telemetry": [
    // wireless-artifact classes only: real or scripted
    // RF context so fusion tests have both signals
    { "t_s": 12.0, "rf_a_dbm": -95, "rf_b_dbm": -92, "quality": 3, "battery": 68, "carrier": true },
    { "t_s": 12.5, "quality": 0, "carrier": false } // every axis but carrier is optional
  ],
  "mic": "DPA 4061",
  "method": "flexed known-broken TA4F at strain relief",
  "chain": "MOTU 8M ch 3, no processing",
  "rate": 48000,
  "source": "bench", // bench | contributed (mtfixture import)
  "license": "CC0"
}
```

Recordings need generous clean lead-in/lead-out around each fault region — the
negative context _inside_ a positive file is part of the test.

`telemetry` carries the same axes §8.6's `telemetry.json` does, so a contributed
bundle imports without losing any of them. Every reading but `carrier` is
optional: receiver families differ in what they report, and a bench-scripted
fixture only fills in the axes its fusion test exercises. **A missing value means
"not reported", never zero** — a fusion rule must not read an absent `rf_a_dbm`
as a full-scale dropout. Schema v1 had only `rf_a_dbm`/`carrier` and made the
former mandatory, which silently discarded exactly the `carrier: false` readings
`rf-hits`/`squelch-mute` fixtures are built around.

### Recording workflow

- **Phase 1 (bootstrapping, before mictrace can do it):** any interface into any
  recorder at 48 kHz mono; annotate regions in an external editor's label track;
  `cargo xtask fixture new <class> <slug>` scaffolds the folder and converts the
  label export to `fixture.json`.
- **Phase 2 (M2 onward — the app is the rig):** run mictrace with the faulty
  hardware plugged in. The replay ring is already recording; **Mark as fault**
  ([04-data-model.md](04-data-model.md) §4.8) is already a region annotator. A dev
  flag (`--fixture-capture <dir>`) writes replay export + marks directly in corpus
  layout. Bench sessions become: flex the cable, mark what you hear, export.
- **Phase 3 (mining existing recordings — `cargo xtask mine <dir>`):** point the
  real FD detector at a library of already-recorded multitrack shows (per-track
  mono WAVs) to surface fault _candidates_ without hours of manual listening.
  Reuses the fixture gate's real-tick-path sweep (consumer #1 below) — same block
  size, same code as live audio — and emits one Audacity-style label track per
  track, candidates ranked by score, as a human review aid. The label track is a
  sidecar loaded next to the show in a DAW; **it never enters the corpus, and
  neither does the show**. A human auditions the markers, keeps only real faults,
  and `--extract`s a short excerpt (with the §8.9 clean lead-in/lead-out) into
  `faults/<class>/…`, its region rebased to the clip's timebase. Rights-gated per
  §8.6: the tool is local/offline (no network, per the no-WAN promise) and the
  only corpus artifacts are hand-picked, rights-cleared excerpts — that clearance
  is a per-show human decision, never automated. Non-fault look-alikes it surfaces
  (applause, plosives, lav kisses) seed the `clean/` gauntlet rather than being
  discarded. Runs on the shipped `fd_defaults.rs` (or placeholder constants
  before one exists) — it deliberately over-fires and the human filters; the loop
  mine → curate → `calibrate` → sharper detector → re-mine bootstraps the corpus
  from real audio.
- **Contributed bundles**: `cargo xtask fixture import <file.mtfixture>` converts a
  §8.6 bundle into the same layout — its manifest already carries class and verdict.

### Programmatic consumption — three consumers

1. **The fixture gate** (`cargo test`, in `mictrace-engine`). A harness walks the
   synced corpus cache, streams each WAV through the _real_ engine tick path — same
   block size, same code as live audio — and collects fired FD events. Scoring: a
   detection overlapping a labeled region (± ~250 ms tolerance) is a true positive;
   firing anywhere in clean territory is a false positive; an untouched region is a
   miss. Per-class precision/recall is asserted against the acceptance gate. The
   test skips with a loud warning when the corpus isn't synced
   (`cargo xtask fixture sync`); CI restores it from a cache keyed by the
   `fixtures.lock` content hash, so the multi-GB fetch happens once per corpus
   bump, not once per PR.
2. **The calibration tool** (`cargo xtask calibrate`, §8.8) — consumes the same
   corpus to _generate_ the shipped defaults.
3. **The augmentation generator** (`cargo xtask fixture-gen`) — synthesizes labeled
   fixtures (impulse trains, gate-shaped dropouts, HF-rolloff ramps, envelope
   pumping) _at test time_ with exact ground truth; nothing synthetic is stored in
   the repo, and per §8.5 nothing synthetic counts toward acceptance — the gate and
   calibration always run against real recordings. It also provides a **gain
   augmentation axis** (X.12): any generated fixture can be rescaled by a linear
   gain factor with no clamping, spanning the same real-world staging range (≈
   −24…+6 dB) as §8.8's calibration sweep. Two consumers feed off it — the
   engine's own level-invariance fixture tests replay a synthetic fixture at each
   offset and assert identical detections, and §8.8's calibration sweep re-scores
   every candidate config across the same axis before choosing an operating point.

The criterion benches reuse the same WAVs for realistic-load numbers, so one synced
corpus feeds testing, calibration, and benchmarking.

One ordering consequence of the separate repo: a detector change and the new fixture
that motivates it land as **two PRs** — the fixture merges in `mictrace-fixtures`
first, then the engine PR bumps `fixtures.lock` (and regenerates `fd_defaults.rs`
if calibration moved). The lock bump keeps the pairing auditable.

## 8.10 FD event capture buffer

The instant-replay ring ([02-audio-engine.md](02-audio-engine.md) §2.3) only ever holds
the trailing 300 s — fine for "what just happened", useless for an alert a tech finally
gets around to a couple of minutes into a busy show, whose onset has already rolled off
the back of the ring by then. The FD event capture buffer exists to fix exactly that
gap: a **second, independent in-RAM buffer**, one per open `AlertKind::Fd` event, that
is filled once at fire time and then kept for as long as the alert stays open.

- **Purpose**: preserve the fault's onset — the moment it started, not just "now" —
  past the point the 300 s replay ring would otherwise have overwritten it.
- **Pre-roll**: starts 5 s before the alert's trigger sample-time, copied out of the
  channel's replay ring (clamped to whatever the ring still actually holds — a channel
  whose ring already rolled past the requested window starts at the oldest sample it
  has, rather than underflowing or padding with silence).
- **Cap**: 65 s total (5 s pre-roll + 60 s post-roll), matching §8.9's own "alert time ±
  60 s" convention for a `*.mtfixture` bundle's `features.json` window. Past the cap the
  capture permanently stops growing — the still-live 300 s replay ring covers "now" for
  as long as the alert stays open; this buffer's job is only the onset. A capture also
  stops growing (and is flagged the same way) if the poll cadence ever falls far enough
  behind that the 300 s replay ring wraps past its high-water mark before that stretch of
  audio is copied out — the ring's own trailing window covers "now" regardless, so this
  only ever costs onset detail on a badly-stalled poller, never a gap spliced into
  otherwise-contiguous audio.
- **Lifecycle**: **fire** (rising-edge `AlertKind::Fd`, back-fill the pre-roll) → **poll**
  (every alert-evaluation cycle while the alert is open, append newly recorded audio) →
  **freeze on clear** (`AlertStatus::Cleared` stops polling, but the capture itself is
  kept — the technician hasn't necessarily looked at it yet; the alerts panel keeps a row
  for a `Cleared` alert for exactly as long as its capture stays open, §5.8, rather than
  dropping it the instant the alert clears) → **freed** when the technician dismisses the
  alert (only legal while it's still `Active`) or explicitly discards its capture (the
  only way to free a `Cleared` row's capture, and also available on an `Active` row) in
  the alerts panel (§5.8), or when the session ends.
- **Bound**: at most 16 concurrent captures (≈6 MB each at 48 kHz) — a channel stuck
  flapping an FD alert must not grow this without limit. Past the bound, the oldest
  *frozen* capture (its alert already cleared) is evicted first; if every open capture
  is still actively polling, the new one is simply refused. A frozen capture also
  releases its unused `FD_CAPTURE_MAX_SECS` reservation and its replay-ring reader
  immediately (rather than holding both for the rest of the session) since it's never
  polled again.
- **Independent of §2.3's replay ring**: its own allocation, filled by copying already-
  committed samples off the replay ring's read path (not a view into it), so it survives
  that ring wrapping around the very audio it was built from. Not on the real-time tick
  path — filled by the host's alert-evaluation loop, mirroring how playback/scrub/export
  already read the replay ring off the tick thread.
- Export: the whole capture → WAV (i16) via `export_wav(path)`, same header/atomic-write
  convention as replay's own `export_wav` — the alerts panel's per-row "Export WAV"
  action.

## 8.11 Testing

- Every Tier 1 feature: synthetic-signal unit tests + fixture precision/recall gates,
  same regime as FD (§2.5 tuning strategy).
- Fusion: mock telemetry scripts an RF dip against fixture dropouts; assert
  `likely_cause` on the emitted alerts. Both directions (dip → `RfLink`,
  solid → `Hardware`).
- Fingerprints: synthetic multi-show drift fixtures (programmatic HF rolloff over N
  simulated shows) must trigger the advisory at the configured sensitivity, and _not_
  trigger on gain-structure changes (the cast-median normalization test).
- Classifier (when it exists): CI evaluates the ONNX artifact against the real fixture
  set; the model file is versioned and the eval report is checked in with it.

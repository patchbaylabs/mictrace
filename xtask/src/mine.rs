//! `cargo xtask mine` (spec/08-fault-detection.md §8.8/§8.9, TODO.md X.9):
//! offline FD candidate-mining over existing multitrack show recordings, to
//! bootstrap the seed corpus from real audio without hours of manual
//! listening.
//!
//! Two modes:
//! - `cargo xtask mine <dir>` -- walks `<dir>` for per-track mono WAVs,
//!   streams each through the real FD detector
//!   ([`mictrace_engine::mine::mine_channel`]), and writes an
//!   Audacity-format label-track sidecar next to each source WAV: a review
//!   aid a human loads next to the show in a DAW to jump marker-to-marker,
//!   audition, and keep only the real faults. Candidates are ranked by
//!   score, highest first.
//! - `cargo xtask mine extract <track.wav> <start_s> <end_s> <class> <slug>
//!   [...]` -- once a human has picked a real candidate, slices a short,
//!   rights-cleared excerpt (with clean lead-in/lead-out) out of that one
//!   track into a ready `faults/<class>/NNN-slug/{audio.wav,fixture.json}`
//!   folder, its region(s) rebased to the clip's own timebase. No manual
//!   math, and the whole show track is never copied or written anywhere.
//!
//! **Rights caveat (load-bearing, spec/08 §8.6/§8.9):** live-show recordings
//! are typically rights-encumbered (copyrighted performance, actors'
//! voices, possibly union agreements). This tool is local/offline -- no
//! network calls, consistent with the project's no-WAN story -- but whether
//! an `extract`ed excerpt is actually cleared to contribute to the public
//! corpus is a per-show human decision this tool never makes or automates.
//! Many mined candidates will be non-fault look-alikes (applause, plosives,
//! lav kisses); those are still useful, as `clean/` gauntlet negatives, not
//! wasted mining time.
//!
//! Label text also carries an optional `(~<slug>?)` hint mapping the
//! dominant feature to spec/08 §8.1's closest matching [`FaultClass`]
//! (`likely_fault_class`) -- a friendlier triage cue than the bare feature
//! name, explicitly a guess (hence the `~`/`?`): a single dominant *feature*
//! is a lossy stand-in for the taxonomy's 14 classes, several of which
//! (`RfCompander`, `RfHit`, `Condensation` vs. `ConnectorOxidation`,
//! `TxLimiter`, `DiaphragmFatigue`, `ResonanceDrift`) need RF telemetry
//! correlation, joint conditions, or spectral tracking no single fused
//! feature can distinguish -- `likely_fault_class` returns `None` rather
//! than force a guess for those. This is the one place `xtask` needs
//! `mictrace-core` (for [`FaultClass`] and its slug) rather than just
//! `mictrace-engine`.

use mictrace_core::marked_events::FaultClass;
use mictrace_engine::fd::FdConfig;
use mictrace_engine::fixture::{Fixture, Region, Source, SCHEMA_VER};
use mictrace_engine::fixture_gate::{read_mono_wav, DEFAULT_BLOCK_LEN};
use mictrace_engine::mine::{mine_channel, Candidate, DominantFeature};
use mictrace_engine::replay::{ReplayReader, ReplayWriter};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::fixture::{next_sequence, slugify};
use crate::label_track;

const USAGE: &str = "usage: cargo xtask mine <dir> [--threshold <score>] [--min-duration <s>]\n   or: cargo xtask mine extract <track.wav> <start_s> <end_s> <class> <slug> \
    [--labels <path>] [--lead-in <s>] [--lead-out <s>] [--out <dir>] [--mic <str>] \
    [--method <str>] [--chain <str>] [--source bench|contributed] [--license <str>]";

/// Mining-appropriate default alert threshold -- deliberately far below
/// [`FdConfig::default`]'s `alert_threshold` (60), which is a placeholder
/// for the *calibrated* production threshold (spec/02 §2.5, pending M3.7),
/// not a mining one. A single fusion weight's *nominal* cap (e.g. `dropout`
/// at 0.20 -> 20) already overstates what a real, briefly-held fault
/// actually reaches: fusion's attack/release hysteresis (250ms attack, 5s
/// release) means a fault shorter than the attack time constant never fully
/// saturates its own weight before decaying again, so real single-fault
/// peak scores land well under their nominal weight cap (empirically ~3 for
/// an isolated 150ms dropout against the shipped default weights/hysteresis
/// -- see `sweep_at_the_mining_default_threshold_finds_a_real_candidate`).
/// Set low enough to catch that, matching this tool's documented design
/// intent (spec/08 §8.9: mining should over-fire and let the human filter,
/// not stay silent) -- overridable with `--threshold` for sweeping a range
/// by hand, or raising it back up on a noisy show that over-fires too much.
const MINE_DEFAULT_ALERT_THRESHOLD: f32 = 1.5;

/// Default minimum candidate duration. At [`MINE_DEFAULT_ALERT_THRESHOLD`]'s
/// near-noise-floor sensitivity, real recordings produce large numbers of
/// sub-100ms runs that are the fused score *dithering* back and forth across
/// the threshold on ordinary ambient noise, not a sustained excursion --
/// empirically, on a real ~1.85h show track, 28 of 348 raw candidates ran
/// under 0.1s and the shortest were ~10ms, far below what the 250ms attack
/// time constant alone should ever produce for a genuine held detection.
/// Dropping anything shorter than this keeps the label track a reviewable
/// list instead of hundreds of un-auditionable blips -- overridable with
/// `--min-duration` (0 disables filtering entirely).
const MINE_DEFAULT_MIN_DURATION_S: f64 = 0.3;

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("extract") => extract(&args[1..]),
        Some(_) => {
            let (dir, alert_threshold, min_duration_s) = parse_sweep_args(args)?;
            sweep(&dir, alert_threshold, min_duration_s)
        }
        None => anyhow::bail!(USAGE),
    }
}

fn parse_sweep_args(args: &[String]) -> anyhow::Result<(PathBuf, f32, f64)> {
    let dir = PathBuf::from(&args[0]);
    let mut alert_threshold = MINE_DEFAULT_ALERT_THRESHOLD;
    let mut min_duration_s = MINE_DEFAULT_MIN_DURATION_S;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--threshold" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--threshold needs a value\n{USAGE}"))?;
                alert_threshold = value
                    .parse()
                    .map_err(|e| anyhow::anyhow!("--threshold {value:?}: {e}"))?;
                i += 2;
            }
            "--min-duration" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--min-duration needs a value\n{USAGE}"))?;
                min_duration_s = value
                    .parse()
                    .map_err(|e| anyhow::anyhow!("--min-duration {value:?}: {e}"))?;
                i += 2;
            }
            other => anyhow::bail!("unknown flag {other}\n{USAGE}"),
        }
    }
    Ok((dir, alert_threshold, min_duration_s))
}

// --- sweep mode ---

/// Not real-time: `mine_channel`'s DSP sweep runs at ~180x real-time in a
/// debug build and ~3,000x in `--release` (measured against a synthetic
/// 3-hour track), since it's just chunking already-in-memory samples through
/// the same lightweight, no-FFT per-tick features the live tick path uses --
/// no wall-clock pacing. The progress bar below exists because a real show
/// (spec caps at 128 channels, tracks can run hours) can still add up to
/// several minutes wall time in a debug build, not because any one track is
/// slow.
fn sweep(dir: &Path, alert_threshold: f32, min_duration_s: f64) -> anyhow::Result<()> {
    let wavs = discover_wavs(dir)?;
    if wavs.is_empty() {
        println!(
            "no *.wav files found under {} -- nothing to mine",
            dir.display()
        );
        return Ok(());
    }

    let config = FdConfig {
        alert_threshold,
        ..FdConfig::default()
    };

    // Bytes on disk, not decoded duration, both because summing real
    // durations would mean decoding every WAV twice (once here, once in the
    // loop below) and because it's a fine proxy either way: for the mono
    // PCM this tool targets, on-disk size is directly proportional to
    // sample count, which is what actually drives `mine_channel`'s cost.
    let sizes: Vec<u64> = wavs
        .iter()
        .map(|w| std::fs::metadata(w).map(|m| m.len()).unwrap_or(0))
        .collect();
    let total_bytes: u64 = sizes.iter().sum();

    println!(
        "cargo xtask mine -- sweeping {} track(s) ({}) under {} with the real FD detector \
         at alert_threshold={alert_threshold:.1}, min_duration={min_duration_s:.2}s \
         (placeholder weights until M3.7's fd_defaults.rs lands; --threshold/--min-duration \
         to override)",
        wavs.len(),
        human_bytes(total_bytes),
        dir.display()
    );
    println!(
        "the whole show is never written anywhere; only per-track label-track sidecars are \
         (spec/08-fault-detection.md §8.9's rights caveat: corpus contribution is a human \
         per-show decision, never automated)\n"
    );

    let start = Instant::now();
    let mut bytes_done: u64 = 0;
    let mut total_candidates = 0usize;
    let mut max_peak_score_seen = 0.0f32;

    for (i, wav) in wavs.iter().enumerate() {
        println!(
            "[{}/{}] {} mining {} ({})...",
            i + 1,
            wavs.len(),
            render_bar(bytes_done, total_bytes),
            wav.display(),
            human_bytes(sizes[i]),
        );

        let (sample_rate, samples) =
            read_mono_wav(wav).map_err(|e| anyhow::anyhow!("reading {}: {e}", wav.display()))?;
        let report = mine_channel(&samples, sample_rate, DEFAULT_BLOCK_LEN, config);
        let raw_count = report.candidates.len();
        let mut candidates: Vec<Candidate> = report
            .candidates
            .into_iter()
            .filter(|c| c.end_s - c.start_s >= min_duration_s)
            .collect();
        let dropped = raw_count - candidates.len();
        candidates.sort_by(|a, b| {
            b.peak_score
                .partial_cmp(&a.peak_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        max_peak_score_seen = max_peak_score_seen.max(report.peak_score_seen);
        total_candidates += candidates.len();

        let sidecar = labels_sidecar_path(wav);
        std::fs::write(&sidecar, format_label_track(&candidates))
            .map_err(|e| anyhow::anyhow!("writing {}: {e}", sidecar.display()))?;

        bytes_done += sizes[i];
        let elapsed = start.elapsed();
        let dropped_note = if dropped > 0 {
            format!(" ({dropped} shorter than {min_duration_s:.2}s dropped)")
        } else {
            String::new()
        };
        let result = if candidates.is_empty() {
            format!(
                "0 candidates (peak score seen: {:.1}, threshold {alert_threshold:.1}){dropped_note}",
                report.peak_score_seen
            )
        } else {
            format!(
                "{} candidate(s) (peak {:.1}){dropped_note}",
                candidates.len(),
                candidates[0].peak_score
            )
        };
        println!(
            "  -> {result} -> {}  (elapsed {}, ETA {})",
            sidecar.display(),
            format_duration(elapsed),
            eta(bytes_done, total_bytes, elapsed)
                .map_or_else(|| "done".to_string(), format_duration_est),
        );
    }

    println!(
        "\n{} mined {} track(s) in {}",
        render_bar(bytes_done, total_bytes),
        wavs.len(),
        format_duration(start.elapsed())
    );
    if total_candidates == 0 {
        println!(
            "no candidates found anywhere in this sweep at threshold {alert_threshold:.1} -- \
             the highest fused score seen in any track was {max_peak_score_seen:.1}; rerun with \
             --threshold {:.1} (or lower) to surface something",
            (max_peak_score_seen * 0.9).max(0.5)
        );
    }

    Ok(())
}

/// `[####------]` (10 cells), filled by `done / total`. Renders as fully
/// filled when `total` is zero (nothing left to divide by, and callers only
/// reach here with a non-empty `wavs`, so zero total bytes means every file
/// read as empty -- not a divide-by-zero worth surfacing as unfinished).
fn render_bar(done: u64, total: u64) -> String {
    const WIDTH: usize = 10;
    let filled = if total == 0 {
        WIDTH
    } else {
        ((done as f64 / total as f64) * WIDTH as f64).round() as usize
    }
    .min(WIDTH);
    let pct = if total == 0 {
        100
    } else {
        ((done as f64 / total as f64) * 100.0).round() as u64
    };
    format!(
        "[{}{}] {pct:>3}%",
        "#".repeat(filled),
        "-".repeat(WIDTH - filled)
    )
}

/// Extrapolates remaining wall time from the average throughput
/// (bytes/second) seen so far -- `None` once `done >= total` (nothing left
/// to estimate) or before any bytes have been processed (no rate yet).
fn eta(done: u64, total: u64, elapsed: Duration) -> Option<Duration> {
    if done == 0 || done >= total || elapsed.as_secs_f64() <= 0.0 {
        return None;
    }
    let bytes_per_sec = done as f64 / elapsed.as_secs_f64();
    let remaining_bytes = (total - done) as f64;
    Some(Duration::from_secs_f64(remaining_bytes / bytes_per_sec))
}

fn format_duration_est(d: Duration) -> String {
    format!("~{}", format_duration(d))
}

/// `12s`, `3m 05s`, or `1h 02m` -- coarse enough for a progress readout, not
/// a stopwatch.
fn format_duration(d: Duration) -> String {
    let total_s = d.as_secs();
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `<dir>/<stem>.labels.txt` beside `wav_path` -- an Audacity-import-ready
/// sidecar, never overwriting the source WAV.
fn labels_sidecar_path(wav_path: &Path) -> PathBuf {
    wav_path.with_extension("labels.txt")
}

/// Audacity label-track export format (`start\tend\tlabel`), the same shape
/// [`label_track::parse`] reads back -- the loop closes with existing
/// tooling (`cargo xtask fixture new --labels`) rather than a bespoke
/// format. `label` carries the peak score, dominant feature, and (when
/// [`likely_fault_class`] has a guess) a `(~<slug>?)` hint, so a human
/// skimming the track in a DAW can triage without opening this tool again.
fn format_label_track(candidates: &[Candidate]) -> String {
    let mut out = String::new();
    for c in candidates {
        let hint = likely_fault_class(c.dominant)
            .map(|class| format!(" (~{}?)", class.slug()))
            .unwrap_or_default();
        out.push_str(&format!(
            "{:.3}\t{:.3}\tfd={:.0} {}{hint}\n",
            c.start_s,
            c.end_s,
            c.peak_score,
            c.dominant.as_str()
        ));
    }
    out
}

/// Best single-class guess for which spec/08 §8.1 taxonomy [`FaultClass`]
/// a candidate's dominant feature is *most* consistent with, per
/// `mictrace-core`'s own diagnosis rule-table evidence phrases
/// (`mictrace_core::diagnosis`) and, where a class was originally
/// synthesized from a specific generator, [`mictrace_engine::fixture_gen`]'s
/// own class-per-generator precedent (`gated_dropout` ->
/// `"pilot-loss-squelch-mute"`). `None` where no single fused feature can
/// stand in for a class that needs RF telemetry correlation
/// (`RfCompander`, `RfHit`), a joint condition distinguishing it from a
/// sibling class (`Condensation`'s "HF still intact" vs.
/// `ConnectorOxidation`'s "+ HF loss"), or spectral/resonance tracking this
/// crate's flat per-tick features don't compute (`TxLimiter`'s
/// crest-factor-ceiling signature is `env_ceiling`, which fusion
/// deliberately excludes from the score -- "feeds a gain advisory, not the
/// fault score" -- so it's not a `DominantFeature` variant at all;
/// `DiaphragmFatigue`/`ResonanceDrift`).
fn likely_fault_class(feature: DominantFeature) -> Option<FaultClass> {
    match feature {
        DominantFeature::ClickRate => Some(FaultClass::SolderIntermittent),
        DominantFeature::Dropout => Some(FaultClass::CableStrain),
        DominantFeature::MuteStuck => Some(FaultClass::SquelchMute),
        DominantFeature::LfThump => Some(FaultClass::LavMicrophonics),
        DominantFeature::ClickLow => Some(FaultClass::ConnectorOxidation),
        DominantFeature::Rattle => Some(FaultClass::LooseCapsule),
        DominantFeature::Moisture => Some(FaultClass::Moisture),
        DominantFeature::HfRatio => Some(FaultClass::CapsuleAging),
        // No taxonomy row describes a raw DC-bias defect -- all 14 classes
        // are mic-mechanical or RF-mechanical failure modes (spec/08
        // §8.1), not preamp/ADC-level electronics faults. Guessing one
        // anyway would be a fabricated hint, not a triage aid.
        DominantFeature::DcOffset => None,
    }
}

/// Recursively walks `dir` for `*.wav` files (case-insensitive extension),
/// skipping `.git` -- mirrors `fixture.rs`'s corpus-walking shape, but over
/// raw per-track show recordings rather than `fixture.json` bundles.
fn discover_wavs(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if dir.is_dir() {
        walk_wavs(dir, &mut out)?;
    }
    out.sort();
    Ok(out)
}

fn walk_wavs(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in
        std::fs::read_dir(dir).map_err(|e| anyhow::anyhow!("reading {}: {e}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if path.is_dir() {
            walk_wavs(&path, out)?;
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        {
            out.push(path);
        }
    }
    Ok(())
}

// --- extract mode ---

const EXTRACT_USAGE: &str = "usage: cargo xtask mine extract <track.wav> <start_s> <end_s> \
    <class> <slug> [--labels <path>] [--lead-in <s>] [--lead-out <s>] [--out <dir>] \
    [--mic <str>] [--method <str>] [--chain <str>] [--source bench|contributed] \
    [--license <str>]";

/// Default clean lead-in/lead-out around the fault window (spec/08 §8.9's
/// recording convention: "generous clean lead-in/lead-out").
const DEFAULT_LEAD_S: f64 = 1.0;

struct ExtractArgs {
    track: PathBuf,
    start_s: f64,
    end_s: f64,
    class: String,
    slug: String,
    labels: Option<PathBuf>,
    lead_in_s: f64,
    lead_out_s: f64,
    out: PathBuf,
    mic: Option<String>,
    method: Option<String>,
    chain: Option<String>,
    source: Option<Source>,
    license: Option<String>,
}

fn parse_extract_args(args: &[String]) -> anyhow::Result<ExtractArgs> {
    if args.len() < 5 {
        anyhow::bail!(EXTRACT_USAGE);
    }
    let track = PathBuf::from(&args[0]);
    let start_s: f64 = args[1]
        .parse()
        .map_err(|e| anyhow::anyhow!("bad start_s {:?}: {e}\n{EXTRACT_USAGE}", args[1]))?;
    let end_s: f64 = args[2]
        .parse()
        .map_err(|e| anyhow::anyhow!("bad end_s {:?}: {e}\n{EXTRACT_USAGE}", args[2]))?;
    if end_s <= start_s {
        anyhow::bail!("end_s ({end_s}) must be greater than start_s ({start_s})");
    }
    let class = args[3].clone();
    let slug = args[4].clone();

    let mut labels = None;
    let mut lead_in_s = DEFAULT_LEAD_S;
    let mut lead_out_s = DEFAULT_LEAD_S;
    let mut out = PathBuf::from(".fixtures");
    let mut mic = None;
    let mut method = None;
    let mut chain = None;
    let mut source = None;
    let mut license = None;

    let mut i = 5;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = args
            .get(i + 1)
            .ok_or_else(|| anyhow::anyhow!("{flag} needs a value\n{EXTRACT_USAGE}"))?;
        match flag {
            "--labels" => labels = Some(PathBuf::from(value)),
            "--lead-in" => {
                lead_in_s = value
                    .parse()
                    .map_err(|e| anyhow::anyhow!("--lead-in {value:?}: {e}"))?
            }
            "--lead-out" => {
                lead_out_s = value
                    .parse()
                    .map_err(|e| anyhow::anyhow!("--lead-out {value:?}: {e}"))?
            }
            "--out" => out = PathBuf::from(value),
            "--mic" => mic = Some(value.clone()),
            "--method" => method = Some(value.clone()),
            "--chain" => chain = Some(value.clone()),
            "--source" => {
                source = Some(match value.as_str() {
                    "bench" => Source::Bench,
                    "contributed" => Source::Contributed,
                    other => anyhow::bail!(
                        "--source must be \"bench\" or \"contributed\", got {other:?}"
                    ),
                })
            }
            "--license" => license = Some(value.clone()),
            other => anyhow::bail!("unknown flag {other}\n{EXTRACT_USAGE}"),
        }
        i += 2;
    }

    Ok(ExtractArgs {
        track,
        start_s,
        end_s,
        class,
        slug,
        labels,
        lead_in_s,
        lead_out_s,
        out,
        mic,
        method,
        chain,
        source,
        license,
    })
}

fn extract(args: &[String]) -> anyhow::Result<()> {
    let parsed = parse_extract_args(args)?;
    let summary = run_extract(&parsed)?;
    println!("{summary}");
    Ok(())
}

/// `region_in_clip = region_in_show - clip_start_s`, dropping (rather than
/// producing an invalid, negative-or-zero-duration) any region that falls
/// entirely outside `[0, clip_duration_s)` once rebased -- the one
/// correctness-critical arithmetic this whole command exists to get right
/// automatically instead of by hand.
fn rebase_regions(regions: &[Region], clip_start_s: f64, clip_duration_s: f64) -> Vec<Region> {
    regions
        .iter()
        .filter_map(|r| {
            let start_s = (r.start_s - clip_start_s).max(0.0);
            let end_s = (r.end_s - clip_start_s).min(clip_duration_s);
            (end_s > start_s).then_some(Region { start_s, end_s })
        })
        .collect()
}

fn run_extract(parsed: &ExtractArgs) -> anyhow::Result<String> {
    let (sample_rate, samples) = read_mono_wav(&parsed.track)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", parsed.track.display()))?;
    let total_duration_s = samples.len() as f64 / f64::from(sample_rate.max(1));
    if parsed.end_s > total_duration_s {
        anyhow::bail!(
            "end_s ({}) is past {}'s duration ({:.3}s)",
            parsed.end_s,
            parsed.track.display(),
            total_duration_s
        );
    }

    let clip_start_s = (parsed.start_s - parsed.lead_in_s).max(0.0);
    let clip_end_s = (parsed.end_s + parsed.lead_out_s).min(total_duration_s);
    if clip_end_s <= clip_start_s {
        anyhow::bail!("computed clip window is empty ({clip_start_s}s, {clip_end_s}s)");
    }
    let clip_start_sample =
        ((clip_start_s * f64::from(sample_rate)).round() as usize).min(samples.len());
    let clip_end_sample =
        ((clip_end_s * f64::from(sample_rate)).round() as usize).min(samples.len());
    let clip_samples = &samples[clip_start_sample..clip_end_sample];
    let clip_duration_s = clip_samples.len() as f64 / f64::from(sample_rate.max(1));

    let show_regions: Vec<Region> = match &parsed.labels {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            label_track::parse(&text)?
        }
        None => vec![Region {
            start_s: parsed.start_s,
            end_s: parsed.end_s,
        }],
    };
    let regions = rebase_regions(&show_regions, clip_start_s, clip_duration_s);
    if regions.is_empty() {
        anyhow::bail!(
            "no labeled region survived rebasing into the extracted clip -- check --lead-in/\
             --lead-out and the label times"
        );
    }

    let slug = slugify(&parsed.slug);
    if slug.is_empty() {
        anyhow::bail!("slug {:?} has no alphanumeric characters", parsed.slug);
    }
    let class_dir = parsed.out.join("faults").join(&parsed.class);
    std::fs::create_dir_all(&class_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", class_dir.display()))?;
    let seq = next_sequence(&class_dir)?;
    let fixture_dir = class_dir.join(format!("{seq:03}-{slug}"));
    if fixture_dir.exists() {
        anyhow::bail!("{} already exists", fixture_dir.display());
    }
    std::fs::create_dir_all(&fixture_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", fixture_dir.display()))?;

    // Reuses mictrace-engine's own replay-ring WAV export, the same path
    // `fixture-gen --preview` writes through -- not a second hand-rolled
    // writer (`xtask/src/fixture_gen.rs`'s `write_preview` is the
    // precedent).
    let capacity = clip_samples.len() as u64;
    let (mut writer, handle) = ReplayWriter::create_with_capacity(sample_rate, capacity)
        .map_err(|e| anyhow::anyhow!("sizing the extract ring: {e}"))?;
    writer.append(clip_samples);
    let reader = ReplayReader::open(&handle);
    let wav_path = fixture_dir.join("audio.wav");
    reader
        .export_wav(reader.valid_range(), &wav_path)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", wav_path.display()))?;

    let fixture = Fixture {
        schema_ver: SCHEMA_VER,
        class: parsed.class.clone(),
        regions: regions.clone(),
        telemetry: Vec::new(),
        mic: parsed
            .mic
            .clone()
            .unwrap_or_else(|| "TODO: mic model, e.g. \"DPA 4061\"".to_string()),
        method: parsed.method.clone().unwrap_or_else(|| {
            format!(
                "mined from {} [{:.3}s, {:.3}s) -- TODO: how this fault actually happened",
                parsed.track.display(),
                parsed.start_s,
                parsed.end_s
            )
        }),
        chain: parsed
            .chain
            .clone()
            .unwrap_or_else(|| "TODO: interface + channel + processing".to_string()),
        rate: sample_rate,
        source: parsed.source.unwrap_or(Source::Bench),
        license: parsed.license.clone().unwrap_or_else(|| "CC0".to_string()),
    };
    let fixture_json = fixture_dir.join("fixture.json");
    fixture
        .save(&fixture_json)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", fixture_json.display()))?;

    Ok(format!(
        "extracted [{:.3}s, {:.3}s) of {} -> {}\n  regions (clip-relative): {:?}\n  \
         the source show track was never copied or written anywhere\n  \
         rights caveat: whether this excerpt may enter the public corpus is a per-show human \
         decision (spec/08-fault-detection.md §8.6) -- fill in the TODO placeholders in \
         fixture.json before submitting",
        clip_start_s,
        clip_end_s,
        parsed.track.display(),
        fixture_dir.display(),
        regions,
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mictrace_engine::fixture_gen::{
        gated_dropout, impulse_train, GatedDropoutConfig, ImpulseTrainConfig,
    };

    // --- likely_fault_class / label formatting ---

    #[test]
    fn likely_fault_class_covers_every_dominant_feature_variant() {
        // Exhaustive by construction (the match in `likely_fault_class` has
        // no wildcard arm), but assert it here too so a future
        // `DominantFeature` variant addition that forgets a mapping fails a
        // test, not just silently returns via a wildcard we don't have.
        let all = [
            DominantFeature::ClickRate,
            DominantFeature::HfRatio,
            DominantFeature::Dropout,
            DominantFeature::DcOffset,
            DominantFeature::MuteStuck,
            DominantFeature::LfThump,
            DominantFeature::ClickLow,
            DominantFeature::Rattle,
            DominantFeature::Moisture,
        ];
        for feature in all {
            let _ = likely_fault_class(feature);
        }
    }

    #[test]
    fn likely_fault_class_maps_click_family_to_their_closest_classes() {
        assert_eq!(
            likely_fault_class(DominantFeature::ClickRate),
            Some(FaultClass::SolderIntermittent)
        );
        assert_eq!(
            likely_fault_class(DominantFeature::ClickLow),
            Some(FaultClass::ConnectorOxidation)
        );
        assert_eq!(
            likely_fault_class(DominantFeature::Rattle),
            Some(FaultClass::LooseCapsule)
        );
    }

    #[test]
    fn likely_fault_class_has_no_guess_for_dc_offset() {
        // No spec/08 §8.1 taxonomy row describes a raw DC-bias defect --
        // forcing a guess here would be a fabricated hint.
        assert_eq!(likely_fault_class(DominantFeature::DcOffset), None);
    }

    #[test]
    fn format_label_track_appends_a_fault_class_hint_when_one_exists() {
        let candidates = vec![Candidate {
            start_s: 1.0,
            end_s: 2.0,
            peak_score: 8.0,
            dominant: DominantFeature::ClickLow,
        }];
        let text = format_label_track(&candidates);
        assert!(
            text.contains("(~connector-oxidation?)"),
            "expected a fault-class hint in {text:?}"
        );
    }

    #[test]
    fn format_label_track_omits_the_hint_when_there_is_no_guess() {
        let candidates = vec![Candidate {
            start_s: 1.0,
            end_s: 2.0,
            peak_score: 8.0,
            dominant: DominantFeature::DcOffset,
        }];
        let text = format_label_track(&candidates);
        assert!(!text.contains('~'), "expected no hint in {text:?}");
        // Still parses back through the existing label-track reader.
        label_track::parse(&text).unwrap();
    }

    // --- progress helpers ---

    #[test]
    fn render_bar_fills_proportionally() {
        assert_eq!(render_bar(0, 100), "[----------]   0%");
        assert_eq!(render_bar(50, 100), "[#####-----]  50%");
        assert_eq!(render_bar(100, 100), "[##########] 100%");
    }

    #[test]
    fn render_bar_on_zero_total_is_fully_filled_not_a_panic() {
        assert_eq!(render_bar(0, 0), "[##########] 100%");
    }

    #[test]
    fn eta_is_none_before_any_progress_or_once_done() {
        assert_eq!(eta(0, 100, Duration::from_secs(1)), None);
        assert_eq!(eta(100, 100, Duration::from_secs(1)), None);
    }

    #[test]
    fn eta_extrapolates_remaining_time_from_average_throughput() {
        // Half done in 10s -> 10 bytes/s -> the other half takes ~10s more.
        let remaining = eta(50, 100, Duration::from_secs(10)).unwrap();
        assert!(
            (remaining.as_secs_f64() - 10.0).abs() < 0.01,
            "got {remaining:?}"
        );
    }

    #[test]
    fn format_duration_picks_the_coarsest_useful_unit() {
        assert_eq!(format_duration(Duration::from_secs(9)), "9s");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m 05s");
        assert_eq!(format_duration(Duration::from_secs(3725)), "1h 02m");
    }

    #[test]
    fn human_bytes_scales_units() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mictrace-xtask-mine-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_mono_wav_i16(path: &Path, sample_rate: u32, samples: &[f32]) {
        let mut data = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            let clamped = s.clamp(-1.0, 1.0);
            let i = (clamped * 32_767.0) as i16;
            data.extend_from_slice(&i.to_le_bytes());
        }
        let byte_rate = sample_rate * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).unwrap();
    }

    // --- discover_wavs ---

    #[test]
    fn discover_wavs_finds_nested_wavs_case_insensitively() {
        let dir = temp_dir("discover");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        write_mono_wav_i16(&dir.join("a.wav"), 48_000, &[0.0]);
        write_mono_wav_i16(&dir.join("sub/B.WAV"), 48_000, &[0.0]);
        std::fs::write(dir.join("notes.txt"), b"not audio").unwrap();

        let found = discover_wavs(&dir).unwrap();
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn discover_wavs_on_a_missing_dir_is_empty_not_an_error() {
        let missing = Path::new("/definitely/not/a/real/mine-source-dir");
        assert!(discover_wavs(missing).unwrap().is_empty());
    }

    // --- rebase_regions: the correctness-critical arithmetic ---

    #[test]
    fn rebase_regions_subtracts_the_clip_start() {
        let regions = vec![Region {
            start_s: 12.4,
            end_s: 12.95,
        }];
        let rebased = rebase_regions(&regions, 11.4, 5.0);
        assert_eq!(rebased.len(), 1);
        assert!((rebased[0].start_s - 1.0).abs() < 1e-9, "{:?}", rebased[0]);
        assert!((rebased[0].end_s - 1.55).abs() < 1e-9, "{:?}", rebased[0]);
    }

    #[test]
    fn rebase_regions_clamps_to_the_clip_bounds() {
        // A region that starts before the clip and ends after it must clamp
        // to [0, clip_duration), not go negative or past the end.
        let regions = vec![Region {
            start_s: 5.0,
            end_s: 20.0,
        }];
        let rebased = rebase_regions(&regions, 8.0, 5.0);
        assert_eq!(
            rebased,
            vec![Region {
                start_s: 0.0,
                end_s: 5.0
            }]
        );
    }

    #[test]
    fn rebase_regions_drops_regions_entirely_outside_the_clip() {
        let regions = vec![
            Region {
                start_s: 1.0,
                end_s: 2.0,
            },
            Region {
                start_s: 100.0,
                end_s: 101.0,
            },
        ];
        let rebased = rebase_regions(&regions, 1.5, 5.0);
        assert_eq!(rebased.len(), 1, "the out-of-range region must be dropped");
    }

    // --- extract: end-to-end ---

    #[test]
    fn extract_writes_a_ready_fixture_with_a_rebased_region() {
        let root = temp_dir("extract-basic");
        let track = root.join("show-track-3.wav");
        let sample_rate = 48_000u32;
        // 20s of silence with a distinguishable ramp so we can sanity-check
        // the clip actually sliced the right samples.
        let samples: Vec<f32> = (0..sample_rate as usize * 20)
            .map(|i| (i as f32 / (sample_rate as f32 * 20.0)) * 0.5)
            .collect();
        write_mono_wav_i16(&track, sample_rate, &samples);

        let out = root.join("out");
        let parsed = ExtractArgs {
            track: track.clone(),
            start_s: 10.0,
            end_s: 10.5,
            class: "loose-housing".to_string(),
            slug: "loose housing".to_string(),
            labels: None,
            lead_in_s: 1.0,
            lead_out_s: 1.0,
            out: out.clone(),
            mic: Some("DPA 4061".to_string()),
            method: None,
            chain: None,
            source: None,
            license: None,
        };

        run_extract(&parsed).unwrap();

        let fixture_dir = out.join("faults/loose-housing/001-loose-housing");
        assert!(fixture_dir.join("audio.wav").exists());
        let fixture = Fixture::load(&fixture_dir.join("fixture.json")).unwrap();
        assert_eq!(fixture.class, "loose-housing");
        assert_eq!(fixture.mic, "DPA 4061");
        // clip is [9.0, 11.5) show-relative -> region [10.0,10.5) rebases to
        // [1.0, 1.5) clip-relative.
        assert_eq!(fixture.regions.len(), 1);
        assert!((fixture.regions[0].start_s - 1.0).abs() < 1e-6);
        assert!((fixture.regions[0].end_s - 1.5).abs() < 1e-6);

        let (clip_rate, clip_samples) = read_mono_wav(&fixture_dir.join("audio.wav")).unwrap();
        assert_eq!(clip_rate, sample_rate);
        // ~2.5s clip, not the whole 20s show.
        assert!(clip_samples.len() < samples.len() / 2);
    }

    #[test]
    fn extract_clamps_lead_in_at_the_start_of_the_track() {
        let root = temp_dir("extract-clamp-start");
        let track = root.join("show.wav");
        let sample_rate = 48_000u32;
        let samples = vec![0.1f32; sample_rate as usize * 3];
        write_mono_wav_i16(&track, sample_rate, &samples);

        let out = root.join("out");
        let parsed = ExtractArgs {
            track,
            start_s: 0.2,
            end_s: 0.5,
            class: "rattle".to_string(),
            slug: "near-start".to_string(),
            labels: None,
            lead_in_s: 1.0, // would go negative without clamping
            lead_out_s: 0.5,
            out,
            mic: None,
            method: None,
            chain: None,
            source: None,
            license: None,
        };

        let summary = run_extract(&parsed).unwrap();
        assert!(summary.contains("[0.000s"), "got: {summary}");
    }

    #[test]
    fn extract_rebases_a_full_label_track_not_just_the_single_window() {
        let root = temp_dir("extract-labels");
        let track = root.join("show.wav");
        let sample_rate = 48_000u32;
        let samples = vec![0.05f32; sample_rate as usize * 30];
        write_mono_wav_i16(&track, sample_rate, &samples);

        let labels_path = root.join("labels.txt");
        std::fs::write(&labels_path, "14.0\t14.4\tclick\n14.8\t15.1\tclick\n").unwrap();

        let out = root.join("out");
        let parsed = ExtractArgs {
            track,
            start_s: 14.0,
            end_s: 15.1,
            class: "solder-intermittent".to_string(),
            slug: "clicky".to_string(),
            labels: Some(labels_path),
            lead_in_s: 1.0,
            lead_out_s: 1.0,
            out: out.clone(),
            mic: None,
            method: None,
            chain: None,
            source: None,
            license: None,
        };

        run_extract(&parsed).unwrap();

        let fixture =
            Fixture::load(&out.join("faults/solder-intermittent/001-clicky/fixture.json")).unwrap();
        assert_eq!(
            fixture.regions.len(),
            2,
            "both labeled regions must survive rebasing"
        );
    }

    #[test]
    fn extract_rejects_an_end_past_the_track_duration() {
        let root = temp_dir("extract-oob");
        let track = root.join("short.wav");
        write_mono_wav_i16(&track, 48_000, &vec![0.0f32; 48_000]); // 1s

        let parsed = ExtractArgs {
            track,
            start_s: 0.5,
            end_s: 5.0,
            class: "rattle".to_string(),
            slug: "x".to_string(),
            labels: None,
            lead_in_s: 0.1,
            lead_out_s: 0.1,
            out: root.join("out"),
            mic: None,
            method: None,
            chain: None,
            source: None,
            license: None,
        };

        assert!(run_extract(&parsed).is_err());
    }

    #[test]
    fn parse_extract_args_requires_end_after_start() {
        let args: Vec<String> = ["t.wav", "5.0", "5.0", "rattle", "slug"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(parse_extract_args(&args).is_err());
    }

    #[test]
    fn parse_extract_args_reads_flags() {
        let args: Vec<String> = [
            "t.wav",
            "1.0",
            "2.0",
            "rattle",
            "slug",
            "--lead-in",
            "0.5",
            "--source",
            "contributed",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse_extract_args(&args).unwrap();
        assert_eq!(parsed.lead_in_s, 0.5);
        assert_eq!(parsed.source, Some(Source::Contributed));
    }

    // --- sweep: end-to-end over a synthetic track ---

    #[test]
    fn sweep_writes_a_label_track_sidecar() {
        let dir = temp_dir("sweep-basic");
        let gen = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 4.0,
            impulse_rate_hz: 1.0,
            impulse_amplitude: 0.95,
            baseline_amplitude: 0.02,
            seed: 3,
        });
        let track = dir.join("track-1.wav");
        write_mono_wav_i16(&track, gen.fixture.rate, &gen.samples);

        sweep(
            &dir,
            MINE_DEFAULT_ALERT_THRESHOLD,
            MINE_DEFAULT_MIN_DURATION_S,
        )
        .unwrap();

        let sidecar = dir.join("track-1.labels.txt");
        assert!(sidecar.exists());
        let text = std::fs::read_to_string(&sidecar).unwrap();
        // Whatever candidates were found (if any) must parse back through
        // the existing label-track reader -- the loop this tool exists to
        // close.
        label_track::parse(&text).unwrap();
    }

    #[test]
    fn sweep_at_the_mining_default_threshold_finds_a_real_candidate() {
        // Regression: FdConfig::default()'s production alert_threshold (60)
        // can never fire on a single isolated fault (largest fusion weight,
        // dropout, caps a lone fault at 20) -- this is exactly what a real
        // user hit mining a real show. MINE_DEFAULT_ALERT_THRESHOLD must
        // actually surface something on an ordinary single-fault recording,
        // not just at a hand-picked test-only threshold.
        let dir = temp_dir("sweep-default-threshold");
        let gen = gated_dropout(GatedDropoutConfig {
            sample_rate: 48_000,
            duration_s: 6.0,
            program_amplitude: 0.5,
            tone_hz: 220.0,
            num_dropouts: 2,
            dropout_duration_s: 0.15,
            collapse_time_s: 0.005,
        });
        let track = dir.join("track-1.wav");
        write_mono_wav_i16(&track, gen.fixture.rate, &gen.samples);

        sweep(
            &dir,
            MINE_DEFAULT_ALERT_THRESHOLD,
            MINE_DEFAULT_MIN_DURATION_S,
        )
        .unwrap();

        let text = std::fs::read_to_string(dir.join("track-1.labels.txt")).unwrap();
        let regions = label_track::parse(&text).unwrap();
        assert!(
            !regions.is_empty(),
            "the mining default threshold must find at least one candidate on a real fault"
        );
    }

    #[test]
    fn sweep_on_an_empty_dir_does_not_error() {
        let dir = temp_dir("sweep-empty");
        assert!(sweep(
            &dir,
            MINE_DEFAULT_ALERT_THRESHOLD,
            MINE_DEFAULT_MIN_DURATION_S
        )
        .is_ok());
    }

    // --- parse_sweep_args ---

    #[test]
    fn parse_sweep_args_defaults_the_threshold_and_min_duration() {
        let args: Vec<String> = vec!["some-dir".to_string()];
        let (dir, threshold, min_duration_s) = parse_sweep_args(&args).unwrap();
        assert_eq!(dir, PathBuf::from("some-dir"));
        assert_eq!(threshold, MINE_DEFAULT_ALERT_THRESHOLD);
        assert_eq!(min_duration_s, MINE_DEFAULT_MIN_DURATION_S);
    }

    #[test]
    fn parse_sweep_args_reads_an_explicit_threshold_and_min_duration() {
        let args: Vec<String> = ["some-dir", "--threshold", "12.5", "--min-duration", "0.75"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (_, threshold, min_duration_s) = parse_sweep_args(&args).unwrap();
        assert_eq!(threshold, 12.5);
        assert_eq!(min_duration_s, 0.75);
    }

    #[test]
    fn sweep_drops_candidates_shorter_than_min_duration() {
        // Regression for a real ~1.85h show track (ANDREJ_001_1): at the
        // near-noise-floor mining threshold, ordinary background noise
        // produces the fused score dithering across the threshold, emitting
        // many sub-100ms "candidates" that are noise, not real detections.
        // A single, sharp, isolated impulse's run should still get filtered
        // out at a generous --min-duration, proving the filter actually
        // drops short runs rather than being a no-op.
        let dir = temp_dir("sweep-min-duration");
        let gen = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 10.0,
            impulse_rate_hz: 2.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.02,
            seed: 7,
        });
        let track = dir.join("track-1.wav");
        write_mono_wav_i16(&track, gen.fixture.rate, &gen.samples);

        sweep(&dir, MINE_DEFAULT_ALERT_THRESHOLD, 0.0).unwrap();
        let unfiltered =
            label_track::parse(&std::fs::read_to_string(dir.join("track-1.labels.txt")).unwrap())
                .unwrap();

        sweep(&dir, MINE_DEFAULT_ALERT_THRESHOLD, 60.0).unwrap();
        let over_filtered =
            label_track::parse(&std::fs::read_to_string(dir.join("track-1.labels.txt")).unwrap())
                .unwrap();

        assert!(
            !unfiltered.is_empty(),
            "sanity check: the unfiltered sweep must find something to filter"
        );
        assert!(
            over_filtered.len() < unfiltered.len(),
            "a 60s min-duration must drop candidates a 0s min-duration kept: \
             unfiltered={}, over_filtered={}",
            unfiltered.len(),
            over_filtered.len()
        );
    }
}

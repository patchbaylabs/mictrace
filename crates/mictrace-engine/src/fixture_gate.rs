//! Fixture gate harness (spec/02-audio-engine.md §2.9, spec/08-fault-detection.md
//! §8.9): the first of the three "programmatic consumption" tools that walk the
//! synced `mictrace-fixtures` corpus cache (`.fixtures/`, fetched by
//! `cargo xtask fixture sync`, pinned by `fixtures.lock`).
//!
//! This module owns the parts that are true regardless of which detector is
//! plugged in: corpus discovery, decoding a fixture's `audio.wav`, streaming it
//! through the *real* [`crate::tick::EngineTick`] path block-by-block (same code,
//! same block size as live audio), and region-overlap scoring (§8.9: "a detection
//! overlapping a labeled region (± ~250 ms tolerance) is a true positive; firing
//! anywhere in clean territory is a false positive; an untouched region is a
//! miss"). It does *not* know what a "fault" sounds like -- `scp.rs` (M3.5) is
//! the caller, plugged in as a `detector` closure over each tick's audio block.
//!
//! ## Per-class scoring, with one shared detector
//!
//! v1 SCP fuses every feature into a single per-channel fault score (spec/02
//! §2.5), not a per-class classifier -- so "per-class precision/recall" (as
//! [`TODO.md`]'s M3.2 entry asks for) needs a definition for what "the class"
//! of a fired event is, given the detector itself doesn't tag one. This harness
//! defines it structurally from the corpus layout instead of the detector:
//!
//! - A fixture with labeled `regions` is a *positive* example for
//!   `fixture.class` (spec/08 §8.9's `faults/<class>/NNN-slug/` layout).
//!   Fired detection *intervals* that overlap one of its regions (tolerance-
//!   expanded) are that class's true positives; intervals overlapping no
//!   region are that class's own false positives; a region with no
//!   overlapping interval is a miss (lowers recall).
//! - A fixture with *no* regions is a *negative* example (spec/08 §8.9: "Empty
//!   for `clean/` false-positive-gauntlet recordings, which have no fault to
//!   bound") -- every detection fired on it is a false positive, shared across
//!   every class's report, since the one detector firing on applause is
//!   equally a precision problem for every fault class it's meant to catch.
//!
//! Classification is by `regions.is_empty()`, not by directory path (`faults/`
//! vs. `clean/`) -- robust to `cargo xtask fixture new`'s current scaffolding
//! (M3.1), which always writes under `faults/<class>/` regardless of whether
//! `<class>` is a fault or a gauntlet category, and to the corpus's real
//! `clean/` layout once that lands.

use crate::fixture::{Fixture, FixtureError, Region};
use crate::mixbus::ListenSelection;
use crate::ring::SampleRing;
use crate::tick::EngineTick;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// §8.9: "a detection overlapping a labeled region (± ~250 ms tolerance)".
pub const DEFAULT_OVERLAP_TOLERANCE_S: f64 = 0.25;

/// Matches a live ~5 ms tick at 48 kHz (spec/01-architecture.md §CPU budget),
/// the block size the real tick path runs at in production.
pub const DEFAULT_BLOCK_LEN: usize = 240;

/// §8.8's acceptance gate: precision ≥ 0.9, recall ≥ 0.8.
pub const ACCEPTANCE_MIN_PRECISION: f64 = 0.9;
pub const ACCEPTANCE_MIN_RECALL: f64 = 0.8;

/// Everything that can go wrong running the gate.
#[derive(Debug, thiserror::Error)]
pub enum FixtureGateError {
    #[error("reading {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path}: not a RIFF/WAVE file")]
    NotWav { path: PathBuf },
    #[error("{path}: missing fmt chunk")]
    MissingFmtChunk { path: PathBuf },
    #[error("{path}: missing data chunk")]
    MissingDataChunk { path: PathBuf },
    #[error("{path}: fixtures must be mono, found {channels} channels")]
    NotMono { path: PathBuf, channels: u16 },
    #[error("{path}: unsupported format (tag {format_tag}, {bits} bits/sample)")]
    UnsupportedFormat {
        path: PathBuf,
        format_tag: u16,
        bits: u16,
    },
    #[error("loading {path}: {source}")]
    Fixture {
        path: PathBuf,
        #[source]
        source: FixtureError,
    },
}

/// One discovered `fixture.json` (+ its sibling `audio.wav`) under a corpus
/// root.
#[derive(Debug, Clone)]
pub struct CorpusEntry {
    pub fixture: Fixture,
    pub json_path: PathBuf,
    pub wav_path: PathBuf,
}

/// Walks `root` recursively (skipping `.git`, since the corpus cache is a git
/// clone) and loads every `fixture.json` found. Returns an empty `Vec` --
/// not an error -- if `root` doesn't exist, so callers can treat "missing"
/// and "present but empty" the same way (both mean "nothing to gate on").
/// Sorted by path for deterministic reports.
pub fn discover_corpus(root: &Path) -> Result<Vec<CorpusEntry>, FixtureGateError> {
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, &mut out)?;
    }
    out.sort_by(|a: &CorpusEntry, b: &CorpusEntry| a.json_path.cmp(&b.json_path));
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<CorpusEntry>) -> Result<(), FixtureGateError> {
    let entries = fs::read_dir(dir).map_err(|source| FixtureGateError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| FixtureGateError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if path.is_dir() {
            walk(&path, out)?;
        } else if path.file_name().is_some_and(|n| n == "fixture.json") {
            let fixture = Fixture::load(&path).map_err(|source| FixtureGateError::Fixture {
                path: path.clone(),
                source,
            })?;
            let wav_path = Fixture::audio_path(&path);
            out.push(CorpusEntry {
                fixture,
                json_path: path,
                wav_path,
            });
        }
    }
    Ok(())
}

/// Whether `root` looks like a synced, non-empty corpus. Missing, empty, or
/// (today's actual state, per `fixtures.lock`'s M0.6 scaffold-only revision)
/// present-but-audio-less all read as "not synced" -- the gate should skip
/// with a warning rather than assert against zero fixtures.
pub fn is_corpus_synced(root: &Path) -> bool {
    matches!(discover_corpus(root), Ok(entries) if !entries.is_empty())
}

/// One fully-decoded corpus fixture: the ground-truth annotation plus its
/// PCM-decoded `audio.wav`, read off disk exactly once.
#[derive(Debug, Clone)]
pub struct LoadedFixture {
    pub fixture: Fixture,
    pub sample_rate: u32,
    pub samples: Vec<f32>,
}

/// [`discover_corpus`] plus a WAV decode of every entry found -- the
/// corpus-loading half of "programmatic consumption" (spec/08 §8.9) shared
/// by [`run_fixture_gate`] and `cargo xtask calibrate`'s constant sweep
/// (M3.7, [`crate::calibrate`]): both need the same decoded samples for
/// every fixture, and a sweep evaluates many candidate constants against the
/// *same* corpus, so decoding happens once here rather than once per
/// (fixture, candidate) pair a naive sweep would otherwise repeat.
pub fn load_corpus(root: &Path) -> Result<Vec<LoadedFixture>, FixtureGateError> {
    discover_corpus(root)?
        .into_iter()
        .map(|entry| {
            let (sample_rate, samples) = read_mono_wav(&entry.wav_path)?;
            Ok(LoadedFixture {
                fixture: entry.fixture,
                sample_rate,
                samples,
            })
        })
        .collect()
}

/// Region-overlap score for one class (or one fixture, before merging):
/// counts of detections classified true/false positive, and how many of the
/// labeled regions had at least one overlapping detection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegionScore {
    pub true_positives: u32,
    pub false_positives: u32,
    pub regions_hit: u32,
    pub regions_total: u32,
}

impl RegionScore {
    /// `TP / (TP + FP)`. `None` when nothing ever fired -- precision is
    /// undefined, not zero, for a detector that never spoke.
    pub fn precision(&self) -> Option<f64> {
        let total = self.true_positives + self.false_positives;
        if total == 0 {
            None
        } else {
            Some(f64::from(self.true_positives) / f64::from(total))
        }
    }

    /// `regions_hit / regions_total`. `None` when there were no labeled
    /// regions to hit (a pure negative/clean fixture).
    pub fn recall(&self) -> Option<f64> {
        if self.regions_total == 0 {
            None
        } else {
            Some(f64::from(self.regions_hit) / f64::from(self.regions_total))
        }
    }

    /// Widened to `pub(crate)` (rather than private) so [`crate::calibrate`]'s
    /// per-candidate sweep (M3.7) can merge region scores the same way
    /// [`score_corpus`] does, without duplicating the accumulation logic.
    pub(crate) fn merge(&mut self, other: RegionScore) {
        self.true_positives += other.true_positives;
        self.false_positives += other.false_positives;
        self.regions_hit += other.regions_hit;
        self.regions_total += other.regions_total;
    }
}

/// Scores a stream of detection *intervals* (`(start_s, end_s)`, seconds from
/// the start of the recording, half-open `[start_s, end_s)`) against a
/// fixture's labeled regions, per §8.9's rule: "a detection overlapping a
/// labeled region (± ~250 ms tolerance) is a true positive ... an untouched
/// region is a miss." A fired run is an interval, not a point -- SCP's
/// spec/02 §2.5 hysteresis (attack ~250 ms, release ~5 s) means one
/// contiguous fired run can span multiple labeled regions, or start before a
/// region and hold through its entire duration. So overlap is computed
/// interval-vs-interval: `tolerance_s` expands each region's bounds (not the
/// detection's), and an interval overlapping the expanded bounds of a region
/// is a true positive for that interval *and* marks the region hit -- one
/// interval may hit several regions, but still counts as exactly one true
/// positive (it's one detection event). An interval overlapping no region's
/// expanded bounds is one false positive. A region overlapped by no interval
/// is a miss (doesn't increment `regions_hit`).
pub fn score_events(events: &[(f64, f64)], regions: &[Region], tolerance_s: f64) -> RegionScore {
    let mut hit = vec![false; regions.len()];
    let mut true_positives = 0u32;
    let mut false_positives = 0u32;

    for &(start_s, end_s) in events {
        let mut matched = false;
        for (region, hit_flag) in regions.iter().zip(hit.iter_mut()) {
            let region_start = region.start_s - tolerance_s;
            let region_end = region.end_s + tolerance_s;
            if start_s <= region_end && end_s >= region_start {
                matched = true;
                *hit_flag = true;
            }
        }
        if matched {
            true_positives += 1;
        } else {
            false_positives += 1;
        }
    }

    RegionScore {
        true_positives,
        false_positives,
        regions_hit: hit.iter().filter(|&&h| h).count() as u32,
        regions_total: regions.len() as u32,
    }
}

/// Streams `samples` through the real [`EngineTick`] path one block at a
/// time -- same code, same block size as live audio (spec/02 §2.9) -- and
/// calls `detector` with each tick's drained channel block. Returns each
/// contiguous fired run as a `(start_s, end_s)` interval (seconds from the
/// start of `samples`, half-open `[start_s, end_s)`): a contiguous run of
/// fired ticks is one detection *event*, not one per tick, matching how an
/// alert fires once when a score crosses its threshold rather than once per
/// 5 ms tick it stays above it -- but the run's full duration is kept
/// (rather than collapsed to its rising-edge timestamp) since scoring needs
/// to know what the run overlapped, not just where it started: spec/02
/// §2.5's hysteresis (attack ~250 ms, release ~5 s) means a single run can
/// span multiple labeled regions or start before one and hold through it.
/// A run still open when `samples` runs out is closed at the end of the
/// stream.
pub fn stream_events<D>(
    samples: &[f32],
    sample_rate: u32,
    block_len: usize,
    mut detector: D,
) -> Vec<(f64, f64)>
where
    D: FnMut(&[f32]) -> bool,
{
    let block_len = block_len.max(1);
    let ring = SampleRing::new(block_len);
    let mut tick = EngineTick::new(1, block_len, sample_rate);
    let selection = ListenSelection::solo(0);
    let sample_rate_f = f64::from(sample_rate.max(1));
    let mut events: Vec<(f64, f64)> = Vec::new();
    let mut was_firing = false;
    let mut run_start_s = 0.0f64;
    let mut ticks_seen = 0usize;

    for (tick_index, chunk) in samples.chunks(block_len).enumerate() {
        ring.push_slice(chunk);
        let inputs: [&SampleRing; 1] = [&ring];
        let _ = tick.run(&inputs, &selection);
        let firing = detector(tick.channel_block(0));
        let t_s = tick_index as f64 * block_len as f64 / sample_rate_f;
        if firing && !was_firing {
            run_start_s = t_s;
        } else if !firing && was_firing {
            events.push((run_start_s, t_s));
        }
        was_firing = firing;
        ticks_seen = tick_index + 1;
    }

    if was_firing {
        let end_s = ticks_seen as f64 * block_len as f64 / sample_rate_f;
        events.push((run_start_s, end_s));
    }

    events
}

/// Per-class result of a full gate run.
#[derive(Debug, Clone)]
pub struct ClassReport {
    pub class: String,
    pub score: RegionScore,
}

impl ClassReport {
    /// Whether this class clears the §8.8 acceptance gate. A detector that
    /// never fired on this class's fixtures has undefined precision, which
    /// reads as "no false alarms" (vacuously true) here -- its recall will
    /// already be 0 and fail the gate on its own.
    pub fn meets(&self, min_precision: f64, min_recall: f64) -> bool {
        self.score.precision().unwrap_or(1.0) >= min_precision
            && self.score.recall().unwrap_or(0.0) >= min_recall
    }
}

/// The result of one gate run: either the corpus wasn't there to run
/// against (skip-with-warning territory), or a full per-class report.
#[derive(Debug, Clone)]
pub enum GateOutcome {
    Skipped { reason: String },
    Complete { reports: Vec<ClassReport> },
}

/// Runs the full fixture gate: discovers the corpus under `root`, and for
/// every fixture found, decodes its `audio.wav` and streams it through the
/// real tick path with a fresh detector instance from `make_detector`
/// (fresh per fixture so state like hysteresis timers doesn't leak between
/// unrelated recordings), then scores the result. Returns
/// [`GateOutcome::Skipped`] instead of an empty report when the corpus isn't
/// synced -- callers (the `#[test]` in `tests/fixture_gate.rs`) turn that
/// into the spec's "skip with a loud warning" rather than a failure.
pub fn run_fixture_gate<F, D>(
    root: &Path,
    block_len: usize,
    tolerance_s: f64,
    make_detector: F,
) -> Result<GateOutcome, FixtureGateError>
where
    F: FnMut() -> D,
    D: FnMut(&[f32]) -> bool,
{
    let fixtures = load_corpus(root)?;
    if fixtures.is_empty() {
        return Ok(GateOutcome::Skipped {
            reason: format!(
                "no fixtures found under {} -- run `cargo xtask fixture sync` \
                 (spec/08-fault-detection.md §8.9); M3.4 (real bench recordings) \
                 hasn't landed yet either, so even a fresh sync may be audio-less",
                root.display()
            ),
        });
    }

    Ok(GateOutcome::Complete {
        reports: score_corpus(&fixtures, block_len, tolerance_s, make_detector),
    })
}

/// Streams every already-decoded fixture through a fresh `detector` instance
/// (`make_detector` is called once per fixture, matching [`run_fixture_gate`]'s
/// "state like hysteresis timers doesn't leak between unrelated recordings")
/// and merges the per-class [`RegionScore`]s, per the module doc's
/// class-vs-clean-negative rule. Split out from [`run_fixture_gate`] so
/// `cargo xtask calibrate`'s constant sweep (M3.7, [`crate::calibrate`]) can
/// score many candidate detectors against one [`load_corpus`] call instead
/// of re-walking and re-decoding the corpus per candidate.
pub fn score_corpus<F, D>(
    fixtures: &[LoadedFixture],
    block_len: usize,
    tolerance_s: f64,
    mut make_detector: F,
) -> Vec<ClassReport>
where
    F: FnMut() -> D,
    D: FnMut(&[f32]) -> bool,
{
    let mut by_class: BTreeMap<String, RegionScore> = BTreeMap::new();
    let mut clean_false_positives = 0u32;

    for entry in fixtures {
        let detector = make_detector();
        let events = stream_events(&entry.samples, entry.sample_rate, block_len, detector);

        if entry.fixture.regions.is_empty() {
            clean_false_positives += events.len() as u32;
        } else {
            let score = score_events(&events, &entry.fixture.regions, tolerance_s);
            by_class
                .entry(entry.fixture.class.clone())
                .or_default()
                .merge(score);
        }
    }

    by_class
        .into_iter()
        .map(|(class, mut score)| {
            score.false_positives += clean_false_positives;
            ClassReport { class, score }
        })
        .collect()
}

// --- Minimal WAV decode (spec/08-fault-detection.md §8.9: mono, unprocessed
// PCM). Deliberately hand-rolled rather than a new dependency -- this crate
// stays dependency-light (AGENTS.md), and `replay.rs` already hand-rolls the
// write side for the same reason. ---

fn le_u16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Reads a mono PCM (or IEEE float) WAV file, returning `(sample_rate,
/// samples)` normalized to `[-1.0, 1.0]`. Walks RIFF chunks rather than
/// assuming a fixed 44-byte header, since real-world recorders/editors
/// (Audition, Reaper, field recorders) routinely add `LIST`/`bext`/`JUNK`
/// chunks before `data`.
///
/// `pub` (rather than crate-private) so `cargo xtask mine` (TODO.md X.9) can
/// decode a show's per-track WAVs with the same decoder [`load_corpus`] uses
/// for the fixture corpus, instead of a second hand-rolled reader.
pub fn read_mono_wav(path: &Path) -> Result<(u32, Vec<f32>), FixtureGateError> {
    let bytes = fs::read(path).map_err(|source| FixtureGateError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let ok_header = bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE";
    if !ok_header {
        return Err(FixtureGateError::NotWav {
            path: path.to_path_buf(),
        });
    }

    let mut pos = 12usize;
    let mut format_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut have_fmt = false;
    let mut data_range: Option<(usize, usize)> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_len = le_u32(&bytes[pos + 4..pos + 8]) as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(chunk_len).min(bytes.len());

        if chunk_id == b"fmt " && body_end.saturating_sub(body_start) >= 16 {
            let body = &bytes[body_start..body_end];
            format_tag = le_u16(&body[0..2]);
            channels = le_u16(&body[2..4]);
            sample_rate = le_u32(&body[4..8]);
            bits_per_sample = le_u16(&body[14..16]);
            have_fmt = true;
        } else if chunk_id == b"data" {
            data_range = Some((body_start, body_end));
        }

        // Chunks are word-aligned in RIFF: a chunk with an odd byte length is
        // followed by one pad byte before the next chunk header.
        pos = body_start
            .saturating_add(chunk_len)
            .saturating_add(chunk_len % 2);
    }

    if !have_fmt {
        return Err(FixtureGateError::MissingFmtChunk {
            path: path.to_path_buf(),
        });
    }
    if channels != 1 {
        return Err(FixtureGateError::NotMono {
            path: path.to_path_buf(),
            channels,
        });
    }
    let (data_start, data_end) = data_range.ok_or_else(|| FixtureGateError::MissingDataChunk {
        path: path.to_path_buf(),
    })?;

    let samples = decode_pcm(&bytes[data_start..data_end], format_tag, bits_per_sample).ok_or(
        FixtureGateError::UnsupportedFormat {
            path: path.to_path_buf(),
            format_tag,
            bits: bits_per_sample,
        },
    )?;

    Ok((sample_rate, samples))
}

fn decode_pcm(data: &[u8], format_tag: u16, bits_per_sample: u16) -> Option<Vec<f32>> {
    match (format_tag, bits_per_sample) {
        // WAVE_FORMAT_PCM
        (1, 8) => Some(
            data.iter()
                .map(|&b| (f32::from(b) - 128.0) / 128.0)
                .collect(),
        ),
        (1, 16) => Some(
            data.chunks_exact(2)
                .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32_768.0)
                .collect(),
        ),
        (1, 24) => Some(
            data.chunks_exact(3)
                .map(|c| {
                    let raw = i32::from(c[0]) | (i32::from(c[1]) << 8) | (i32::from(c[2]) << 16);
                    let signed = (raw << 8) >> 8; // sign-extend the 24-bit value
                    signed as f32 / 8_388_608.0
                })
                .collect(),
        ),
        (1, 32) => Some(
            data.chunks_exact(4)
                .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0)
                .collect(),
        ),
        // WAVE_FORMAT_IEEE_FLOAT
        (3, 32) => Some(
            data.chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        ),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fixture::Source;

    /// Self-cleaning temp directory, unique per test + process (mirrors
    /// `fixture.rs`'s `TempPath`).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mictrace-fixture-gate-{}-{name}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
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
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits/sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        fs::write(path, wav).unwrap();
    }

    fn write_fixture(dir: &Path, class: &str, regions: Vec<Region>) {
        fs::create_dir_all(dir).unwrap();
        let fixture = Fixture {
            schema_ver: crate::fixture::SCHEMA_VER,
            class: class.to_string(),
            regions,
            telemetry: vec![],
            mic: "DPA 4061".to_string(),
            method: "test fixture".to_string(),
            chain: "n/a".to_string(),
            rate: 48_000,
            source: Source::Bench,
            license: "CC0".to_string(),
        };
        fixture.save(&dir.join("fixture.json")).unwrap();
    }

    // --- WAV decode ---

    #[test]
    fn reads_16_bit_pcm_round_trip() {
        let tmp = TempDir::new("wav-16");
        let path = tmp.path().join("audio.wav");
        let original = vec![0.0, 0.5, -0.5, 0.999_9, -0.999_9];
        write_mono_wav_i16(&path, 48_000, &original);

        let (sample_rate, samples) = read_mono_wav(&path).unwrap();

        assert_eq!(sample_rate, 48_000);
        assert_eq!(samples.len(), original.len());
        for (got, want) in samples.iter().zip(original.iter()) {
            assert!((got - want).abs() < 0.001, "got {got}, want {want}");
        }
    }

    #[test]
    fn rejects_non_wav_bytes() {
        let tmp = TempDir::new("not-wav");
        let path = tmp.path().join("audio.wav");
        fs::write(&path, b"not a riff file at all").unwrap();
        let err = read_mono_wav(&path).unwrap_err();
        assert!(matches!(err, FixtureGateError::NotWav { .. }));
    }

    #[test]
    fn rejects_stereo() {
        let tmp = TempDir::new("stereo");
        let path = tmp.path().join("audio.wav");
        let mut wav = Vec::new();
        let data = vec![0u8; 8]; // 2 stereo frames, 16-bit
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        fs::write(&path, wav).unwrap();

        let err = read_mono_wav(&path).unwrap_err();
        assert!(matches!(err, FixtureGateError::NotMono { channels: 2, .. }));
    }

    // --- Region-overlap scoring ---

    #[test]
    fn detection_inside_region_is_a_true_positive() {
        let regions = vec![Region {
            start_s: 4.2,
            end_s: 4.95,
        }];
        let score = score_events(&[(4.5, 4.5)], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(score.true_positives, 1);
        assert_eq!(score.false_positives, 0);
        assert_eq!(score.regions_hit, 1);
        assert_eq!(score.recall(), Some(1.0));
        assert_eq!(score.precision(), Some(1.0));
    }

    #[test]
    fn detection_just_within_tolerance_counts() {
        let regions = vec![Region {
            start_s: 10.0,
            end_s: 11.0,
        }];
        // 0.2s before the region's start, within the 0.25s tolerance.
        let score = score_events(&[(9.8, 9.8)], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(score.true_positives, 1);
        assert_eq!(score.regions_hit, 1);
    }

    #[test]
    fn detection_beyond_tolerance_is_a_false_positive_and_region_is_a_miss() {
        let regions = vec![Region {
            start_s: 10.0,
            end_s: 11.0,
        }];
        // 0.3s before the region's start, and ending there too (a momentary
        // blip, not a held run): outside the 0.25s tolerance.
        let score = score_events(&[(9.7, 9.7)], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(score.true_positives, 0);
        assert_eq!(score.false_positives, 1);
        assert_eq!(score.regions_hit, 0, "the region was never hit");
        assert_eq!(score.recall(), Some(0.0));
    }

    #[test]
    fn untouched_region_is_a_miss_without_penalizing_precision() {
        let regions = vec![Region {
            start_s: 1.0,
            end_s: 2.0,
        }];
        let score = score_events(&[], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(score.regions_hit, 0);
        assert_eq!(score.recall(), Some(0.0));
        assert_eq!(score.precision(), None, "no detections fired at all");
    }

    #[test]
    fn no_regions_means_every_detection_is_a_false_positive() {
        let score = score_events(
            &[(1.0, 1.0), (2.0, 2.0), (3.0, 3.0)],
            &[],
            DEFAULT_OVERLAP_TOLERANCE_S,
        );
        assert_eq!(score.true_positives, 0);
        assert_eq!(score.false_positives, 3);
        assert_eq!(score.recall(), None, "no regions to recall");
    }

    #[test]
    fn one_detection_can_satisfy_multiple_overlapping_regions() {
        let regions = vec![
            Region {
                start_s: 1.0,
                end_s: 2.0,
            },
            Region {
                start_s: 1.5,
                end_s: 2.5,
            },
        ];
        let score = score_events(&[(1.8, 1.8)], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(score.true_positives, 1, "one detection, one TP count");
        assert_eq!(
            score.regions_hit, 2,
            "but both regions it overlaps count as hit"
        );
    }

    #[test]
    fn held_run_spanning_two_distant_regions_hits_both_as_one_true_positive() {
        // spec/02 §2.5's release hysteresis (~5s) can hold a single fired run
        // over multiple labeled regions that are seconds apart. Reduced to a
        // single rising-edge timestamp, region 7.0-7.5 would silently read as
        // an untouched miss even though the run covered it the whole time.
        let regions = vec![
            Region {
                start_s: 4.0,
                end_s: 4.5,
            },
            Region {
                start_s: 7.0,
                end_s: 7.5,
            },
        ];
        // Rises at 4.1s (inside region 1) and, per the release hysteresis,
        // doesn't fall until 7.6s -- well past region 2's end.
        let score = score_events(&[(4.1, 7.6)], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(
            score.true_positives, 1,
            "one held run is one detection event, not two"
        );
        assert_eq!(score.false_positives, 0);
        assert_eq!(
            score.regions_hit, 2,
            "the run overlapped both regions, so both are hits"
        );
        assert_eq!(score.regions_total, 2);
        assert_eq!(score.recall(), Some(1.0));
    }

    #[test]
    fn early_rising_edge_overlapping_region_for_its_full_duration_is_a_true_positive() {
        // A run whose rising edge lands outside the ±250ms point-tolerance
        // window but which is *held* through the entire labeled region must
        // score as a true positive on the region's own overlap, not as a
        // false positive + miss from judging only the rising-edge timestamp.
        let regions = vec![Region {
            start_s: 10.0,
            end_s: 11.0,
        }];
        // Rises 0.3s before the region (outside the 0.25s point-tolerance)
        // but holds through the region's entire duration.
        let score = score_events(&[(9.7, 11.0)], &regions, DEFAULT_OVERLAP_TOLERANCE_S);
        assert_eq!(score.true_positives, 1);
        assert_eq!(score.false_positives, 0);
        assert_eq!(score.regions_hit, 1);
        assert_eq!(score.recall(), Some(1.0));
    }

    // --- Real tick-path streaming ---

    #[test]
    fn stream_events_emits_one_event_per_rising_edge() {
        // Loud for ticks 2..5, silent otherwise; detector fires above 0.4 RMS.
        let sample_rate = 48_000;
        let block_len = 240;
        let mut samples = vec![0.0f32; block_len * 8];
        for s in &mut samples[block_len * 2..block_len * 5] {
            *s = 0.9;
        }
        let events = stream_events(&samples, sample_rate, block_len, |block| {
            let energy: f32 = block.iter().map(|s| s * s).sum::<f32>() / block.len() as f32;
            energy.sqrt() > 0.4
        });
        assert_eq!(events.len(), 1, "one contiguous loud run == one event");
        let expected_start = 2.0 * block_len as f64 / sample_rate as f64;
        let expected_end = 5.0 * block_len as f64 / sample_rate as f64;
        assert!((events[0].0 - expected_start).abs() < 1e-9);
        assert!((events[0].1 - expected_end).abs() < 1e-9);
    }

    #[test]
    fn stream_events_underrun_tail_is_silence_not_a_panic() {
        // 2.5 blocks worth of samples -- the last partial block must be
        // silence-filled by the real tick path, not panic.
        let events = stream_events(&vec![0.9f32; 600], 48_000, 240, |block| {
            block.iter().any(|&s| s.abs() > 0.5)
        });
        assert_eq!(
            events.len(),
            1,
            "one contiguous loud run across all 3 ticks"
        );
        // Still firing when the stream ran out: closed at the end of the
        // stream (3 full ticks' worth), not left dangling.
        assert_eq!(events[0].0, 0.0);
        let expected_end = 3.0 * 240.0 / 48_000.0;
        assert!((events[0].1 - expected_end).abs() < 1e-9);
    }

    // --- Corpus discovery + full gate orchestration ---

    #[test]
    fn discover_corpus_returns_empty_for_missing_root() {
        let missing = Path::new("/definitely/not/a/real/mictrace-fixtures/path");
        let entries = discover_corpus(missing).unwrap();
        assert!(entries.is_empty());
        assert!(!is_corpus_synced(missing));
    }

    #[test]
    fn gate_skips_with_a_reason_when_corpus_is_empty() {
        let tmp = TempDir::new("empty-corpus");
        let outcome = run_fixture_gate(tmp.path(), 240, DEFAULT_OVERLAP_TOLERANCE_S, || {
            |_: &[f32]| false
        })
        .unwrap();
        match outcome {
            GateOutcome::Skipped { reason } => assert!(reason.contains("fixture sync")),
            GateOutcome::Complete { .. } => panic!("expected Skipped for an empty corpus"),
        }
    }

    #[test]
    fn gate_scores_a_synthetic_corpus_end_to_end() {
        let tmp = TempDir::new("synthetic-corpus");
        let sample_rate = 48_000u32;
        let block_len = 240usize;

        // A fault fixture: loud (0.9) for exactly the labeled region, silent
        // otherwise.
        let fault_dir = tmp.path().join("faults/rattle/001-test");
        fs::create_dir_all(&fault_dir).unwrap();
        let region_start_tick = 4usize;
        let region_len_ticks = 3usize;
        let mut fault_samples = vec![0.0f32; block_len * 10];
        for s in &mut fault_samples
            [region_start_tick * block_len..(region_start_tick + region_len_ticks) * block_len]
        {
            *s = 0.9;
        }
        write_mono_wav_i16(&fault_dir.join("audio.wav"), sample_rate, &fault_samples);
        let region_start_s = region_start_tick as f64 * block_len as f64 / sample_rate as f64;
        let region_end_s =
            (region_start_tick + region_len_ticks) as f64 * block_len as f64 / sample_rate as f64;
        write_fixture(
            &fault_dir,
            "rattle",
            vec![Region {
                start_s: region_start_s,
                end_s: region_end_s,
            }],
        );

        // A clean fixture with one spurious loud burst -- always a false
        // positive since it has no regions.
        let clean_dir = tmp.path().join("clean/applause/001-test");
        fs::create_dir_all(&clean_dir).unwrap();
        let mut clean_samples = vec![0.0f32; block_len * 6];
        for s in &mut clean_samples[block_len..block_len * 2] {
            *s = 0.9;
        }
        write_mono_wav_i16(&clean_dir.join("audio.wav"), sample_rate, &clean_samples);
        write_fixture(&clean_dir, "applause", vec![]);

        let detector_threshold = 0.4;
        let outcome = run_fixture_gate(tmp.path(), block_len, DEFAULT_OVERLAP_TOLERANCE_S, || {
            move |block: &[f32]| {
                let energy: f32 = block.iter().map(|s| s * s).sum::<f32>() / block.len() as f32;
                energy.sqrt() > detector_threshold
            }
        })
        .unwrap();

        let GateOutcome::Complete { reports } = outcome else {
            panic!("expected a complete report for a non-empty corpus");
        };
        assert_eq!(reports.len(), 1, "only one class has labeled regions");
        let rattle = &reports[0];
        assert_eq!(rattle.class, "rattle");
        assert_eq!(rattle.score.true_positives, 1, "hit the fault region once");
        assert_eq!(rattle.score.regions_hit, 1);
        assert_eq!(rattle.score.regions_total, 1);
        assert_eq!(
            rattle.score.false_positives, 1,
            "the clean fixture's spurious burst counts against every class"
        );
        assert_eq!(rattle.score.recall(), Some(1.0));
        assert_eq!(rattle.score.precision(), Some(0.5));
        assert!(!rattle.meets(ACCEPTANCE_MIN_PRECISION, ACCEPTANCE_MIN_RECALL));
    }
}

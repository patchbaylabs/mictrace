//! `cargo xtask fixture <sync|new|import>` (spec/08-fault-detection.md §8.9).

use crate::fixtures_lock::FixturesLock;
use crate::label_track;
use mictrace_core::marked_events::FaultClass;
use mictrace_core::mtfixture::{Bundle, Stream};
use mictrace_engine::fixture::{Fixture, Region, Source, TelemetrySample, SCHEMA_VER};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("sync") => sync(),
        Some("new") => new(&args[1..]),
        Some("import") => {
            let file = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("usage: cargo xtask fixture import <file.mtfixture>")
            })?;
            import(file)
        }
        _ => {
            println!("usage: cargo xtask fixture <sync|new <class> <slug>|import <file>>");
            Ok(())
        }
    }
}

/// Reads `fixtures.lock`, fetches the pinned revision into `.fixtures/`
/// (gitignored), and verifies its content hash.
fn sync() -> anyhow::Result<()> {
    let lock = FixturesLock::load(Path::new("fixtures.lock"))?;

    if !lock.is_configured() {
        println!(
            "fixtures.lock has no corpus configured yet (repo = \"TBD\"). Skipping sync -- \
             see TODO.md M0.6 to create the mictrace-fixtures repo."
        );
        return Ok(());
    }

    let cache_dir = Path::new(".fixtures");
    if cache_dir.join(".git").exists() {
        run_git(cache_dir, &["fetch", "origin", &lock.revision])?;
        run_git(cache_dir, &["checkout", &lock.revision])?;
    } else {
        run_git(Path::new("."), &["clone", &lock.repo, ".fixtures"])?;
        run_git(cache_dir, &["checkout", &lock.revision])?;
    }

    let actual = hash_tree(cache_dir)?;
    let expected = lock
        .content_hash
        .strip_prefix("sha256:")
        .unwrap_or(&lock.content_hash);
    if actual != expected {
        anyhow::bail!(
            "fixtures.lock content_hash mismatch at revision {}: expected {expected}, got {actual}",
            lock.revision
        );
    }

    println!(
        "synced mictrace-fixtures @ {} into .fixtures/ (hash verified)",
        lock.revision
    );
    Ok(())
}

fn run_git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let status = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .map_err(|e| anyhow::anyhow!("spawning git {args:?} in {}: {e}", dir.display()))?;
    if !status.success() {
        anyhow::bail!("git {args:?} failed in {}", dir.display());
    }
    Ok(())
}

/// sha256 over sorted (relative_path, contents) pairs, skipping `.git`.
fn hash_tree(dir: &Path) -> anyhow::Result<String> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();

    let mut hasher = Sha256::new();
    for rel in files {
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(std::fs::read(dir.join(&rel))?);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else {
            out.push(path.strip_prefix(root)?.to_path_buf());
        }
    }
    Ok(())
}

const NEW_USAGE: &str = "usage: cargo xtask fixture new <class> <slug> \
    [--labels <path>] [--wav <path>] [--mic <str>] [--method <str>] \
    [--chain <str>] [--rate <hz>] [--source bench|contributed] [--license <str>]";

/// Parsed `fixture new` CLI arguments (everything after `new`).
struct NewArgs {
    class: String,
    slug: String,
    labels: Option<PathBuf>,
    wav: Option<PathBuf>,
    mic: Option<String>,
    method: Option<String>,
    chain: Option<String>,
    rate: Option<u32>,
    source: Option<Source>,
    license: Option<String>,
}

fn parse_new_args(args: &[String]) -> anyhow::Result<NewArgs> {
    let class = args
        .first()
        .ok_or_else(|| anyhow::anyhow!(NEW_USAGE))?
        .clone();
    let slug = args
        .get(1)
        .ok_or_else(|| anyhow::anyhow!(NEW_USAGE))?
        .clone();

    let mut labels = None;
    let mut wav = None;
    let mut mic = None;
    let mut method = None;
    let mut chain = None;
    let mut rate = None;
    let mut source = None;
    let mut license = None;

    let mut i = 2;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = args
            .get(i + 1)
            .ok_or_else(|| anyhow::anyhow!("{flag} needs a value\n{NEW_USAGE}"))?;
        match flag {
            "--labels" => labels = Some(PathBuf::from(value)),
            "--wav" => wav = Some(PathBuf::from(value)),
            "--mic" => mic = Some(value.clone()),
            "--method" => method = Some(value.clone()),
            "--chain" => chain = Some(value.clone()),
            "--rate" => {
                rate = Some(
                    value
                        .parse::<u32>()
                        .map_err(|e| anyhow::anyhow!("--rate {value:?}: {e}"))?,
                )
            }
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
            other => anyhow::bail!("unknown flag {other}\n{NEW_USAGE}"),
        }
        i += 2;
    }

    Ok(NewArgs {
        class,
        slug,
        labels,
        wav,
        mic,
        method,
        chain,
        rate,
        source,
        license,
    })
}

/// Lowercases and replaces runs of non-alphanumeric characters with a single
/// `-`, trimming leading/trailing dashes -- so `"cable strain #2"` becomes
/// `"cable-strain-2"`. `pub(crate)` so `cargo xtask mine extract` (TODO.md
/// X.9) can reuse it for its own `faults/<class>/NNN-slug/` layout, instead
/// of a second slugify implementation.
pub(crate) fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// The next unused `NNN` sequence number under `class_dir`, scanning
/// existing `NNN-*` subdirectory names (spec/08-fault-detection.md §8.9's
/// `faults/<class>/NNN-short-slug/` layout). `pub(crate)` -- see
/// [`slugify`]'s doc note.
pub(crate) fn next_sequence(class_dir: &Path) -> anyhow::Result<u32> {
    let mut max = 0u32;
    if class_dir.exists() {
        for entry in std::fs::read_dir(class_dir)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", class_dir.display()))?
        {
            let entry = entry?;
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty() && name.as_bytes().get(digits.len()) == Some(&b'-') {
                if let Ok(n) = digits.parse::<u32>() {
                    max = max.max(n);
                }
            }
        }
    }
    Ok(max + 1)
}

fn new(args: &[String]) -> anyhow::Result<()> {
    let parsed = parse_new_args(args)?;
    let summary = scaffold(Path::new(".fixtures"), &parsed)?;
    println!("{summary}");
    Ok(())
}

/// Does the actual scaffolding under `fixtures_root` (`.fixtures` for the
/// real CLI; a temp dir in tests). Returns a human-readable summary.
fn scaffold(fixtures_root: &Path, parsed: &NewArgs) -> anyhow::Result<String> {
    let slug = slugify(&parsed.slug);
    if slug.is_empty() {
        anyhow::bail!("slug {:?} has no alphanumeric characters", parsed.slug);
    }

    let class_dir = fixtures_root.join("faults").join(&parsed.class);
    std::fs::create_dir_all(&class_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", class_dir.display()))?;

    let seq = next_sequence(&class_dir)?;
    let fixture_dir = class_dir.join(format!("{seq:03}-{slug}"));
    if fixture_dir.exists() {
        anyhow::bail!("{} already exists", fixture_dir.display());
    }
    std::fs::create_dir_all(&fixture_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", fixture_dir.display()))?;

    let (regions, labels_note): (Vec<Region>, String) = match &parsed.labels {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            let regions = label_track::parse(&text)?;
            (regions, format!("converted from {}", path.display()))
        }
        None => (
            Vec::new(),
            "none -- edit fixture.json to add them".to_string(),
        ),
    };

    let wav_status = match &parsed.wav {
        Some(src) => {
            std::fs::copy(src, fixture_dir.join("audio.wav"))
                .map_err(|e| anyhow::anyhow!("copying {} -> audio.wav: {e}", src.display()))?;
            "copied".to_string()
        }
        None => "NOT copied -- place audio.wav in the fixture dir manually".to_string(),
    };

    let fixture = Fixture {
        schema_ver: SCHEMA_VER,
        class: parsed.class.clone(),
        regions,
        telemetry: Vec::new(),
        mic: parsed
            .mic
            .clone()
            .unwrap_or_else(|| "TODO: mic model, e.g. \"DPA 4061\"".to_string()),
        method: parsed
            .method
            .clone()
            .unwrap_or_else(|| "TODO: how this fault was manufactured".to_string()),
        chain: parsed
            .chain
            .clone()
            .unwrap_or_else(|| "TODO: interface + channel + processing".to_string()),
        rate: parsed.rate.unwrap_or(48_000),
        source: parsed.source.unwrap_or(Source::Bench),
        license: parsed.license.clone().unwrap_or_else(|| "CC0".to_string()),
    };

    let fixture_json = fixture_dir.join("fixture.json");
    fixture
        .save(&fixture_json)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", fixture_json.display()))?;

    Ok(format!(
        "scaffolded {}\n  regions: {} ({labels_note})\n  audio.wav: {wav_status}\n  \
         fill in the TODO placeholders in fixture.json before submitting (mic/method/chain, license grant)",
        fixture_dir.display(),
        fixture.regions.len(),
    ))
}

/// `cargo xtask fixture import <file.mtfixture>` (spec/08 §8.6's
/// "Submission and curation": "convert a bundle to corpus layout via
/// `cargo xtask fixture import`, §8.9"). Un-stubbed for M5.14:
/// un-zips + structurally validates the bundle
/// (`mictrace_core::mtfixture::Bundle::from_bytes` already enforces
/// schema_ver and the Stream A/B ↔ audio-presence invariant), then layers
/// on the checks that need this crate's own corpus knowledge (fault class
/// must be present and a recognized taxonomy slug; a Stream A clip's
/// `audio.wav` must have a sane nonzero duration) before placing it under
/// `faults/<class>/NNN-slug/`, reusing [`slugify`]/[`next_sequence`]'s
/// existing scaffolding logic so a contributed and a bench-recorded fixture
/// land through the exact same numbering scheme.
///
/// **Stream B has no home in the WAV-based `faults/` layout** (spec/08
/// §8.9's tree diagram has no audio-less variant) — rather than fabricate
/// one, this prints what a maintainer PR to `mictrace-fixtures` needs
/// instead, per this function's own original stub comment and spec/08
/// §8.6's "Submission and curation" (PRs carry the license grant + claimed
/// fault class; a maintainer reviews before merge).
fn import(file: &str) -> anyhow::Result<()> {
    let bytes = std::fs::read(file).map_err(|e| anyhow::anyhow!("reading {file}: {e}"))?;
    let bundle = Bundle::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("{file}: {e}"))?;
    let summary = import_bundle(Path::new(".fixtures"), &bundle, file)?;
    println!("{summary}");
    Ok(())
}

/// Does the actual import under `fixtures_root` (`.fixtures` for the real
/// CLI; a temp dir in tests) — split out the same way [`scaffold`] is, so
/// tests don't need to touch the real corpus cache. Returns a human-
/// readable summary (or guidance, for a Stream B bundle / one missing a
/// class) rather than writing anything for the cases that can't be placed.
fn import_bundle(
    fixtures_root: &Path,
    bundle: &Bundle,
    source_name: &str,
) -> anyhow::Result<String> {
    let manifest = &bundle.manifest;

    let Some(class) = &manifest.fault_class else {
        return Ok(format!(
            "{source_name} has no fault class in its manifest — nothing to file it under in \
             the corpus. Pick a class (spec/08 §8.1's taxonomy) and re-export, or route this \
             bundle through CONTRIBUTING's email/web-form fallback with the class noted by hand."
        ));
    };
    if !FaultClass::ALL.iter().any(|c| c.slug() == class) {
        anyhow::bail!(
            "{source_name}: fault class {class:?} isn't in spec/08 §8.1's taxonomy \
             (known slugs: {})",
            FaultClass::ALL
                .iter()
                .map(|c| c.slug())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    if manifest.stream == Stream::B {
        return Ok(format!(
            "{source_name} is a Stream B (feature-only) bundle — spec/08 §8.9's `faults/` corpus \
             layout is WAV-based and has no audio-less slot for it. Its features.json/telemetry.json \
             are still valuable (spec/08 §8.6: \"labels are valuable even if never submitted\") — \
             open a PR against mictrace-fixtures attaching this file directly (or use CONTRIBUTING's \
             email/web-form fallback), with claimed class {class:?} and license {:?} noted for the \
             maintainer to review; there's nothing this command can place on disk for it.",
            manifest.license
        ));
    }

    let audio = bundle
        .audio_wav
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("{source_name}: Stream A bundle has no audio.wav"))?;
    let duration_s = wav_duration_s(audio, manifest.sample_rate)
        .ok_or_else(|| anyhow::anyhow!("{source_name}: audio.wav has no readable `data` chunk"))?;
    if duration_s <= 0.0 {
        anyhow::bail!("{source_name}: audio.wav has zero duration -- nothing to import");
    }

    let class_dir = fixtures_root.join("faults").join(class);
    std::fs::create_dir_all(&class_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", class_dir.display()))?;
    let seq = next_sequence(&class_dir)?;
    let slug = slugify(source_slug(&manifest.source));
    let fixture_dir = class_dir.join(format!("{seq:03}-{slug}"));
    if fixture_dir.exists() {
        anyhow::bail!("{} already exists", fixture_dir.display());
    }
    std::fs::create_dir_all(&fixture_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", fixture_dir.display()))?;
    std::fs::write(fixture_dir.join("audio.wav"), audio)
        .map_err(|e| anyhow::anyhow!("writing audio.wav: {e}"))?;

    // The tech's own annotation, when the bundle carries one: `[Contribute…]`
    // widens a mark/drag-selection's range by clean lead-in/lead-out and
    // records the fault span itself as a clip-relative region (spec/08 §8.9,
    // `mtfixture::Manifest::regions`), which is exactly the ground truth the
    // fixture gate scores against.
    //
    // Falling back to the clip's full span keeps the old behavior for the
    // cases that genuinely have no annotation: an alert nobody marked (FD
    // fires on a rising edge, so it bounds no span of its own) and bundles
    // written before the field existed. A maintainer reviewing the PR can
    // tighten those by hand -- which is what the summary below asks for.
    let annotated = !manifest.regions.is_empty();
    let regions = if annotated {
        manifest
            .regions
            .iter()
            // Clamped defensively: a hand-edited bundle claiming a region
            // past the end of its own audio would otherwise write a
            // `fixture.json` the corpus loader accepts and the gate then
            // scores against a span that doesn't exist.
            .filter_map(|r| {
                let start_s = r.start_s.max(0.0);
                let end_s = r.end_s.min(duration_s);
                (end_s > start_s).then_some(Region { start_s, end_s })
            })
            .collect()
    } else {
        vec![Region {
            start_s: 0.0,
            end_s: duration_s,
        }]
    };
    // Every region could have been clamped away by a bundle whose regions
    // all sit outside its audio -- treat that as unannotated rather than
    // writing a `fixture.json` with no ground truth at all.
    let regions = if regions.is_empty() {
        vec![Region {
            start_s: 0.0,
            end_s: duration_s,
        }]
    } else {
        regions
    };
    // Straight through, all axes: `fixture.json` schema v2 carries the same
    // "RF A/B, quality, battery, carrier" set a bundle's `telemetry.json`
    // does (spec/08 §8.6), so nothing has to be dropped here any more. The
    // v1 schema had only `rf_a_dbm`/`carrier` and made the former
    // mandatory, which meant this both discarded three axes and silently
    // filtered out every reading whose receiver reported no RF figure at
    // all -- exactly the `carrier: false` dropout samples an `rf-hits` or
    // `squelch-mute` fusion test is looking for.
    let telemetry: Vec<TelemetrySample> = bundle
        .telemetry
        .iter()
        .map(|t| TelemetrySample {
            t_s: t.t_s,
            rf_a_dbm: t.rf_a_dbm.map(f64::from),
            rf_b_dbm: t.rf_b_dbm.map(f64::from),
            quality: t.quality,
            battery: t.battery,
            carrier: t.carrier,
        })
        .collect();

    let fixture = Fixture {
        schema_ver: SCHEMA_VER,
        class: class.clone(),
        regions,
        telemetry,
        mic: manifest.mic.clone(),
        method: format!("contributed via *.mtfixture import ({:?})", manifest.source),
        chain: "unknown -- contributed bundle, no chain metadata".to_string(),
        rate: manifest.sample_rate,
        source: Source::Contributed,
        license: manifest.license.clone(),
    };
    let fixture_json = fixture_dir.join("fixture.json");
    fixture
        .save(&fixture_json)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", fixture_json.display()))?;

    let regions_note = if annotated {
        format!(
            "{} region(s) from the contributor's own marks",
            fixture.regions.len()
        )
    } else {
        "the whole clip (bundle carried no marks -- tighten by hand before \
         submitting, spec/08 §8.9 wants clean lead-in/lead-out around the fault)"
            .to_string()
    };
    Ok(format!(
        "imported {source_name} -> {}\n  class: {class}\n  duration: {duration_s:.2}s\n  \
         regions: {regions_note}\n  license: {}\n  fill in `chain` in fixture.json before \
         submitting -- a contributed bundle carries no signal-chain metadata",
        fixture_dir.display(),
        fixture.license,
    ))
}

fn source_slug(source: &mictrace_core::mtfixture::Source) -> &'static str {
    match source {
        mictrace_core::mtfixture::Source::Alert { .. } => "contributed-alert",
        mictrace_core::mtfixture::Source::Mark => "contributed-mark",
    }
}

/// The `data` chunk's sample count, in seconds, from a canonical (or
/// merely chunk-ordered) mono 16-bit PCM WAV file's bytes -- scans chunks
/// from offset 12 rather than assuming the fixed 44-byte header
/// `wav_bytes_from_i16_mono` always writes, so this also tolerates a WAV
/// with extra chunks before `data` (e.g. one round-tripped through another
/// tool). `None` if no `data` chunk is found before the bytes run out.
fn wav_duration_s(bytes: &[u8], sample_rate: u32) -> Option<f64> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut cursor = 12usize;
    while cursor + 8 <= bytes.len() {
        let chunk_id = &bytes[cursor..cursor + 4];
        let chunk_len = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().ok()?) as usize;
        let data_start = cursor + 8;
        if chunk_id == b"data" {
            let data_len = chunk_len.min(bytes.len().saturating_sub(data_start));
            let samples = data_len / 2; // mono i16
            return Some(samples as f64 / f64::from(sample_rate.max(1)));
        }
        // Chunks are word-aligned: an odd-length chunk has a pad byte.
        cursor = data_start + chunk_len + (chunk_len % 2);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-xtask-fixture-new-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn bare_args(class: &str, slug: &str) -> NewArgs {
        NewArgs {
            class: class.to_string(),
            slug: slug.to_string(),
            labels: None,
            wav: None,
            mic: None,
            method: None,
            chain: None,
            rate: None,
            source: None,
            license: None,
        }
    }

    #[test]
    fn slugify_lowercases_and_collapses_punctuation() {
        assert_eq!(slugify("Cable Strain #2"), "cable-strain-2");
        assert_eq!(slugify("  leading/trailing  "), "leading-trailing");
        assert_eq!(slugify("already-a-slug"), "already-a-slug");
    }

    #[test]
    fn next_sequence_starts_at_one_for_an_empty_or_missing_dir() {
        let dir = temp_dir("empty-seq");
        assert_eq!(next_sequence(&dir.join("does-not-exist")).unwrap(), 1);
        assert_eq!(next_sequence(&dir).unwrap(), 1);
    }

    #[test]
    fn next_sequence_finds_the_max_plus_one() {
        let dir = temp_dir("max-seq");
        std::fs::create_dir_all(dir.join("001-first")).unwrap();
        std::fs::create_dir_all(dir.join("003-third")).unwrap();
        std::fs::create_dir_all(dir.join("002-second")).unwrap();
        // Non-conforming entries must not confuse the scan.
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::write(dir.join("004-not-a-dir"), b"stray file").unwrap();

        assert_eq!(next_sequence(&dir).unwrap(), 4);
    }

    #[test]
    fn parse_new_args_requires_class_and_slug() {
        assert!(parse_new_args(&[]).is_err());
        assert!(parse_new_args(&["solder-intermittent".to_string()]).is_err());
    }

    #[test]
    fn parse_new_args_reads_flags() {
        let args: Vec<String> = [
            "rattle",
            "loose-housing",
            "--mic",
            "Sennheiser MKE 2",
            "--rate",
            "48000",
            "--source",
            "contributed",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let parsed = parse_new_args(&args).unwrap();
        assert_eq!(parsed.class, "rattle");
        assert_eq!(parsed.slug, "loose-housing");
        assert_eq!(parsed.mic.as_deref(), Some("Sennheiser MKE 2"));
        assert_eq!(parsed.rate, Some(48_000));
        assert_eq!(parsed.source, Some(Source::Contributed));
    }

    #[test]
    fn parse_new_args_rejects_unknown_flags() {
        let args: Vec<String> = ["rattle", "slug", "--bogus", "x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(parse_new_args(&args).is_err());
    }

    #[test]
    fn scaffold_creates_fixture_json_with_defaults() {
        let root = temp_dir("scaffold-defaults");
        let parsed = bare_args("solder-intermittent", "test cable");

        scaffold(&root, &parsed).unwrap();

        let fixture_json = root.join("faults/solder-intermittent/001-test-cable/fixture.json");
        assert!(fixture_json.exists());

        let fixture = Fixture::load(&fixture_json).unwrap();
        assert_eq!(fixture.schema_ver, SCHEMA_VER);
        assert_eq!(fixture.class, "solder-intermittent");
        assert!(fixture.regions.is_empty());
        assert_eq!(fixture.rate, 48_000);
        assert_eq!(fixture.source, Source::Bench);
        assert_eq!(fixture.license, "CC0");
    }

    #[test]
    fn scaffold_increments_sequence_across_calls() {
        let root = temp_dir("scaffold-sequence");
        scaffold(&root, &bare_args("rattle", "first")).unwrap();
        scaffold(&root, &bare_args("rattle", "second")).unwrap();

        assert!(root.join("faults/rattle/001-first/fixture.json").exists());
        assert!(root.join("faults/rattle/002-second/fixture.json").exists());
    }

    #[test]
    fn scaffold_converts_a_label_track_into_regions() {
        let root = temp_dir("scaffold-labels");
        let labels_path = root.join("labels.txt");
        std::fs::write(&labels_path, "4.2\t4.95\tclick\n12.1\t13.4\tclick\n").unwrap();

        let mut parsed = bare_args("solder-intermittent", "bench-flex");
        parsed.labels = Some(labels_path);
        scaffold(&root, &parsed).unwrap();

        let fixture =
            Fixture::load(&root.join("faults/solder-intermittent/001-bench-flex/fixture.json"))
                .unwrap();
        assert_eq!(
            fixture.regions,
            vec![
                Region {
                    start_s: 4.2,
                    end_s: 4.95
                },
                Region {
                    start_s: 12.1,
                    end_s: 13.4
                },
            ]
        );
    }

    #[test]
    fn scaffold_copies_the_wav_when_given() {
        let root = temp_dir("scaffold-wav");
        let wav_path = root.join("source.wav");
        std::fs::write(&wav_path, b"RIFF....WAVEfmt ").unwrap();

        let mut parsed = bare_args("rattle", "housing");
        parsed.wav = Some(wav_path);
        scaffold(&root, &parsed).unwrap();

        let copied = root.join("faults/rattle/001-housing/audio.wav");
        assert_eq!(std::fs::read(copied).unwrap(), b"RIFF....WAVEfmt ");
    }

    #[test]
    fn scaffold_rejects_a_slug_with_no_alphanumeric_characters() {
        let root = temp_dir("scaffold-bad-slug");
        let parsed = bare_args("rattle", "###");
        assert!(scaffold(&root, &parsed).is_err());
    }

    // --- `fixture import` (M5.14) ------------------------------------------

    fn sample_feature() -> mictrace_core::marked_events::FeatureSample {
        mictrace_core::marked_events::FeatureSample {
            at: 0,
            rms_db: -20.0,
            peak_db: -12.0,
            fd_score: 80.0,
            moisture: false,
            click_rate: 0.0,
            hf_ratio: 0.5,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        }
    }

    fn build_bundle(stream: Stream, class: Option<&str>, audio: Option<Vec<i16>>) -> Bundle {
        Bundle::build(mictrace_core::mtfixture::BuildParams {
            stream,
            source: mictrace_core::mtfixture::source_from_mark(),
            fault_class: class.map(str::to_string),
            mic: "DPA 4061".to_string(),
            sample_rate: 48_000,
            license: "CC0".to_string(),
            contributor: None,
            app_ver: "0.1.0".to_string(),
            features: vec![sample_feature()],
            telemetry: Vec::new(),
            regions: Vec::new(),
            audio_i16: audio,
        })
        .expect("well-formed test bundle")
    }

    #[test]
    fn import_bundle_places_stream_a_into_corpus_layout() {
        let root = temp_dir("import-stream-a");
        let samples: Vec<i16> = (0..48_000).map(|i| ((i % 2000) - 1000) as i16).collect();
        let bundle = build_bundle(Stream::A, Some("solder-intermittent"), Some(samples));

        let summary = import_bundle(&root, &bundle, "test.mtfixture").unwrap();
        assert!(summary.contains("imported"));

        let fixture_dir = root.join("faults/solder-intermittent/001-contributed-mark");
        assert!(fixture_dir.join("audio.wav").exists());
        let fixture = Fixture::load(&fixture_dir.join("fixture.json")).unwrap();
        assert_eq!(fixture.class, "solder-intermittent");
        assert_eq!(fixture.source, Source::Contributed);
        assert_eq!(fixture.regions.len(), 1);
        assert!((fixture.regions[0].end_s - 1.0).abs() < 0.01);
        assert_eq!(fixture.license, "CC0");
    }

    /// The full spec/08 §8.6 -> §8.9 loop: a bundle built the way
    /// `contribute_dialog` would, imported into a fresh corpus root, must
    /// land a fixture `mictrace_engine::fixture_gate`'s real corpus reader
    /// (the fixture gate / calibrate / mine's shared consumer) accepts.
    #[test]
    fn import_bundle_round_trips_through_the_fixture_gate_reader() {
        let root = temp_dir("import-round-trip");
        let samples: Vec<i16> = (0..48_000).map(|i| ((i % 2000) - 1000) as i16).collect();
        let bundle = build_bundle(Stream::A, Some("loose-housing"), Some(samples.clone()));
        import_bundle(&root, &bundle, "test.mtfixture").unwrap();

        let corpus = mictrace_engine::fixture_gate::load_corpus(&root).unwrap();
        assert_eq!(corpus.len(), 1);
        assert_eq!(corpus[0].fixture.class, "loose-housing");
        assert_eq!(corpus[0].sample_rate, 48_000);
        assert_eq!(corpus[0].samples.len(), samples.len());
    }

    /// Schema v2's payoff at the import end: every telemetry axis reaches
    /// `fixture.json`, and a reading whose receiver reported no RF figure —
    /// the `carrier: false` dropout an `rf-hits`/`squelch-mute` fusion test
    /// is built around — is no longer silently filtered out.
    #[test]
    fn import_bundle_carries_every_telemetry_axis_into_the_fixture() {
        let root = temp_dir("import-telemetry");
        let samples: Vec<i16> = (0..48_000).map(|i| ((i % 2000) - 1000) as i16).collect();
        let bundle = Bundle::build(mictrace_core::mtfixture::BuildParams {
            stream: Stream::A,
            source: mictrace_core::mtfixture::source_from_mark(),
            fault_class: Some("rf-hits".to_string()),
            mic: "DPA 4061".to_string(),
            sample_rate: 48_000,
            license: "CC0".to_string(),
            contributor: None,
            app_ver: "0.1.0".to_string(),
            features: vec![sample_feature()],
            telemetry: vec![
                mictrace_core::mtfixture::TelemetryEntry {
                    t_s: 0.25,
                    rf_a_dbm: Some(-45),
                    rf_b_dbm: Some(-48),
                    quality: Some(4),
                    battery: Some(72),
                    carrier: true,
                },
                mictrace_core::mtfixture::TelemetryEntry {
                    t_s: 0.75,
                    rf_a_dbm: None,
                    rf_b_dbm: None,
                    quality: Some(0),
                    battery: Some(71),
                    carrier: false,
                },
            ],
            regions: Vec::new(),
            audio_i16: Some(samples),
        })
        .expect("well-formed test bundle");

        import_bundle(&root, &bundle, "test.mtfixture").unwrap();

        let fixture =
            Fixture::load(&root.join("faults/rf-hits/001-contributed-mark/fixture.json")).unwrap();
        assert_eq!(fixture.telemetry.len(), 2, "neither reading may be dropped");
        assert_eq!(fixture.telemetry[0].rf_a_dbm, Some(-45.0));
        assert_eq!(fixture.telemetry[0].rf_b_dbm, Some(-48.0));
        assert_eq!(fixture.telemetry[0].quality, Some(4));
        assert_eq!(fixture.telemetry[0].battery, Some(72));
        assert!(fixture.telemetry[0].carrier);
        assert_eq!(fixture.telemetry[1].rf_a_dbm, None);
        assert_eq!(fixture.telemetry[1].quality, Some(0));
        assert!(!fixture.telemetry[1].carrier);
    }

    #[test]
    fn import_bundle_prints_guidance_for_stream_b_instead_of_writing_anything() {
        let root = temp_dir("import-stream-b");
        let bundle = build_bundle(Stream::B, Some("moisture"), None);
        let summary = import_bundle(&root, &bundle, "test.mtfixture").unwrap();
        assert!(summary.contains("Stream B"));
        assert!(!root.join("faults").exists());
    }

    #[test]
    fn import_bundle_rejects_an_unknown_fault_class() {
        let root = temp_dir("import-unknown-class");
        let bundle = build_bundle(Stream::A, Some("not-a-real-class"), Some(vec![0; 48_000]));
        assert!(import_bundle(&root, &bundle, "test.mtfixture").is_err());
    }

    #[test]
    fn import_bundle_prints_guidance_when_no_fault_class_present() {
        let root = temp_dir("import-no-class");
        let bundle = build_bundle(Stream::A, None, Some(vec![0; 48_000]));
        let summary = import_bundle(&root, &bundle, "test.mtfixture").unwrap();
        assert!(summary.contains("no fault class"));
        assert!(!root.join("faults").exists());
    }

    #[test]
    fn import_rejects_a_malformed_mtfixture_file() {
        let dir = temp_dir("import-malformed-file");
        let path = dir.join("bad.mtfixture");
        std::fs::write(&path, b"not a zip at all").unwrap();
        let err = import(path.to_str().expect("utf8 path")).unwrap_err();
        assert!(format!("{err:#}").contains("zip"));
    }

    #[test]
    fn wav_duration_s_reads_the_data_chunk_length() {
        let samples: Vec<i16> = vec![0; 48_000]; // 1 second at 48kHz
        let wav = mictrace_core::mtfixture::wav_bytes_from_i16_mono(48_000, &samples);
        let duration = wav_duration_s(&wav, 48_000).unwrap();
        assert!((duration - 1.0).abs() < 1e-9);
    }

    #[test]
    fn wav_duration_s_rejects_non_wav_bytes() {
        assert!(wav_duration_s(b"not a wav", 48_000).is_none());
    }
}

//! `cargo xtask fixture <sync|new|import>` (spec/08-fault-detection.md §8.9).

use crate::fixtures_lock::FixturesLock;
use crate::label_track;
use mictrace_engine::fixture::{Fixture, Region, Source, SCHEMA_VER};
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

fn import(file: &str) -> anyhow::Result<()> {
    println!(
        "contract: cargo xtask fixture import {file}\n\
         - unzips a *.mtfixture bundle (manifest.json + features.json + telemetry.json[+ audio.wav])\n\
         - converts the Stream A/B bundle into corpus layout under faults/<class>/NNN-<slug>/\n\
         - the manifest's license grant + fault class flow straight into fixture.json (spec/08 §8.6, §8.9)\n\
         - stub: not yet implemented"
    );
    Ok(())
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
}

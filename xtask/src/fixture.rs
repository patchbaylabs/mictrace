//! `cargo xtask fixture <sync|new|import>` (spec/08-fault-detection.md §8.9).

use crate::fixtures_lock::FixturesLock;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("sync") => sync(),
        Some("new") => {
            let class = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: cargo xtask fixture new <class> <slug>"))?;
            let slug = args
                .get(2)
                .ok_or_else(|| anyhow::anyhow!("usage: cargo xtask fixture new <class> <slug>"))?;
            new(class, slug)
        }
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

fn new(class: &str, slug: &str) -> anyhow::Result<()> {
    println!(
        "contract: cargo xtask fixture new {class} {slug}\n\
         - scaffolds .fixtures/faults/{class}/NNN-{slug}/ (audio.wav + fixture.json)\n\
         - NNN is the next unused sequence number under faults/{class}/\n\
         - converts an external label-track export into fixture.json regions (schema_ver 1, spec/08 §8.9)\n\
         - stub: not yet implemented"
    );
    Ok(())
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

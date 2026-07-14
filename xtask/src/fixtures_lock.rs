//! Minimal parser for `fixtures.lock` (spec/08-fault-detection.md §8.9): three
//! flat `key = "value"` lines, deliberately not a full TOML dependency.

use std::path::Path;

pub struct FixturesLock {
    pub repo: String,
    pub revision: String,
    pub content_hash: String,
}

impl FixturesLock {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;

        let mut repo = None;
        let mut revision = None;
        let mut content_hash = None;

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"').to_string();
            match key.trim() {
                "repo" => repo = Some(value),
                "revision" => revision = Some(value),
                "content_hash" => content_hash = Some(value),
                _ => {}
            }
        }

        Ok(Self {
            repo: repo.ok_or_else(|| anyhow::anyhow!("fixtures.lock missing `repo`"))?,
            revision: revision
                .ok_or_else(|| anyhow::anyhow!("fixtures.lock missing `revision`"))?,
            content_hash: content_hash
                .ok_or_else(|| anyhow::anyhow!("fixtures.lock missing `content_hash`"))?,
        })
    }

    /// `repo = "TBD"` marks the corpus as not yet created (M0.6).
    pub fn is_configured(&self) -> bool {
        !self.repo.is_empty() && self.repo != "TBD"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_repo_lock_file() {
        let lock = FixturesLock::load(Path::new(&format!(
            "{}/../fixtures.lock",
            env!("CARGO_MANIFEST_DIR")
        )))
        .expect("repo fixtures.lock must parse");
        assert!(lock.is_configured());
        assert_eq!(lock.revision.len(), 40);
        assert!(lock.content_hash.starts_with("sha256:"));
    }

    #[test]
    fn tbd_repo_is_not_configured() {
        let dir =
            std::env::temp_dir().join(format!("mictrace-xtask-test-tbd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("fixtures.lock");
        std::fs::write(
            &path,
            "repo = \"TBD\"\nrevision = \"0\"\ncontent_hash = \"sha256:0\"\n",
        )
        .expect("write TBD lock");
        let lock = FixturesLock::load(&path).expect("TBD lock must still parse");
        assert!(!lock.is_configured());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_missing_fields() {
        let dir = std::env::temp_dir().join(format!("mictrace-xtask-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("fixtures.lock");
        std::fs::write(&path, "repo = \"x\"\n").expect("write partial lock");
        assert!(FixturesLock::load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

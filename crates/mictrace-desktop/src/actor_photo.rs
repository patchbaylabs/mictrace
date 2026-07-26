//! Copies an operator-picked headshot file into the project directory
//! (spec/04-data-model.md §4.6: "actor photos live beside [the project
//! file]"), returning the path *relative* to that directory for storage in
//! `ActorProfile::photo` (spec/04 §4.1) — never an absolute path, so a
//! saved project folder stays portable across machines/drives/OSes (see
//! `mictrace_core::actor`'s own doc comment).

use std::fs;
use std::io;
use std::path::Path;

/// Subdirectory (beside the project file) headshots live in — keeps the
/// show bundle tidy rather than dropping images next to the
/// `.mictrace`/`.bak` files themselves. `show_file::create_bundle_dirs`
/// creates it up front so every saved show has the same shape whether or
/// not a headshot has been uploaded yet.
pub const ACTORS_DIR: &str = "actors";

/// Copies `source` into `project_dir/actors/`, returning the resulting
/// path relative to `project_dir` (e.g. `"actors/anna.jpg"`) for storage in
/// `ActorProfile::photo`. Renames on collision (`<stem>-2.<ext>`, `-3`, ...)
/// rather than silently overwriting a different actor's already-uploaded
/// photo that happens to share a filename (a different show's "anna.jpg"
/// off a phone camera roll, say).
pub fn copy_into_project_dir(project_dir: &Path, source: &Path) -> io::Result<String> {
    let actors_dir = project_dir.join(ACTORS_DIR);
    fs::create_dir_all(&actors_dir)?;
    let file_name = source
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "source has no file name"))?;
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = source.extension().map(|s| s.to_string_lossy().into_owned());
    let mut dest = actors_dir.join(file_name);
    let mut n = 2;
    while dest.exists() {
        let candidate = match &ext {
            Some(ext) => format!("{stem}-{n}.{ext}"),
            None => format!("{stem}-{n}"),
        };
        dest = actors_dir.join(candidate);
        n += 1;
    }
    fs::copy(source, &dest)?;
    // Forward slashes on every platform (`ActorProfile::photo`'s own doc
    // comment: the stored path is meant to be portable across OSes, not
    // just machines) — `Path::join`/`strip_prefix` above produce backslash
    // separators on Windows otherwise.
    let relative = dest
        .strip_prefix(project_dir)
        .unwrap_or(&dest)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mictrace-test-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn copies_the_file_and_returns_a_relative_path() {
        let project_dir = temp_dir("project");
        let source_dir = temp_dir("source");
        let source = source_dir.join("anna.jpg");
        fs::write(&source, b"fake jpeg bytes").expect("write source");

        let relative = copy_into_project_dir(&project_dir, &source).expect("copy");
        assert_eq!(relative, "actors/anna.jpg");
        assert!(project_dir.join("actors/anna.jpg").is_file());
        assert_eq!(
            fs::read(project_dir.join("actors/anna.jpg")).unwrap(),
            b"fake jpeg bytes"
        );

        let _ = fs::remove_dir_all(&project_dir);
        let _ = fs::remove_dir_all(&source_dir);
    }

    #[test]
    fn a_filename_collision_gets_a_numbered_suffix_rather_than_overwriting() {
        let project_dir = temp_dir("project-collide");
        fs::create_dir_all(project_dir.join(ACTORS_DIR)).unwrap();
        fs::write(
            project_dir.join("actors/anna.jpg"),
            b"existing actor's photo",
        )
        .unwrap();

        let source_dir = temp_dir("source-collide");
        let source = source_dir.join("anna.jpg");
        fs::write(&source, b"a different actor, same filename").unwrap();

        let relative = copy_into_project_dir(&project_dir, &source).expect("copy");
        assert_eq!(relative, "actors/anna-2.jpg");
        assert_eq!(
            fs::read(project_dir.join("actors/anna.jpg")).unwrap(),
            b"existing actor's photo",
            "must never overwrite the pre-existing file"
        );

        let _ = fs::remove_dir_all(&project_dir);
        let _ = fs::remove_dir_all(&source_dir);
    }

    #[test]
    fn a_source_with_no_extension_still_gets_a_numbered_suffix_on_collision() {
        let project_dir = temp_dir("project-noext");
        fs::create_dir_all(project_dir.join(ACTORS_DIR)).unwrap();
        fs::write(project_dir.join("actors/anna"), b"existing").unwrap();

        let source_dir = temp_dir("source-noext");
        let source = source_dir.join("anna");
        fs::write(&source, b"new").unwrap();

        let relative = copy_into_project_dir(&project_dir, &source).expect("copy");
        assert_eq!(relative, "actors/anna-2");

        let _ = fs::remove_dir_all(&project_dir);
        let _ = fs::remove_dir_all(&source_dir);
    }
}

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
///
/// Oversized images (longest side over [`PROJECT_PHOTO_MAX_SIDE`]) are
/// downscaled and re-encoded rather than copied byte-for-byte, so a
/// phone-camera original doesn't bloat the show bundle or make every later
/// wire transfer re-decode megabytes. Images already within the limit, and
/// anything the `image` crate can't decode, are copied untouched.
pub fn copy_into_project_dir(project_dir: &Path, source: &Path) -> io::Result<String> {
    let resized = downscale_oversized(source);
    let actors_dir = project_dir.join(ACTORS_DIR);
    fs::create_dir_all(&actors_dir)?;
    let file_name = source
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "source has no file name"))?;
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = match &resized {
        Some((_, ext)) => Some((*ext).to_string()),
        None => source.extension().map(|s| s.to_string_lossy().into_owned()),
    };
    let mut dest = match &resized {
        Some((_, ext)) => actors_dir.join(format!("{stem}.{ext}")),
        None => actors_dir.join(file_name),
    };
    let mut n = 2;
    while dest.exists() {
        let candidate = match &ext {
            Some(ext) => format!("{stem}-{n}.{ext}"),
            None => format!("{stem}-{n}"),
        };
        dest = actors_dir.join(candidate);
        n += 1;
    }
    match resized {
        Some((bytes, _)) => fs::write(&dest, bytes)?,
        None => {
            fs::copy(source, &dest)?;
        }
    }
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

/// Longest side, in pixels, a headshot is stored at in the project. Matches
/// the card renderer's texture cap (`card_photo::MAX_TEXTURE_SIDE`) — the
/// stored copy never needs more than the UI will paint.
pub const PROJECT_PHOTO_MAX_SIDE: u32 = 1024;

/// Guidance shown beside every "Choose photo…" button.
pub const PHOTO_HINT: &str = "PNG or JPEG, portrait or square, about 1000 px on the long side \
is plenty. Larger images are scaled down automatically.";

/// JPEG quality for stored opaque photos.
const JPEG_QUALITY: u8 = 90;

/// `Some((encoded bytes, extension))` when `source` decodes and exceeds
/// [`PROJECT_PHOTO_MAX_SIDE`]: scaled to fit (aspect ratio kept), PNG if it
/// has alpha (JPEG would flatten it), JPEG otherwise. `None` means "copy the
/// original" — it already fits, can't be read, or can't be decoded/encoded.
fn downscale_oversized(source: &Path) -> Option<(Vec<u8>, &'static str)> {
    use image::codecs::jpeg::JpegEncoder;
    use image::{DynamicImage, ImageFormat};

    let image = image::open(source).ok()?;
    if image.width().max(image.height()) <= PROJECT_PHOTO_MAX_SIDE {
        return None;
    }
    let image = image.resize(
        PROJECT_PHOTO_MAX_SIDE,
        PROJECT_PHOTO_MAX_SIDE,
        image::imageops::FilterType::Lanczos3,
    );
    let mut out = Vec::new();
    if image.color().has_alpha() {
        DynamicImage::ImageRgba8(image.into_rgba8())
            .write_to(&mut io::Cursor::new(&mut out), ImageFormat::Png)
            .ok()?;
        Some((out, "png"))
    } else {
        JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
            .encode_image(&image.into_rgb8())
            .ok()?;
        Some((out, "jpg"))
    }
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

    #[test]
    fn an_oversized_photo_is_downscaled_and_reencoded_as_jpeg() {
        let project_dir = temp_dir("big-project");
        let source_dir = temp_dir("big-source");
        let source = source_dir.join("anna.png");
        image::RgbImage::new(3000, 2000)
            .save(&source)
            .expect("write source");

        let relative = copy_into_project_dir(&project_dir, &source).expect("copy");

        assert_eq!(relative, "actors/anna.jpg");
        let stored = image::open(project_dir.join(&relative)).expect("decode stored");
        assert_eq!((stored.width(), stored.height()), (1024, 683));

        let _ = fs::remove_dir_all(&project_dir);
        let _ = fs::remove_dir_all(&source_dir);
    }

    #[test]
    fn an_oversized_photo_with_alpha_stays_png() {
        let project_dir = temp_dir("alpha-project");
        let source_dir = temp_dir("alpha-source");
        let source = source_dir.join("anna.png");
        image::RgbaImage::new(2048, 2048)
            .save(&source)
            .expect("write source");

        let relative = copy_into_project_dir(&project_dir, &source).expect("copy");

        assert_eq!(relative, "actors/anna.png");
        let stored = image::open(project_dir.join(&relative)).expect("decode stored");
        assert_eq!((stored.width(), stored.height()), (1024, 1024));
        assert!(stored.color().has_alpha());

        let _ = fs::remove_dir_all(&project_dir);
        let _ = fs::remove_dir_all(&source_dir);
    }

    #[test]
    fn a_photo_within_the_limit_is_copied_byte_for_byte() {
        let project_dir = temp_dir("small-project");
        let source_dir = temp_dir("small-source");
        let source = source_dir.join("anna.png");
        image::RgbImage::new(512, 512)
            .save(&source)
            .expect("write source");

        let relative = copy_into_project_dir(&project_dir, &source).expect("copy");

        assert_eq!(relative, "actors/anna.png");
        assert_eq!(
            fs::read(project_dir.join(&relative)).unwrap(),
            fs::read(&source).unwrap()
        );

        let _ = fs::remove_dir_all(&project_dir);
        let _ = fs::remove_dir_all(&source_dir);
    }
}

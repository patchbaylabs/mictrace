//! Server-side half of actor headshot transfer (spec/03 §3.2 "Actor photo
//! transfer"): turns the project's on-disk headshots into the opaque
//! `photo_id`s the snapshot carries, and into small encoded images when a
//! client asks for one.
//!
//! Two deliberately different costs:
//!
//! - **Ids are stat-only.** `publish_network_state` rebuilds the snapshot
//!   every frame, so [`WirePhotos::photo_id`] must be a cache lookup after
//!   its first call per path — one `metadata()` call, no decode.
//! - **Pixels are lazy.** A client's `RequestActorPhoto` queues a job for one
//!   background worker that reads, downscales to [`WIRE_PHOTO_MAX_SIDE`] and
//!   re-encodes the file (a phone-camera original is megabytes; the card
//!   never paints past ~460 px). Results are cached per id, and the worker is
//!   single-threaded so a client connecting to a 128-actor show costs one
//!   decode at a time, not 128 at once. Finished jobs are handed back via
//!   [`WirePhotos::take_ready`], polled by the UI thread, so the worker
//!   never needs a handle on the network layer.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use mictrace_proto::ChannelSnapshot;
use mictrace_server::net::registry::ClientId;

/// Longest side, in pixels, of an image sent to a client. The largest card
/// paints a headshot at 232 points (~464 px on a 2x display).
pub const WIRE_PHOTO_MAX_SIDE: u32 = 512;

/// JPEG quality for opaque photos. Plenty for a card-sized thumbnail.
const JPEG_QUALITY: u8 = 85;

/// A finished transfer job: `(client, photo_id, encoded bytes)`.
pub type ReadyPhoto = (ClientId, u64, Arc<Vec<u8>>);

#[derive(Default)]
struct Inner {
    /// `(project dir, project-relative path)` -> id (`None`: unreadable).
    ids: HashMap<(PathBuf, String), Option<u64>>,
    /// id -> the file it was derived from.
    paths: HashMap<u64, PathBuf>,
    /// id -> already-encoded wire bytes.
    encoded: HashMap<u64, Arc<Vec<u8>>>,
    ready: Vec<ReadyPhoto>,
    jobs: Option<Sender<(ClientId, u64)>>,
}

/// Cheap to clone (`Arc` inside); one per app.
#[derive(Clone, Default)]
pub struct WirePhotos(Arc<Mutex<Inner>>);

impl WirePhotos {
    /// The id for the headshot at `relative` under `project_dir`, or `None`
    /// if the file can't be stat'ed. Memoized per `(dir, relative)` for the
    /// life of the show — see [`Self::clear`].
    pub fn photo_id(&self, project_dir: &Path, relative: &str) -> Option<u64> {
        let mut inner = self.lock();
        let key = (project_dir.to_path_buf(), relative.to_string());
        if let Some(cached) = inner.ids.get(&key) {
            return *cached;
        }
        let path = project_dir.join(relative);
        let id = std::fs::metadata(&path).ok().map(|meta| {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            mictrace_core::wire::photo_version_id(relative, meta.len(), modified)
        });
        if let Some(id) = id {
            inner.paths.insert(id, path);
        }
        inner.ids.insert(key, id);
        id
    }

    /// Fills `snapshot.actor.photo_id` from the actor's `photo` path. A
    /// no-op without an actor, a photo, or a saved show (`project_dir`
    /// `None`: photos live beside the show file, spec/04 §4.6).
    pub fn decorate(&self, project_dir: Option<&Path>, snapshot: &mut ChannelSnapshot) {
        let (Some(dir), Some(actor)) = (project_dir, snapshot.actor.as_mut()) else {
            return;
        };
        actor.photo_id = actor
            .photo
            .as_deref()
            .and_then(|relative| self.photo_id(dir, relative));
    }

    /// The one way the app turns a channel snapshot into a broadcast delta:
    /// a `ChannelUpdated` whose actor carries its current `photo_id`. Every
    /// `ChannelUpdated` the server emits must come through here (or
    /// [`Self::decorate_delta`]) — a delta without the id would leave
    /// clients on a stale or missing headshot, silently.
    /// `app.rs`'s `no_raw_channel_updated_broadcasts` test enforces it.
    pub fn channel_updated(
        &self,
        project_dir: Option<&Path>,
        mut snapshot: ChannelSnapshot,
    ) -> mictrace_proto::DeltaPayload {
        self.decorate(project_dir, &mut snapshot);
        mictrace_proto::DeltaPayload::ChannelUpdated(snapshot)
    }

    /// [`Self::channel_updated`] for a delta built elsewhere (the mic-check
    /// handler lives in the server crate, which has no project directory):
    /// decorates a `ChannelUpdated`, passes every other delta through.
    pub fn decorate_delta(
        &self,
        project_dir: Option<&Path>,
        delta: mictrace_proto::DeltaPayload,
    ) -> mictrace_proto::DeltaPayload {
        match delta {
            mictrace_proto::DeltaPayload::ChannelUpdated(snapshot) => {
                self.channel_updated(project_dir, snapshot)
            }
            other => other,
        }
    }

    /// [`Self::decorate`] over every channel of a full `StateSnapshot` —
    /// what a freshly connecting client's `Welcome` carries.
    pub fn decorate_state(
        &self,
        project_dir: Option<&Path>,
        snapshot: &mut mictrace_proto::StateSnapshot,
    ) {
        for channel in &mut snapshot.channels {
            self.decorate(project_dir, channel);
        }
    }

    /// Forget every memoized id and cached encode — call when a different
    /// show is opened/created or the show is saved elsewhere, so a reused
    /// relative path can't resolve against the previous show's files.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.ids.clear();
        inner.paths.clear();
        inner.encoded.clear();
    }

    /// Queues `client`'s request for `photo_id`. An id this server never
    /// issued (stale snapshot, swapped show) is dropped silently. The
    /// result shows up in [`Self::take_ready`].
    pub fn request(&self, client: ClientId, photo_id: u64) {
        let mut inner = self.lock();
        if let Some(bytes) = inner.encoded.get(&photo_id).cloned() {
            inner.ready.push((client, photo_id, bytes));
            return;
        }
        if !inner.paths.contains_key(&photo_id) {
            tracing::debug!(
                client,
                photo_id,
                "RequestActorPhoto for an unknown photo id"
            );
            return;
        }
        if inner.jobs.is_none() {
            let (tx, rx) = mpsc::channel::<(ClientId, u64)>();
            inner.jobs = Some(tx);
            let shared = self.clone();
            let spawned = std::thread::Builder::new()
                .name("mictrace-wire-photos".into())
                .spawn(move || {
                    while let Ok((client, photo_id)) = rx.recv() {
                        shared.run_job(client, photo_id);
                    }
                });
            if let Err(err) = spawned {
                tracing::warn!(error = %err, "could not start the actor-photo encoder thread");
                inner.jobs = None;
                return;
            }
        }
        if let Some(jobs) = &inner.jobs {
            let _ = jobs.send((client, photo_id));
        }
    }

    /// Drains finished jobs for the caller to send.
    pub fn take_ready(&self) -> Vec<ReadyPhoto> {
        std::mem::take(&mut self.lock().ready)
    }

    fn run_job(&self, client: ClientId, photo_id: u64) {
        let cached_or_path = {
            let inner = self.lock();
            match inner.encoded.get(&photo_id) {
                Some(bytes) => Ok(bytes.clone()),
                None => Err(inner.paths.get(&photo_id).cloned()),
            }
        };
        let bytes = match cached_or_path {
            Ok(bytes) => bytes,
            Err(None) => return,
            Err(Some(path)) => {
                let encoded = std::fs::read(&path)
                    .ok()
                    .and_then(|source| encode_for_wire(&source));
                let Some(encoded) = encoded else {
                    tracing::warn!(path = %path.display(), "could not encode actor headshot for a client");
                    return;
                };
                let bytes = Arc::new(encoded);
                self.lock().encoded.insert(photo_id, bytes.clone());
                bytes
            }
        };
        self.lock().ready.push((client, photo_id, bytes));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Decodes `source` (any format the `image` crate build supports),
/// downscales so neither side exceeds [`WIRE_PHOTO_MAX_SIDE`] (aspect ratio
/// kept; smaller images are not upscaled), and re-encodes: PNG when the
/// image has an alpha channel (JPEG would flatten it), JPEG otherwise.
/// `None` for undecodable input or a result over
/// `client_audio::MAX_ACTOR_PHOTO_BYTES` (the receiver would reject it).
pub fn encode_for_wire(source: &[u8]) -> Option<Vec<u8>> {
    use image::codecs::jpeg::JpegEncoder;
    use image::{DynamicImage, ImageFormat};

    let mut image = image::load_from_memory(source).ok()?;
    if image.width().max(image.height()) > WIRE_PHOTO_MAX_SIDE {
        image = image.resize(
            WIRE_PHOTO_MAX_SIDE,
            WIRE_PHOTO_MAX_SIDE,
            image::imageops::FilterType::Triangle,
        );
    }
    let mut out = Vec::new();
    if image.color().has_alpha() {
        DynamicImage::ImageRgba8(image.into_rgba8())
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .ok()?;
    } else {
        let rgb = image.into_rgb8();
        JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
            .encode_image(&rgb)
            .ok()?;
    }
    (out.len() as u64 <= mictrace_server::net::client_audio::MAX_ACTOR_PHOTO_BYTES).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mictrace-wirephotos-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join("actors")).expect("create temp dir");
        dir
    }

    fn png_bytes(width: u32, height: u32, alpha: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let image = if alpha {
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                width,
                height,
                image::Rgba([200, 30, 30, 128]),
            ))
        } else {
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                width,
                height,
                image::Rgb([200, 30, 30]),
            ))
        };
        image
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode test png");
        out
    }

    #[test]
    fn large_opaque_images_shrink_to_a_jpeg_within_the_side_limit() {
        let encoded = encode_for_wire(&png_bytes(2000, 1000, false)).expect("encode");
        assert_eq!(&encoded[..2], &[0xFF, 0xD8], "opaque photos become JPEG");
        let decoded = image::load_from_memory(&encoded).expect("decode");
        assert_eq!((decoded.width(), decoded.height()), (512, 256));
    }

    #[test]
    fn small_images_are_not_upscaled_and_alpha_stays_png() {
        let encoded = encode_for_wire(&png_bytes(100, 80, true)).expect("encode");
        assert_eq!(&encoded[..4], &[0x89, b'P', b'N', b'G']);
        let decoded = image::load_from_memory(&encoded).expect("decode");
        assert_eq!((decoded.width(), decoded.height()), (100, 80));
    }

    #[test]
    fn undecodable_input_yields_none() {
        assert!(encode_for_wire(b"not an image").is_none());
    }

    #[test]
    fn photo_id_is_stable_distinct_per_file_and_none_for_a_missing_file() {
        let dir = temp_dir("ids");
        std::fs::write(dir.join("actors/a.png"), png_bytes(4, 4, false)).unwrap();
        std::fs::write(dir.join("actors/b.png"), png_bytes(5, 5, false)).unwrap();
        let photos = WirePhotos::default();

        let a = photos.photo_id(&dir, "actors/a.png").expect("a");
        assert_eq!(photos.photo_id(&dir, "actors/a.png"), Some(a));
        assert_ne!(photos.photo_id(&dir, "actors/b.png"), Some(a));
        assert_eq!(photos.photo_id(&dir, "actors/missing.png"), None);
    }

    #[test]
    fn decorate_sets_the_id_only_when_there_is_an_actor_photo_and_a_dir() {
        let dir = temp_dir("decorate");
        std::fs::write(dir.join("actors/a.png"), png_bytes(4, 4, false)).unwrap();
        let photos = WirePhotos::default();
        let entry = || {
            mictrace_proto::ActorProfileEntry::new(
                "Anna".into(),
                "Lead".into(),
                None,
                Some("actors/a.png".into()),
            )
        };
        let snap = |actor| {
            ChannelSnapshot::new(0, "Lav".into(), mictrace_proto::CheckState::Unchecked)
                .with_actor(actor)
        };

        let mut with = snap(Some(entry()));
        photos.decorate(Some(&dir), &mut with);
        assert!(with.actor.as_ref().unwrap().photo_id.is_some());

        let mut no_dir = snap(Some(entry()));
        photos.decorate(None, &mut no_dir);
        assert_eq!(no_dir.actor.as_ref().unwrap().photo_id, None);

        let mut no_actor = snap(None);
        photos.decorate(Some(&dir), &mut no_actor);
        assert!(no_actor.actor.is_none());
    }

    #[test]
    fn channel_updated_and_decorate_delta_carry_the_photo_id() {
        let dir = temp_dir("delta");
        std::fs::write(dir.join("actors/a.png"), png_bytes(4, 4, false)).unwrap();
        let photos = WirePhotos::default();
        let expected = photos.photo_id(&dir, "actors/a.png");
        assert!(expected.is_some());
        let snapshot = || {
            ChannelSnapshot::new(3, "Lav".into(), mictrace_proto::CheckState::Unchecked).with_actor(
                Some(mictrace_proto::ActorProfileEntry::new(
                    "Anna".into(),
                    "Lead".into(),
                    None,
                    Some("actors/a.png".into()),
                )),
            )
        };
        let id_of = |delta: mictrace_proto::DeltaPayload| match delta {
            mictrace_proto::DeltaPayload::ChannelUpdated(c) => c.actor.unwrap().photo_id,
            other => panic!("expected ChannelUpdated, got {other:?}"),
        };

        assert_eq!(
            id_of(photos.channel_updated(Some(&dir), snapshot())),
            expected
        );
        assert_eq!(
            id_of(photos.decorate_delta(
                Some(&dir),
                mictrace_proto::DeltaPayload::ChannelUpdated(snapshot())
            )),
            expected
        );
        // Without a saved show there is nowhere to find the file.
        assert_eq!(id_of(photos.channel_updated(None, snapshot())), None);
        // Other deltas are untouched.
        assert!(matches!(
            photos.decorate_delta(Some(&dir), mictrace_proto::DeltaPayload::StateHash(9)),
            mictrace_proto::DeltaPayload::StateHash(9)
        ));
    }

    #[test]
    fn decorate_state_fills_every_channel_with_a_photo() {
        let dir = temp_dir("state");
        std::fs::write(dir.join("actors/a.png"), png_bytes(4, 4, false)).unwrap();
        std::fs::write(dir.join("actors/b.png"), png_bytes(5, 5, false)).unwrap();
        let channel = |id: u16, photo: Option<&str>| {
            ChannelSnapshot::new(id, "Lav".into(), mictrace_proto::CheckState::Unchecked)
                .with_actor(Some(mictrace_proto::ActorProfileEntry::new(
                    "X".into(),
                    "Y".into(),
                    None,
                    photo.map(str::to_string),
                )))
        };
        let mut snapshot = mictrace_proto::StateSnapshot::new(
            vec![
                channel(0, Some("actors/a.png")),
                channel(1, Some("actors/b.png")),
                channel(2, None),
            ],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        );
        WirePhotos::default().decorate_state(Some(&dir), &mut snapshot);
        let ids: Vec<_> = snapshot
            .channels
            .iter()
            .map(|c| c.actor.as_ref().unwrap().photo_id)
            .collect();
        assert!(ids[0].is_some() && ids[1].is_some());
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[2], None);
    }

    #[test]
    fn request_encodes_in_the_background_and_unknown_ids_are_ignored() {
        let dir = temp_dir("request");
        std::fs::write(dir.join("actors/a.png"), png_bytes(1500, 900, false)).unwrap();
        let photos = WirePhotos::default();
        let id = photos.photo_id(&dir, "actors/a.png").expect("id");

        photos.request(7, id ^ 1); // never issued
        photos.request(7, id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let ready = loop {
            let ready = photos.take_ready();
            if !ready.is_empty() {
                break ready;
            }
            assert!(Instant::now() < deadline, "encoder never finished");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(ready.len(), 1);
        assert_eq!((ready[0].0, ready[0].1), (7, id));

        // Second ask is served from the cache without a worker round trip.
        photos.request(8, id);
        let again = photos.take_ready();
        assert_eq!(again.len(), 1);
        assert!(Arc::ptr_eq(&again[0].2, &ready[0].2));

        photos.clear();
        photos.request(9, id);
        assert!(photos.take_ready().is_empty(), "clear() forgets issued ids");
    }
}

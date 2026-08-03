//! Instant Replay (spec/02-audio-engine.md §2.3): a rolling 300 s recording
//! per channel, always on, playback possible while recording continues.
//! Storage is one in-RAM ring per channel, int16 at native sample rate — no
//! disk I/O in the audio path, no SSD wear, no file lifecycle to manage
//! (spec/01-architecture.md §memory budget: "Replay storage: in-RAM ring
//! buffers (plain heap) … no disk in the audio path, no SSD wear").
//!
//! [`ReplayWriter`] owns one channel's ring and a monotonic write cursor
//! (`u64` samples since engine start — the same clock used by
//! meters/timeline/alerts, so "jump to where the alert fired" is exact
//! arithmetic). The cursor doubles as a seqlock alongside a *reserve*
//! cursor: `append` publishes `reserve` (atomically, with a release fence)
//! before touching sample slots and the write cursor (release store) after,
//! so a concurrent [`ReplayReader`] can validate that nothing it copied was
//! overwritten mid-read — see [`ReplayReader::read_at`].
//!
//! RT contract: `ReplayWriter::append` is the only method on the tick path.
//! It is infallible and allocation-free — pure atomic stores into a ring
//! sized once at construction (asserted in `tests/no_alloc.rs`). Readers
//! (playback/scrub/export) share the same ring through a clonable
//! [`ReplayHandle`] and read behind the write cursor with no synchronization
//! against the tick thread beyond the seqlock above — there is no flusher
//! thread and no file to open.
//!
//! Replay is deliberately transient: it lives only as long as the process,
//! and nothing here is ever written to disk. Anything worth keeping is
//! exported to WAV via [`ReplayReader::export_wav`] ("save this crackle for
//! the shop").

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, AtomicI16, AtomicU64, Ordering};
use std::sync::Arc;

/// Rolling window length (spec/02 §2.3: "Rolling 300 s per channel").
pub const REPLAY_SECONDS: u64 = 300;

/// `pub(crate)`: [`crate::fd_capture`]'s `FdCapture::export_wav` reuses this
/// (and the WAV-writing helpers below it) verbatim rather than duplicating
/// the mono-16-bit-PCM format, so the two capture kinds' exported files are
/// byte-for-byte the same shape.
pub(crate) const BYTES_PER_SAMPLE: usize = 2;

/// Bytes one channel's ring occupies for `window_secs` at `sample_rate`
/// (spec/01 §memory budget: "48 000 Hz × 2 B × 300 s = 28.8 MB per
/// channel"). Exposed so a caller can size the low-memory guard (02 §2.3,
/// M2.8) *before* any ring is actually created, not just read back an
/// already-allocated [`ReplayHandle`]'s size.
pub fn ram_bytes_for(sample_rate: u32, window_secs: u64) -> u64 {
    u64::from(sample_rate) * window_secs * BYTES_PER_SAMPLE as u64
}

/// f32 sample (nominal ±1.0 full scale) → i16, clamped then rounded.
#[inline]
pub fn f32_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Inverse of [`f32_to_i16`] for the playback path feeding the mix bus.
#[inline]
pub fn i16_to_f32(sample: i16) -> f32 {
    f32::from(sample) / 32767.0
}

pub(crate) fn invalid_input(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// An owned, immutable copy of one channel's replay ring at a moment in
/// time — "pause the ring" (spec/05-desktop-ui.md §5.3).
///
/// The ring itself can never stop: it feeds fault detection, alerts, meters
/// and every other channel, so halting the writer to hold a range still
/// would starve all of them. Instead a technician who pauses a Timeline
/// window to snip a fault out for a fixture gets this — the channel's whole
/// readable window copied out once, at an absolute sample offset that never
/// moves again. A selection dragged against a frozen clip cannot age out
/// from under the person editing it, which is the entire point: without it,
/// pausing for a few minutes over a 300 s ring silently evaporates the audio
/// being annotated.
///
/// Immutable and `Arc`-shared, so publishing one to the tick thread costs a
/// pointer rather than 28.8 MB (`ram_bytes_for`'s own worked example is
/// exactly one of these at 48 kHz), and reading a block out of it on the
/// tick path is a bounds check plus a copy — no allocation, no lock, no
/// atomics, unlike the live ring's seqlock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenClip {
    /// Absolute sample time of `samples[0]` — on the same "samples since
    /// engine start" clock as [`ReplayWriter`]'s cursor, so a range captured
    /// against the live ring stays meaningful against the clip.
    start: u64,
    samples: Arc<[i16]>,
}

impl FrozenClip {
    /// Builds a clip directly from owned samples — for tests and for callers
    /// that already hold the audio (the ring's own snapshot path is
    /// [`ReplayReader::freeze`]).
    pub fn new(start: u64, samples: impl Into<Arc<[i16]>>) -> Self {
        Self {
            start,
            samples: samples.into(),
        }
    }

    /// Absolute sample times this clip covers. Unlike a live ring's
    /// `valid_range()`, this never moves.
    pub fn range(&self) -> Range<u64> {
        self.start..self.start + self.samples.len() as u64
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Bytes this clip pins for as long as it's held — the cost of a freeze,
    /// for the UI to surface and for the low-memory guard to reason about.
    pub fn ram_bytes(&self) -> u64 {
        (self.samples.len() * BYTES_PER_SAMPLE) as u64
    }

    /// Samples at absolute time `start`, matching [`ReplayReader::read_at`]'s
    /// contract exactly so the tick path can swap one for the other: returns
    /// how many contiguous samples were written from `start`, or 0 when
    /// `start` falls outside this clip. No seqlock re-check — a frozen clip
    /// has no writer to race.
    pub fn read_at(&self, start: u64, out: &mut [i16]) -> usize {
        if !self.range().contains(&start) {
            return 0;
        }
        let offset = (start - self.start) as usize;
        let n = (self.samples.len() - offset).min(out.len());
        out[..n].copy_from_slice(&self.samples[offset..offset + n]);
        n
    }

    /// The whole clip, for the export/annotation paths that want the audio
    /// rather than a block at a time.
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }
}

/// Copies samples for absolute times `[start, start + out.len())` into `out`,
/// clamped to what the ring still holds. Returns how many samples were
/// written (contiguous from `start`); 0 if `start` has already been
/// overwritten or not yet been recorded. Relaxed per-slot loads pair with
/// [`ReplayWriter::append`]'s relaxed stores; the seqlock bracketing that
/// makes racing reads safe to *trust* lives in the callers.
fn read_ring(
    slots: &[AtomicI16],
    capacity: u64,
    cursor: u64,
    start: u64,
    out: &mut [i16],
) -> usize {
    let valid_start = cursor.saturating_sub(capacity);
    if !(valid_start..cursor).contains(&start) {
        return 0;
    }
    let n = (cursor - start).min(out.len() as u64) as usize;
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        let idx = ((start + i as u64) % capacity) as usize;
        *slot = slots[idx].load(Ordering::Relaxed);
    }
    n
}

/// Backing for one channel's replay ring (spec/01-architecture.md §memory
/// budget): int16 samples held in ordinary process memory, sized once at
/// construction. Every field another thread can observe is an atomic — the
/// per-sample slots included — so the live writer and any number of
/// [`ReplayReader`]s share one allocation with no `unsafe` (a relaxed
/// `AtomicI16` store/load compiles to a plain move on every desktop target).
/// The seqlock protocol: reserve published before sample stores, write
/// cursor after.
///
/// Nothing here can outlive the process: rings free themselves when the last
/// writer/reader handle drops.
struct ReplayRing {
    sample_rate: u32,
    capacity_samples: u64,
    cursor: AtomicU64,
    reserve: AtomicU64,
    samples: Box<[AtomicI16]>,
}

/// Manual so debug-printing a writer never dumps the multi-megasample ring.
impl fmt::Debug for ReplayRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplayRing")
            .field("sample_rate", &self.sample_rate)
            .field("capacity_samples", &self.capacity_samples)
            .field("cursor", &self.cursor)
            .field("reserve", &self.reserve)
            .finish_non_exhaustive()
    }
}

/// Clonable attach point for one channel's replay ring, returned by
/// [`ReplayWriter::create`] — a ring has no path or file to reopen, so this
/// is what a consumer stores per channel (e.g. for the export worker) and
/// later turns into readers via [`ReplayReader::open`]. Holding a handle
/// keeps the ring's memory alive even after the writer drops.
#[derive(Debug, Clone)]
pub struct ReplayHandle(Arc<ReplayRing>);

impl ReplayHandle {
    pub fn sample_rate(&self) -> u32 {
        self.0.sample_rate
    }

    pub fn capacity_samples(&self) -> u64 {
        self.0.capacity_samples
    }

    /// RAM this ring actually occupies (spec/01 §memory budget), for the
    /// UI's replay usage readout (02 §2.3, M2.2).
    pub fn ram_bytes(&self) -> u64 {
        self.0.capacity_samples * BYTES_PER_SAMPLE as u64
    }
}

/// A canonical PCM WAV header is exactly 44 bytes: `RIFF` chunk header +
/// `fmt ` chunk (16-byte PCM layout) + `data` chunk header.
pub(crate) const WAV_HEADER_BYTES: usize = 44;
/// RIFF chunk size excludes the 8-byte `RIFF`+size prefix, so it is the
/// remaining 36 header bytes plus the data payload.
pub(crate) const WAV_RIFF_OVERHEAD: u32 = WAV_HEADER_BYTES as u32 - 8;

/// Canonical 44-byte header for a mono 16-bit PCM WAV stream. `byte_rate`
/// is `sample_rate * BYTES_PER_SAMPLE`, pre-computed (checked) by the
/// caller so this stays infallible.
pub(crate) fn wav_header(
    sample_rate: u32,
    byte_rate: u32,
    data_bytes: u32,
) -> [u8; WAV_HEADER_BYTES] {
    let mut header = [0u8; WAV_HEADER_BYTES];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(WAV_RIFF_OVERHEAD + data_bytes).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // format: PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // channels: mono
    header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&(BYTES_PER_SAMPLE as u16).to_le_bytes()); // block align
    header[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

/// Staging path for an atomic WAV export: a hidden sibling of `path` (same
/// directory, so the final `rename` never crosses a filesystem), made unique
/// by pid plus a process-wide counter so concurrent exports never collide.
pub(crate) fn wav_staging_path(path: &Path) -> io::Result<PathBuf> {
    static EXPORT_SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().ok_or_else(|| {
        invalid_input(format!(
            "replay export path {} has no file name",
            path.display()
        ))
    })?;
    let mut staged = OsString::from(".");
    staged.push(name);
    staged.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        EXPORT_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(path.with_file_name(staged))
}

/// Writes `bytes` to `staging`, syncs them to disk, and renames onto `path`
/// — the write-new-then-rename idiom, so `path` itself is only ever touched
/// by the final atomic rename. Split out so `export_wav` can clean up
/// `staging` on any error with a single `inspect_err`.
pub(crate) fn write_staged_then_rename(
    staging: &Path,
    path: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    let mut file = File::create(staging)?;
    file.write_all(bytes)?;
    // Contents reach disk before the rename publishes them, so a power cut
    // right after a successful export cannot leave an empty `path`.
    file.sync_all()?;
    drop(file);
    std::fs::rename(staging, path)
}

/// Owning writer for one channel's replay ring. Exactly one exists per
/// channel per session; `append` runs on the engine tick thread.
#[derive(Debug)]
pub struct ReplayWriter {
    ring: Arc<ReplayRing>,
    capacity_samples: u64,
    cursor: u64,
    sample_rate: u32,
}

impl ReplayWriter {
    /// Creates a ring sized for the standard 300 s window at `sample_rate`.
    /// The returned [`ReplayHandle`] is the ring's only attach point — the
    /// caller keeps it per channel (e.g. for the export worker), and readers
    /// come from [`ReplayReader::open`].
    pub fn create(sample_rate: u32) -> io::Result<(Self, ReplayHandle)> {
        Self::create_with_capacity(sample_rate, u64::from(sample_rate) * REPLAY_SECONDS)
    }

    /// As [`create`](Self::create) with an explicit ring capacity in
    /// samples — tests want small rings.
    pub fn create_with_capacity(
        sample_rate: u32,
        capacity_samples: u64,
    ) -> io::Result<(Self, ReplayHandle)> {
        if sample_rate == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replay ring sample rate must be nonzero",
            ));
        }
        if capacity_samples == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replay ring capacity must be nonzero",
            ));
        }
        // Bounds the allocation so a corrupt/adversarial capacity can't be
        // asked to size a ring past what fits in memory addressing — the
        // same overflow bound the old file-backed ring used, checked
        // against `AtomicI16`'s size instead of a file length.
        if capacity_samples
            .checked_mul(std::mem::size_of::<AtomicI16>() as u64)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("replay ring capacity {capacity_samples} overflows the ring size"),
            ));
        }
        // The one allocation of a ring's life, at init time — `append` stays
        // allocation-free (tests/no_alloc.rs).
        let samples: Box<[AtomicI16]> = (0..capacity_samples).map(|_| AtomicI16::new(0)).collect();
        let ring = Arc::new(ReplayRing {
            sample_rate,
            capacity_samples,
            cursor: AtomicU64::new(0),
            reserve: AtomicU64::new(0),
            samples,
        });
        let writer = Self {
            ring: ring.clone(),
            capacity_samples,
            cursor: 0,
            sample_rate,
        };
        Ok((writer, ReplayHandle(ring)))
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn capacity_samples(&self) -> u64 {
        self.capacity_samples
    }

    /// Absolute sample time of the *next* sample to be appended — i.e. the
    /// total number of samples ever written, on the engine-start clock shared
    /// with meters/timeline/alerts.
    pub fn write_cursor(&self) -> u64 {
        self.cursor
    }

    /// Absolute sample times currently held by the ring (empty until the
    /// first append).
    pub fn valid_range(&self) -> Range<u64> {
        self.cursor.saturating_sub(self.capacity_samples)..self.cursor
    }

    /// Appends one tick's block for this channel, converting f32 → i16 and
    /// wrapping in place. Infallible, allocation-free, and lock-free (RT
    /// path). A block longer than the whole ring degenerates to keeping only
    /// its newest `capacity` samples (the older ones would have been
    /// overwritten within this same call).
    ///
    /// Seqlock ordering for concurrent [`ReplayReader`]s: the *reserve*
    /// cursor is published (release-fenced) before any sample slot is
    /// touched, and the *write* cursor is published (release store) only
    /// after all of them land, so a reader can bracket its copy with the two
    /// cursors and detect an overwrite that raced it.
    pub fn append(&mut self, samples: &[f32]) {
        let capacity = self.capacity_samples;
        let end = self.cursor + samples.len() as u64;
        self.ring.reserve.store(end, Ordering::Relaxed);
        // Keeps the reserve store from sinking below the sample writes: any
        // reader that can observe a scribbled slot also observes reserve.
        fence(Ordering::Release);
        let skip = (samples.len() as u64).saturating_sub(capacity);
        self.cursor += skip;
        for &sample in &samples[skip as usize..] {
            let idx = (self.cursor % capacity) as usize;
            self.ring.samples[idx].store(f32_to_i16(sample), Ordering::Relaxed);
            self.cursor += 1;
        }
        debug_assert_eq!(self.cursor, end);
        // Release: a reader that acquires this cursor sees every sample
        // written above.
        self.ring.cursor.store(self.cursor, Ordering::Release);
    }

    /// Reads samples at absolute time `start` (see [`read_ring`] semantics).
    /// In-process playback-while-recording (M2.3) reads through the writer;
    /// everything else uses a [`ReplayReader`].
    pub fn read_at(&self, start: u64, out: &mut [i16]) -> usize {
        read_ring(
            &self.ring.samples,
            self.capacity_samples,
            self.cursor,
            start,
            out,
        )
    }
}

/// Read-only view of a replay ring — playback, scrub, and export all come
/// through here. Multiple readers may coexist with the live writer: the
/// write cursor is re-read (atomically) on every call, so a reader sees
/// appends as they land, and [`read_at`](Self::read_at) re-validates against
/// the reserve cursor after copying, so a read the writer overwrote
/// mid-copy is discarded (returns 0) instead of surfacing torn samples.
/// `Clone`: cheap (an `Arc` clone plus two `Copy` fields) — callers that
/// need to hold onto a reader alongside other per-consumer state (rather
/// than re-`open`ing from a handle every time) can just keep an owned clone,
/// e.g. `mictrace-desktop`'s FD capture store, which pairs one reader with
/// each open [`crate::fd_capture::FdCapture`] it polls.
#[derive(Debug, Clone)]
pub struct ReplayReader {
    ring: Arc<ReplayRing>,
    capacity_samples: u64,
    sample_rate: u32,
}

impl ReplayReader {
    /// Attaches to a ring via the handle its writer's [`ReplayWriter::create`]
    /// returned. Infallible (nothing to validate: the handle can only come
    /// from a successful create) and safe alongside the live writer, with
    /// the identical seqlock discipline in [`read_at`](Self::read_at).
    pub fn open(handle: &ReplayHandle) -> Self {
        Self {
            ring: handle.0.clone(),
            capacity_samples: handle.0.capacity_samples,
            sample_rate: handle.0.sample_rate,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn capacity_samples(&self) -> u64 {
        self.capacity_samples
    }

    /// Absolute sample time of the next sample the writer will append,
    /// loaded atomically so a live writer's concurrent update can never be
    /// observed torn.
    pub fn write_cursor(&self) -> u64 {
        self.ring.cursor.load(Ordering::Acquire)
    }

    /// Absolute sample times currently readable.
    pub fn valid_range(&self) -> Range<u64> {
        let cursor = self.write_cursor();
        cursor.saturating_sub(self.capacity_samples)..cursor
    }

    /// Reads samples at absolute time `start` (see [`read_ring`] semantics),
    /// safely even while the writer is live: the copy is bracketed
    /// seqlock-style between an acquire load of the write cursor (only
    /// fully-published samples are copied) and a re-check of the reserve
    /// cursor (if the writer started overwriting any copied slot mid-read,
    /// the whole read is discarded and 0 is returned — by then `start` has
    /// aged out of the valid window anyway).
    pub fn read_at(&self, start: u64, out: &mut [i16]) -> usize {
        let cursor = self.write_cursor();
        let n = read_ring(
            &self.ring.samples,
            self.capacity_samples,
            cursor,
            start,
            out,
        );
        if n == 0 {
            return 0;
        }
        // Keeps the reserve load from hoisting above the copy's sample
        // reads (pairs with the release fence in `ReplayWriter::append`).
        fence(Ordering::Acquire);
        let reserve = self.ring.reserve.load(Ordering::Relaxed);
        // The writer scribbles on slots for absolute times `< reserve`; a
        // slot we copied (time `t` in `[start, start + n)`) is aliased by
        // time `t + capacity`, so our copy is intact iff the writer has not
        // begun any sample at or beyond `start + capacity`.
        if reserve.saturating_sub(self.capacity_samples) > start {
            return 0;
        }
        n
    }

    /// Copies everything currently readable into an owned [`FrozenClip`] —
    /// the "pause the ring" snapshot (spec/02 §2.3, spec/05 §5.3). One
    /// allocation of exactly `valid_range().len()` samples, taken off the
    /// tick path by whoever is pausing.
    ///
    /// Reads in chunks against the same live-writer seqlock [`Self::read_at`]
    /// uses, and **stops at the first chunk the writer laps** rather than
    /// splicing a gap: the result is always one contiguous run, just possibly
    /// shorter at the old end than `valid_range()` promised a moment earlier.
    /// Returns `None` if nothing survived — a ring that aged out entirely
    /// between the range read and the copy.
    pub fn freeze(&self) -> Option<FrozenClip> {
        let valid = self.valid_range();
        let len = usize::try_from(valid.end.saturating_sub(valid.start)).ok()?;
        if len == 0 {
            return None;
        }
        let mut samples = vec![0i16; len];
        // Chunked so one lapped chunk costs that chunk, not the whole copy —
        // at 300 s the oldest end is always the part racing the writer.
        const CHUNK: usize = 1 << 16;
        let mut filled = 0usize;
        while filled < len {
            let take = CHUNK.min(len - filled);
            let start = valid.start + filled as u64;
            let n = self.read_at(start, &mut samples[filled..filled + take]);
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            return None;
        }
        samples.truncate(filled);
        Some(FrozenClip {
            start: valid.start,
            samples: samples.into(),
        })
    }

    /// Exports absolute sample times `[range.start, range.end)` to `path` as
    /// a mono 16-bit PCM WAV file at the ring's native rate (spec/02 §2.3:
    /// "any time range → WAV (i16) via `export_wav(range, path)`" — the
    /// "save this crackle for the shop" workflow). Sample-accurate by
    /// construction: the payload is the ring's i16 samples verbatim — the
    /// f32 → i16 conversion happened once, in [`ReplayWriter::append`] — so
    /// sample `t` of the ring is byte-for-byte sample `t - range.start` of
    /// the file.
    ///
    /// The whole range must be readable in one piece; a range that is empty,
    /// not yet recorded, or (partly) overwritten — including aging out mid-
    /// copy under a live writer — is `InvalidInput`, never padded or
    /// silence-filled. On any error `path` is untouched: the WAV is staged
    /// in a hidden temp file beside it and renamed into place only once
    /// fully written and synced, so a failed export preserves a pre-existing
    /// file at `path`, never creates one, and never leaves a partial WAV
    /// (the staging file is removed on failure). Not an RT
    /// method: it allocates and does file I/O, so it runs on a UI/worker
    /// thread, exactly like [`open`](Self::open).
    pub fn export_wav(&self, range: Range<u64>, path: &Path) -> io::Result<()> {
        if range.start >= range.end {
            return Err(invalid_input(format!(
                "empty replay export range {}..{}",
                range.start, range.end
            )));
        }
        let n_samples = range.end - range.start;
        let data_bytes = n_samples
            .checked_mul(BYTES_PER_SAMPLE as u64)
            .and_then(|bytes| u32::try_from(bytes).ok())
            .and_then(|bytes| bytes.checked_add(WAV_RIFF_OVERHEAD).map(|_| bytes))
            .ok_or_else(|| {
                invalid_input(format!(
                    "replay export range of {n_samples} samples does not fit a WAV data chunk"
                ))
            })?;
        let byte_rate = self
            .sample_rate
            .checked_mul(BYTES_PER_SAMPLE as u32)
            .ok_or_else(|| {
                invalid_input(format!(
                    "replay ring sample rate {} overflows the WAV byte rate",
                    self.sample_rate
                ))
            })?;

        // Pre-checks give precise errors; the single `read_at` below is the
        // authority (it re-validates seqlock-style against a live writer).
        let valid = self.valid_range();
        if range.end > valid.end {
            return Err(invalid_input(format!(
                "replay export range {}..{} not yet recorded (write cursor at {})",
                range.start, range.end, valid.end
            )));
        }
        if range.start < valid.start {
            return Err(invalid_input(format!(
                "replay export range {}..{} overwritten (ring now holds {}..{})",
                range.start, range.end, valid.start, valid.end
            )));
        }
        let mut samples = vec![0i16; n_samples as usize];
        // One read for the whole range so the export is atomic: every
        // exported sample was simultaneously valid. The cursor only grows,
        // so after the checks above the read either returns everything or
        // detects that `range.start` aged out while copying.
        if self.read_at(range.start, &mut samples) != samples.len() {
            return Err(invalid_input(format!(
                "replay export range {}..{} overwritten while copying",
                range.start, range.end
            )));
        }

        let mut bytes = Vec::with_capacity(WAV_HEADER_BYTES + data_bytes as usize);
        bytes.extend_from_slice(&wav_header(self.sample_rate, byte_rate, data_bytes));
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        // Stage beside `path` and rename into place: `path` is only ever
        // touched by the final atomic rename, so a failed export (disk
        // full, crash mid-write) can neither destroy a pre-existing file at
        // `path` nor leave a truncated WAV there.
        let staging = wav_staging_path(path)?;
        write_staged_then_rename(&staging, path, &bytes).inspect_err(|_| {
            // Never leave the staging file behind a failed export.
            let _ = std::fs::remove_file(&staging);
        })
    }
}

// Tests exercise io::Result-heavy setup where `unwrap` on a fresh tempfile is
// the clearest failure mode, so the crate-level unwrap ban is lifted here.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Self-cleaning temp file path for WAV export destinations; unique per
    /// test so `cargo test`'s parallel runners never collide.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("mictrace-replay-{}-{name}.wav", std::process::id()));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// f32 inputs whose i16 conversion is exactly `i`, so ring contents are
    /// recognizable absolute-time markers in assertions.
    fn marker(i: u64) -> f32 {
        i as f32 / 32767.0
    }

    // --- FrozenClip ("pause the ring", spec/05 §5.3) ---------------------

    #[test]
    fn frozen_clip_reads_match_the_live_rings_read_at_contract() {
        let clip = FrozenClip::new(1_000, vec![10i16, 11, 12, 13]);
        assert_eq!(clip.range(), 1_000..1_004);

        let mut out = [0i16; 2];
        assert_eq!(clip.read_at(1_001, &mut out), 2);
        assert_eq!(out, [11, 12]);

        // Short read at the end returns what exists, like the ring does.
        let mut out = [0i16; 8];
        assert_eq!(clip.read_at(1_002, &mut out), 2);
        assert_eq!(&out[..2], &[12, 13]);

        // Outside the clip reads nothing, never a padded or wrapped block.
        assert_eq!(clip.read_at(999, &mut out), 0);
        assert_eq!(clip.read_at(1_004, &mut out), 0);
    }

    /// The whole point of freezing: the clip's range is fixed, so a range
    /// captured before the ring rolled on still reads back afterwards.
    #[test]
    fn frozen_clip_still_reads_after_the_live_ring_has_lapped_past_it() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 8).unwrap();
        let reader = ReplayReader::open(&handle);
        for i in 0..8 {
            writer.append(&[marker(i)]);
        }

        let clip = reader.freeze().unwrap();
        assert_eq!(clip.range(), 0..8);

        // Lap the ring completely — every original sample is gone from it.
        for i in 8..16 {
            writer.append(&[marker(i)]);
        }
        let mut out = [0i16; 4];
        assert_eq!(
            reader.read_at(0, &mut out),
            0,
            "the live ring has legitimately aged this range out"
        );

        // The frozen copy is unaffected.
        assert_eq!(clip.read_at(0, &mut out), 4);
        assert_eq!(out, [0, 1, 2, 3]);
    }

    #[test]
    fn freeze_captures_exactly_the_valid_range() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 8).unwrap();
        let reader = ReplayReader::open(&handle);
        // Half-full ring: valid_range is clamped to what was actually written.
        for i in 0..4 {
            writer.append(&[marker(i)]);
        }
        let clip = reader.freeze().unwrap();
        assert_eq!(clip.range(), 0..4);
        assert_eq!(clip.samples(), &[0, 1, 2, 3]);
        assert_eq!(clip.ram_bytes(), 8);
    }

    #[test]
    fn freeze_of_an_untouched_ring_is_none_rather_than_a_silent_clip() {
        let (_writer, handle) = ReplayWriter::create_with_capacity(48_000, 8).unwrap();
        let reader = ReplayReader::open(&handle);
        assert!(reader.freeze().is_none());
    }

    #[test]
    fn ram_bytes_for_matches_the_spec_arithmetic() {
        // spec/01 §memory budget: "48 000 Hz × 2 B × 300 s = 28.8 MB per channel".
        assert_eq!(
            ram_bytes_for(48_000, REPLAY_SECONDS),
            28_800_000,
            "48 kHz @ 300 s must be exactly 28.8 MB"
        );
        assert_eq!(ram_bytes_for(48_000, 1), 96_000);
    }

    #[test]
    fn handle_ram_bytes_matches_actual_capacity() {
        let (_writer, handle) = ReplayWriter::create_with_capacity(48_000, 1024).unwrap();
        assert_eq!(handle.ram_bytes(), 1024 * 2);
    }

    #[test]
    fn conversion_clamps_and_round_trips() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(2.0), 32767, "over-full-scale must clamp");
        assert_eq!(f32_to_i16(-2.0), -32767);
        assert_eq!(f32_to_i16(0.5), 16384); // 16383.5 rounds up
        for v in [-32767i16, -12345, 0, 1, 12345, 32767] {
            assert_eq!(f32_to_i16(i16_to_f32(v)), v);
        }
    }

    // Real root cause of the 60-minute CI miri timeout (the concurrent test
    // above was a red herring — it now runs in well under a second): this
    // test's whole point is the full-size 300 s default (48 000 × 300 =
    // 14.4M `AtomicI16` elements), and allocating+initializing that many
    // elements one at a time through Miri's interpreter never finished in
    // a 41+ minute run before the job got killed. The arithmetic and
    // metadata this test checks need no allocation at that scale to verify
    // — every other test already exercises the real read/write/seqlock
    // code paths Miri cares about, at capacities from 16 to a few thousand.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "allocates the full 14.4M-sample default ring; \
                   impractically slow under Miri's interpreter, and adds no \
                   UB coverage beyond what the smaller-capacity tests already give"
    )]
    fn create_defaults_to_300s_capacity() {
        let (writer, handle) = ReplayWriter::create(48_000).unwrap();
        assert_eq!(writer.capacity_samples(), 48_000 * REPLAY_SECONDS);
        assert_eq!(handle.sample_rate(), 48_000);
        assert_eq!(handle.capacity_samples(), 48_000 * REPLAY_SECONDS);
        assert_eq!(writer.write_cursor(), 0);
        assert!(writer.valid_range().is_empty());
    }

    #[test]
    fn append_then_read_back_at_absolute_times() {
        let (mut writer, _handle) = ReplayWriter::create_with_capacity(48_000, 1024).unwrap();
        // Two appends, as two consecutive ticks would produce.
        let first: Vec<f32> = (0..240).map(marker).collect();
        let second: Vec<f32> = (240..480).map(marker).collect();
        writer.append(&first);
        writer.append(&second);
        assert_eq!(writer.write_cursor(), 480);
        assert_eq!(writer.valid_range(), 0..480);

        // Read a window straddling the two appends at an arbitrary absolute
        // offset: pure arithmetic on the shared sample clock.
        let mut out = [0i16; 100];
        let n = writer.read_at(200, &mut out);
        assert_eq!(n, 100);
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v as u64, 200 + i as u64);
        }

        // A read overlapping the end is clamped to what exists...
        let n = writer.read_at(470, &mut out);
        assert_eq!(n, 10);
        assert_eq!(out[9], 479);
        // ...and reads at/past the cursor, or on an empty ring, return 0.
        assert_eq!(writer.read_at(480, &mut out), 0);
        assert_eq!(writer.read_at(9999, &mut out), 0);
    }

    #[test]
    fn wraparound_keeps_only_the_newest_capacity_samples() {
        let (mut writer, _handle) = ReplayWriter::create_with_capacity(48_000, 64).unwrap();
        // 100 samples through a 64-sample ring, in tick-sized chunks.
        let samples: Vec<f32> = (0..100).map(marker).collect();
        for chunk in samples.chunks(10) {
            writer.append(chunk);
        }
        assert_eq!(writer.write_cursor(), 100);
        assert_eq!(writer.valid_range(), 36..100);

        // The oldest surviving sample is absolute time 36; everything before
        // it has been overwritten and must read as gone.
        let mut out = [0i16; 64];
        assert_eq!(writer.read_at(35, &mut out), 0);
        // The full surviving window (which itself straddles the physical
        // wrap point at absolute time 64) reads back exactly.
        let n = writer.read_at(36, &mut out);
        assert_eq!(n, 64);
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(
                v as u64,
                36 + i as u64,
                "sample at absolute time {}",
                36 + i
            );
        }
    }

    #[test]
    fn one_append_longer_than_the_ring_keeps_its_tail() {
        let (mut writer, _handle) = ReplayWriter::create_with_capacity(48_000, 16).unwrap();
        let samples: Vec<f32> = (0..40).map(marker).collect();
        writer.append(&samples);
        assert_eq!(writer.write_cursor(), 40);
        assert_eq!(writer.valid_range(), 24..40);
        let mut out = [0i16; 16];
        assert_eq!(writer.read_at(24, &mut out), 16);
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v as u64, 24 + i as u64);
        }
    }

    #[test]
    fn reader_attached_over_a_live_writer_sees_appends_as_they_land() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(44_100, 128).unwrap();
        let samples: Vec<f32> = (0..200).map(marker).collect();
        for chunk in samples.chunks(50) {
            writer.append(chunk);
        }

        let live = ReplayReader::open(&handle);
        assert_eq!(live.sample_rate(), 44_100);
        assert_eq!(live.capacity_samples(), 128);
        assert_eq!(live.write_cursor(), 200);
        assert_eq!(live.valid_range(), 72..200);
        let mut out = [0i16; 128];
        let n = live.read_at(72, &mut out);
        assert_eq!(n, 128);
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v as u64, 72 + i as u64);
        }
        // Overwritten history is gone, exactly as for the writer.
        assert_eq!(live.read_at(71, &mut out), 0);

        // The handle keeps the ring alive past the writer (a reader attached
        // *after* the writer drops still sees everything).
        drop(writer);
        let late = ReplayReader::open(&handle);
        assert_eq!(late.write_cursor(), 200);
        assert_eq!(late.read_at(72, &mut out), 128);
    }

    #[test]
    fn writer_rejects_zero_rate_or_capacity() {
        assert!(ReplayWriter::create(0).is_err());
        assert!(ReplayWriter::create_with_capacity(48_000, 0).is_err());
    }

    #[test]
    fn create_rejects_capacity_that_overflows_the_ring_size() {
        let err = ReplayWriter::create_with_capacity(48_000, u64::MAX).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// A reader racing the writer never returns torn or overwritten samples
    /// as valid — every sample it reports must equal its absolute-time
    /// marker. Reads the writer laps mid-copy come back as 0, never as
    /// garbage — the seqlock protocol's whole point.
    ///
    /// Sizes are scaled way down under Miri: this test's whole point is two
    /// real OS threads racing on genuine atomics, which is exactly the case
    /// Miri's interpreter (data-race detection on every access, across a
    /// real thread interleaving) is slowest at — the full native-size loop
    /// pushed a CI run past the 60-minute job ceiling once mmap stopped
    /// making the crate Miri-incompatible outright (mmap's `MmapMut` was
    /// never actually interpretable by Miri, so this cost was never paid
    /// before the RAM-only backing made the whole crate real Miri-clean).
    /// The scaled-down run still wraps the ring many times over and still
    /// races real appends against real reads — same seqlock code path,
    /// same UB class Miri is checking for — just far fewer iterations of it.
    #[test]
    fn concurrent_reader_never_observes_torn_or_overwritten_samples() {
        #[cfg(miri)]
        const CAPACITY: u64 = 64;
        #[cfg(not(miri))]
        const CAPACITY: u64 = 4096;
        #[cfg(miri)]
        const BLOCK: u64 = 8;
        #[cfg(not(miri))]
        const BLOCK: u64 = 128;
        #[cfg(miri)]
        const TOTAL: u64 = 512;
        #[cfg(not(miri))]
        const TOTAL: u64 = 256 * 1024;
        #[cfg(miri)]
        const OUT_LEN: usize = 32;
        #[cfg(not(miri))]
        const OUT_LEN: usize = 512;
        // Markers must fit i16, so absolute time wraps at a period coprime
        // enough with CAPACITY that aliased slots always hold a *different*
        // marker than the one overwritten. CAPACITY is always a power of
        // two here and PERIOD is odd, so gcd(CAPACITY, PERIOD) == 1 holds
        // for both the full-size and Miri-scaled runs.
        const PERIOD: u64 = 20_011;

        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, CAPACITY).unwrap();
        let reader = ReplayReader::open(&handle);
        let barrier = std::sync::Barrier::new(2);

        std::thread::scope(|s| {
            s.spawn(|| {
                barrier.wait();
                let mut block = [0f32; BLOCK as usize];
                let mut t = 0u64;
                while t < TOTAL {
                    for (i, slot) in block.iter_mut().enumerate() {
                        *slot = marker((t + i as u64) % PERIOD);
                    }
                    writer.append(&block);
                    t += BLOCK;
                }
            });
            s.spawn(|| {
                barrier.wait();
                let mut out = [0i16; OUT_LEN];
                loop {
                    let cursor = reader.write_cursor();
                    if cursor >= TOTAL {
                        break;
                    }
                    // Chase the middle of the valid window so reads race
                    // real appends rather than trailing far behind them.
                    let start = cursor.saturating_sub(CAPACITY / 2);
                    let n = reader.read_at(start, &mut out);
                    for (i, &v) in out[..n].iter().enumerate() {
                        assert_eq!(
                            v as u64,
                            (start + i as u64) % PERIOD,
                            "torn/overwritten sample surfaced at absolute time {}",
                            start + i as u64
                        );
                    }
                }
                // Deterministic epilogue: with the writer done, the final
                // window must read back in full and exactly.
                let start = TOTAL - CAPACITY;
                let n = reader.read_at(start, &mut out);
                assert_eq!(n, out.len());
                for (i, &v) in out.iter().enumerate() {
                    assert_eq!(v as u64, (start + i as u64) % PERIOD);
                }
            });
        });
    }

    /// Reference WAV built independently of the production `wav_header`
    /// helper: every field is written out literally from the RIFF/WAVE spec
    /// (mono PCM, 16-bit), so the bit-for-bit comparisons below would catch
    /// a header bug even if `export_wav` and its header helper agreed with
    /// each other.
    fn reference_wav(sample_rate: u32, payload: &[i16]) -> Vec<u8> {
        let data_len = (payload.len() * 2) as u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes()); // chunk size
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes()); // fmt payload size (PCM)
        wav.extend_from_slice(&1u16.to_le_bytes()); // audio format: PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // channels: 1
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for sample in payload {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }

    /// The M2 gate test (spec/07 §M2: "exported WAV is sample-accurate
    /// against a reference capture"): known samples go in through the real
    /// append path, and the exported file must equal the independently
    /// constructed reference byte sequence exactly.
    #[test]
    fn export_wav_matches_a_reference_capture_bit_for_bit() {
        let out = TempPath::new("export-reference");
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 1024).unwrap();
        let samples: Vec<f32> = (0..480).map(marker).collect();
        // Through the append path in tick-sized blocks, as recording does.
        for chunk in samples.chunks(120) {
            writer.append(chunk);
        }

        // The writer stays live: this is export-while-recording, the shape
        // M2.7's transport-strip export button uses.
        let reader = ReplayReader::open(&handle);
        reader.export_wav(120..360, out.path()).unwrap();

        let payload: Vec<i16> = (120..360).map(|t| t as i16).collect();
        assert_eq!(
            std::fs::read(out.path()).unwrap(),
            reference_wav(48_000, &payload)
        );

        // A different sub-range (and the full range) are exact too — the
        // range is arbitrary per spec/02 §2.3.
        reader.export_wav(0..480, out.path()).unwrap();
        let payload: Vec<i16> = (0..480).map(|t| t as i16).collect();
        assert_eq!(
            std::fs::read(out.path()).unwrap(),
            reference_wav(48_000, &payload)
        );
    }

    #[test]
    fn export_wav_is_seamless_across_the_wrap_point() {
        let out = TempPath::new("export-wrap");
        let (mut writer, handle) = ReplayWriter::create_with_capacity(44_100, 64).unwrap();
        let samples: Vec<f32> = (0..100).map(marker).collect();
        for chunk in samples.chunks(10) {
            writer.append(chunk);
        }

        let reader = ReplayReader::open(&handle);
        assert_eq!(reader.valid_range(), 36..100);
        // 36..100 physically straddles the wrap at absolute time 64; the
        // exported payload must be seamless across it.
        reader.export_wav(36..100, out.path()).unwrap();
        let payload: Vec<i16> = (36..100).map(|t| t as i16).collect();
        assert_eq!(
            std::fs::read(out.path()).unwrap(),
            reference_wav(44_100, &payload)
        );
    }

    #[test]
    fn export_wav_rejects_empty_unrecorded_or_overwritten_ranges() {
        let out = TempPath::new("export-bad-ranges");
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 64).unwrap();
        let samples: Vec<f32> = (0..100).map(marker).collect();
        writer.append(&samples);
        let reader = ReplayReader::open(&handle);
        assert_eq!(reader.valid_range(), 36..100);

        // Empty and reversed ranges. The reversed literal is the point here
        // (a caller-side bug `export_wav` must reject), not an iteration bug.
        #[allow(clippy::reversed_empty_ranges)]
        for range in [50..50, 60..50] {
            let err = reader.export_wav(range, out.path()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        // Past the write cursor: not yet recorded.
        let err = reader.export_wav(90..110, out.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // Fully and partially overwritten history. Sample-accuracy means
        // refusing, never silence-filling the missing head.
        for range in [0..30, 30..50] {
            let err = reader.export_wav(range, out.path()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        // No failed export may leave a file behind.
        assert!(!out.path().exists());

        // The precise boundaries still work.
        assert!(reader.export_wav(36..100, out.path()).is_ok());
    }

    /// The write-staged-then-rename discipline: a failed export must leave
    /// whatever was at `path` exactly as it was (M2.4's data-loss trap is a
    /// truncate-in-place write that fails halfway) and clean up its staging
    /// file, while a successful export atomically replaces `path`.
    #[test]
    fn export_wav_failure_preserves_destination_and_leaves_no_staging_litter() {
        let out = TempPath::new("export-atomic");
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 64).unwrap();
        let samples: Vec<f32> = (0..100).map(marker).collect();
        writer.append(&samples);
        let reader = ReplayReader::open(&handle);

        // Validation-stage failure over a pre-existing file: byte-identical
        // survival, where truncate-in-place would have emptied it.
        std::fs::write(out.path(), b"precious").unwrap();
        reader.export_wav(90..110, out.path()).unwrap_err();
        assert_eq!(std::fs::read(out.path()).unwrap(), b"precious");

        // I/O-stage failure, after the samples were read and staged: make
        // the final rename fail by putting a directory at `path`.
        std::fs::remove_file(out.path()).unwrap();
        std::fs::create_dir(out.path()).unwrap();
        assert!(reader.export_wav(36..100, out.path()).is_err());
        assert!(out.path().is_dir(), "failed export must not disturb `path`");
        // ...and the staging temp file must have been removed again.
        let name = out
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let litter: Vec<String> = std::fs::read_dir(out.path().parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|entry| entry.contains(&name) && *entry != name)
            .collect();
        assert_eq!(litter, Vec::<String>::new());
        std::fs::remove_dir(out.path()).unwrap();

        // A successful export atomically replaces a pre-existing file.
        std::fs::write(out.path(), b"stale non-WAV bytes").unwrap();
        reader.export_wav(36..100, out.path()).unwrap();
        assert!(std::fs::read(out.path()).unwrap().starts_with(b"RIFF"));
    }
}

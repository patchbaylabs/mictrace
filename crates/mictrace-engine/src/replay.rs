//! Instant Replay ring files (spec/02-audio-engine.md §2.3): a rolling 300 s
//! recording per channel, always on, playback possible while recording
//! continues. Storage is one memory-mapped file per channel
//! (`replay/ch_NNN.ring`), i16 at native sample rate, written sequentially so
//! the OS page cache does the heavy lifting (spec/01-architecture.md §memory
//! budget).
//!
//! File layout: one 4 KiB header page (magic, version, sample rate, capacity,
//! monotonic write cursor, reserve cursor) followed by the sample ring. The
//! cursor in the header is refreshed on every append, so a crashed session's
//! replay is still readable — there is no clean-shutdown finalization step at
//! all. The cursor pair doubles as a seqlock: `append` publishes the
//! *reserve* cursor (atomically, with a release fence) before touching sample
//! bytes and the *write* cursor (release store) after, so a concurrent
//! [`ReplayReader`] can validate that nothing it copied was overwritten
//! mid-read — see [`ReplayReader::read_at`].
//!
//! Addressing is by **absolute sample time**: `u64` samples since engine
//! start, the same clock used by meters/timeline/alerts. The write cursor
//! *is* the absolute time of the next sample to be appended, so "jump to
//! where the alert fired" is exact arithmetic, and `valid_range()` is the
//! window of absolute times currently held by the ring.
//!
//! RT contract: `ReplayWriter::append` is the only method on the tick path.
//! It is infallible and allocation-free — pure stores into an already-sized
//! mapping (asserted in `tests/no_alloc.rs`). Durability is someone else's
//! job: the T2 flusher thread (hosted in `mictrace-server`, M2.2) opens a
//! [`ReplayFlusher`] over the same file and `msync`s it lazily, and readers
//! (playback/scrub/export — M2.3/M2.4) open the same file read-only via
//! `ReplayReader`.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, Ordering};

use memmap2::{Mmap, MmapMut};

/// Rolling window length (spec/02 §2.3: "Rolling 300 s per channel").
pub const REPLAY_SECONDS: u64 = 300;
/// The header occupies exactly one page; samples start at this offset.
pub const HEADER_PAGE_BYTES: usize = 4096;
/// First eight bytes of every replay ring file.
pub const MAGIC: [u8; 8] = *b"MICTRPLY";
/// Bumped on any incompatible layout change; readers reject mismatches.
pub const FORMAT_VERSION: u32 = 1;

const BYTES_PER_SAMPLE: usize = 2;

// Header field offsets (all little-endian). The two cursors are accessed
// atomically after creation (see `map::atomic_u64`), so their offsets must
// stay 8-byte aligned.
const MAGIC_OFFSET: usize = 0;
const VERSION_OFFSET: usize = 8;
const SAMPLE_RATE_OFFSET: usize = 12;
const CAPACITY_OFFSET: usize = 16;
const CURSOR_OFFSET: usize = 24;
/// Absolute sample time one past the last sample the writer has *started*
/// writing (`>= cursor`; published before the sample bytes, where the write
/// cursor is published after). The gap `[cursor, reserve)` is the region a
/// reader must treat as in flux.
const RESERVE_OFFSET: usize = 32;

/// The one place in this crate that touches `unsafe` (per M0.3's isolation
/// guidance): constructing the memory maps, plus viewing the two header
/// cursors as atomics. `memmap2`'s constructors are `unsafe` because the
/// map's backing file could be truncated or resized by another process while
/// mapped, which would turn ordinary slice reads into UB. mictrace owns its
/// replay directory outright — files are created at stream start, sized
/// once, never truncated while a session runs, and deleted only on clean
/// exit (spec/02 §2.3) — so the contract holds for every mapping made here.
/// Everything outside this module is safe code operating on plain `&[u8]` /
/// `&mut [u8]` views and `&AtomicU64` header fields.
#[allow(unsafe_code)]
mod map {
    use std::fs::File;
    use std::io;
    use std::sync::atomic::AtomicU64;

    use memmap2::{Mmap, MmapMut};

    pub(super) fn map_mut(file: &File) -> io::Result<MmapMut> {
        // SAFETY: see the module doc — the file is exclusively owned by this
        // session, fully sized via `set_len` before mapping, and never
        // truncated while the map lives.
        unsafe { MmapMut::map_mut(file) }
    }

    pub(super) fn map_ro(file: &File) -> io::Result<Mmap> {
        // SAFETY: as above; readers map the same session-owned, fixed-size
        // file (possibly from a crashed session, which never shrinks it).
        unsafe { Mmap::map(file) }
    }

    /// Views eight header bytes as an `AtomicU64` so the write/reserve
    /// cursors can be shared between the live writer and readers without
    /// torn 64-bit reads. `off` must be a multiple of 8.
    pub(super) fn atomic_u64(bytes: &[u8], off: usize) -> &AtomicU64 {
        let ptr = bytes[off..off + 8].as_ptr();
        debug_assert_eq!(
            ptr as usize % std::mem::align_of::<AtomicU64>(),
            0,
            "header cursor offsets must stay 8-byte aligned"
        );
        // SAFETY: the slice indexing above bounds-checks the eight bytes and
        // ties the returned lifetime to the mapping's borrow; mappings are
        // page-aligned and `off` is a multiple of 8, so the pointer is
        // aligned; every bit pattern is a valid `AtomicU64`; and once a file
        // can be shared, all access to these bytes goes through this atomic
        // view (the only plain writes are in `create_with_capacity`, before
        // the header carries valid magic), so no non-atomic aliasing races
        // with it.
        unsafe { &*ptr.cast::<AtomicU64>() }
    }
}

/// `replay/ch_NNN.ring` naming (spec/02 §2.3). Zero-padded to three digits so
/// listings sort in channel order.
pub fn channel_ring_path(replay_dir: &Path, channel: u32) -> PathBuf {
    replay_dir.join(format!("ch_{channel:03}.ring"))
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

fn invalid_data(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn get_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn get_u64(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

/// Total file size for a ring of `capacity_samples`, or `None` if it would
/// overflow `u64` — the capacity read back from a file header is untrusted,
/// so this must never wrap (a wrapped value in release mode would pass the
/// truncation check and let reads run past the mapping).
fn file_len_for(capacity_samples: u64) -> Option<u64> {
    capacity_samples
        .checked_mul(BYTES_PER_SAMPLE as u64)?
        .checked_add(HEADER_PAGE_BYTES as u64)
}

/// Copies samples for absolute times `[start, start + out.len())` into `out`,
/// clamped to what the ring still holds. Returns how many samples were
/// written (contiguous from `start`); 0 if `start` has already been
/// overwritten or not yet been recorded.
fn read_ring(bytes: &[u8], capacity: u64, cursor: u64, start: u64, out: &mut [i16]) -> usize {
    let valid_start = cursor.saturating_sub(capacity);
    if !(valid_start..cursor).contains(&start) {
        return 0;
    }
    let n = (cursor - start).min(out.len() as u64) as usize;
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        let idx = ((start + i as u64) % capacity) as usize;
        let off = HEADER_PAGE_BYTES + idx * BYTES_PER_SAMPLE;
        *slot = i16::from_le_bytes([bytes[off], bytes[off + 1]]);
    }
    n
}

/// Owning writer for one channel's replay ring. Exactly one exists per
/// channel per session; `append` runs on the engine tick thread.
#[derive(Debug)]
pub struct ReplayWriter {
    map: MmapMut,
    capacity_samples: u64,
    cursor: u64,
    sample_rate: u32,
}

impl ReplayWriter {
    /// Creates (or truncates) `path` sized for the standard 300 s window at
    /// `sample_rate` and maps it read-write.
    ///
    /// Must not be called for a path that any live mapping still covers —
    /// a previous session's `ReplayWriter`, a `ReplayReader`, or a
    /// `ReplayFlusher` (including one an in-flight T2 pass is still
    /// holding). The truncate here is exactly the operation `mod map`'s
    /// safety contract rules out while a mapping exists; re-creating a
    /// channel's ring mid-session requires every mapping of the old file
    /// to be dropped first.
    pub fn create(path: &Path, sample_rate: u32) -> io::Result<Self> {
        Self::create_with_capacity(path, sample_rate, u64::from(sample_rate) * REPLAY_SECONDS)
    }

    /// As [`create`](Self::create) but with an explicit ring capacity in
    /// samples — tests and the `--replay-ram` sizing experiments (M2.8) want
    /// small rings.
    pub fn create_with_capacity(
        path: &Path,
        sample_rate: u32,
        capacity_samples: u64,
    ) -> io::Result<Self> {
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
        let file_len = file_len_for(capacity_samples).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("replay ring capacity {capacity_samples} overflows the file size"),
            )
        })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        // Sized up-front (sparse where the filesystem allows) so `append`
        // can never grow the file — a fixed-size mapping is what keeps the
        // append path infallible and the mmap safety contract trivial.
        file.set_len(file_len)?;
        let mut mapping = map::map_mut(&file)?;

        mapping[MAGIC_OFFSET..MAGIC_OFFSET + MAGIC.len()].copy_from_slice(&MAGIC);
        mapping[VERSION_OFFSET..VERSION_OFFSET + 4].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        mapping[SAMPLE_RATE_OFFSET..SAMPLE_RATE_OFFSET + 4]
            .copy_from_slice(&sample_rate.to_le_bytes());
        mapping[CAPACITY_OFFSET..CAPACITY_OFFSET + 8]
            .copy_from_slice(&capacity_samples.to_le_bytes());
        mapping[CURSOR_OFFSET..CURSOR_OFFSET + 8].copy_from_slice(&0u64.to_le_bytes());
        mapping[RESERVE_OFFSET..RESERVE_OFFSET + 8].copy_from_slice(&0u64.to_le_bytes());

        Ok(Self {
            map: mapping,
            capacity_samples,
            cursor: 0,
            sample_rate,
        })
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
    /// path); the header's write cursor is refreshed before returning so a
    /// crash at any later point still leaves a readable file. A block longer
    /// than the whole ring degenerates to keeping only its newest `capacity`
    /// samples (the older ones would have been overwritten within this same
    /// call).
    ///
    /// Seqlock ordering for concurrent [`ReplayReader`]s: the *reserve*
    /// cursor is published (release-fenced) before any sample byte is
    /// touched, and the *write* cursor is published (release store) only
    /// after all of them land, so a reader can bracket its copy with the two
    /// cursors and detect an overwrite that raced it.
    pub fn append(&mut self, samples: &[f32]) {
        let capacity = self.capacity_samples;
        let end = self.cursor + samples.len() as u64;
        map::atomic_u64(&self.map, RESERVE_OFFSET).store(end, Ordering::Relaxed);
        // Keeps the reserve store from sinking below the sample writes: any
        // reader that can observe a scribbled slot also observes reserve.
        fence(Ordering::Release);
        let skip = (samples.len() as u64).saturating_sub(capacity);
        self.cursor += skip;
        for &sample in &samples[skip as usize..] {
            let idx = (self.cursor % capacity) as usize;
            let off = HEADER_PAGE_BYTES + idx * BYTES_PER_SAMPLE;
            self.map[off..off + BYTES_PER_SAMPLE]
                .copy_from_slice(&f32_to_i16(sample).to_le_bytes());
            self.cursor += 1;
        }
        debug_assert_eq!(self.cursor, end);
        // Release: a reader that acquires this cursor sees every sample
        // written above.
        map::atomic_u64(&self.map, CURSOR_OFFSET).store(self.cursor, Ordering::Release);
    }

    /// Reads samples at absolute time `start` (see [`read_ring`] semantics).
    /// In-process playback-while-recording (M2.3) reads through the writer;
    /// everything else uses a [`ReplayReader`].
    pub fn read_at(&self, start: u64, out: &mut [i16]) -> usize {
        read_ring(&self.map, self.capacity_samples, self.cursor, start, out)
    }

    /// Synchronous `msync` of the whole mapping, for an owner that wants
    /// durability at a known point (tests; clean-exit paths). The T2 flusher
    /// thread cannot use this — the live writer is owned `&mut` by the tick
    /// thread — so it `msync`s through its own [`ReplayFlusher`] mapping
    /// instead. Never called from the tick thread either way.
    pub fn flush(&self) -> io::Result<()> {
        self.map.flush()
    }
}

/// Validated header fields, shared by the non-writer openers
/// ([`ReplayReader::open`], [`ReplayFlusher::open`]) so both reject garbage,
/// version skew, and truncation identically.
struct Header {
    sample_rate: u32,
    capacity_samples: u64,
}

fn validate_header(mapping: &[u8]) -> io::Result<Header> {
    if mapping.len() < HEADER_PAGE_BYTES {
        return Err(invalid_data(format!(
            "replay ring shorter than its header page ({} bytes)",
            mapping.len()
        )));
    }
    if mapping[MAGIC_OFFSET..MAGIC_OFFSET + MAGIC.len()] != MAGIC {
        return Err(invalid_data("bad replay ring magic".to_string()));
    }
    let version = get_u32(mapping, VERSION_OFFSET);
    if version != FORMAT_VERSION {
        return Err(invalid_data(format!(
            "unsupported replay ring version {version} (expected {FORMAT_VERSION})"
        )));
    }
    let sample_rate = get_u32(mapping, SAMPLE_RATE_OFFSET);
    let capacity_samples = get_u64(mapping, CAPACITY_OFFSET);
    if sample_rate == 0 || capacity_samples == 0 {
        return Err(invalid_data(format!(
            "replay ring header has zero sample rate ({sample_rate}) or capacity \
             ({capacity_samples})"
        )));
    }
    let claimed_len = file_len_for(capacity_samples).ok_or_else(|| {
        invalid_data(format!(
            "replay ring header claims a capacity ({capacity_samples} samples) that \
             overflows the file size"
        ))
    })?;
    if (mapping.len() as u64) < claimed_len {
        return Err(invalid_data(format!(
            "replay ring truncated: {} bytes on disk, header claims {claimed_len}",
            mapping.len()
        )));
    }
    Ok(Header {
        sample_rate,
        capacity_samples,
    })
}

/// Flush-only handle to one channel's ring file, held by the T2 replay
/// flusher thread (spec/01-architecture.md §threads: "[T2] replay flusher:
/// mmap ring writes → msync (lazy)"). The live [`ReplayWriter`] is owned
/// `&mut` by the tick thread, so T2 cannot call [`ReplayWriter::flush`];
/// instead this opens its *own* read-write mapping of the same file — the OS
/// backs both mappings with the same page-cache pages, so an `msync` here
/// writes back exactly the pages the tick thread dirtied, with zero
/// synchronization against (and zero work on) the RT path. This handle never
/// reads or writes sample bytes.
#[derive(Debug)]
pub struct ReplayFlusher {
    map: MmapMut,
}

impl ReplayFlusher {
    /// Opens an existing ring file for flushing, with the same header
    /// validation as [`ReplayReader::open`] — wiring the flusher to a file
    /// that isn't a replay ring is a bug worth catching at registration.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mapping = map::map_mut(&file)?;
        validate_header(&mapping)?;
        Ok(Self { map: mapping })
    }

    /// Synchronous `msync` of the whole mapping — the OS only writes back
    /// dirty pages, so a mostly-clean ring costs little. Blocking is fine:
    /// this runs on the low-priority T2 thread, never the tick thread.
    pub fn flush(&self) -> io::Result<()> {
        self.map.flush()
    }
}

/// Read-only view of a replay ring file — playback, scrub, export, and
/// post-crash recovery all come through here. Multiple readers may coexist
/// with the live writer: the write cursor is re-read (atomically) from the
/// header on every call, so a reader over a live file sees appends as they
/// land, and [`read_at`](Self::read_at) re-validates against the reserve
/// cursor after copying, so a read the writer overwrote mid-copy is
/// discarded (returns 0) instead of surfacing torn samples.
#[derive(Debug)]
pub struct ReplayReader {
    map: Mmap,
    capacity_samples: u64,
    sample_rate: u32,
}

impl ReplayReader {
    /// Opens and validates an existing ring file, including one left behind
    /// by a crashed session.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mapping = map::map_ro(&file)?;
        let header = validate_header(&mapping)?;
        Ok(Self {
            map: mapping,
            capacity_samples: header.capacity_samples,
            sample_rate: header.sample_rate,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn capacity_samples(&self) -> u64 {
        self.capacity_samples
    }

    /// Absolute sample time of the next sample the writer will append, as
    /// last published to the header (live: refreshed every append; after a
    /// crash: wherever recording had reached). Loaded atomically so a live
    /// writer's concurrent update can never be observed torn.
    pub fn write_cursor(&self) -> u64 {
        map::atomic_u64(&self.map, CURSOR_OFFSET).load(Ordering::Acquire)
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
        let n = read_ring(&self.map, self.capacity_samples, cursor, start, out);
        if n == 0 {
            return 0;
        }
        // Keeps the reserve load from hoisting above the copy's sample
        // reads (pairs with the release fence in `ReplayWriter::append`).
        fence(Ordering::Acquire);
        let reserve = map::atomic_u64(&self.map, RESERVE_OFFSET).load(Ordering::Relaxed);
        // The writer scribbles on slots for absolute times `< reserve`; a
        // slot we copied (time `t` in `[start, start + n)`) is aliased by
        // time `t + capacity`, so our copy is intact iff the writer has not
        // begun any sample at or beyond `start + capacity`.
        if reserve.saturating_sub(self.capacity_samples) > start {
            return 0;
        }
        n
    }
}

// Tests exercise io::Result-heavy setup where `unwrap` on a fresh tempfile is
// the clearest failure mode, so the crate-level unwrap ban is lifted here.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Self-cleaning temp file path; unique per test so `cargo test`'s
    /// parallel runners never collide.
    struct TempRing(PathBuf);

    impl TempRing {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mictrace-replay-{}-{name}.ring",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRing {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// f32 inputs whose i16 conversion is exactly `i`, so ring contents are
    /// recognizable absolute-time markers in assertions.
    fn marker(i: u64) -> f32 {
        i as f32 / 32767.0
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

    #[test]
    fn channel_ring_path_is_zero_padded() {
        let dir = Path::new("replay");
        assert_eq!(channel_ring_path(dir, 7), dir.join("ch_007.ring"));
        assert_eq!(channel_ring_path(dir, 123), dir.join("ch_123.ring"));
    }

    #[test]
    fn create_sizes_the_file_and_defaults_to_300s() {
        let tmp = TempRing::new("create-default");
        let writer = ReplayWriter::create(tmp.path(), 48_000).unwrap();
        assert_eq!(writer.capacity_samples(), 48_000 * REPLAY_SECONDS);
        let on_disk = std::fs::metadata(tmp.path()).unwrap().len();
        // 28.8 MB of samples + the header page (spec/02 §2.3).
        assert_eq!(on_disk, 4096 + 48_000 * 300 * 2);
        assert_eq!(writer.write_cursor(), 0);
        assert!(writer.valid_range().is_empty());
    }

    #[test]
    fn append_then_read_back_at_absolute_times() {
        let tmp = TempRing::new("append-read");
        let mut writer = ReplayWriter::create_with_capacity(tmp.path(), 48_000, 1024).unwrap();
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
        let tmp = TempRing::new("wraparound");
        let mut writer = ReplayWriter::create_with_capacity(tmp.path(), 48_000, 64).unwrap();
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
        let tmp = TempRing::new("oversized-append");
        let mut writer = ReplayWriter::create_with_capacity(tmp.path(), 48_000, 16).unwrap();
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
    fn reader_sees_a_live_writer_and_survives_a_crash() {
        let tmp = TempRing::new("crash-reopen");
        let mut writer = ReplayWriter::create_with_capacity(tmp.path(), 44_100, 128).unwrap();
        let samples: Vec<f32> = (0..200).map(marker).collect();
        for chunk in samples.chunks(50) {
            writer.append(chunk);
        }

        // A reader over the *live* file already sees everything — proof that
        // no shutdown step is needed for the file to be valid, which is the
        // whole crash-safety story (the header cursor is refreshed on every
        // append, never at exit).
        let live = ReplayReader::open(tmp.path()).unwrap();
        assert_eq!(live.sample_rate(), 44_100);
        assert_eq!(live.capacity_samples(), 128);
        assert_eq!(live.write_cursor(), 200);
        drop(live);

        // "Crash": the writer goes away with no flush, no finalize. The data
        // lives on in the page cache / on disk under the same file.
        drop(writer);

        let reader = ReplayReader::open(tmp.path()).unwrap();
        assert_eq!(reader.write_cursor(), 200);
        assert_eq!(reader.valid_range(), 72..200);
        let mut out = [0i16; 128];
        let n = reader.read_at(72, &mut out);
        assert_eq!(n, 128);
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v as u64, 72 + i as u64);
        }
        // Overwritten history is gone, exactly as for the writer.
        assert_eq!(reader.read_at(71, &mut out), 0);
    }

    #[test]
    fn reader_rejects_garbage_and_truncated_files() {
        let tmp = TempRing::new("bad-magic");
        std::fs::write(tmp.path(), vec![0u8; HEADER_PAGE_BYTES + 64]).unwrap();
        let err = ReplayReader::open(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let tmp = TempRing::new("too-short");
        std::fs::write(tmp.path(), b"MICTRPLY").unwrap();
        let err = ReplayReader::open(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Valid header claiming more samples than the file holds (e.g. a
        // crash before the filesystem persisted the full set_len).
        let tmp = TempRing::new("truncated");
        {
            let writer = ReplayWriter::create_with_capacity(tmp.path(), 48_000, 1024).unwrap();
            drop(writer);
        }
        let full_len = std::fs::metadata(tmp.path()).unwrap().len();
        let file = OpenOptions::new().write(true).open(tmp.path()).unwrap();
        file.set_len(full_len - 512).unwrap();
        drop(file);
        let err = ReplayReader::open(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn reader_rejects_capacity_that_overflows_the_file_size() {
        // A valid-looking header whose capacity field would wrap the
        // `header + capacity * 2` computation. In release mode the wrapped
        // size once slipped past the truncation check and sent reads out of
        // bounds; it must be rejected as InvalidData like any corruption.
        for (name, capacity) in [
            ("overflow-mul", u64::MAX),
            ("overflow-add", u64::MAX / BYTES_PER_SAMPLE as u64),
        ] {
            let tmp = TempRing::new(name);
            let mut bytes = vec![0u8; HEADER_PAGE_BYTES + 64];
            bytes[MAGIC_OFFSET..MAGIC_OFFSET + MAGIC.len()].copy_from_slice(&MAGIC);
            bytes[VERSION_OFFSET..VERSION_OFFSET + 4]
                .copy_from_slice(&FORMAT_VERSION.to_le_bytes());
            bytes[SAMPLE_RATE_OFFSET..SAMPLE_RATE_OFFSET + 4]
                .copy_from_slice(&48_000u32.to_le_bytes());
            bytes[CAPACITY_OFFSET..CAPACITY_OFFSET + 8].copy_from_slice(&capacity.to_le_bytes());
            std::fs::write(tmp.path(), bytes).unwrap();
            let err = ReplayReader::open(tmp.path()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "capacity {capacity}"
            );
        }
    }

    #[test]
    fn writer_rejects_capacity_that_overflows_the_file_size() {
        let tmp = TempRing::new("create-overflow");
        let err = ReplayWriter::create_with_capacity(tmp.path(), 48_000, u64::MAX).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// The documented live-reader contract: a reader racing the writer never
    /// returns torn or overwritten samples as valid — every sample it
    /// reports must equal its absolute-time marker. Reads the writer laps
    /// mid-copy come back as 0, never as garbage.
    #[test]
    fn concurrent_reader_never_observes_torn_or_overwritten_samples() {
        const CAPACITY: u64 = 4096;
        const BLOCK: u64 = 128;
        const TOTAL: u64 = 256 * 1024;
        // Markers must fit i16, so absolute time wraps at a period coprime
        // enough with CAPACITY that aliased slots always hold a *different*
        // marker than the one overwritten.
        const PERIOD: u64 = 20_011;

        let tmp = TempRing::new("concurrent");
        let mut writer = ReplayWriter::create_with_capacity(tmp.path(), 48_000, CAPACITY).unwrap();
        let reader = ReplayReader::open(tmp.path()).unwrap();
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
                let mut out = [0i16; 512];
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

    #[test]
    fn flusher_msyncs_a_live_writers_file_without_disturbing_it() {
        let tmp = TempRing::new("flusher-live");
        let mut writer = ReplayWriter::create_with_capacity(tmp.path(), 48_000, 256).unwrap();
        // Opened over the live writer's file, exactly as T2 does at channel
        // registration — the writer keeps appending afterwards.
        let flusher = ReplayFlusher::open(tmp.path()).unwrap();
        let samples: Vec<f32> = (0..100).map(marker).collect();
        writer.append(&samples[..60]);
        flusher.flush().unwrap();
        writer.append(&samples[60..]);
        flusher.flush().unwrap();

        // msync must not disturb the shared pages: everything reads back,
        // both live and after a "crash" (writer dropped, no finalize).
        drop(writer);
        let reader = ReplayReader::open(tmp.path()).unwrap();
        assert_eq!(reader.write_cursor(), 100);
        let mut out = [0i16; 100];
        assert_eq!(reader.read_at(0, &mut out), 100);
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v as u64, i as u64);
        }
        // The flusher outliving the writer is also fine (T2 may flush a
        // channel the tick thread already tore down).
        flusher.flush().unwrap();
    }

    #[test]
    fn flusher_rejects_files_that_are_not_replay_rings() {
        let tmp = TempRing::new("flusher-garbage");
        std::fs::write(tmp.path(), vec![0u8; HEADER_PAGE_BYTES + 64]).unwrap();
        let err = ReplayFlusher::open(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn writer_rejects_zero_rate_or_capacity() {
        let tmp = TempRing::new("zero-args");
        assert!(ReplayWriter::create(tmp.path(), 0).is_err());
        assert!(ReplayWriter::create_with_capacity(tmp.path(), 48_000, 0).is_err());
    }
}

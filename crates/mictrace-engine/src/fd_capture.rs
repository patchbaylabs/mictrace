//! FD event capture buffer (spec/08-fault-detection.md §8.10 "FD event
//! capture buffer", TODO M3.17): a SECOND in-RAM buffer, independent of the main
//! [`crate::replay`] 300 s rolling ring, that captures one channel's audio
//! starting 5 s *before* an FD alert fires. Its whole reason to exist: the
//! replay ring only ever holds `now - REPLAY_SECONDS .. now`, so a fault
//! that stays open for more than a few minutes has already had its onset
//! aged out of replay by the time a technician gets to it. This buffer is
//! filled once, at alert time, and then kept — a technician inspecting a
//! two-hour-old alert can still hear the exact moment it started.
//!
//! NOT on the RT tick path. Nothing in this module runs on the engine tick
//! thread; [`FdCapture::begin`] and [`FdCapture::poll`] are driven by the
//! host's alert-evaluation loop (`mictrace-desktop`'s `evaluate_alerts`,
//! TODO M3.17's host wiring), copying already-committed samples out of a
//! [`crate::replay::ReplayReader`] — the same non-RT read path
//! [`crate::replay::ReplayReader::export_wav`] uses. This mirrors
//! `replay.rs`'s own writer/reader split: `ReplayWriter::append` is the only
//! method that has to be RT-safe, and everything downstream of it (playback,
//! scrub, export, and now this) just reads behind the write cursor.
//!
//! [`FdCapture`] owns its own `Vec<i16>`, reserved once (to
//! [`FD_CAPTURE_MAX_SECS`] worth of samples) at [`FdCapture::begin`] and
//! never grown afterward — copying out of the replay ring rather than
//! referencing it means the capture survives the replay ring wrapping
//! around and overwriting the very samples it was built from. A capture's
//! lifecycle (spec/08): **fire** (`begin`, back-fills the 5 s pre-roll) →
//! **poll** (called every evaluation cycle while the alert is open, appends
//! new samples) → **freeze** (the alert's condition clears — polling stops,
//! but the capture itself is kept: the technician hasn't looked yet) →
//! **freed** (the technician closes/dismisses the alert in the panel, or the
//! session ends — ordinary `Drop`, nothing to clean up). The host-side store
//! that owns this lifecycle and bounds how many captures exist at once lives
//! in `mictrace-desktop` (spec is silent on which crate; captures are a
//! per-session UI concern like `ReplayStore`, not core session state), not
//! here — this module is just the buffer and its fill/export mechanics.

use std::io;
use std::path::Path;

use crate::replay::{
    invalid_input, wav_header, wav_staging_path, write_staged_then_rename, ReplayReader,
    BYTES_PER_SAMPLE, WAV_HEADER_BYTES, WAV_RIFF_OVERHEAD,
};

/// Seconds of audio captured *before* the alert trigger (spec/08: "starting
/// 5 seconds before the alert trigger").
pub const FD_CAPTURE_PRE_ROLL_SECS: u64 = 5;

/// Hard cap on total captured duration — 5 s pre-roll + 60 s post-roll,
/// matching spec/08 §8.9's "alert time ± 60 s" bundle-export convention
/// (the same window a `*.mtfixture`'s `features.json` covers). Once a
/// capture hits this, it stops growing: the technician is meant to inspect
/// the fault *onset* here, while the live 5-minute replay ring still covers
/// "now" for as long as the alert stays open.
pub const FD_CAPTURE_MAX_SECS: u64 = 65;

/// One alert's captured onset audio — an independent copy, not a view into
/// the replay ring, so it outlives that ring wrapping around it.
///
/// `samples` is reserved to `FD_CAPTURE_MAX_SECS * sample_rate` once, in
/// [`FdCapture::begin`], and [`FdCapture::poll`] only ever grows it up to
/// that same reserved capacity — the "no growth in poll" contract this
/// module promises callers polling many open captures every evaluation
/// cycle.
#[derive(Debug, Clone)]
pub struct FdCapture {
    samples: Vec<i16>,
    /// Absolute sample-time (the same monotonic engine-start clock
    /// `crate::replay` uses) of `samples[0]`.
    start: u64,
    sample_rate: u32,
    /// Set once `samples.len()` reaches the `FD_CAPTURE_MAX_SECS` cap;
    /// `poll` becomes a permanent no-op afterward.
    truncated: bool,
    /// Set by `freeze`: stop polling permanently (the alert's underlying
    /// condition cleared). The capture itself is kept — freeing it is the
    /// host's job, on the technician's close/dismiss action.
    frozen: bool,
}

impl FdCapture {
    /// Starts a capture for an alert that just fired at absolute sample-time
    /// `alert_at`, back-filling the [`FD_CAPTURE_PRE_ROLL_SECS`] pre-roll
    /// (and anything already recorded past it, up to the current write
    /// cursor) from `reader`'s replay ring.
    ///
    /// The requested pre-roll start (`alert_at - 5s`) is clamped to
    /// whatever `reader` still actually holds
    /// ([`crate::replay::ReplayReader::valid_range`]): an alert firing less
    /// than 5 s into a session gets a shorter pre-roll (clamped at 0, not
    /// underflowed — `alert_at` saturates), and an alert firing on a channel
    /// whose replay ring has already overwritten the requested pre-roll
    /// window (a long-idle channel whose ring wrapped since) starts instead
    /// at the oldest sample the ring still has. Either way the actual start
    /// is recorded in [`start_time`](Self::start_time), never silently
    /// padded with silence.
    pub fn begin(reader: &ReplayReader, alert_at: u64) -> Self {
        let sample_rate = reader.sample_rate();
        let pre_roll = FD_CAPTURE_PRE_ROLL_SECS * u64::from(sample_rate);
        let valid = reader.valid_range();
        let requested_start = alert_at.saturating_sub(pre_roll);
        let start = requested_start.max(valid.start);
        let max_samples = FD_CAPTURE_MAX_SECS * u64::from(sample_rate);

        let mut capture = Self {
            samples: Vec::with_capacity(max_samples as usize),
            start,
            sample_rate,
            truncated: false,
            frozen: false,
        };
        capture.poll(reader);
        capture
    }

    /// Appends whatever `reader` has newly committed since this capture's
    /// high-water mark, up to `reader`'s current write cursor. No-op once
    /// [`is_truncated`](Self::is_truncated) or
    /// [`is_frozen`](Self::is_frozen) — the whole point of both flags is to
    /// stop paying for this call.
    ///
    /// If the caller's poll cadence ever falls far enough behind that the
    /// replay ring wraps *past* this capture's high-water mark before it's
    /// copied (the ring holding [`crate::replay::REPLAY_SECONDS`] of
    /// history, this needs the host to stop polling for minutes — a blocking
    /// Save-As dialog on the same UI thread that drives evaluate_alerts is a
    /// concretely reachable way to stall that long), that stretch of audio
    /// is gone from the source ring and cannot be recovered: rather than
    /// splice a gap into what's supposed to be contiguous audio, the capture
    /// permanently stops growing at that point (the same "never pad, never
    /// lie about what's there" rule
    /// [`crate::replay::ReplayReader::export_wav`] follows) and latches
    /// [`is_truncated`](Self::is_truncated) so the panel can show the loss
    /// and every later call is a true no-op — checked *before* touching
    /// `samples`, so a stuck capture never pays for a resize-then-failed-read
    /// on every evaluation cycle. In practice the host polls every open
    /// capture on the same cadence it evaluates alerts (well under a
    /// second), far more often than the 300 s ring could wrap.
    ///
    /// A still-empty capture whose clamped [`start`](Self::start_time) has
    /// aged out from under a live writer (the race `begin`'s doc comment
    /// describes) is different: nothing has been lost *from this capture*
    /// yet, so `start` is re-clamped to the ring's current oldest valid
    /// sample and retried on the next call, rather than latching truncated
    /// on a capture that never got the chance to hold anything.
    pub fn poll(&mut self, reader: &ReplayReader) {
        if self.frozen || self.truncated {
            return;
        }
        let sample_rate = u64::from(self.sample_rate);
        let max_samples = FD_CAPTURE_MAX_SECS * sample_rate;
        let high_water = self.start + self.samples.len() as u64;
        let cursor = reader.write_cursor();
        if cursor <= high_water {
            return;
        }
        let remaining = max_samples.saturating_sub(self.samples.len() as u64);
        if remaining == 0 {
            self.truncated = true;
            return;
        }
        let valid_start = reader.valid_range().start;
        if high_water < valid_start {
            if self.samples.is_empty() {
                // Nothing captured yet: the pre-roll start `begin` clamped
                // has since aged out under the live writer. Re-clamp and
                // retry next poll instead of reading a window that's
                // already gone and stalling forever with zero samples.
                self.start = valid_start;
            } else {
                // The ring wrapped past this capture's high-water mark
                // before it could be copied out -- that stretch of audio is
                // gone for good. Latch truncated rather than repeatedly
                // resizing + zero-filling for a read that will always fail.
                self.truncated = true;
            }
            return;
        }
        let want = (cursor - high_water).min(remaining);
        let old_len = self.samples.len();
        let new_len = old_len + want as usize;
        // Grows only within the capacity `begin` already reserved to
        // `max_samples` — never reallocates.
        self.samples.resize(new_len, 0);
        let n = reader.read_at(high_water, &mut self.samples[old_len..new_len]);
        self.samples.truncate(old_len + n);
        if self.samples.len() as u64 >= max_samples {
            self.truncated = true;
        }
    }

    /// Stops polling permanently — called once the alert's underlying
    /// condition clears (`AlertStatus::Cleared`, spec/04 §4.3). The captured
    /// audio itself is kept: the technician hasn't necessarily looked at it
    /// yet, and freeing it is a separate, explicit action (spec/08: freed
    /// when the alert is closed/dismissed in the panel, or the session
    /// ends). `samples` never grows again after this call (`poll` is a
    /// permanent no-op once [`is_frozen`](Self::is_frozen)), so its
    /// [`FD_CAPTURE_MAX_SECS`]-sized reservation is dead weight from here on
    /// — `shrink_to_fit` releases whatever of it was never filled (a brief
    /// flapping alert can free most of the ~6 MB reservation), keeping only
    /// the samples actually captured.
    pub fn freeze(&mut self) {
        self.frozen = true;
        self.samples.shrink_to_fit();
    }

    /// Absolute sample-time of `samples()[0]` — the actual pre-roll start
    /// after clamping (see [`begin`](Self::begin)'s doc comment).
    pub fn start_time(&self) -> u64 {
        self.start
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Captured duration so far, for a panel row like "capture 12.3 s" or
    /// "capture 65 s ⏹ truncated" ([`is_truncated`](Self::is_truncated)).
    pub fn duration_secs(&self) -> f64 {
        self.samples.len() as f64 / f64::from(self.sample_rate.max(1))
    }

    /// Whether this capture has permanently stopped growing, either because
    /// it hit the [`FD_CAPTURE_MAX_SECS`] cap or because the poll cadence
    /// fell far enough behind that the source ring wrapped past its
    /// high-water mark before the audio could be copied out (see
    /// [`poll`](Self::poll)'s doc comment) — independent of [`is_frozen`]: a
    /// capture can be truncated while the alert is still open.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Whether [`freeze`](Self::freeze) has been called (the alert cleared,
    /// polling stopped) — the host's LRU eviction (spec/08's 16-event bound)
    /// only ever drops a frozen capture, never one still actively polling.
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// The captured samples, oldest first, `samples()[0]` at
    /// [`start_time`](Self::start_time).
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }

    /// Exports the whole capture to `path` as a mono 16-bit PCM WAV file at
    /// its native sample rate, using the exact same header/atomic-write
    /// conventions as
    /// [`crate::replay::ReplayReader::export_wav`] (down to reusing its
    /// helpers): staged beside `path` and renamed into place only once fully
    /// written and synced, so a failed export never touches a pre-existing
    /// `path` and never leaves a partial WAV there. An empty capture (the
    /// alert fired but nothing was ever polled in) is `InvalidInput`, never
    /// an empty-but-valid file.
    pub fn export_wav(&self, path: &Path) -> io::Result<()> {
        if self.samples.is_empty() {
            return Err(invalid_input(
                "fd capture export has no samples".to_string(),
            ));
        }
        let n_samples = self.samples.len() as u64;
        let data_bytes = n_samples
            .checked_mul(BYTES_PER_SAMPLE as u64)
            .and_then(|bytes| u32::try_from(bytes).ok())
            .and_then(|bytes| bytes.checked_add(WAV_RIFF_OVERHEAD).map(|_| bytes))
            .ok_or_else(|| {
                invalid_input(format!(
                    "fd capture export of {n_samples} samples does not fit a WAV data chunk"
                ))
            })?;
        let byte_rate = self
            .sample_rate
            .checked_mul(BYTES_PER_SAMPLE as u32)
            .ok_or_else(|| {
                invalid_input(format!(
                    "fd capture sample rate {} overflows the WAV byte rate",
                    self.sample_rate
                ))
            })?;

        let mut bytes = Vec::with_capacity(WAV_HEADER_BYTES + data_bytes as usize);
        bytes.extend_from_slice(&wav_header(self.sample_rate, byte_rate, data_bytes));
        for &sample in &self.samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let staging = wav_staging_path(path)?;
        write_staged_then_rename(&staging, path, &bytes).inspect_err(|_| {
            let _ = std::fs::remove_file(&staging);
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::replay::{ReplayReader, ReplayWriter};
    use std::path::PathBuf;

    /// Self-cleaning temp file path for WAV export destinations; unique per
    /// test so `cargo test`'s parallel runners never collide (mirrors
    /// `replay.rs`'s own `TempPath` test helper).
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mictrace-fd-capture-{}-{name}.wav",
                std::process::id()
            ));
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

    /// f32 input whose i16 conversion is exactly `i`, so ring contents are
    /// recognizable absolute-time markers in assertions (mirrors
    /// `replay.rs`'s own `marker`).
    fn marker(i: u64) -> f32 {
        i as f32 / 32767.0
    }

    fn assert_markers(samples: &[i16], start: u64) {
        for (i, &v) in samples.iter().enumerate() {
            assert_eq!(v as u64, start + i as u64, "sample at offset {i}");
        }
    }

    #[test]
    fn begin_clamps_a_short_pre_roll_near_session_start() {
        // 1 kHz "sample rate" keeps 2 s of audio (2 000 samples, well under
        // `marker`'s i16 range) while still exercising a real 5 s pre-roll
        // request against a session only 2 s old -- no wraparound risk here,
        // only the `alert_at - 5s` underflow-into-clamp path is under test.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(1_000, 10_000).unwrap();
        let samples: Vec<f32> = (0..2_000).map(marker).collect(); // 2 s of audio
        writer.append(&samples);

        let reader = ReplayReader::open(&handle);
        let capture = FdCapture::begin(&reader, 2_000); // alert 2s in, 5s pre-roll requested
        assert_eq!(
            capture.start_time(),
            0,
            "pre-roll must clamp to session start, not underflow"
        );
        assert_eq!(capture.samples().len(), 2_000);
        assert_markers(capture.samples(), 0);
        assert!(!capture.is_truncated());
        assert!(!capture.is_frozen());
    }

    #[test]
    fn begin_on_an_already_overwritten_pre_roll_window_starts_at_oldest_valid_sample() {
        // Tiny ring: 20 samples at 10 Hz (2 s of history) -- the requested
        // 5 s pre-roll is long gone by the time the ring holds 200 samples.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(10, 20).unwrap();
        let samples: Vec<f32> = (0..200).map(marker).collect();
        writer.append(&samples);
        assert_eq!(writer.valid_range(), 180..200);

        let reader = ReplayReader::open(&handle);
        let capture = FdCapture::begin(&reader, 199);
        assert_eq!(
            capture.start_time(),
            180,
            "must start at the oldest sample the ring still holds, not underflow into gone history"
        );
        assert_markers(capture.samples(), 180);
    }

    #[test]
    fn poll_re_clamps_a_still_empty_capture_whose_start_aged_out_before_its_first_read() {
        // An alert firing the instant a channel's ring goes live (nothing
        // appended yet) clamps `start` to 0 with nothing to back-fill --
        // `begin`'s internal poll is a no-op. If the writer then races far
        // ahead before the next `poll`, that clamped `start` ages out from
        // under the still-empty capture; the capture must re-clamp and
        // recover rather than latch truncated on a window it never got the
        // chance to hold anything from.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(1, 10).unwrap();
        let reader = ReplayReader::open(&handle);
        let mut capture = FdCapture::begin(&reader, 0);
        assert!(capture.samples().is_empty());
        assert_eq!(capture.start_time(), 0);

        // The ring races 20x past its own capacity before the next poll.
        let all: Vec<f32> = (0..200).map(marker).collect();
        writer.append(&all);
        assert!(reader.valid_range().start > capture.start_time());

        capture.poll(&reader);
        assert!(
            !capture.is_truncated(),
            "a capture that never held anything must recover, not latch truncated"
        );
        assert!(
            capture.samples().is_empty(),
            "the first poll after aging out only re-clamps; it doesn't also read"
        );
        assert_eq!(capture.start_time(), reader.valid_range().start);

        // The next poll reads from the re-clamped start and recovers.
        capture.poll(&reader);
        assert!(!capture.samples().is_empty());
        assert!(!capture.is_truncated());
        assert_markers(capture.samples(), capture.start_time());
    }

    #[test]
    fn poll_appends_new_samples_across_ring_wraparound() {
        // 50-sample ring at 100 Hz -- appended in 10-sample chunks well past
        // the ring's own capacity, so it wraps several times over the test.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(100, 50).unwrap();
        let all: Vec<f32> = (0..30).map(marker).collect();
        writer.append(&all);

        let reader = ReplayReader::open(&handle);
        let mut capture = FdCapture::begin(&reader, 30);
        assert_eq!(capture.samples().len(), 30);

        for chunk_start in (30..300).step_by(10) {
            let chunk: Vec<f32> = (chunk_start..chunk_start + 10).map(marker).collect();
            writer.append(&chunk);
            capture.poll(&reader);
        }

        assert_eq!(capture.samples().len(), 300);
        assert_markers(capture.samples(), 0);
        assert!(!capture.is_truncated());
    }

    #[test]
    fn poll_latches_truncated_when_the_ring_wraps_past_the_high_water_mark_without_polling() {
        // Tiny 10-sample ring at 1 Hz -- `begin`'s 5 s pre-roll clamps down
        // to 5 samples, small enough that a single big append laps the ring
        // many times over without any intervening `poll` call, simulating a
        // caller that stalled (e.g. a blocking Save-As dialog) for far
        // longer than the ring's window.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(1, 10).unwrap();
        let pre: Vec<f32> = (0..10).map(marker).collect();
        writer.append(&pre);

        let reader = ReplayReader::open(&handle);
        let mut capture = FdCapture::begin(&reader, 10);
        let high_water = capture.start_time() + capture.samples().len() as u64;
        assert!(!capture.samples().is_empty());
        assert!(!capture.is_truncated());

        // Never poll while the writer laps the 10-sample ring 20x over --
        // the capture's high-water mark is long gone from `valid_range` by
        // the time `poll` finally runs.
        let more: Vec<f32> = (10..210).map(marker).collect();
        writer.append(&more);
        assert!(
            reader.valid_range().start > high_water,
            "test setup: the ring must have wrapped past the capture's high-water mark"
        );

        let len_before = capture.samples().len();
        capture.poll(&reader);
        assert!(
            capture.is_truncated(),
            "poll must latch truncated once the ring has wrapped past the high-water mark, \
             not silently stay unmarked"
        );
        assert_eq!(
            capture.samples().len(),
            len_before,
            "no zero-filled garbage must be appended for the lost stretch"
        );

        // Repeated polls must be true no-ops -- the whole point of the fix.
        writer.append(&[marker(9_999)]);
        capture.poll(&reader);
        assert_eq!(capture.samples().len(), len_before);
        assert!(capture.is_truncated());
    }

    #[test]
    fn poll_stops_and_sets_truncated_at_the_max_secs_cap() {
        // 10 Hz keeps `FD_CAPTURE_MAX_SECS` (65 s) worth of samples to a
        // manageable 650 for a fast test.
        let (mut writer, handle) = ReplayWriter::create_with_capacity(10, 2_000).unwrap();
        let pre: Vec<f32> = (0..50).map(marker).collect();
        writer.append(&pre);

        let reader = ReplayReader::open(&handle);
        let mut capture = FdCapture::begin(&reader, 50);
        assert!(!capture.is_truncated());

        for chunk_start in (50..1_000).step_by(50) {
            let chunk: Vec<f32> = (chunk_start..chunk_start + 50).map(marker).collect();
            writer.append(&chunk);
            capture.poll(&reader);
        }

        assert_eq!(capture.samples().len() as u64, FD_CAPTURE_MAX_SECS * 10);
        assert!(capture.is_truncated());
        assert_markers(capture.samples(), 0);

        // Further polling is a permanent no-op past the cap.
        writer.append(&[marker(9_999)]);
        capture.poll(&reader);
        assert_eq!(capture.samples().len() as u64, FD_CAPTURE_MAX_SECS * 10);
    }

    #[test]
    fn freeze_stops_growth_without_marking_truncated() {
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 480_000).unwrap();
        let pre: Vec<f32> = (0..1_000).map(marker).collect();
        writer.append(&pre);

        let reader = ReplayReader::open(&handle);
        let mut capture = FdCapture::begin(&reader, 1_000);
        let len_at_freeze = capture.samples().len();
        let max_samples = (FD_CAPTURE_MAX_SECS * 48_000) as usize;
        assert_eq!(
            capture.samples.capacity(),
            max_samples,
            "test setup: begin reserves the full FD_CAPTURE_MAX_SECS capacity up front"
        );
        capture.freeze();
        assert!(capture.is_frozen());
        assert!(!capture.is_truncated());
        assert!(
            capture.samples.capacity() < max_samples,
            "freeze must release the unused reservation via shrink_to_fit"
        );

        writer.append(&(1_000..2_000).map(marker).collect::<Vec<_>>());
        capture.poll(&reader);
        assert_eq!(
            capture.samples().len(),
            len_at_freeze,
            "a frozen capture must never grow again"
        );
    }

    #[test]
    fn export_wav_round_trips_the_captured_samples() {
        let out = TempPath::new("round-trip");
        let (mut writer, handle) = ReplayWriter::create_with_capacity(48_000, 480_000).unwrap();
        let all: Vec<f32> = (0..1_000).map(marker).collect();
        writer.append(&all);

        let reader = ReplayReader::open(&handle);
        let capture = FdCapture::begin(&reader, 1_000);
        capture.export_wav(out.path()).unwrap();

        let bytes = std::fs::read(out.path()).unwrap();
        assert!(bytes.starts_with(b"RIFF"));
        assert_eq!(&bytes[8..12], b"WAVE");
        let payload = &bytes[44..];
        assert_eq!(payload.len(), capture.samples().len() * 2);
        for (i, chunk) in payload.chunks_exact(2).enumerate() {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            assert_eq!(sample, capture.samples()[i]);
        }
    }

    #[test]
    fn export_wav_rejects_an_empty_capture() {
        let out = TempPath::new("empty");
        let (writer, handle) = ReplayWriter::create_with_capacity(48_000, 480_000).unwrap();
        drop(writer); // never appended: the ring stays empty
        let reader = ReplayReader::open(&handle);
        let capture = FdCapture::begin(&reader, 0);
        assert!(capture.samples().is_empty());
        let err = capture.export_wav(out.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!out.path().exists());
    }
}

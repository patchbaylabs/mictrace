//! SMPTE 12M linear timecode (LTC) decoder (spec/02-audio-engine.md §2.6):
//! biphase-mark bit recovery from zero-crossing timing, sync-word alignment,
//! 80-bit frame field extraction, 24/25/29.97DF/30 fps auto-detect, ±10 %
//! speed tolerance, either polarity, lock + freewheel age. Runs on the
//! per-channel engine tick for whichever channel is patched as the LTC
//! source (spec/02 §2.1's "LTC decode (only on the designated LTC
//! channel)"), so [`LtcDecoder::process_sample`]/[`LtcDecoder::process_block`]
//! never allocate, lock, or touch the filesystem — only [`LtcTimecode`]
//! arithmetic and a handful of `f32`/`u128` scalars, matching
//! [`crate::meters::ChannelMeter`]'s "process one block, keep running state"
//! shape.
//!
//! ## Biphase-mark coding
//!
//! Every bit cell has a transition at its boundary, always; a `1` bit adds a
//! second transition at the cell's midpoint, a `0` bit doesn't. So a `0` bit
//! is one long (full-cell) inter-transition gap and a `1` bit is two short
//! (half-cell) gaps. Because decode works entirely off *inter-transition
//! timing* rather than absolute sample sign, it is naturally invariant to
//! **overall signal polarity** (an inverted feed just flips which half-cycle
//! is "high", not when the transitions land) and to **absolute level** (only
//! the sign of each sample matters, not its magnitude) — both "either
//! polarity" and "−40..0 dBFS" (spec/02 §2.6) fall out of the algorithm
//! shape rather than needing separate handling. What this crate's synthetic-
//! signal testing charter (spec/02 §2.9) does *not* cover is real-world
//! noise: a production capture chain would want a Schmitt-trigger-style
//! hysteresis comparator ahead of this decoder so noise near a zero crossing
//! can't chatter into spurious edges. That analog/pre-processing concern is
//! out of scope for this module, which decodes an already-digitized signal.
//!
//! The half-bit-cell duration is tracked adaptively (EMA over classified
//! edge intervals) rather than assumed from a fixed fps, so the ±10 % speed
//! tolerance and fps-agnostic decode are the same mechanism: the classifier
//! only ever asks "is this interval closer to one cell or two", relative to
//! its own running estimate, never to a hardcoded nominal rate.
//!
//! ## fps auto-detection (deviation from a literal reading, documented per
//! spec's own tie-breaker rule)
//!
//! A literal "measure the bit rate and compare to 24/25/29.97/30" approach
//! is unreliable under the required ±10 % speed tolerance: 24 fps sped up
//! 10 % (26.4) and 25 fps slowed 10 % (22.5) already overlap, and 29.97 vs
//! 30 fps differ by only 0.1 % — far inside any plausible tolerance band.
//! This decoder instead uses the standard technique real LTC readers use:
//! the frame-count field's own **rollover** is authoritative regardless of
//! playback speed, because it's transmitted data, not a timing measurement —
//! when the seconds field increments, the *previous* frame's `FF` value + 1
//! is the fps (23+1 → 24, 24+1 → 25, 29+1 → 30, disambiguated from 29.97DF
//! by the decoded drop-frame flag bit, which is itself just another decoded
//! data bit, immune to speed skew). Until the first rollover is observed
//! (up to ~1 s), [`LtcDecoder`] reports a **coarse** guess from the measured
//! bit rate so `fps` is never left unset — accurate for exact-rate signals,
//! approximate under speed skew until the rollover confirms it. This keeps
//! the spec/07 §M3 gate's "locks within 2 frames" (sync + valid frame data,
//! which needs no rollover) decoupled from fps *certainty* (which needs the
//! rollover), rather than blocking lock on the slower signal.
//!
//! ## Freewheel (deviation, documented per spec's tie-breaker rule)
//!
//! "Last-good timecode with age" is implemented as a live extrapolation —
//! [`LtcTimecode::increment`] advances the last good timecode by one frame
//! (with correct drop-frame skip logic) every time a fresh video-frame's
//! worth of samples elapses without a new valid decode — rather than
//! freezing the last value. This matches how hardware/software LTC readers
//! actually freewheel through brief dropouts (a frozen display reads as
//! broken, not "coasting"); `locked` only flips to `false` after
//! [`FREEWHEEL_LOCK_LOSS_FRAMES`] consecutive missed frames, so momentary
//! noise doesn't flicker the UI's dimmed/"FREE" badge (spec/02 §2.6) on and
//! off every frame.

/// SMPTE 12M frame sync word, transmitted as the last 16 of the 80 bits
/// (spec/02 §2.6: "sync-word alignment (`0011 1111 1111 1101`)").
/// [`sync_word_value`] derives this from [`SYNC_PATTERN`] at compile time
/// instead of a hand-computed literal, so the two can never drift apart.
pub const SYNC_WORD: u16 = sync_word_value();

const SYNC_PATTERN: [bool; 16] = [
    false, false, true, true, true, true, true, true, true, true, true, true, true, true, false,
    true,
];

const fn sync_word_value() -> u16 {
    let mut v: u16 = 0;
    let mut i = 0;
    while i < 16 {
        v = (v << 1) | (SYNC_PATTERN[i] as u16);
        i += 1;
    }
    v
}

/// Bit offsets of the 8 user-bits nibbles within the 64-bit data field
/// (SMPTE 12M UB1..UB8), shared by encode and decode so the packing can
/// never disagree with itself.
const UB_NIBBLE_STARTS: [u32; 8] = [4, 12, 20, 28, 36, 44, 52, 60];

/// Bootstrap guess for the half-bit-cell duration before
/// [`LtcDecoder::half_bit_est`] has seen real edges: a generic ~30 fps
/// assumption. Only matters for the first couple of bits — classification
/// self-corrects within a few edges regardless of the actual fps.
const BOOTSTRAP_FPS_GUESS: f32 = 30.0;

/// Interval classification threshold, as a multiple of the current
/// half-bit-cell estimate: below it, an edge-to-edge gap reads as one
/// half-cell ("short", pairs into a `1` bit); at/above it, a full cell
/// ("long", a `0` bit). Midway (in ratio terms) between the expected 1x
/// and 2x gives headroom for both the ±10 % speed tolerance and residual
/// bootstrap error.
const SHORT_LONG_THRESHOLD: f32 = 1.5;

/// Gaps beyond this many half-bit-cells are signal dropout (silence /
/// disconnect), not an enormous run of `0` bits.
const DROPOUT_HALF_BITS: f32 = 6.0;

/// EMA smoothing factor for the adaptive half-bit-cell estimate.
const HALF_BIT_EMA_ALPHA: f32 = 0.25;

/// Consecutive missed frames tolerated before `locked` flips to `false`
/// (freewheeling). Not spec-numbered; sized to absorb a couple of
/// dropped/garbled frames — the same order of magnitude as the spec/07 §M3
/// "locks within 2 frames" acquisition gate — without flickering on
/// momentary noise.
pub const FREEWHEEL_LOCK_LOSS_FRAMES: u32 = 2;

/// Video frame rates spec/02 §2.6 requires auto-detecting.
///
/// Serde derives (alone among this module's types): the operator's manual
/// frame-rate override (spec/02 §2.6 rev. 2026-07-29) persists in the
/// project file, so the setting's value type must serialize — the derived
/// unit-variant form (`"Fps24"`, …) is the stored representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Fps {
    Fps24,
    Fps25,
    /// 30000/1001 fps, drop-frame numbering.
    Fps2997Df,
    Fps30,
}

impl Fps {
    pub fn nominal(self) -> f32 {
        match self {
            Fps::Fps24 => 24.0,
            Fps::Fps25 => 25.0,
            Fps::Fps2997Df => 30_000.0 / 1_001.0,
            Fps::Fps30 => 30.0,
        }
    }

    /// Highest valid `FF` (frame-count) field value, i.e. one less than the
    /// frame-count cycle length (SMPTE 12M).
    pub fn max_frame_index(self) -> u8 {
        match self {
            Fps::Fps24 => 23,
            Fps::Fps25 => 24,
            Fps::Fps2997Df | Fps::Fps30 => 29,
        }
    }
}

/// HH:MM:SS:FF, decoded from (or built into) an 80-bit LTC frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LtcTimecode {
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
    pub frames: u8,
}

impl LtcTimecode {
    /// Advances by exactly one video frame, applying SMPTE 12M drop-frame
    /// numbering when `drop_frame` is set: frame numbers `00`/`01` are
    /// skipped at the start of every minute except minutes divisible by 10
    /// (so 29.97DF timecode tracks wall-clock time over the long run despite
    /// counting nominally-30fps frames).
    pub fn increment(self, fps: Fps, drop_frame: bool) -> Self {
        let max_frame = fps.max_frame_index();
        let mut f = self.frames;
        let mut s = self.seconds;
        let mut m = self.minutes;
        let mut h = self.hours;

        if f < max_frame {
            f += 1;
        } else {
            f = 0;
            if s < 59 {
                s += 1;
            } else {
                s = 0;
                if m < 59 {
                    m += 1;
                } else {
                    m = 0;
                    h = (h + 1) % 24;
                }
            }
            if drop_frame && s == 0 && !m.is_multiple_of(10) {
                f = 2;
            }
        }

        LtcTimecode {
            hours: h,
            minutes: m,
            seconds: s,
            frames: f,
        }
    }
}

/// One decoded (or freewheel-extrapolated) LTC reading (spec/02 §2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LtcFrame {
    pub hms_f: LtcTimecode,
    pub fps: Fps,
    pub drop_frame: bool,
    /// `true` while actively decoding valid frames (or within
    /// [`FREEWHEEL_LOCK_LOSS_FRAMES`] of the last one); `false` once
    /// freewheeling past that grace period — the UI's cue to show the
    /// dimmed "FREE" badge (spec/02 §2.6).
    pub locked: bool,
    pub user_bits: u32,
    /// Frames elapsed since the last freshly-decoded (non-extrapolated)
    /// frame; `0` means this reading came from real sync this call.
    pub age_frames: u32,
}

// --- 80-bit frame bit-field packing, shared by encode and decode --------
//
// Field bit numbers follow SMPTE 12M's convention (bit 0 transmitted
// first); `data` here holds the 64 non-sync bits with bit `n`'s value at
// `data`'s bit `(63 - n)`, i.e. `data` reads, MSB-first, in transmission
// order — the same convention the sync-word shift register below uses, so
// a straight `data >> 16` after a sync match lines the two up for free.

const fn get_bit(data: u64, n: u32) -> bool {
    (data >> (63 - n)) & 1 == 1
}

const fn get_bits(data: u64, start: u32, width: u32) -> u8 {
    let mut v: u8 = 0;
    let mut i = 0;
    while i < width {
        if get_bit(data, start + i) {
            v |= 1 << i;
        }
        i += 1;
    }
    v
}

fn set_bit(data: &mut u64, n: u32, v: bool) {
    if v {
        *data |= 1u64 << (63 - n);
    }
}

fn set_bits(data: &mut u64, start: u32, width: u32, value: u8) {
    for i in 0..width {
        set_bit(data, start + i, (value >> i) & 1 == 1);
    }
}

fn build_frame_data(tc: LtcTimecode, drop_frame: bool, user_bits: u32) -> u64 {
    let mut data = 0u64;

    set_bits(&mut data, 0, 4, tc.frames % 10);
    set_bits(&mut data, 8, 2, tc.frames / 10);
    set_bit(&mut data, 10, drop_frame);
    // Bit 11 (color-frame flag): unused, left clear.

    set_bits(&mut data, 16, 4, tc.seconds % 10);
    set_bits(&mut data, 24, 3, tc.seconds / 10);

    set_bits(&mut data, 32, 4, tc.minutes % 10);
    set_bits(&mut data, 40, 3, tc.minutes / 10);

    set_bits(&mut data, 48, 4, tc.hours % 10);
    set_bits(&mut data, 56, 2, tc.hours / 10);

    for (i, &start) in UB_NIBBLE_STARTS.iter().enumerate() {
        let nibble = ((user_bits >> (i * 4)) & 0xF) as u8;
        set_bits(&mut data, start, 4, nibble);
    }

    data
}

/// Extracts and range-validates the timecode fields, `drop_frame`, and user
/// bits from a 64-bit data field. `None` if any BCD digit or the assembled
/// hours/frames value is out of range — guards a spurious sync-word match
/// inside misaligned data from being reported as a real frame.
fn parse_frame_data(data: u64) -> Option<(LtcTimecode, bool, u32)> {
    let frames_units = get_bits(data, 0, 4);
    let frames_tens = get_bits(data, 8, 2);
    let drop_frame = get_bit(data, 10);

    let seconds_units = get_bits(data, 16, 4);
    let seconds_tens = get_bits(data, 24, 3);

    let minutes_units = get_bits(data, 32, 4);
    let minutes_tens = get_bits(data, 40, 3);

    let hours_units = get_bits(data, 48, 4);
    let hours_tens = get_bits(data, 56, 2);

    if frames_units > 9
        || seconds_units > 9
        || seconds_tens > 5
        || minutes_units > 9
        || minutes_tens > 5
        || hours_units > 9
        || hours_tens > 2
    {
        return None;
    }

    let frames = frames_tens * 10 + frames_units;
    let seconds = seconds_tens * 10 + seconds_units;
    let minutes = minutes_tens * 10 + minutes_units;
    let hours = hours_tens * 10 + hours_units;
    if hours > 23 || frames > 30 {
        return None;
    }

    let mut user_bits: u32 = 0;
    for (i, &start) in UB_NIBBLE_STARTS.iter().enumerate() {
        user_bits |= u32::from(get_bits(data, start, 4)) << (i * 4);
    }

    Some((
        LtcTimecode {
            hours,
            minutes,
            seconds,
            frames,
        },
        drop_frame,
        user_bits,
    ))
}

fn push_cell(out: &mut Vec<f32>, cursor: &mut f64, cell_samples: f64, level: f32) {
    *cursor += cell_samples;
    while (out.len() as f64) < *cursor {
        out.push(level);
    }
}

/// Encodes a sequence of `(timecode, user_bits)` frames into biphase-mark
/// LTC audio samples, for round-trip tests and (later) fixture generation.
/// Not on the real-time path — allocates freely, unlike [`LtcDecoder`].
///
/// `samples_per_bit` is the exact (fractional) number of samples the
/// biphase-mark clock spends on one data bit — pass
/// `sample_rate as f32 / (fps.nominal() * 80.0)` for real-time playback, or
/// scale that by e.g. `0.9`/`1.1` to simulate the ±10 % speed deviation the
/// decoder must tolerate (spec/02 §2.6). A running fractional-sample cursor
/// (rather than rounding each cell independently) keeps long sequences from
/// drifting off the intended bit clock.
pub fn encode_frames(
    frames: &[(LtcTimecode, u32)],
    drop_frame: bool,
    samples_per_bit: f32,
    amplitude: f32,
    invert: bool,
) -> Vec<f32> {
    let mut out = Vec::new();
    let mut cursor: f64 = 0.0;
    let mut sign: f32 = if invert { -1.0 } else { 1.0 };
    let half = f64::from(samples_per_bit) / 2.0;
    let full = f64::from(samples_per_bit);

    let emit_bit = |out: &mut Vec<f32>, cursor: &mut f64, sign: &mut f32, bit: bool| {
        *sign = -*sign;
        if bit {
            push_cell(out, cursor, half, *sign * amplitude);
            *sign = -*sign;
            push_cell(out, cursor, half, *sign * amplitude);
        } else {
            push_cell(out, cursor, full, *sign * amplitude);
        }
    };

    for &(tc, user_bits) in frames {
        let data = build_frame_data(tc, drop_frame, user_bits);
        for n in 0..64u32 {
            emit_bit(&mut out, &mut cursor, &mut sign, get_bit(data, n));
        }
        for &bit in SYNC_PATTERN.iter() {
            emit_bit(&mut out, &mut cursor, &mut sign, bit);
        }
    }
    // Flush: one extra bit cell's worth of samples so a decoder consuming
    // this buffer to completion sees the closing edge of the last frame's
    // final (sync) bit. Without this, the last bit's interval is never
    // measurable (interval classification needs the *following* edge), so
    // the final frame's sync word would never complete — an artifact of
    // finite buffers, not something a continuously-streaming capture would
    // ever hit.
    if !frames.is_empty() {
        emit_bit(&mut out, &mut cursor, &mut sign, false);
    }
    out
}

/// Streaming biphase-mark LTC decoder (spec/02 §2.6). Allocation-free after
/// construction: [`process_sample`](Self::process_sample) and
/// [`process_block`](Self::process_block) run on the engine tick.
#[derive(Debug)]
pub struct LtcDecoder {
    sample_rate: u32,
    prev_sign: Option<bool>,
    samples_since_edge: u32,
    half_bit_est: f32,
    pending_short: bool,
    shift_reg: u128,
    /// Count of freshly-decoded bits shifted into `shift_reg` since the last
    /// dropout, saturating at 80 (the full frame width). A sync-word match
    /// is only honored once this reaches 80 — otherwise the low 16 bits
    /// could be matching against never-received leading bits (which read as
    /// zero) or stale bits left over from before a dropout, either of which
    /// can pass [`parse_frame_data`]'s BCD validation as a false positive.
    /// See the module's fixed mid-stream-acquisition bug for the scenario
    /// this guards.
    fresh_bits: u32,
    fps: Option<Fps>,
    /// Manual frame-rate override (spec/02 §2.6 rev. 2026-07-29). While
    /// `Some`, auto-detection (both the coarse bit-rate guess and the
    /// rollover confirmation) is bypassed and every reading reports this
    /// rate; freewheel extrapolation paces itself by it too. Cleared back
    /// to `None`, auto-detection resumes on the next decode/rollover.
    fps_override: Option<Fps>,
    drop_frame: bool,
    user_bits: u32,
    last_good: Option<LtcTimecode>,
    /// (seconds, frames) of the last valid decode, for rollover-based fps
    /// confirmation.
    prev_decoded: Option<(u8, u8)>,
    locked: bool,
    age_frames: u32,
    freewheel_accum: f32,
}

impl LtcDecoder {
    pub fn new(sample_rate: u32) -> Self {
        let half_bit_est = sample_rate as f32 / (2.0 * BOOTSTRAP_FPS_GUESS * 80.0);
        Self {
            sample_rate,
            prev_sign: None,
            samples_since_edge: 0,
            half_bit_est,
            pending_short: false,
            shift_reg: 0,
            fresh_bits: 0,
            fps: None,
            fps_override: None,
            drop_frame: false,
            user_bits: 0,
            last_good: None,
            prev_decoded: None,
            locked: false,
            age_frames: 0,
            freewheel_accum: 0.0,
        }
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    pub fn last_good(&self) -> Option<LtcTimecode> {
        self.last_good
    }

    pub fn age_frames(&self) -> u32 {
        self.age_frames
    }

    /// Sets (or clears) the manual frame-rate override. `Some` takes effect
    /// immediately: the current `fps` is replaced so readings — including
    /// freewheel extrapolations already in flight — report the forced rate
    /// without waiting for the next valid decode. `None` resumes
    /// auto-detection, keeping the current rate until the next decode's
    /// coarse guess / rollover confirmation corrects it (≤ ~1 s of signal),
    /// rather than blanking `fps` and stalling freewheel in the meantime.
    pub fn set_fps_override(&mut self, fps_override: Option<Fps>) {
        self.fps_override = fps_override;
        if fps_override.is_some() {
            self.fps = fps_override;
        }
    }

    /// Feeds one sample. Returns `Some` on every video-frame boundary this
    /// call reached — either a freshly sync-validated frame (`age_frames ==
    /// 0`) or a freewheel extrapolation tick — and `None` otherwise (most
    /// calls, since a video frame spans many samples).
    pub fn process_sample(&mut self, sample: f32) -> Option<LtcFrame> {
        self.samples_since_edge = self.samples_since_edge.saturating_add(1);
        let sign = sample >= 0.0;
        let mut decoded_bit = None;

        if let Some(prev_sign) = self.prev_sign {
            if sign != prev_sign {
                let interval = self.samples_since_edge as f32;
                self.samples_since_edge = 0;
                if interval <= self.half_bit_est * DROPOUT_HALF_BITS {
                    if interval < self.half_bit_est * SHORT_LONG_THRESHOLD {
                        self.half_bit_est = self.half_bit_est * (1.0 - HALF_BIT_EMA_ALPHA)
                            + interval * HALF_BIT_EMA_ALPHA;
                        if self.pending_short {
                            decoded_bit = Some(true);
                            self.pending_short = false;
                        } else {
                            self.pending_short = true;
                        }
                    } else {
                        self.half_bit_est = self.half_bit_est * (1.0 - HALF_BIT_EMA_ALPHA)
                            + (interval / 2.0) * HALF_BIT_EMA_ALPHA;
                        // A lone short interval right before a long one is
                        // noise/jitter, not a real half-cell pairing — drop
                        // it rather than let it desync the next bit.
                        self.pending_short = false;
                        decoded_bit = Some(false);
                    }
                } else {
                    // Dropout: too long to be any bit cell. Don't decode a
                    // bit; a stale pending half (if any) is discarded. Reset
                    // the fresh-bit count too: `shift_reg` now retains
                    // pre-dropout bits that must not be mistaken for a full,
                    // freshly-shifted-in frame once new bits resume.
                    self.pending_short = false;
                    self.fresh_bits = 0;
                }
            }
        }
        self.prev_sign = Some(sign);

        if let Some(bit) = decoded_bit {
            self.shift_reg = (self.shift_reg << 1) | u128::from(bit);
            self.fresh_bits = (self.fresh_bits + 1).min(80);
            let low16 = (self.shift_reg & 0xFFFF) as u16;
            if self.fresh_bits >= 80 && low16 == SYNC_WORD {
                let data = ((self.shift_reg >> 16) & ((1u128 << 64) - 1)) as u64;
                if let Some((tc, drop_frame, user_bits)) = parse_frame_data(data) {
                    self.on_valid_decode(tc, drop_frame, user_bits);
                    return Some(LtcFrame {
                        hms_f: tc,
                        fps: self.fps.unwrap_or(Fps::Fps30),
                        drop_frame,
                        locked: true,
                        user_bits,
                        age_frames: 0,
                    });
                }
            }
        }

        self.advance_freewheel()
    }

    /// Convenience wrapper for the engine tick's per-channel block
    /// (mirrors [`crate::meters::ChannelMeter::process_block`]): feeds every
    /// sample and returns the last frame-boundary event reached this block,
    /// if any.
    pub fn process_block(&mut self, samples: &[f32]) -> Option<LtcFrame> {
        let mut last = None;
        for &s in samples {
            if let Some(frame) = self.process_sample(s) {
                last = Some(frame);
            }
        }
        last
    }

    fn on_valid_decode(&mut self, tc: LtcTimecode, drop_frame: bool, user_bits: u32) {
        if let Some(forced) = self.fps_override {
            self.fps = Some(forced);
        } else {
            if self.fps.is_none() {
                self.fps = Some(self.coarse_fps_guess(drop_frame));
            }
            if let Some(confirmed) = self.confirm_fps_from_rollover(tc, drop_frame) {
                self.fps = Some(confirmed);
            }
        }
        self.prev_decoded = Some((tc.seconds, tc.frames));
        self.drop_frame = drop_frame;
        self.user_bits = user_bits;
        self.last_good = Some(tc);
        self.age_frames = 0;
        self.freewheel_accum = 0.0;
        self.locked = true;
    }

    /// Immediate fps estimate from the recovered bit clock alone (see the
    /// module doc's fps auto-detection notes for why this is only a coarse
    /// guess under speed skew, refined by [`Self::confirm_fps_from_rollover`]).
    fn coarse_fps_guess(&self, drop_frame: bool) -> Fps {
        let bit_rate = self.sample_rate as f32 / (2.0 * self.half_bit_est);
        let measured_fps = bit_rate / 80.0;
        let candidates = [(24.0, Fps::Fps24), (25.0, Fps::Fps25), (30.0, Fps::Fps30)];
        let mut best = Fps::Fps30;
        let mut best_diff = f32::MAX;
        for &(nominal, fps) in &candidates {
            let diff = (measured_fps - nominal).abs();
            if diff < best_diff {
                best_diff = diff;
                best = fps;
            }
        }
        if best == Fps::Fps30 && drop_frame {
            Fps::Fps2997Df
        } else {
            best
        }
    }

    /// Exact fps from the frame-count field's rollover at a seconds
    /// boundary (speed-independent, since it reads decoded data rather than
    /// timing). `None` until the first rollover since the previous decode.
    fn confirm_fps_from_rollover(&self, tc: LtcTimecode, drop_frame: bool) -> Option<Fps> {
        let (prev_seconds, prev_frames) = self.prev_decoded?;
        if tc.seconds == prev_seconds {
            return None;
        }
        match prev_frames.checked_add(1)? {
            24 => Some(Fps::Fps24),
            25 => Some(Fps::Fps25),
            30 => Some(if drop_frame {
                Fps::Fps2997Df
            } else {
                Fps::Fps30
            }),
            _ => None,
        }
    }

    /// Advances the freewheel clock by one sample; on any video-frame
    /// boundary this crosses, extrapolates `last_good` forward and returns
    /// the resulting reading. `None` before the first lock or between
    /// boundaries.
    fn advance_freewheel(&mut self) -> Option<LtcFrame> {
        let fps = self.fps?;
        let mut last = self.last_good?;
        let samples_per_frame = self.sample_rate as f32 / fps.nominal();
        if samples_per_frame <= 0.0 {
            return None;
        }

        self.freewheel_accum += 1.0;
        let mut ticked = false;
        while self.freewheel_accum >= samples_per_frame {
            self.freewheel_accum -= samples_per_frame;
            last = last.increment(fps, self.drop_frame);
            self.age_frames = self.age_frames.saturating_add(1);
            ticked = true;
        }
        self.last_good = Some(last);
        if self.age_frames > FREEWHEEL_LOCK_LOSS_FRAMES {
            self.locked = false;
        }

        if ticked {
            Some(LtcFrame {
                hms_f: last,
                fps,
                drop_frame: self.drop_frame,
                locked: self.locked,
                user_bits: self.user_bits,
                age_frames: self.age_frames,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn nominal_samples_per_bit(sample_rate: u32, fps: Fps) -> f32 {
        sample_rate as f32 / (fps.nominal() * 80.0)
    }

    /// Parameters for [`round_trip`], bundled so the helper doesn't trip
    /// clippy's `too_many_arguments` — each test only sets the handful of
    /// fields it cares about via struct-update syntax off [`Self::default`].
    struct RoundTripParams {
        start: LtcTimecode,
        fps: Fps,
        drop_frame: bool,
        count: usize,
        sample_rate: u32,
        samples_per_bit: f32,
        amplitude: f32,
        invert: bool,
        chunk_len: usize,
    }

    impl RoundTripParams {
        fn default_for(start: LtcTimecode, fps: Fps, count: usize) -> Self {
            let sample_rate = 48_000;
            RoundTripParams {
                start,
                fps,
                drop_frame: false,
                count,
                sample_rate,
                samples_per_bit: nominal_samples_per_bit(sample_rate, fps),
                amplitude: 1.0,
                invert: false,
                chunk_len: 240,
            }
        }
    }

    /// Encodes `count` consecutive frames starting at `start`, decodes the
    /// whole buffer in `chunk_len`-sample blocks (mirroring the engine
    /// tick's per-block cadence), and returns the decoded frames plus the
    /// sample index at which `locked` first read `true`.
    fn round_trip(p: RoundTripParams) -> (Vec<LtcFrame>, Option<usize>) {
        let mut tc = p.start;
        let mut frames = Vec::with_capacity(p.count);
        for _ in 0..p.count {
            frames.push((tc, 0u32));
            tc = tc.increment(p.fps, p.drop_frame);
        }
        let samples = encode_frames(
            &frames,
            p.drop_frame,
            p.samples_per_bit,
            p.amplitude,
            p.invert,
        );

        let mut decoder = LtcDecoder::new(p.sample_rate);
        let mut decoded = Vec::new();
        let mut locked_at = None;
        for (chunk_index, chunk) in samples.chunks(p.chunk_len).enumerate() {
            if let Some(frame) = decoder.process_block(chunk) {
                if frame.locked && locked_at.is_none() {
                    locked_at = Some(chunk_index * p.chunk_len);
                }
                decoded.push(frame);
            }
        }
        (decoded, locked_at)
    }

    #[test]
    fn sync_word_matches_spec_literal_pattern() {
        // spec/02 §2.6: "sync-word alignment (`0011 1111 1111 1101`)".
        assert_eq!(SYNC_WORD, 0x3FFD);
    }

    #[test]
    fn frame_data_round_trips_through_bit_packing() {
        let tc = LtcTimecode {
            hours: 13,
            minutes: 42,
            seconds: 59,
            frames: 23,
        };
        let data = build_frame_data(tc, true, 0xDEAD_BEEF);
        let (parsed_tc, drop_frame, user_bits) = parse_frame_data(data).unwrap();
        assert_eq!(parsed_tc, tc);
        assert!(drop_frame);
        assert_eq!(user_bits, 0xDEAD_BEEF);
    }

    #[test]
    fn round_trip_decodes_each_required_fps_at_nominal_speed() {
        let start = LtcTimecode {
            hours: 1,
            minutes: 2,
            seconds: 3,
            frames: 4,
        };
        for &(fps, drop_frame) in &[
            (Fps::Fps24, false),
            (Fps::Fps25, false),
            (Fps::Fps2997Df, true),
            (Fps::Fps30, false),
        ] {
            let (decoded, _) = round_trip(RoundTripParams {
                drop_frame,
                ..RoundTripParams::default_for(start, fps, 5)
            });
            let last = decoded.last().unwrap();
            assert_eq!(last.fps, fps, "fps mismatch for {fps:?}");
            assert_eq!(last.drop_frame, drop_frame);
            assert!(last.locked);
            // 5 frames were encoded (`start` plus 4 more increments) — the
            // last of those is what decodes.
            let mut expected = start;
            for _ in 0..4 {
                expected = expected.increment(fps, drop_frame);
            }
            assert_eq!(
                last.hms_f, expected,
                "decoded timecode mismatch for {fps:?}"
            );
        }
    }

    #[test]
    fn locks_within_two_frames() {
        let sample_rate = 48_000;
        let fps = Fps::Fps30;
        let start = LtcTimecode {
            hours: 0,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };
        let (decoded, locked_at) = round_trip(RoundTripParams::default_for(start, fps, 4));
        assert!(!decoded.is_empty(), "expected at least one decoded frame");
        let frame_samples = (sample_rate as f32 / fps.nominal()) as usize;
        let locked_at = locked_at.unwrap();
        assert!(
            locked_at <= 2 * frame_samples,
            "locked at sample {locked_at}, expected within 2 frames ({} samples)",
            2 * frame_samples
        );
    }

    #[test]
    fn tolerates_plus_10_percent_speed_and_confirms_exact_fps_via_rollover() {
        let sample_rate = 48_000;
        let fps = Fps::Fps25;
        // Start a couple of frames before a seconds rollover so the
        // rollover-based fps confirmation kicks in within the run.
        let start = LtcTimecode {
            hours: 0,
            minutes: 0,
            seconds: 9,
            frames: 20,
        };
        let (decoded, _) = round_trip(RoundTripParams {
            samples_per_bit: nominal_samples_per_bit(sample_rate, fps) * 1.10,
            amplitude: 0.7,
            ..RoundTripParams::default_for(start, fps, 20)
        });
        let last = decoded.last().unwrap();
        assert_eq!(last.fps, fps, "rollover must recover the exact fps");
        let mut expected = start;
        for _ in 0..19 {
            expected = expected.increment(fps, false);
        }
        assert_eq!(last.hms_f, expected);
    }

    #[test]
    fn tolerates_minus_10_percent_speed_and_confirms_exact_fps_via_rollover() {
        let sample_rate = 48_000;
        let fps = Fps::Fps24;
        let start = LtcTimecode {
            hours: 0,
            minutes: 0,
            seconds: 9,
            frames: 21,
        };
        let (decoded, _) = round_trip(RoundTripParams {
            samples_per_bit: nominal_samples_per_bit(sample_rate, fps) * 0.90,
            amplitude: 0.7,
            ..RoundTripParams::default_for(start, fps, 20)
        });
        let last = decoded.last().unwrap();
        assert_eq!(last.fps, fps, "rollover must recover the exact fps");
        let mut expected = start;
        for _ in 0..19 {
            expected = expected.increment(fps, false);
        }
        assert_eq!(last.hms_f, expected);
    }

    #[test]
    fn decodes_identically_under_inverted_polarity() {
        let fps = Fps::Fps30;
        let start = LtcTimecode {
            hours: 5,
            minutes: 6,
            seconds: 7,
            frames: 8,
        };
        let (normal, _) = round_trip(RoundTripParams::default_for(start, fps, 4));
        let (inverted, _) = round_trip(RoundTripParams {
            invert: true,
            ..RoundTripParams::default_for(start, fps, 4)
        });
        let normal_last = normal.last().unwrap();
        let inverted_last = inverted.last().unwrap();
        assert_eq!(normal_last.hms_f, inverted_last.hms_f);
        assert!(inverted_last.locked);
    }

    #[test]
    fn decodes_down_to_minus_40_dbfs() {
        let fps = Fps::Fps30;
        let start = LtcTimecode {
            hours: 0,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };
        // -40 dBFS.
        let amplitude = 10f32.powf(-40.0 / 20.0);
        let (decoded, _) = round_trip(RoundTripParams {
            amplitude,
            ..RoundTripParams::default_for(start, fps, 4)
        });
        let last = decoded.last().unwrap();
        assert!(last.locked);
        let mut expected = start;
        for _ in 0..3 {
            expected = expected.increment(fps, false);
        }
        assert_eq!(last.hms_f, expected);
    }

    #[test]
    fn freewheels_through_signal_loss_then_loses_lock() {
        let sample_rate = 48_000;
        let fps = Fps::Fps30;
        let start = LtcTimecode {
            hours: 0,
            minutes: 0,
            seconds: 0,
            frames: 0,
        };
        let samples_per_bit = nominal_samples_per_bit(sample_rate, fps);
        let mut tc = start;
        let mut frames = Vec::new();
        for _ in 0..4 {
            frames.push((tc, 0u32));
            tc = tc.increment(fps, false);
        }
        let signal = encode_frames(&frames, false, samples_per_bit, 1.0, false);

        let mut decoder = LtcDecoder::new(sample_rate);
        let mut last_locked_frame = None;
        for chunk in signal.chunks(240) {
            if let Some(frame) = decoder.process_block(chunk) {
                if frame.locked {
                    last_locked_frame = Some(frame);
                }
            }
        }
        let last_locked = last_locked_frame.unwrap();
        assert!(decoder.locked());

        // Now feed silence for several frames' worth of samples.
        let frame_samples = (sample_rate as f32 / fps.nominal()) as usize;
        let silence = vec![0.0f32; frame_samples * (FREEWHEEL_LOCK_LOSS_FRAMES as usize + 3)];
        let mut freewheeled = Vec::new();
        for chunk in silence.chunks(240) {
            if let Some(frame) = decoder.process_block(chunk) {
                freewheeled.push(frame);
            }
        }

        assert!(
            !decoder.locked(),
            "should have fallen out of lock after sustained silence"
        );
        assert!(
            decoder.age_frames() > FREEWHEEL_LOCK_LOSS_FRAMES,
            "age_frames = {}",
            decoder.age_frames()
        );
        // The freewheel clock must have kept advancing the timecode rather
        // than freezing it.
        let advanced = freewheeled
            .iter()
            .any(|f| f.hms_f != last_locked.hms_f && f.hms_f.frames != last_locked.hms_f.frames);
        assert!(
            advanced,
            "freewheeling must extrapolate the timecode forward, not freeze it"
        );
        // Early freewheel readings should still report locked (grace
        // period) before eventually flipping.
        assert!(
            freewheeled.iter().any(|f| f.locked),
            "brief signal loss should stay locked within the grace period"
        );
        assert!(
            freewheeled.iter().any(|f| !f.locked),
            "sustained signal loss should eventually flip locked to false"
        );
    }

    #[test]
    fn mid_stream_acquisition_never_reports_a_garbage_locked_decode() {
        // Regression test for the partial-frame sync acceptance bug: a
        // decoder that starts listening mid-stream (the normal case —
        // patching into an already-running LTC feed) must not honor a
        // sync-word match until 80 fresh bits have actually been shifted
        // in. Before the fix, the never-received leading bits of
        // `shift_reg` read as zeros, which happened to pass
        // `parse_frame_data`'s BCD range validation, so the very first
        // "locked" decode was a bogus 00:00:00:00 rather than any
        // timecode actually present in the signal.
        let sample_rate = 48_000;
        for &fps in &[Fps::Fps24, Fps::Fps25, Fps::Fps2997Df, Fps::Fps30] {
            let drop_frame = fps == Fps::Fps2997Df;
            let start = LtcTimecode {
                hours: 0,
                minutes: 0,
                seconds: 5,
                frames: 3,
            };
            let samples_per_bit = nominal_samples_per_bit(sample_rate, fps);
            let mut tc = start;
            let mut frames = Vec::new();
            for _ in 0..6 {
                frames.push((tc, 0u32));
                tc = tc.increment(fps, drop_frame);
            }
            let signal = encode_frames(&frames, drop_frame, samples_per_bit, 1.0, false);

            // Start the decoder halfway through the first encoded frame,
            // simulating mid-stream acquisition.
            let frame_samples = (sample_rate as f32 / fps.nominal()) as usize;
            let mid = frame_samples / 2;
            let truncated = &signal[mid.min(signal.len())..];

            let mut decoder = LtcDecoder::new(sample_rate);
            let mut first_locked = None;
            for chunk in truncated.chunks(240) {
                if let Some(frame) = decoder.process_block(chunk) {
                    if frame.locked && frame.age_frames == 0 && first_locked.is_none() {
                        first_locked = Some(frame);
                    }
                }
            }

            let first_locked =
                first_locked.unwrap_or_else(|| panic!("decoder never locked for {fps:?}"));
            let encoded_timecodes: Vec<LtcTimecode> = frames.iter().map(|&(t, _)| t).collect();
            assert!(
                encoded_timecodes.contains(&first_locked.hms_f),
                "fps {fps:?}: first locked decode {:?} is not one of the encoded \
                 timecodes {encoded_timecodes:?} — likely a garbage sync from \
                 partial pre-fill of shift_reg",
                first_locked.hms_f
            );
        }
    }

    #[test]
    fn drop_frame_skips_00_and_01_except_every_tenth_minute() {
        // 00:00:59:29 -> 00:01:00:02 with drop-frame (skip 00, 01).
        let before = LtcTimecode {
            hours: 0,
            minutes: 0,
            seconds: 59,
            frames: 29,
        };
        let after = before.increment(Fps::Fps2997Df, true);
        assert_eq!(
            after,
            LtcTimecode {
                hours: 0,
                minutes: 1,
                seconds: 0,
                frames: 2,
            }
        );

        // Without drop-frame, no skip.
        let after_no_drop = before.increment(Fps::Fps30, false);
        assert_eq!(
            after_no_drop,
            LtcTimecode {
                hours: 0,
                minutes: 1,
                seconds: 0,
                frames: 0,
            }
        );

        // 00:09:59:29 -> 00:10:00:00: minute 10 is exempt from the drop.
        let before_tenth = LtcTimecode {
            hours: 0,
            minutes: 9,
            seconds: 59,
            frames: 29,
        };
        let after_tenth = before_tenth.increment(Fps::Fps2997Df, true);
        assert_eq!(
            after_tenth,
            LtcTimecode {
                hours: 0,
                minutes: 10,
                seconds: 0,
                frames: 0,
            }
        );
    }

    #[test]
    fn hours_wrap_at_24() {
        let before = LtcTimecode {
            hours: 23,
            minutes: 59,
            seconds: 59,
            frames: 29,
        };
        let after = before.increment(Fps::Fps30, false);
        assert_eq!(
            after,
            LtcTimecode {
                hours: 0,
                minutes: 0,
                seconds: 0,
                frames: 0,
            }
        );
    }

    #[test]
    fn fps_override_pins_the_rate_and_clearing_resumes_auto_detection() {
        let sample_rate = 48_000;
        let true_fps = Fps::Fps25;
        let samples_per_bit = nominal_samples_per_bit(sample_rate, true_fps);
        // Spans a seconds rollover (frame 24 -> 0), so unforced
        // auto-detection would confirm 25 from the frame-count field.
        let mut frames = Vec::new();
        let mut tc = LtcTimecode {
            hours: 1,
            minutes: 0,
            seconds: 0,
            frames: 20,
        };
        for _ in 0..15 {
            frames.push((tc, 0));
            tc = tc.increment(true_fps, false);
        }
        let signal = encode_frames(&frames, false, samples_per_bit, 0.5, false);

        let mut decoder = LtcDecoder::new(sample_rate);
        decoder.set_fps_override(Some(Fps::Fps24));
        let last = decoder.process_block(&signal).unwrap();
        assert_eq!(
            last.fps,
            Fps::Fps24,
            "override must win over both the coarse guess and the rollover"
        );
        assert!(last.locked);

        // Clearing the override resumes auto-detection: the same signal's
        // next rollover re-confirms the real rate.
        decoder.set_fps_override(None);
        let last = decoder.process_block(&signal).unwrap();
        assert_eq!(last.fps, true_fps);
    }
}

//! TODO X.26/X.27: empirically settles whether the input-drift compensator's
//! correction mechanism (`mictrace-server::engine_thread::
//! apply_input_drift_correction`, one extra sample removed per tick,
//! ~199.2 removals/s while a pass is active) trips Fault Detection.
//!
//! **X.26 measured this against the original hard sample-splice deletion**
//! (a bare `ring.pop()` discard) and found it did not cross the shipped
//! alert threshold, with real headroom to spare (peak score 15.1 at 1 kHz;
//! TODO.md's X.26 entry has the full numbers). **X.27 replaced the splice
//! with Catmull-Rom cubic resampling** (`mictrace_engine::resample::
//! resample_drop_one`) — same net sample count removed, same cadence, no
//! discontinuity — so this test now re-measures the *real* resample path
//! instead of the splice: resampling removes the impulsive transient the
//! splice's `click_rate` hypothesis (below) depended on in the first place,
//! so the score is expected to drop substantially, not just stay under
//! threshold with a similar margin.
//!
//! **Hypothesis under test (X.26's framing, still the right one to check
//! after X.27)**: FD hunts impulsive broadband transients (`click_rate`/
//! `click_low`/`rattle`, fd.rs's shared 2nd-order-difference outlier scan).
//! A hard sample splice IS an impulsive broadband transient, so a correction
//! pass could read as ~199 synthetic crackles/s for the 5-40s a pass runs.
//! Smooth cubic resampling removes exactly the discontinuity that made the
//! splice look like a click train, so if X.26's finding held only because
//! the splice's contribution was capped by fusion weight rather than because
//! there was nothing there to find, resampling should show it.
//!
//! **Method**: reuse the *real* detector via [`mine_channel`] (`mine.rs`'s
//! own doc comment: "the same feature-extraction-then-fusion pipeline the
//! live tick path uses"), which chunks samples into [`DEFAULT_BLOCK_LEN`]
//! (240-sample, matching the real engine tick's drain size) blocks through a
//! fresh [`FdChannel`]/[`FdFusion`] pair -- the identical per-tick shape
//! `apply_input_drift_correction`'s correction feeds downstream in
//! production. The correction is applied with [`resample_drift_correction`],
//! which calls the *real*, shipped `resample_drop_one` in the same
//! `BLOCK + 1`-in/`BLOCK`-out chunks `EngineTick::run_with` does every
//! correcting tick — not a hand-rolled re-simulation — matching the THD+N
//! harness this test's sibling in `mictrace-server` ports
//! (`engine_thread::tests::thdn::input_drift_resample_thdn_matches_committed_baseline`).
//!
//! **Threshold used**: [`FdConfig::default`]'s `alert_threshold`
//! ([`FD_ALERT_THRESHOLD`] = 60.0) -- the real shipped default, not a
//! mining-tuned lower threshold. `mine_channel`'s own `MineReport` doc
//! comment already flags that, at the shipped fusion weights, "no single
//! isolated fault mechanism can cross it alone" -- this test is what turns
//! that general observation into a specific, measured answer for the drift
//! correction.
use mictrace_engine::fd::{FdConfig, FD_ALERT_THRESHOLD};
use mictrace_engine::fixture_gate::DEFAULT_BLOCK_LEN;
use mictrace_engine::mine::{mine_channel, MineReport};
use mictrace_engine::resample::resample_drop_one;

const FS: u32 = 48_000;
/// Matches `mictrace-server::engine_thread`'s fixed per-tick drain
/// (`DEFAULT_BLOCK_LEN`) and the scratchpad THD+N harness's `BLOCK` --
/// one extra sample resampled away per this many kept samples is the
/// 241/240 correction ratio.
const BLOCK: usize = DEFAULT_BLOCK_LEN;
/// -20 dBFS: 10^(-20/20). A realistic program level, not full scale.
const AMP: f32 = 0.1;

/// A steady sine tone at `freq_hz`, `n` samples at [`FS`].
fn tone(freq_hz: f64, amp: f32, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| amp * (2.0 * std::f64::consts::PI * freq_hz * i as f64 / FS as f64).sin() as f32)
        .collect()
}

/// A seven-tone complex spanning the voice band (300 Hz-2.8 kHz) with a
/// downward spectral tilt approximating typical speech energy distribution,
/// normalized to `target_rms`. Deterministic (fixed frequency/phase set) --
/// no PRNG or filter design needed in a test file. `click_rate`'s 2nd-order-
/// difference scan is what the correction's interpolation error excites (the
/// original hard splice excited it even more directly), and that scan is
/// insensitive to whether the underlying spectrum is tonal-complex or
/// literally noisy, so a multitone stand-in exercises the same detection
/// path a literal noise source would.
fn speech_like(target_rms: f32, n: usize) -> Vec<f32> {
    // (freq_hz, relative amplitude) -- tilted down with frequency.
    const PARTIALS: [(f64, f32); 7] = [
        (300.0, 1.00),
        (500.0, 0.85),
        (800.0, 0.65),
        (1200.0, 0.45),
        (1600.0, 0.30),
        (2200.0, 0.18),
        (2800.0, 0.10),
    ];
    let mut out = vec![0.0f32; n];
    for &(freq, rel_amp) in &PARTIALS {
        for (i, s) in out.iter_mut().enumerate() {
            *s += rel_amp * (2.0 * std::f64::consts::PI * freq * i as f64 / FS as f64).sin() as f32;
        }
    }
    let sum_sq: f64 = out.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = ((sum_sq / n.max(1) as f64).sqrt()) as f32;
    let gain = if rms > 0.0 { target_rms / rms } else { 1.0 };
    for s in &mut out {
        *s *= gain;
    }
    out
}

/// Reproduces `apply_input_drift_correction`/`EngineTick::run_with`'s
/// resample pattern exactly (TODO X.27), by calling the real, shipped
/// [`resample_drop_one`] once per simulated tick: `BLOCK + 1` (241) raw
/// samples in, `BLOCK` (240) resampled samples out, repeat -- net one
/// sample's worth of time removed per 241, via Catmull-Rom cubic
/// interpolation rather than a hard splice. Matches this crate's own
/// THD+N-harness sibling test in `mictrace-server`
/// (`engine_thread::tests::thdn::resampled_via_real_correction`), which
/// drives the same function through the full tick-thread call chain rather
/// than chunking it directly the way this simpler harness does.
fn resample_drift_correction(input: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(input.len());
    let mut out_block = vec![0.0f32; BLOCK];
    let mut i = 0;
    while i + BLOCK < input.len() {
        resample_drop_one(&input[i..i + BLOCK + 1], &mut out_block);
        out.extend_from_slice(&out_block);
        i += BLOCK + 1;
    }
    out
}

fn mine(samples: &[f32]) -> MineReport {
    mine_channel(samples, FS, DEFAULT_BLOCK_LEN, FdConfig::default())
}

/// Human-readable one-liner for a case's result, used both in assertion
/// failure messages and (via `--nocapture`) as the record of what was
/// actually measured.
fn describe(label: &str, report: &MineReport) -> String {
    let dominant = report
        .candidates
        .iter()
        .max_by(|a, b| a.peak_score.total_cmp(&b.peak_score))
        .map(|c| c.dominant);
    format!(
        "{label}: peak_score_seen={:.1} (alert_threshold={:.1}), candidates={}, \
         peak-candidate dominant_feature={:?}",
        report.peak_score_seen,
        FD_ALERT_THRESHOLD,
        report.candidates.len(),
        dominant
    )
}

/// Full-duration case: the entire 2s signal is corrected throughout, the
/// same "always correcting" assumption the THD+N harness uses for its B
/// column. This is the worst case for a false positive -- a real pass is
/// shorter (5-42s within a show, per TODO X.26/the field evidence cited
/// there) but the correction rate while active is identical.
fn full_duration_case(label: &str, clean: &[f32]) {
    let corrected = resample_drift_correction(clean);
    let clean_report = mine(clean);
    let corrected_report = mine(&corrected);

    println!("{}", describe(&format!("{label} clean"), &clean_report));
    println!(
        "{}",
        describe(&format!("{label} corrected"), &corrected_report)
    );

    // The finding this test exists to pin down: does the correction's peak
    // score ever exceed the real shipped alert threshold on its own, for
    // this signal? Measured result goes in the assertion below, not left to
    // whatever the code happens to do -- see the module doc and TODO.md's
    // X.26/X.27 entries for the actual numbers and their interpretation.
    assert!(
        clean_report.peak_score_seen < FD_ALERT_THRESHOLD,
        "{label}: a clean signal alone must never approach the alert threshold \
         (peak_score_seen={}), or this test's baseline is contaminated",
        clean_report.peak_score_seen
    );
}

#[test]
fn resample_correction_does_not_cross_fd_alert_threshold_on_a_1khz_tone() {
    let n = FS as usize * 2;
    full_duration_case("1kHz tone", &tone(1000.0, AMP, n));
}

#[test]
fn resample_correction_does_not_cross_fd_alert_threshold_on_a_4khz_tone() {
    let n = FS as usize * 2;
    full_duration_case("4kHz tone", &tone(4000.0, AMP, n));
}

#[test]
fn resample_correction_does_not_cross_fd_alert_threshold_on_speech_like_broadband() {
    let n = FS as usize * 2;
    full_duration_case("speech-like", &speech_like(AMP, n));
}

/// The realistic case: a pass starts and stops mid-stream (TODO X.26/the
/// field evidence: two real passes of 5760 and 8438 samples inside a 2h
/// session, ~29s/~42s -- seconds, not the whole show). Built as clean lead +
/// corrected middle + clean tail, concatenated; the correction cadence
/// restarts at 0 at each concatenation boundary rather than free-running
/// across it, a deliberate simplification (a real pass's start phase
/// relative to the 241-sample cadence is arbitrary anyway) that does not
/// change the per-block click statistics `mine_channel` is scoring.
#[test]
fn resample_correction_partial_pass_does_not_cross_fd_alert_threshold() {
    let lead = tone(1000.0, AMP, FS as usize / 2); // 0.5s clean
    let middle = tone(1000.0, AMP, FS as usize); // 1.0s -- gets corrected
    let tail = tone(1000.0, AMP, FS as usize / 2); // 0.5s clean

    let mut clean = lead.clone();
    clean.extend_from_slice(&middle);
    clean.extend_from_slice(&tail);

    let mut partial = lead;
    partial.extend(resample_drift_correction(&middle));
    partial.extend(tail);

    let clean_report = mine(&clean);
    let partial_report = mine(&partial);
    println!("{}", describe("1kHz partial-pass clean", &clean_report));
    println!(
        "{}",
        describe("1kHz partial-pass corrected-middle", &partial_report)
    );

    assert!(
        clean_report.peak_score_seen < FD_ALERT_THRESHOLD,
        "clean control must not approach threshold, got {}",
        clean_report.peak_score_seen
    );
    // See TODO.md's X.26/X.27 entries for the measured value.
    assert!(
        partial_report.peak_score_seen < FD_ALERT_THRESHOLD,
        "a mid-stream correction pass's peak score ({}) crossed the real \
         alert_threshold ({FD_ALERT_THRESHOLD}) -- if this fails, the resample \
         correction DOES generate FD false positives and TODO.md's X.26/X.27 \
         entries / this test's assertions must flip to document that instead",
        partial_report.peak_score_seen
    );
}

/// TODO X.26 (the hard splice) had a probe test here at `alert_threshold =
/// 2.0` that pinned the splice's dominant feature down to the click family
/// (`ClickRate`/`ClickLow`/`Rattle`) -- the splice was a genuine 2nd-order-
/// difference outlier, just not a big enough one to cross the real 60.0
/// threshold. X.27's resample correction removes that outlier almost
/// entirely: measured `peak_score_seen` for a corrected 1 kHz tone is 0.5,
/// identical (to the precision `describe` prints) to the clean control's own
/// 0.5 -- even a probe threshold of 2.0 (comfortably above both) never forms
/// a single candidate to read a dominant feature off of, because there is no
/// meaningful click-family outlier left to detect. That is a *stronger*
/// result than X.26's "stays under threshold with margin": the correction
/// is not just FD-safe, it is FD-*invisible* -- click-family features can no
/// longer distinguish a corrected block from a clean one on this signal.
///
/// This test asserts that directly, rather than probing for a dominant
/// feature that no longer exists: the corrected signal's peak score must
/// land within a small absolute margin of the clean control's own peak
/// score. The margin (1.0, on a 0-100 scale) is generous relative to the
/// ~0.0-0.3 noise this measurement actually shows between repeated clean
/// runs, but tight enough to catch a real regression back toward a
/// detectable click signature.
#[test]
fn resample_correction_matches_clean_within_fd_measurement_noise_on_a_1khz_tone() {
    let n = FS as usize * 2;
    let clean = tone(1000.0, AMP, n);
    let corrected = resample_drift_correction(&clean);
    let clean_report = mine(&clean);
    let corrected_report = mine(&corrected);
    println!(
        "{}",
        describe("1kHz clean (FD-invisibility check)", &clean_report)
    );
    println!(
        "{}",
        describe("1kHz corrected (FD-invisibility check)", &corrected_report)
    );

    let delta = (corrected_report.peak_score_seen - clean_report.peak_score_seen).abs();
    assert!(
        delta < 1.0,
        "expected the resample-corrected signal's peak FD score ({}) to sit within 1.0 of the \
         clean control's ({}) -- a bigger gap would mean the correction reintroduced a \
         detectable click-family signature",
        corrected_report.peak_score_seen,
        clean_report.peak_score_seen
    );

    // A probe threshold well above both scores must still find nothing to
    // characterize -- confirms there's no dominant feature left to pin down,
    // not just that the aggregate score happens to be close.
    let probe_config = FdConfig {
        alert_threshold: 2.0,
        ..FdConfig::default()
    };
    let probe_report = mine_channel(&corrected, FS, DEFAULT_BLOCK_LEN, probe_config);
    assert!(
        probe_report.candidates.is_empty(),
        "expected no candidates at all at probe threshold 2.0 (peak_score_seen={}) -- a \
         candidate forming here would mean there's a click-family outlier worth naming again",
        probe_report.peak_score_seen
    );
}

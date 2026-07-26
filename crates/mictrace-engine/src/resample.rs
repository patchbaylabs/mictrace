//! Catmull-Rom cubic resampling (TODO X.27). Input-drift correction used to
//! remove one sample per correcting tick with a bare `ring.pop()` discard
//! (`mictrace-server::engine_thread::apply_input_drift_correction`'s old
//! behaviour) — a hard splice measured at -28.5 dB THD+N at 1 kHz, dominated
//! by inharmonic sidebands at the ~199 Hz deletion rate rather than harmonic
//! distortion (TODO.md's X.26 entry, which put committed numbers on what a
//! future interpolated replacement had to beat). This module is that
//! replacement's DSP half: the same net sample count is still removed every
//! correcting tick (X.8's latch/rate are unchanged), but by resampling
//! rather than deleting.
//!
//! Lives alongside [`crate::ring::InputDriftCompensator`] — same crate,
//! reusable DSP, dependency-light per this crate's own doc comment — but in
//! its own module rather than inside `ring.rs` itself: `ring.rs` is the one
//! file in this workspace that requires both `make miri` and the opt-in loom
//! suite before it changes (AGENTS.md), because of its hand-rolled lock-free
//! SPSC atomics. This resampler is pure arithmetic over plain slices and
//! touches none of that, so keeping it in its own file keeps those two gates
//! scoped to what they actually need to cover.

/// Catmull-Rom cubic resample: `in_` must have exactly `out.len() + 1`
/// samples; `out` is filled with `out.len()` resampled values covering the
/// same span. This is the "drain `block_len + 1`, keep `block_len`" resample
/// the input-drift corrector needs once per correcting tick
/// (`engine_thread::apply_input_drift_correction`/`tick::EngineTick::
/// run_with`) — removing exactly one sample's worth of time from the block,
/// smoothly, instead of splicing one sample out at a single point.
///
/// **Grid choice, and why it matters more than it looks.** The output grid
/// is `pos(j) = j * in_.len() / out.len()` for `j` in `0..out.len()` — the
/// same 241-in/240-out ratio a from-scratch offline resampler would use
/// (matches `mictrace-server::engine_thread::tests::thdn`'s hand-computed
/// `asrc` reference model exactly). An earlier version of this function used
/// the endpoint-normalized grid `j * (in_.len() - 1) / (out.len() - 1)`
/// instead, reasoning that it made both boundary samples land on exact,
/// unmodified raw input (zero cross-tick state needed) — true, but it also
/// shifts *every interior sample's* interpolation phase by a per-block
/// amount that compounds against the reference model's phase, which cost
/// 5-14 dB of THD+N across the audible range when measured through the real
/// correction path
/// (`engine_thread::tests::thdn::input_drift_resample_thdn_matches_committed_baseline`,
/// TODO.md's X.27 entry) versus the hand-computed reference — a real,
/// measured gap, not a rounding difference. Matching the reference grid
/// exactly closed that gap to within ~0.5 dB at every tested frequency. The
/// cost is that the very last output sample per call (`j = out.len() - 1`)
/// no longer lands exactly at `t = 0`: its `p3` control point would be one
/// index past `in_`'s end, which is not yet available in a live per-tick
/// drain (that sample belongs to *next* tick's not-yet-popped data) — see
/// the bounds-clamping note below for how that's handled safely, and this
/// module's tests for the resulting (tiny, single-sample) deviation from
/// exact ramp reproduction there.
///
/// Every control point access is bounds-clamped rather than trusting the
/// grid math to stay in range: clamped reads only ever happen for the first
/// sample's `p0` (`i - 1 = -1`, where the true weight is exactly zero at
/// `t = 0`, so the clamp changes nothing numerically) and the last sample's
/// `p3` (`i + 2` one past the end, where the weight is *not* zero — this is
/// the one deliberate, small approximation this function makes, trading one
/// sample's worth of extra error per `out.len()`-sample call for never
/// needing a sample this tick hasn't drained yet). No allocation: operates
/// purely over the caller's slices, safe to call from the tick thread once
/// per correcting tick.
pub fn resample_drop_one(in_: &[f32], out: &mut [f32]) {
    let n_out = out.len();
    if n_out == 0 {
        return;
    }
    let last_in = in_.len().saturating_sub(1);
    if n_out == 1 {
        // Degenerate case (only reachable with a pathologically tiny
        // `block_len`, never in production at `DEFAULT_BLOCK_LEN`): nothing
        // to interpolate between, so just take the first sample.
        out[0] = in_.first().copied().unwrap_or(0.0);
        return;
    }

    // Sample `idx`, clamped into `in_`'s valid range — see this function's
    // own doc comment for exactly when this clamp is (and isn't) numerically
    // free.
    let at = |idx: isize| -> f32 {
        let clamped = idx.clamp(0, last_in as isize) as usize;
        in_.get(clamped).copied().unwrap_or(0.0)
    };

    let step = in_.len() as f32 / n_out as f32;
    for (j, o) in out.iter_mut().enumerate() {
        let pos = j as f32 * step;
        // `pos` is always >= 0, so truncation toward zero is floor.
        let i = (pos as isize).min(last_in as isize);
        let t = pos - i as f32;

        let (p0, p1, p2, p3) = (at(i - 1), at(i), at(i + 1), at(i + 2));
        // Catmull-Rom basis in Horner form (matches the reference model in
        // `mictrace-server::engine_thread::tests::thdn`'s `asrc` helper).
        let a0 = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
        let a1 = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
        let a2 = -0.5 * p0 + 0.5 * p2;
        *o = ((a0 * t + a1) * t + a2) * t + p1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_length_matches_the_caller_supplied_slice() {
        let in_: Vec<f32> = (0..241).map(|i| i as f32).collect();
        let mut out = vec![0.0f32; 240];
        resample_drop_one(&in_, &mut out);
        assert_eq!(
            out.len(),
            240,
            "resample must fill exactly the caller's slice"
        );
        // Every sample must have been touched (no leftover zero from a loop
        // that stopped early) — a ramp starting at 0.0 would make a leftover
        // zero look suspiciously like a valid value, so use a nonzero-slope
        // ramp offset from zero instead.
        let in_offset: Vec<f32> = (0..241).map(|i| 10.0 + i as f32).collect();
        let mut out2 = vec![-1.0f32; 240];
        resample_drop_one(&in_offset, &mut out2);
        assert!(
            out2.iter().all(|&s| s >= 10.0),
            "every output sample must have been written"
        );
    }

    /// Catmull-Rom is exact on linear data (the a0/a1 terms algebraically
    /// cancel for any evenly-spaced ramp, for any `t`), so resampling a ramp
    /// must reproduce it exactly at every point whose four control points
    /// are all real (unclamped) samples of that same ramp. That's every
    /// output sample except the very last one (`j = out.len() - 1`), whose
    /// `p3` control point is clamped rather than a real ramp value one
    /// index past `in_`'s end — see this module's doc comment for why. The
    /// last sample is checked separately below, against a *generous*
    /// tolerance (it's approximate by design, not a bug) rather than
    /// dropped from the test entirely.
    #[test]
    fn exact_on_a_linear_ramp() {
        let n_in = 241;
        let n_out = 240;
        let slope = 0.75_f32;
        let intercept = -3.0_f32;
        let in_: Vec<f32> = (0..n_in).map(|i| intercept + slope * i as f32).collect();
        let mut out = vec![0.0f32; n_out];
        resample_drop_one(&in_, &mut out);
        for (j, &s) in out.iter().enumerate().take(n_out - 1) {
            // Expected value at the same continuous position the resampler
            // targets: pos(j) = j * n_in / n_out (this function's own grid).
            let pos = j as f32 * n_in as f32 / n_out as f32;
            let expected = intercept + slope * pos;
            assert!(
                (s - expected).abs() < 1e-3,
                "sample {j}: got {s}, expected {expected} (ramp must be reproduced exactly \
                 away from the clamped last sample)"
            );
        }
        // Last sample: `p3` is clamped to `in_`'s last element instead of
        // the ramp's true (one-past-the-end) continuation, so this is a
        // bounded approximation, not exact — still close, since Catmull-Rom
        // with `t` near 1 weights `p3` lightly.
        let last = out[n_out - 1];
        let true_last_ramp_value = intercept + slope * (n_in - 1) as f32;
        assert!(
            (last - true_last_ramp_value).abs() < 0.5,
            "last sample {last} should stay reasonably close to the ramp's true endpoint \
             {true_last_ramp_value} despite the deliberate clamp there"
        );
    }

    /// A DC (constant) signal is a degenerate ramp with zero slope — no
    /// interpolation artifact should introduce any offset from that
    /// constant, at any point in the output, including the clamped last
    /// sample (clamping a constant signal can only ever reproduce the same
    /// constant, unlike the sloped-ramp case above).
    #[test]
    fn no_dc_offset_introduced() {
        let in_ = vec![0.42f32; 241];
        let mut out = vec![0.0f32; 240];
        resample_drop_one(&in_, &mut out);
        for (j, &s) in out.iter().enumerate() {
            assert!(
                (s - 0.42).abs() < 1e-5,
                "sample {j}: got {s}, expected exactly 0.42 (constant input must stay constant)"
            );
        }
    }

    /// The first output sample must reproduce the first *raw* input sample
    /// exactly (`t = 0` there always, regardless of grid/ratio choice — see
    /// this module's doc comment). The last sample is deliberately *not*
    /// checked here for exactness (see `exact_on_a_linear_ramp`'s doc
    /// comment for why): it's close to, not equal to, the last raw sample
    /// on general (non-ramp) input.
    #[test]
    fn first_sample_passes_through_the_first_raw_sample_unmodified() {
        let in_: Vec<f32> = (0..241).map(|i| (i as f32 * 0.017).sin()).collect();
        let mut out = vec![0.0f32; 240];
        resample_drop_one(&in_, &mut out);
        assert_eq!(
            out[0], in_[0],
            "first output sample must equal the first raw sample exactly"
        );
    }

    #[test]
    fn degenerate_single_output_sample_takes_the_first_input() {
        let in_ = [1.0, 2.0];
        let mut out = [0.0f32; 1];
        resample_drop_one(&in_, &mut out);
        assert_eq!(out[0], 1.0);
    }

    #[test]
    fn empty_output_is_a_no_op() {
        let in_ = [1.0, 2.0, 3.0];
        let mut out: [f32; 0] = [];
        resample_drop_one(&in_, &mut out); // must not panic
    }

    /// Short/malformed `in_` (shorter than `out.len() + 1`, only reachable if
    /// a future caller mis-sizes the drain buffer) must degrade to bounds-
    /// clamped reads rather than panicking — the tick thread can never
    /// tolerate a panic on this path.
    #[test]
    fn undersized_input_clamps_instead_of_panicking() {
        let in_ = [1.0f32, 2.0];
        let mut out = vec![0.0f32; 8];
        resample_drop_one(&in_, &mut out); // must not panic or index out of bounds
    }
}

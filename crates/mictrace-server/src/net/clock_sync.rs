//! Client-side server-clock estimator (spec/03-network-protocol.md §3.5,
//! §3.7's heartbeat cadence; TODO M4.7). **Pure**: no tokio, no I/O, no
//! `std::time::Instant` reads of its own — `net::client_session::run`'s
//! 2 s heartbeat timer feeds it plain microsecond/sample values (when a
//! `Ping` was sent, when its `Pong` arrived, what `server_clock` it carried)
//! and this module only does the RTT/offset arithmetic. Mirrors `net::
//! jitter::JitterBuffer`'s "pure core, tokio glue one layer up" split, and
//! is unit-tested the same way: synthetic exchanges with known ground truth
//! rather than a real clock or a real connection.
//!
//! ## Model (spec/03 §3.5: "EWMA of RTT/2")
//! Each resolved `Ping`/`Pong` exchange gives one RTT sample
//! (`now_local_micros - sent_local_micros`) and one implied reading of the
//! server's sample clock *at the exchange's midpoint* — the usual
//! symmetric-latency assumption (no one-way delay measurement in v1,
//! matching spec/03 §3.5's "no attempt at inter-device audio sync"): the
//! server is assumed to have read `server_clock` at local time
//! `now_local_micros - rtt/2`. [`ClockEstimator`] keeps a single EWMA-
//! blended anchor (a `(local_micros, server_samples)` pair) rather than a
//! bare scalar offset, so [`ClockEstimator::server_clock_now`] can
//! extrapolate forward from it at the connection's `sample_rate` between
//! heartbeats — spec/03 §3.5's whole point: a client renders on the
//! server's sample clock, not on "whenever the last Pong happened to say."

/// EWMA smoothing factor for both the RTT estimate and the server-clock
/// anchor (spec/03 §3.5: "EWMA of RTT/2") — 1/8 is the conventional choice
/// TCP's own RTT estimator popularized (RFC 6298's `SRTT` smoothing),
/// balancing responsiveness to a real link change against chasing every
/// single heartbeat's jitter. The very first sample bypasses this (this
/// module's "fast start") since there's no prior estimate to blend with.
const EWMA_ALPHA: f64 = 1.0 / 8.0;

/// spec/03 §3.7: "3 misses ⇒ client shows reconnecting." This module only
/// tracks the count and exposes [`ClockEstimator::link_lost`] — the actual
/// reconnect flow is TODO M4.8's job.
pub const MISSED_PONG_LINK_LOST_THRESHOLD: u32 = 3;

fn ewma(prev: f64, sample: f64) -> f64 {
    prev + EWMA_ALPHA * (sample - prev)
}

/// [`ClockEstimator::rtt_stats`]'s snapshot — raw last-sample RTT alongside
/// the smoothed estimate, in microseconds (kept as `f64`/`u64` rather than
/// `std::time::Duration` purely so this module never has to round-trip
/// through it internally; callers wanting a `Duration` can build one
/// trivially).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RttStats {
    pub last_rtt_micros: u64,
    pub smoothed_rtt_micros: u64,
}

struct EstimatorState {
    smoothed_rtt_micros: f64,
    last_rtt_micros: f64,
    /// EWMA-blended anchor: at local monotonic time `anchor_local_micros`,
    /// the server's sample clock was (approximately) `anchor_server_samples`.
    /// [`ClockEstimator::server_clock_now`] extrapolates forward from this
    /// pair at `sample_rate` rather than the caller re-deriving "elapsed
    /// since anchor" itself.
    anchor_local_micros: f64,
    anchor_server_samples: f64,
}

/// Estimates "what is the server's sample clock right now" from a stream of
/// Ping/Pong exchanges (spec/03 §3.5). `sample_rate` is passed to each
/// call rather than stored at construction — it comes from `Event::Welcome`,
/// which lands *after* `net::client_session::ClientSession::connect` has
/// already allocated this estimator (same "allocate the handle eagerly,
/// know its real parameters later" shape `client_audio::AudioOut`/
/// `AudioStats` already use) — so there's nothing to default it to before
/// the first real value is known.
#[derive(Default)]
pub struct ClockEstimator {
    /// `None` until the first `Pong` ever lands.
    state: Option<EstimatorState>,
    missed_pongs: u32,
}

impl ClockEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one resolved `Pong`: `sent_local_micros` is this client's own
    /// local monotonic-clock reading when the matching `Command::Ping{t}`
    /// was sent (`t` itself, echoed back unchanged by the server per spec/03
    /// §3.3), `now_local_micros` is the local reading when the `Pong`
    /// arrived, `server_clock` is `Event::Pong::server_clock`, and
    /// `sample_rate` is this connection's negotiated rate (`Event::
    /// Welcome::sample_rate`). Resets the missed-pong counter — a reply
    /// arrived, however late.
    pub fn on_pong(
        &mut self,
        sent_local_micros: u64,
        now_local_micros: u64,
        server_clock: u64,
        sample_rate: u32,
    ) {
        self.missed_pongs = 0;
        if sample_rate == 0 {
            // Audio stopped (spec/03 §3.3): `server_clock` is meaningless,
            // so it is not an estimate sample -- the reply still counts as
            // a heartbeat.
            return;
        }
        let sample_rate = f64::from(sample_rate);
        let rtt_micros = now_local_micros.saturating_sub(sent_local_micros) as f64;
        // spec/03 §3.5's symmetric-latency assumption: the server read its
        // clock at the exchange's midpoint.
        let anchor_local_micros = now_local_micros as f64 - rtt_micros / 2.0;
        let anchor_server_samples = server_clock as f64;

        match &mut self.state {
            None => {
                // Fast start (module doc comment): taken outright, not
                // blended against a nonexistent prior estimate.
                self.state = Some(EstimatorState {
                    smoothed_rtt_micros: rtt_micros,
                    last_rtt_micros: rtt_micros,
                    anchor_local_micros,
                    anchor_server_samples,
                });
            }
            Some(state) => {
                state.last_rtt_micros = rtt_micros;
                state.smoothed_rtt_micros = ewma(state.smoothed_rtt_micros, rtt_micros);
                // Extrapolate the *previous* anchor forward to this
                // exchange's midpoint before blending: both values then mean
                // "the server clock at this same instant," which is what
                // makes an EWMA blend of them meaningful across unevenly
                // spaced heartbeats (blending two anchors from different
                // instants would just be comparing apples to oranges).
                let elapsed_micros = anchor_local_micros - state.anchor_local_micros;
                let extrapolated_prior =
                    state.anchor_server_samples + elapsed_micros * sample_rate / 1_000_000.0;
                state.anchor_server_samples = ewma(extrapolated_prior, anchor_server_samples);
                state.anchor_local_micros = anchor_local_micros;
            }
        }
    }

    /// A `Pong` arrived whose `server_clock` must not be used (audio is
    /// stopped, spec/03 §3.3): resets the missed-pong counter without
    /// touching the clock/RTT estimate.
    pub fn on_heartbeat_ack(&mut self) {
        self.missed_pongs = 0;
    }

    /// A heartbeat's `Ping` went unanswered before the next one fired
    /// (spec/03 §3.7's missed-heartbeat counting). Three in a row ⇒
    /// [`link_lost`](Self::link_lost).
    pub fn on_missed_pong(&mut self) {
        self.missed_pongs = self.missed_pongs.saturating_add(1);
    }

    pub fn link_lost(&self) -> bool {
        self.missed_pongs >= MISSED_PONG_LINK_LOST_THRESHOLD
    }

    /// Extrapolates the server's sample clock at local monotonic time
    /// `local_now_micros` from the latest blended anchor, at `sample_rate`
    /// samples/sec — `None` until at least one `Pong` has ever landed, or if
    /// `sample_rate` is 0 (audio stopped; no rate to extrapolate with).
    /// Clamped at zero (a `local_now_micros` before the anchor, e.g. a
    /// slightly-out-of-order caller, reads as "the earliest known instant"
    /// rather than an underflowed huge value).
    pub fn server_clock_now(&self, local_now_micros: u64, sample_rate: u32) -> Option<u64> {
        let state = self.state.as_ref()?;
        if sample_rate == 0 {
            return None;
        }
        let sample_rate = f64::from(sample_rate);
        let elapsed_micros = local_now_micros as f64 - state.anchor_local_micros;
        let samples = state.anchor_server_samples + elapsed_micros * sample_rate / 1_000_000.0;
        Some(samples.max(0.0).round() as u64)
    }

    /// `None` until at least one `Pong` has landed.
    pub fn rtt_stats(&self) -> Option<RttStats> {
        self.state.as_ref().map(|s| RttStats {
            last_rtt_micros: s.last_rtt_micros.max(0.0) as u64,
            smoothed_rtt_micros: s.smoothed_rtt_micros.max(0.0) as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 48_000;

    #[test]
    fn server_clock_now_is_none_before_any_pong() {
        let estimator = ClockEstimator::new();
        assert_eq!(estimator.server_clock_now(1_000_000, SAMPLE_RATE), None);
        assert_eq!(estimator.rtt_stats(), None);
    }

    /// First-sample fast start: after exactly one `Pong`, the estimate must
    /// be taken outright (the exact single-sample computation), not damped
    /// toward zero by blending against a nonexistent prior anchor.
    #[test]
    fn first_pong_is_a_fast_start_not_damped_by_the_ewma() {
        let mut estimator = ClockEstimator::new();
        // Ping sent at local t=1_000_000us, 20ms (20_000us) round trip,
        // server_clock read at the midpoint (t=1_010_000us) was exactly
        // 500_000 samples.
        estimator.on_pong(1_000_000, 1_020_000, 500_000, SAMPLE_RATE);

        // Right at the anchor instant, the estimate must equal the raw
        // server_clock exactly -- any EWMA damping of the first sample
        // toward a zero-valued prior would show up as a large error here.
        assert_eq!(
            estimator.server_clock_now(1_010_000, SAMPLE_RATE),
            Some(500_000)
        );
        let rtt = estimator.rtt_stats().expect("one sample landed");
        assert_eq!(rtt.last_rtt_micros, 20_000);
        assert_eq!(rtt.smoothed_rtt_micros, 20_000);
    }

    /// Synthetic exchange with a known true offset and symmetric latency:
    /// models the server's sample clock, as a function of the *client's own*
    /// local monotonic timeline, as `server_clock(t) = true_offset +
    /// t * sample_rate / 1e6` -- i.e. the two clocks tick at the same rate,
    /// offset by a fixed amount. With perfectly symmetric one-way latency
    /// (exactly what spec/03 §3.5's model assumes), a single exchange's
    /// estimate should match the model to within a tiny rounding tolerance.
    #[test]
    fn a_single_exchange_with_symmetric_latency_converges_to_the_true_offset() {
        let true_offset_samples: f64 = 2_000_000.0;
        let one_way_latency_micros: f64 = 15_000.0;
        let sent_local: f64 = 3_000_000.0;
        let now_local = sent_local + 2.0 * one_way_latency_micros;
        let server_read_at = sent_local + one_way_latency_micros;
        let server_clock =
            (true_offset_samples + server_read_at * SAMPLE_RATE as f64 / 1_000_000.0) as u64;

        let mut estimator = ClockEstimator::new();
        estimator.on_pong(
            sent_local as u64,
            now_local as u64,
            server_clock,
            SAMPLE_RATE,
        );

        // Check the model at a handful of local times, including ones after
        // the anchor (extrapolation) and not just at the anchor itself.
        for t in [now_local, now_local + 500_000.0, now_local + 2_000_000.0] {
            let expected = (true_offset_samples + t * SAMPLE_RATE as f64 / 1_000_000.0).round();
            let got = estimator
                .server_clock_now(t as u64, SAMPLE_RATE)
                .expect("a pong has landed") as f64;
            assert!(
                (got - expected).abs() < 2.0,
                "at t={t}: expected ~{expected}, got {got}"
            );
        }
    }

    /// Multiple exchanges with a fixed true offset and *no* jitter (constant
    /// symmetric latency each time) must keep tracking that same true
    /// offset, not drift away from it as more samples accumulate.
    #[test]
    fn repeated_clean_exchanges_stay_converged_to_the_true_offset() {
        let true_offset_samples: f64 = 10_000_000.0;
        let one_way_latency_micros: f64 = 8_000.0;
        let mut estimator = ClockEstimator::new();

        let mut sent_local = 0.0_f64;
        for _ in 0..20 {
            let now_local = sent_local + 2.0 * one_way_latency_micros;
            let server_read_at = sent_local + one_way_latency_micros;
            let server_clock =
                (true_offset_samples + server_read_at * SAMPLE_RATE as f64 / 1_000_000.0) as u64;
            estimator.on_pong(
                sent_local as u64,
                now_local as u64,
                server_clock,
                SAMPLE_RATE,
            );
            sent_local += 2_000_000.0; // next heartbeat, 2s later
        }

        let last_now = sent_local - 2_000_000.0 + 2.0 * one_way_latency_micros;
        let expected = (true_offset_samples + last_now * SAMPLE_RATE as f64 / 1_000_000.0).round();
        let got = estimator
            .server_clock_now(last_now as u64, SAMPLE_RATE)
            .unwrap() as f64;
        assert!(
            (got - expected).abs() < 2.0,
            "expected ~{expected}, got {got}"
        );
    }

    /// Jittered RTTs where the forward/return legs are *asymmetric* (spec/03
    /// §3.5's symmetric-latency assumption doesn't perfectly hold — the
    /// realistic case) inject a per-exchange **error** into the raw
    /// single-sample estimate proportional to `(forward - return)`.
    /// Alternating which leg is slower every exchange flips that raw error's
    /// sign every time. Measuring the estimate's *error against the known
    /// model* (rather than the raw estimate itself, which legitimately keeps
    /// climbing every heartbeat as real time passes — that's not jitter,
    /// that's the clock doing its job) isolates the jitter's effect: an
    /// un-smoothed re-estimate would flip between the two full-magnitude
    /// errors every exchange, while the EWMA-blended error must move by only
    /// a fraction of that swing per step.
    #[test]
    fn jittered_asymmetric_latency_is_smoothed_not_swung_wildly() {
        let true_offset_samples: f64 = 5_000_000.0;
        // Same total RTT (60ms) every time -- only which leg is slower
        // alternates -- so this isolates the effect of latency *asymmetry*
        // from RTT magnitude changes.
        let slow_leg = 55_000.0_f64;
        let fast_leg = 5_000.0_f64;
        let mut estimator = ClockEstimator::new();

        // Per-exchange raw error (before any EWMA blending) works out to
        // `(forward - return)/2 * sample_rate/1e6` samples (the gap between
        // the assumed exchange midpoint and the server's true clock-read
        // instant) -- a fresh, un-smoothed re-estimate would show *exactly*
        // this magnitude, flipping sign every exchange.
        let raw_error_magnitude = (slow_leg - fast_leg) / 2.0 * SAMPLE_RATE as f64 / 1_000_000.0;

        let mut sent_local = 0.0_f64;
        let mut previous_error: Option<f64> = None;
        let mut max_error_step = 0.0_f64;
        let mut first_error = None;
        for i in 0..12 {
            let (forward, ret) = if i % 2 == 0 {
                (fast_leg, slow_leg)
            } else {
                (slow_leg, fast_leg)
            };
            let now_local = sent_local + forward + ret;
            let server_read_at = sent_local + forward; // when the server actually read its clock
            let server_clock =
                (true_offset_samples + server_read_at * SAMPLE_RATE as f64 / 1_000_000.0) as u64;
            estimator.on_pong(
                sent_local as u64,
                now_local as u64,
                server_clock,
                SAMPLE_RATE,
            );

            let estimate = estimator
                .server_clock_now(now_local as u64, SAMPLE_RATE)
                .unwrap() as f64;
            let true_value = true_offset_samples + now_local * SAMPLE_RATE as f64 / 1_000_000.0;
            let error = estimate - true_value;
            if first_error.is_none() {
                first_error = Some(error);
            }
            if let Some(prev) = previous_error {
                max_error_step = max_error_step.max((error - prev).abs());
            }
            previous_error = Some(error);
            sent_local += 2_000_000.0; // next heartbeat, 2s later
        }

        // The very first (fast-start) sample is raw, un-smoothed -- its
        // error should be (about) the full single-exchange magnitude.
        assert!(
            (first_error.unwrap().abs() - raw_error_magnitude).abs() < 1.0,
            "expected the first sample's error to be ~{raw_error_magnitude}, got {:?}",
            first_error
        );
        // Every subsequent step's error must move by well under the full
        // "flip between the two signs" swing a raw re-estimate would show
        // (`2 * raw_error_magnitude`) -- proof the EWMA is actually damping
        // consecutive jitter, not just happening to land on small numbers.
        assert!(
            max_error_step < raw_error_magnitude,
            "EWMA should damp consecutive jitter-driven error swings well under a raw flip \
             ({}); got a max per-step error change of {max_error_step}",
            2.0 * raw_error_magnitude
        );
    }

    /// Extrapolation between pongs must advance at exactly `sample_rate`
    /// samples/sec, not drift or stay flat between heartbeats.
    #[test]
    fn extrapolation_between_pongs_advances_at_the_sample_rate() {
        let mut estimator = ClockEstimator::new();
        estimator.on_pong(0, 20_000, 1_000_000, SAMPLE_RATE);

        let anchor_local = 10_000u64; // midpoint of the exchange above
        let a = estimator
            .server_clock_now(anchor_local, SAMPLE_RATE)
            .unwrap();
        let delta_micros = 250_000u64; // 250ms later
        let b = estimator
            .server_clock_now(anchor_local + delta_micros, SAMPLE_RATE)
            .unwrap();

        let expected_delta_samples =
            (delta_micros as f64 * SAMPLE_RATE as f64 / 1_000_000.0).round() as u64;
        assert_eq!(b - a, expected_delta_samples);
    }

    #[test]
    fn missed_pongs_set_link_lost_at_exactly_three_and_a_pong_resets_it() {
        let mut estimator = ClockEstimator::new();
        assert!(!estimator.link_lost());
        estimator.on_missed_pong();
        assert!(!estimator.link_lost());
        estimator.on_missed_pong();
        assert!(
            !estimator.link_lost(),
            "two misses must not yet be link_lost"
        );
        estimator.on_missed_pong();
        assert!(
            estimator.link_lost(),
            "three consecutive misses must be link_lost"
        );

        // A subsequent Pong resets the streak.
        estimator.on_pong(0, 10_000, 100_000, SAMPLE_RATE);
        assert!(!estimator.link_lost());
    }

    #[test]
    fn missed_pong_count_does_not_overflow_past_saturation() {
        let mut estimator = ClockEstimator::new();
        // Reach into the private field directly (same-module test access)
        // rather than looping `u32::MAX` times to get there -- this test
        // only cares that one more miss right at the ceiling doesn't panic.
        estimator.missed_pongs = u32::MAX;
        estimator.on_missed_pong(); // must saturate, not wrap or panic
        assert_eq!(estimator.missed_pongs, u32::MAX);
        assert!(estimator.link_lost());
    }

    /// Audio stopped (spec/03 §3.3): a `Pong` with `sample_rate == 0` still
    /// answers the heartbeat but must not create or move the estimate.
    #[test]
    fn pong_with_zero_sample_rate_clears_misses_but_adds_no_sample() {
        let mut estimator = ClockEstimator::new();
        estimator.on_missed_pong();
        estimator.on_missed_pong();
        estimator.on_pong(1_000, 2_000, 0, 0);
        assert!(!estimator.link_lost());
        assert_eq!(estimator.rtt_stats(), None);
        estimator.on_missed_pong();
        estimator.on_missed_pong();
        assert!(!estimator.link_lost(), "the earlier misses must be cleared");

        // And it does not disturb an existing estimate either.
        estimator.on_pong(1_000_000, 1_020_000, 500_000, SAMPLE_RATE);
        let before = estimator.rtt_stats();
        estimator.on_pong(3_000_000, 3_000_100, 0, 0);
        assert_eq!(estimator.rtt_stats(), before);
    }

    #[test]
    fn heartbeat_ack_resets_misses_without_touching_the_estimate() {
        let mut estimator = ClockEstimator::new();
        for _ in 0..MISSED_PONG_LINK_LOST_THRESHOLD {
            estimator.on_missed_pong();
        }
        assert!(estimator.link_lost());
        estimator.on_heartbeat_ack();
        assert!(!estimator.link_lost());
        assert_eq!(estimator.rtt_stats(), None);
        assert_eq!(estimator.server_clock_now(1_000, SAMPLE_RATE), None);
    }

    #[test]
    fn server_clock_now_is_none_for_a_zero_sample_rate() {
        let mut estimator = ClockEstimator::new();
        estimator.on_pong(1_000_000, 1_020_000, 500_000, SAMPLE_RATE);
        assert!(estimator.server_clock_now(1_010_000, SAMPLE_RATE).is_some());
        assert_eq!(estimator.server_clock_now(1_010_000, 0), None);
    }
}

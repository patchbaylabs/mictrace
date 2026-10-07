//! The parts of the booth theme that are specific to mictrace: everything
//! shared with sidestage/rcpmix (the neutral ladder, MD3 role names, type/
//! shape/elevation scales, [`apply`]) now lives in the `patchbay-ui` crate
//! and is re-exported here (`pub use patchbay_ui::theme::*` below), so every
//! existing `theme::BG_APP`/`theme::PRIMARY`/`theme::apply` call site in this
//! crate keeps resolving unchanged.
//!
//! What's left in this file is what never made sense outside mictrace: the
//! meter/battery/RF colour ramps, the Timeline/Big-LTC/diagnostics chrome
//! literals, and the Settings window's three-role type scale.

pub use patchbay_ui::theme::*;

use egui::Color32;

// ---------------------------------------------------------------------------
// Semantics — state, mictrace-only
// ---------------------------------------------------------------------------

/// A second listen colour for multi-listen members, distinguishable from
/// [`ACCENT`] at a glance without competing with it.
pub const ACCENT_MULTI: Color32 = Color32::from_rgb(56, 196, 156);

/// Fault-detection score — its own hue so an FD sparkline is findable
/// across a full grid without reading a single label.
pub const FD: Color32 = Color32::from_rgb(214, 138, 232);
/// The OSC focus pin (spec/03 §3.8, spec/05 §5.2, TODO M5.15) — "attention"
/// (a show-control tool pointing at this channel), which spec requires be
/// visually distinct from [`ACCENT`]'s "audible" amber so the two are never
/// confusable. A cyan roughly equidistant from [`ACCENT_MULTI`]'s teal and
/// `INFO`'s blue, and clear of [`FD`]'s magenta.
pub const FOCUS_PIN: Color32 = Color32::from_rgb(64, 208, 224);
/// The half-waveform's audio history. Deliberately *not* `OK`: the
/// waveform sits directly under the meter, and painting both the same green
/// made a card read as one tall green mass rather than "level, then
/// history". A cooler, desaturated relative keeps them related without
/// letting the history compete with the live level.
pub const WAVEFORM: Color32 = Color32::from_rgb(92, 170, 158);

/// spec/08 §8.3's `likely_cause` diagnosis badge, for the one cause with no
/// existing role to alias: `mictrace_core::alerts::LikelyCause::Hardware`.
/// Chrome-only (the alerts panel row and the Timeline window's alert-marker
/// tick, `alerts_panel::likely_cause_color`) — never the grid's card tint,
/// which has its own fixed palette in `alerts_panel::AlertTint::rgb`
/// (shared with `channel_card::paint_alert_tint`, out of X.39's scope).
///
/// `LikelyCause::RfLink` doesn't need a new constant: it aliases `INFO`
/// directly, since "the likely cause is an RF problem" is the same concept
/// `INFO`'s "RF, and only RF" already covers, not a different one that
/// happens to want a similar hue (the distinction the `PRIMARY`/`ACCENT`
/// split exists to protect). `LikelyCause::Hardware` has no such existing
/// concept to fold into, so it gets its own token instead of reusing [`FD`]
/// (a sparkline's hue, not a general "something's wrong with the
/// fault-detection pipeline" badge) or `DANGER`/`WARN` (both already mean
/// something more specific than "a diagnosis guessed hardware").
pub const CAUSE_HARDWARE: Color32 = Color32::from_rgb(150, 110, 220);

// ---------------------------------------------------------------------------
// Signal → colour
// ---------------------------------------------------------------------------

/// dBFS the meter's scale bottoms out at (spec's card mock reads "-18.2" as
/// a normal working level, so the useful range is the top 60 dB).
pub const METER_FLOOR_DB: f32 = -60.0;
/// Where the meter turns from `OK` to `WARN` — conventional broadcast
/// headroom marker.
pub const METER_WARN_DB: f32 = -18.0;
/// Where it turns from `WARN` to `DANGER`.
pub const METER_DANGER_DB: f32 = -6.0;

/// `db` as a 0..=1 position along the meter's scale.
pub fn meter_fraction(db: f32) -> f32 {
    ((db - METER_FLOOR_DB) / -METER_FLOOR_DB).clamp(0.0, 1.0)
}

/// The colour of the meter *at* a given scale position — a positional
/// three-zone ramp (green / amber / red), not a colour keyed on the current
/// level.
///
/// The distinction matters. If the whole bar recoloured to red on a peak,
/// judging level would mean reading a colour; with a positional ramp the
/// bar's *length* is the reading and the colour just tells you which zone
/// that length has reached — so a grid of 128 meters can be scanned for
/// "anything in the red" purely peripherally.
pub fn meter_zone_color(db: f32) -> Color32 {
    if db >= METER_DANGER_DB {
        DANGER
    } else if db >= METER_WARN_DB {
        WARN
    } else {
        OK
    }
}

/// Battery percent → colour. Thresholds match `mictrace_core`'s default
/// `battery_min` alert (20%) so the card's colour change and the alert that
/// fires are the same event, never two different ideas of "low".
pub fn battery_color(percent: u8) -> Color32 {
    if percent >= 50 {
        OK
    } else if percent >= 20 {
        WARN
    } else {
        DANGER
    }
}

/// RF dBm → 0..=1 bar height, on the same -120..-20 dBm scale the Timeline
/// window's RF lane uses.
pub fn rf_fraction(dbm: i16) -> f32 {
    ((f32::from(dbm) + 120.0) / 100.0).clamp(0.0, 1.0)
}

// ---------------------------------------------------------------------------
// Diagnostic & legacy chrome — literals centralized from their call sites
// ---------------------------------------------------------------------------
//
// Everything below this line was, until X.39, an `egui::Color32` literal
// sitting inline at its point of use. These screens (the Timeline scrub
// windows, the Big LTC clock, Diagnostics' warning banners, a handful of
// one-off placeholders) predate the grid/MD3 palette and were never brought
// onto it. Deliberately **not** folded into `ACCENT`/`OK`/`WARN`/etc. here —
// these are a visually distinct, more oscilloscope-like register (near-black
// lane backgrounds, saturated trace colours) than either the grid or MD3
// chrome, and equalizing the palettes is a real design decision for whoever
// next touches these screens, not a side effect of just giving the values
// names. So this section is pure centralization: same pixels, one place to
// find them.

/// Generic "this fixed hue, at a caller-supplied opacity" helper — several
/// of the constants below pair a fixed RGB with a per-call alpha (a photo
/// overlay's opacity setting, a selection band's drag-vs-committed state),
/// which needs `r()`/`g()`/`b()` pulled back out of a `Color32` rather than
/// keeping a second, alpha-less literal in sync with it by hand.
pub fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

// --- Card / list placeholders -----------------------------------------

/// `card_photo.rs`'s per-card initials placeholder panel (shown wherever
/// there's no headshot texture yet) — paired with [`with_alpha`] since it
/// fades with the same photo-opacity setting a real headshot would.
pub const PHOTO_PLACEHOLDER_BG: Color32 = Color32::from_rgb(60, 64, 70);
/// The initials text painted over [`PHOTO_PLACEHOLDER_BG`].
pub const PHOTO_PLACEHOLDER_TEXT: Color32 = Color32::from_rgb(220, 222, 226);
/// `app.rs`'s Actor Library row thumbnail — a smaller, separate placeholder
/// tile from the card grid's own ([`PHOTO_PLACEHOLDER_BG`]), not unified
/// with it here for the same "centralize, don't redesign" reason as the
/// rest of this section.
pub const ACTOR_THUMB_PLACEHOLDER_BG: Color32 = Color32::from_gray(48);
/// The initials text painted over [`ACTOR_THUMB_PLACEHOLDER_BG`].
pub const ACTOR_THUMB_PLACEHOLDER_TEXT: Color32 = Color32::from_gray(190);

/// `channel_card.rs`'s dark halo behind the mic-check pip, so the pip
/// itself survives landing on a bright patch of headshot.
/// The card pip for a mic that hasn't been checked yet — orange, kept apart
/// from `OK` (checked) and `WARN` (attention) so the three read at a glance.
pub const MIC_CHECK_PIP_UNCHECKED: Color32 = Color32::from_rgb(240, 120, 20);
pub const MIC_CHECK_PIP_ATTENTION: Color32 = Color32::from_rgb(230, 50, 50);
pub const MIC_CHECK_PIP_HALO: Color32 = Color32::from_black_alpha(140);

/// `groups_panel.rs`'s ring around the currently-selected swatch in the
/// group colour picker — white reads against any swatch hue, unlike a
/// single fixed accent that would vanish against a similarly-hued swatch.
pub const SWATCH_SELECTED_RING: Color32 = Color32::WHITE;

/// Diagnostics' input-ring-occupancy sparkline trace.
pub const OCCUPANCY_SPARKLINE: Color32 = Color32::from_rgb(90, 170, 250);

// --- Alert card tints (`alerts_panel::AlertTint`) -----------------------
//
// spec/05 §5.2: "peak = red flash, FD = amber, silence = blue-grey" — the
// whole-card tint, a different palette from the grid's own semantic
// `DANGER`/`WARN`/`FD` tokens by design; `AlertTint::rgb` pulls these back
// out as a plain `(u8, u8, u8)` tuple — its own doc comment explains why it
// stays `Color32`-free at that API boundary.

pub const ALERT_TINT_PEAK: Color32 = Color32::from_rgb(214, 64, 64);
pub const ALERT_TINT_FD: Color32 = Color32::from_rgb(224, 168, 48);
pub const ALERT_TINT_SILENCE: Color32 = Color32::from_rgb(108, 128, 150);

// --- Mic Check overlay (`mic_check_view.rs`) ----------------------------

/// Checked = the same green as the meter bars *in spirit*, not literally
/// `OK` — this was hand-picked separately and the two have drifted;
/// centralized as-is rather than quietly re-pointed at `OK`, which would
/// change how this screen actually renders.
pub const MIC_CHECK_CHECKED: Color32 = Color32::from_rgb(46, 139, 60);
pub const MIC_CHECK_UNCHECKED: Color32 = Color32::from_gray(70);
/// Same caveat as [`MIC_CHECK_CHECKED`]: a separate red, not an alias
/// of `DANGER`.
pub const MIC_CHECK_ATTENTION: Color32 = Color32::from_rgb(200, 40, 40);
/// The "!" attention corner button's idle fill (armed fill reuses
/// [`AMBER_ADVISORY`] below — same literal the code already used inline).
pub const MIC_CHECK_ATTN_IDLE: Color32 = Color32::from_gray(50);
/// Painted directly on a saturated state-colour tile (the card's own fill,
/// or the attention badge): the card label, the keyboard-focus ring, and
/// the "!" glyph all use plain white so they read on every tile colour.
pub const MIC_CHECK_ON_TILE: Color32 = Color32::WHITE;

// --- Diagnostics / chrome banners, Timeline & Big LTC windows -----------
//
// One shared amber and one shared green, reused across every diagnostic
// screen below (the app's warning-banner colour, its "things are live/
// locked" colour) — plus each window's own palette.

/// The advisory-warning amber used throughout Diagnostics' banners
/// (low-memory, desync, mDNS failure, drift-correcting, output errors),
/// the Timeline window's FD trace/threshold/label and REPLAY readout, and
/// the Big LTC window's Freewheel state.
pub const AMBER_ADVISORY: Color32 = Color32::from_rgb(255, 179, 0);
/// "Live"/"locked" green shared by the Timeline window's LIVE readout and
/// the Big LTC window's LOCK state.
pub const LIVE_GREEN: Color32 = Color32::from_rgb(46, 200, 87);
/// Blocking/fatal errors (audio failed to start, show file failed to load,
/// disconnected) — deliberately brighter and more saturated than `DANGER`,
/// which the grid uses for a per-channel condition an operator works around
/// mid-show; these banners mean the app itself can't proceed.
pub const FATAL_ERROR: Color32 = Color32::RED;

/// The Timeline scrub-plot's level lane background — shared between
/// `show_waveform_windows` (server mode) and `show_network_waveform_window`
/// (client mode), which paint the identical lane twice for the two data
/// sources (spec/05 §5.2's client-mode parity rule).
pub const TIMELINE_LEVEL_LANE_BG: Color32 = Color32::from_gray(20);
/// The FD lane's and RF lane's background — one step darker than
/// [`TIMELINE_LEVEL_LANE_BG`] in the original literals; kept distinct
/// rather than unified since that's the difference actually on screen
/// today.
pub const TIMELINE_SUBLANE_BG: Color32 = Color32::from_gray(18);
/// The level lane's bipolar waveform trace.
pub const TIMELINE_WAVEFORM_TRACE: Color32 = Color32::from_rgb(120, 200, 140);
/// The level lane's center baseline.
pub const TIMELINE_MIDLINE: Color32 = Color32::from_gray(60);
/// Painted directly over a Timeline lane's near-black background: the
/// playhead cursor line and the crosshair readout's label text.
pub const TIMELINE_ON_DARK: Color32 = Color32::WHITE;
/// Marked-event ("Mark as fault") tick, on both the level lane and the FD
/// lane.
pub const TIMELINE_FAULT_MARKER: Color32 = Color32::from_rgb(90, 180, 255);
/// Base hue for the drag-select band, both in progress and once committed
/// — only the alpha differs (see [`TIMELINE_SELECTION_DRAG_ALPHA`]/
/// [`TIMELINE_SELECTION_COMMITTED_ALPHA`]), paired via [`with_alpha`].
pub const TIMELINE_SELECTION_RGB: Color32 = Color32::from_rgb(120, 170, 255);
/// A drag still in progress reads more strongly than the band left behind
/// once it's released — see [`TIMELINE_SELECTION_COMMITTED_ALPHA`].
pub const TIMELINE_SELECTION_DRAG_ALPHA: u8 = 60;
/// The band's resting opacity once a drag has committed to a selection.
pub const TIMELINE_SELECTION_COMMITTED_ALPHA: u8 = 35;
/// The hover crosshair's vertical line.
pub const TIMELINE_CROSSHAIR_LINE: Color32 = Color32::from_gray(160);
/// The crosshair readout's label background (text itself is
/// [`TIMELINE_ON_DARK`]).
pub const TIMELINE_CROSSHAIR_LABEL_BG: Color32 = Color32::from_black_alpha(200);
/// Repeated-every-lane axis labels: the RF lane's "-20"/"-120" and the FD
/// lane's "100"/"0" scale ends.
pub const TIMELINE_LANE_LABEL: Color32 = Color32::from_gray(150);
/// A lane's internal scale gridline (the RF lane's -70 dBm mid-scale rule) —
/// deliberately barely above [`TIMELINE_SUBLANE_BG`]: it exists to let the
/// eye judge a trace's height, not to be read itself.
pub const TIMELINE_LANE_GRID: Color32 = Color32::from_gray(38);
/// The "Mark as fault" form's warning when the drag-selected range has aged
/// out of the replay ring and can no longer embed audio.
pub const TIMELINE_STALE_SELECTION_WARNING: Color32 = Color32::from_rgb(220, 80, 80);

/// The RF lane's antenna-A trace.
pub const RF_TRACE_A: Color32 = Color32::from_rgb(120, 200, 255);
/// Antenna B: same hue as [`RF_TRACE_A`], dimmer (design note: "B same hue
/// dimmer") — but only dim enough to still read as a line on
/// [`TIMELINE_SUBLANE_BG`], since B is the one that usually dips first.
pub const RF_TRACE_B: Color32 = Color32::from_rgb(86, 138, 186);

/// The RF lane's quality ribbon: a solid band along the bottom of the lane,
/// stepped by the receiver's raw 0..=5 quality reading
/// (`TelemetrySample::quality`).
///
/// Deliberately *problem-forward* rather than the plain dark→bright-green
/// ramp this used to be: a healthy 5/5 now reads as a quiet band and only
/// degradation gains visual weight. The old ramp put maximum brightness on
/// the everything-is-fine case, so a lane full of good telemetry was a wall
/// of green that both buried the A/B traces drawn over it and trained the
/// eye to ignore the one colour that should mean "look here".
///
/// Out-of-range values clamp rather than panic, same "never a fake reading,
/// but never a crash either" contract this lane's own caller documents.
pub fn rf_quality_color(quality: u8) -> Color32 {
    match quality.min(5) {
        5 => mix(TIMELINE_SUBLANE_BG, OK, 35),
        4 => mix(TIMELINE_SUBLANE_BG, OK, 65),
        3 => mix(TIMELINE_SUBLANE_BG, WARN, 65),
        2 => mix(TIMELINE_SUBLANE_BG, ACCENT, 85),
        _ => DANGER,
    }
}

/// The Big LTC Window's own background (spec/05 §5.5) — plain black, not
/// `BG_APP`: the seven-segment digits are the whole point of this window
/// and want maximum contrast, the same reasoning a broadcast countdown
/// clock is lit on black rather than dark grey.
pub const LTC_WINDOW_BG: Color32 = Color32::BLACK;
/// The fps/DF readout in the LTC window's control row.
pub const LTC_FPS_LABEL: Color32 = Color32::GRAY;
/// "NO LTC SIGNAL".
pub const LTC_NO_SIGNAL_LABEL: Color32 = Color32::from_rgb(120, 120, 120);
/// Seven-segment on/off colours per lock state — dimmed lit/unlit pair for
/// each of the three states (spec/05 §5.5: "freewheel shows dimmed
/// digits").
pub const LTC_SEG_NO_SIGNAL_ON: Color32 = Color32::from_rgb(60, 60, 60);
pub const LTC_SEG_NO_SIGNAL_OFF: Color32 = Color32::from_rgb(18, 18, 18);
pub const LTC_SEG_LOCKED_ON: Color32 = Color32::from_rgb(255, 140, 0);
pub const LTC_SEG_LOCKED_OFF: Color32 = Color32::from_rgb(40, 26, 10);
pub const LTC_SEG_FREEWHEEL_ON: Color32 = Color32::from_rgb(140, 90, 20);
pub const LTC_SEG_FREEWHEEL_OFF: Color32 = Color32::from_rgb(30, 22, 10);

// ---------------------------------------------------------------------------
// The three-role type scale
// ---------------------------------------------------------------------------
//
// The full MD3 scale gives a screen more sizes than it has jobs. Settings
// only ever does three things with type: name a section, label or state a
// value, and explain one underneath. Anything past those three reads as
// variance rather than hierarchy — the Settings window used to carry four
// sizes (22/16/14/11), the 22 belonging to exactly one string (Network's
// pairing code).
//
// **Scoped to the Settings window for now**, pending a decision on whether
// the whole app moves to it — hence a function a call site opts into rather
// than a change to `apply()`. The channel grid in particular is not
// obviously a fit: its readouts are sized by how far across a booth they
// have to be legible, which is a different constraint from hierarchy.

/// Section titles — [`md3::section_heading`](crate::md3)'s size, which is
/// what every Settings section body uses to head a group.
pub const SETTINGS_HEADING_SIZE: f32 = TITLE_MEDIUM_SIZE;
/// Everything that is a control, a label on one, or a value in one: the
/// default for any widget that doesn't ask for something else.
pub const SETTINGS_BODY_SIZE: f32 = BODY_MEDIUM_SIZE;
/// The explanatory line under a control — `ui.small()`'s size. Deliberately
/// a wide step below body: a comment that reads as nearly-body just adds
/// weight to a screen the operator is scanning, rather than receding.
pub const SETTINGS_COMMENT_SIZE: f32 = LABEL_SMALL_SIZE;

/// Collapses `style`'s five `TextStyle` roles onto the three sizes above,
/// so nothing rendered under it can land off-scale — including a call site
/// that asks for `TextStyle::Heading` directly (Network's pairing code),
/// which lands on the heading role instead of the app-wide 22.
///
/// Applied per-`Ui` by the Settings window's two panels rather than to the
/// `Context`: a deferred viewport shares one `egui::Context` with the main
/// window, so a context-level change here would silently resize the channel
/// grid too.
pub fn settings_type_scale(style: &mut egui::Style) {
    for (role, font) in [
        (egui::TextStyle::Heading, text(SETTINGS_HEADING_SIZE)),
        (egui::TextStyle::Body, text(SETTINGS_BODY_SIZE)),
        (egui::TextStyle::Button, text(SETTINGS_BODY_SIZE)),
        (egui::TextStyle::Monospace, mono(SETTINGS_BODY_SIZE)),
        (egui::TextStyle::Small, text(SETTINGS_COMMENT_SIZE)),
    ] {
        style.text_styles.insert(role, font);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Relative luminance per WCAG 2.x.
    fn luminance(c: Color32) -> f64 {
        let ch = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        let (hi, lo) = if x > y { (x, y) } else { (y, x) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// Every state colour has to be distinguishable from the card it sits
    /// on — a 3:1 floor is WCAG's own bar for non-text graphics, and these
    /// *are* the graphics (an FD sparkline, a hardware-cause badge, a
    /// multi-listen ring).
    #[test]
    fn state_colors_clear_the_non_text_contrast_floor() {
        for (name, color) in [
            ("fd", FD),
            ("accent_multi", ACCENT_MULTI),
            ("cause_hardware", CAUSE_HARDWARE),
        ] {
            let ratio = contrast(color, BG_CARD);
            assert!(ratio >= 3.0, "{name} vs card is only {ratio:.2}:1");
        }
    }

    /// [`CAUSE_HARDWARE`]'s own doc comment explains why it isn't just
    /// [`FD`] reused: an FD sparkline's hue has to mean only "this is an FD
    /// score" for it to stay findable across a full grid. If the two ever
    /// drifted close enough to read as the same colour, a Timeline alert
    /// marker tinted for "likely cause: hardware" sitting next to an FD
    /// sparkline would undermine exactly that.
    #[test]
    fn hardware_cause_badge_is_distinct_from_the_fd_sparkline_hue() {
        let d = (i32::from(CAUSE_HARDWARE.r()) - i32::from(FD.r())).abs()
            + (i32::from(CAUSE_HARDWARE.g()) - i32::from(FD.g())).abs()
            + (i32::from(CAUSE_HARDWARE.b()) - i32::from(FD.b())).abs();
        assert!(d >= 60, "cause_hardware and fd differ by only {d}");
    }

    #[test]
    fn meter_fraction_spans_the_floor_to_zero_dbfs() {
        assert_eq!(meter_fraction(-120.0), 0.0);
        assert_eq!(meter_fraction(METER_FLOOR_DB), 0.0);
        assert_eq!(meter_fraction(-30.0), 0.5);
        assert_eq!(meter_fraction(0.0), 1.0);
        assert_eq!(meter_fraction(6.0), 1.0);
    }

    #[test]
    fn meter_zones_switch_at_the_documented_thresholds() {
        assert_eq!(meter_zone_color(-40.0), OK);
        assert_eq!(meter_zone_color(METER_WARN_DB), WARN);
        assert_eq!(meter_zone_color(-10.0), WARN);
        assert_eq!(meter_zone_color(METER_DANGER_DB), DANGER);
        assert_eq!(meter_zone_color(0.0), DANGER);
    }

    #[test]
    fn battery_color_matches_the_default_low_battery_alert_threshold() {
        assert_eq!(battery_color(100), OK);
        assert_eq!(battery_color(50), OK);
        assert_eq!(battery_color(49), WARN);
        assert_eq!(battery_color(20), WARN);
        assert_eq!(battery_color(19), DANGER);
        assert_eq!(battery_color(0), DANGER);
    }

    #[test]
    fn rf_fraction_spans_the_timeline_lanes_scale() {
        assert_eq!(rf_fraction(-120), 0.0);
        assert_eq!(rf_fraction(-70), 0.5);
        assert_eq!(rf_fraction(-20), 1.0);
        assert_eq!(rf_fraction(0), 1.0);
    }

    /// Three jobs, three sizes. The point of [`settings_type_scale`] is the
    /// *count*, so that's what's asserted: a sixth role, or a fourth size
    /// slipped into the table, fails here rather than in a screenshot
    /// nobody takes.
    #[test]
    fn the_settings_type_scale_offers_exactly_three_sizes() {
        let mut style = egui::Style::default();
        settings_type_scale(&mut style);
        let sizes: std::collections::BTreeSet<u32> = style
            .text_styles
            .values()
            .map(|font| font.size.to_bits())
            .collect();
        assert_eq!(
            sizes.len(),
            3,
            "settings type scale renders {} distinct sizes",
            sizes.len()
        );
        // `md3::section_heading` sets its own `FontId` rather than reading
        // `TextStyle::Heading`, so it would happily drift off the scale it
        // is supposed to *be*.
        assert_eq!(title_medium().size, SETTINGS_HEADING_SIZE);
    }
}

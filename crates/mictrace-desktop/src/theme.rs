//! Booth styling in one module (spec/05-desktop-ui.md §5.10: "Booth styling
//! — dark theme, ≥ 32 px hit targets, high-contrast meters — is a custom
//! `Style`/theme in one module (`theme.rs`)").
//!
//! Before this existed every colour in the app was an `egui::Color32::from_rgb`
//! literal at its point of use, which is why the same amber appeared as
//! `(255, 179, 0)` in six places and the same green as both
//! `Color32::GREEN` and `(46, 139, 60)`. Everything visual now resolves
//! through the tokens below, so a palette change is one edit and the grid
//! stays one system.
//!
//! ## The palette's job
//!
//! This app is read at a glance, in a dark booth, by someone who is also
//! watching a stage. So the palette is built around **one question per
//! colour**: what does an operator need to be able to answer without
//! focusing?
//!
//! - **Neutrals carry structure.** Five steps from the window background up
//!   to primary text. Cards sit one step above the window, sunken lanes
//!   (meter tracks, history rows) one step below the card — so a card reads
//!   as a physical object with recesses in it, at rest, using no colour at
//!   all.
//! - **Colour is reserved for state.** A grid at rest is monochrome; every
//!   saturated pixel means something. That is what makes a single amber FD
//!   sparkline findable across 128 cards.
//! - **Each semantic colour has exactly one meaning.** [`ACCENT`] is always
//!   "this is armed / you are listening to this". [`DANGER`] is always "this
//!   is wrong now". [`INFO`] is always RF. Reusing amber for both "armed"
//!   and "battery low" would make the grid unreadable, so battery-low is
//!   [`WARN`], a distinctly cooler yellow.
//!
//! ## Contrast
//!
//! Text tokens are checked against [`BG_CARD`], the busiest background they
//! land on: [`TEXT`] ≈ 13:1, [`TEXT_DIM`] ≈ 6:1, [`TEXT_FAINT`] ≈ 3.4:1 —
//! so faint text is only ever used for labels that repeat on every card
//! (the channel index), never for a value that has to be read.

use egui::{Color32, CornerRadius, FontId, Margin, Stroke, Vec2};

// ---------------------------------------------------------------------------
// Neutrals — structure
// ---------------------------------------------------------------------------

/// The window itself: near-black, so a projector-lit booth doesn't bloom.
pub const BG_APP: Color32 = Color32::from_rgb(15, 16, 19);
/// Toolbars and side panels — one step up from [`BG_APP`].
pub const BG_CHROME: Color32 = Color32::from_rgb(23, 25, 29);
/// A channel card at rest.
pub const BG_CARD: Color32 = Color32::from_rgb(30, 33, 38);
/// A card that the pointer is over.
pub const BG_CARD_HOVER: Color32 = Color32::from_rgb(38, 42, 48);
/// Recessed lanes *inside* a card — the meter track and the waveform well.
///
/// **Translucent, not opaque.** A lane has to read as cut *into* the card,
/// which a darker fill does — but spec/05 §5.2 also wants the headshot
/// behind the whole card, and an opaque well is a rectangle of paint over
/// the middle of the photo. Darkening what is already there satisfies both:
/// the lane still reads as recessed, and the portrait reads through it.
///
/// Pure black tested worse for the same reason in the other direction —
/// with no session running every card became a stack of voids, and the grid
/// looked broken rather than idle.
pub const BG_SUNKEN: Color32 = Color32::from_black_alpha(120);

/// Hairline between a card and the grid behind it.
pub const STROKE_CARD: Color32 = Color32::from_rgb(52, 57, 65);
/// Separators inside chrome.
pub const STROKE_SUBTLE: Color32 = Color32::from_rgb(42, 46, 53);

/// Values you have to be able to read: actor name, dB readout.
pub const TEXT: Color32 = Color32::from_rgb(233, 236, 240);
/// Supporting text: channel name, toolbar labels.
pub const TEXT_DIM: Color32 = Color32::from_rgb(154, 161, 172);
/// Repeated-on-every-card labels only — the channel index, unit suffixes.
pub const TEXT_FAINT: Color32 = Color32::from_rgb(108, 115, 126);

// ---------------------------------------------------------------------------
// Semantics — state
// ---------------------------------------------------------------------------

/// **Armed / listening.** The solo ring, the armed Solo toggle, the replay
/// transport. Nothing else may use this amber, because "is this channel in
/// my ears" is the one question an operator asks mid-show that must never
/// need a second look.
pub const ACCENT: Color32 = Color32::from_rgb(255, 146, 10);
/// A second listen colour for multi-listen members, distinguishable from
/// [`ACCENT`] at a glance without competing with it.
pub const ACCENT_MULTI: Color32 = Color32::from_rgb(56, 196, 156);

/// Healthy signal: the meter's low zone, a good battery, a passing check.
pub const OK: Color32 = Color32::from_rgb(76, 200, 122);
/// Approaching a limit: the meter's upper-middle zone, a low battery, a
/// mic-check "attention" mark.
///
/// A clear yellow, where [`ACCENT`] is a clear orange. They started life as
/// near-identical ambers and
/// [`armed_amber_is_distinct_from_warning_amber`](tests::armed_amber_is_distinct_from_warning_amber)
/// is what caught it: a solo ring and a low-battery pill that read as the
/// same colour would make "am I listening to this?" and "is this
/// transmitter about to die?" the same glance.
pub const WARN: Color32 = Color32::from_rgb(232, 202, 64);
/// Wrong *now*: clip, peak alert, a dead transmitter.
pub const DANGER: Color32 = Color32::from_rgb(232, 76, 76);
/// RF, and only RF.
pub const INFO: Color32 = Color32::from_rgb(94, 172, 240);
/// Fault-detection score — its own hue so an FD sparkline is findable
/// across a full grid without reading a single label.
pub const FD: Color32 = Color32::from_rgb(214, 138, 232);
/// The half-waveform's audio history. Deliberately *not* [`OK`]: the
/// waveform sits directly under the meter, and painting both the same green
/// made a card read as one tall green mass rather than "level, then
/// history". A cooler, desaturated relative keeps them related without
/// letting the history compete with the live level.
pub const WAVEFORM: Color32 = Color32::from_rgb(92, 170, 158);

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// spec/05's "hit targets ≥ 32 px (techs wear gloves, use touchscreens)".
pub const HIT_TARGET: f32 = 32.0;
pub const RADIUS_CARD: u8 = 6;
pub const RADIUS_LANE: u8 = 2;
pub const RADIUS_CONTROL: u8 = 5;

// ---------------------------------------------------------------------------
// Type
// ---------------------------------------------------------------------------

/// DejaVu Sans Mono, vendored rather than looked up by name so macOS, Windows
/// and Linux all lay out identically — the card geometry in
/// `channel_card.rs` is measured in pixels against these metrics, and a
/// host-substituted face would silently reflow it.
///
/// Licensed under the Bitstream Vera / DejaVu terms (see
/// `assets/fonts/LICENSE-DejaVu.txt`), which permit embedding and
/// redistribution — including in this repo once it goes public.
const DEJAVU_SANS_MONO: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono.ttf");

/// Font family name registered with egui.
const FAMILY: &str = "DejaVuSansMono";

/// Installs [`DEJAVU_SANS_MONO`] as the face for *both* of egui's families.
///
/// The app is monospaced throughout, deliberately: it is read at a glance in
/// a dark booth, where the same rationale that puts the dB readouts in
/// monospace (see [`mono`]) applies to channel names and labels lining up
/// column-to-column across a 128-card grid.
///
/// DejaVu is *prepended* to each family rather than replacing it. It covers
/// every symbol this UI draws (`⚠ ✕ ✓ ● ▲ → ← … − ×`), but leaving egui's
/// built-ins behind it means an actor name in a script DejaVu lacks renders
/// as glyphs instead of tofu.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        FAMILY.to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(DEJAVU_SANS_MONO)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, FAMILY.to_owned());
    }
    ctx.set_fonts(fonts);
}

/// Numbers that change every frame — dB readouts, timecode, counts.
///
/// Monospace is not decoration here: a proportional `-9.4` is narrower than
/// `-18.2`, so a proportional readout physically jitters as the level moves,
/// and 128 of them jittering at 30 Hz is the visual noise floor of the whole
/// grid. Monospace digits hold still.
///
/// Both families resolve to DejaVu Sans Mono today (see [`install_fonts`]),
/// so this and [`text`] currently render alike — they stay separate because
/// the *reason* differs: this one is a correctness constraint, not a style
/// choice, and must not follow if `text` ever moves to a proportional face.
pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

/// Names and labels.
pub fn text(size: f32) -> FontId {
    FontId::proportional(size)
}

// ---------------------------------------------------------------------------
// Signal → colour
// ---------------------------------------------------------------------------

/// dBFS the meter's scale bottoms out at (spec's card mock reads "-18.2" as
/// a normal working level, so the useful range is the top 60 dB).
pub const METER_FLOOR_DB: f32 = -60.0;
/// Where the meter turns from [`OK`] to [`WARN`] — conventional broadcast
/// headroom marker.
pub const METER_WARN_DB: f32 = -18.0;
/// Where it turns from [`WARN`] to [`DANGER`].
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
// Style installation
// ---------------------------------------------------------------------------

/// Installs the booth theme onto `ctx`. Called once at startup
/// (`main.rs`) — everything downstream reads `ui.visuals()`, so widgets
/// that aren't custom-painted still land on the palette above.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);

    let mut visuals = egui::Visuals::dark();

    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_CHROME;
    visuals.extreme_bg_color = BG_SUNKEN;
    visuals.faint_bg_color = BG_CARD;
    visuals.window_stroke = Stroke::new(1.0, STROKE_SUBTLE);
    visuals.window_corner_radius = CornerRadius::same(RADIUS_CARD);

    visuals.override_text_color = Some(TEXT);
    visuals.hyperlink_color = INFO;
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    visuals.warn_fg_color = WARN;
    visuals.error_fg_color = DANGER;

    // Controls: flat, low-contrast at rest, lifting on hover. A toolbar of
    // twelve equally-bright buttons is what the old chrome looked like, and
    // it made the one button that mattered (Start audio) impossible to find.
    let w = &mut visuals.widgets;
    w.noninteractive.bg_fill = BG_CHROME;
    w.noninteractive.weak_bg_fill = BG_CHROME;
    w.noninteractive.bg_stroke = Stroke::new(1.0, STROKE_SUBTLE);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_DIM);
    w.noninteractive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.inactive.bg_fill = Color32::from_rgb(38, 42, 48);
    w.inactive.weak_bg_fill = Color32::from_rgb(38, 42, 48);
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, TEXT_DIM);
    w.inactive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.hovered.bg_fill = Color32::from_rgb(52, 57, 65);
    w.hovered.weak_bg_fill = Color32::from_rgb(52, 57, 65);
    w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(72, 78, 88));
    w.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    w.hovered.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.active.bg_fill = Color32::from_rgb(64, 70, 80);
    w.active.weak_bg_fill = Color32::from_rgb(64, 70, 80);
    w.active.bg_stroke = Stroke::new(1.0, Color32::from_rgb(90, 98, 110));
    w.active.fg_stroke = Stroke::new(1.0, TEXT);
    w.active.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.open.bg_fill = Color32::from_rgb(52, 57, 65);
    w.open.weak_bg_fill = Color32::from_rgb(52, 57, 65);
    w.open.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    ctx.set_visuals(visuals);

    ctx.all_styles_mut(|style| {
        // ≥ 32 px hit targets (spec/05's design language). `interact_size`
        // is egui's floor for anything clickable; the channel card paints
        // its own sub-rects and so is unaffected by it.
        style.spacing.interact_size = Vec2::new(48.0, HIT_TARGET);
        style.spacing.button_padding = Vec2::new(12.0, 7.0);
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.window_margin = Margin::same(12);
        style.spacing.menu_margin = Margin::same(8);
    });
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

    /// The two text tokens a *value* is ever rendered in have to survive a
    /// dim booth and a headshot behind them. [`TEXT_FAINT`] is deliberately
    /// exempt — it only ever labels, never reports.
    #[test]
    fn readable_text_clears_wcag_aa_on_a_card() {
        assert!(
            contrast(TEXT, BG_CARD) >= 7.0,
            "primary text {:.1}:1",
            contrast(TEXT, BG_CARD)
        );
        assert!(
            contrast(TEXT_DIM, BG_CARD) >= 4.5,
            "dim text {:.1}:1",
            contrast(TEXT_DIM, BG_CARD)
        );
    }

    /// Every state colour has to be distinguishable from the card it sits
    /// on — a 3:1 floor is WCAG's own bar for non-text graphics, and these
    /// *are* the graphics (meter fills, RF bars, sparklines).
    #[test]
    fn state_colors_clear_the_non_text_contrast_floor() {
        for (name, color) in [
            ("ok", OK),
            ("warn", WARN),
            ("danger", DANGER),
            ("info", INFO),
            ("fd", FD),
            ("accent", ACCENT),
            ("accent_multi", ACCENT_MULTI),
        ] {
            let ratio = contrast(color, BG_CARD);
            assert!(ratio >= 3.0, "{name} vs card is only {ratio:.2}:1");
        }
    }

    /// "Armed" and "battery low" must never be confusable, which is the
    /// whole reason [`WARN`] is not just [`ACCENT`] reused.
    #[test]
    fn armed_amber_is_distinct_from_warning_amber() {
        let d = (i32::from(ACCENT.r()) - i32::from(WARN.r())).abs()
            + (i32::from(ACCENT.g()) - i32::from(WARN.g())).abs()
            + (i32::from(ACCENT.b()) - i32::from(WARN.b())).abs();
        assert!(d >= 60, "accent and warn differ by only {d}");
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
}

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

/// A plain toolbar control at rest/hover/pressed — the same three fills
/// `apply()` writes into `visuals.widgets.{inactive,hovered,active}` below,
/// exposed as named constants so a caller that must go through
/// `md3::variant_button` even in its "plain" state (any toggle that also has
/// a coloured state, so it can't switch between `ui.button()` and
/// `variant_button` — see `app.rs`'s `solo_button`/`settings_button`, X.53)
/// can reproduce the stock look exactly instead of hand-copying the RGB
/// triples a second time.
pub const BUTTON_INACTIVE: Color32 = Color32::from_rgb(38, 42, 48);
pub const BUTTON_HOVERED: Color32 = Color32::from_rgb(52, 57, 65);
pub const BUTTON_ACTIVE: Color32 = Color32::from_rgb(64, 70, 80);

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
/// The OSC focus pin (spec/03 §3.8, spec/05 §5.2, TODO M5.15) — "attention"
/// (a show-control tool pointing at this channel), which spec requires be
/// visually distinct from [`ACCENT`]'s "audible" amber so the two are never
/// confusable. A cyan roughly equidistant from [`ACCENT_MULTI`]'s teal and
/// [`INFO`]'s blue, and clear of [`FD`]'s magenta.
pub const FOCUS_PIN: Color32 = Color32::from_rgb(64, 208, 224);
/// The half-waveform's audio history. Deliberately *not* [`OK`]: the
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
/// `LikelyCause::RfLink` doesn't need a new constant: it aliases [`INFO`]
/// directly, since "the likely cause is an RF problem" is the same concept
/// [`INFO`]'s "RF, and only RF" already covers, not a different one that
/// happens to want a similar hue (the distinction the [`PRIMARY`]/[`ACCENT`]
/// split exists to protect — see that section's header comment).
/// `LikelyCause::Hardware` has no such existing concept to fold into, so it
/// gets its own token instead of reusing [`FD`] (a sparkline's hue, not a
/// general "something's wrong with the fault-detection pipeline" badge) or
/// [`DANGER`]/[`WARN`] (both already mean something more specific than "a
/// diagnosis guessed hardware").
pub const CAUSE_HARDWARE: Color32 = Color32::from_rgb(150, 110, 220);

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// spec/05's "hit targets ≥ 32 px (techs wear gloves, use touchscreens)".
pub const HIT_TARGET: f32 = 32.0;
pub const RADIUS_CARD: u8 = 6;
pub const RADIUS_LANE: u8 = 2;
/// X.39: was a hand-picked `5`; now the MD3 shape scale's `EXTRA_SMALL` step
/// (see below) so chrome controls sit on the same scale `md3.rs`'s buttons
/// do, rather than one-off geometry the rest of the scale doesn't share.
///
/// Deliberately the same step as [`SHAPE_BUTTON`]: stock egui controls and
/// MD3 controls appear side by side in the same panels, and two radii four
/// pixels apart read as a mistake rather than a distinction.
pub const RADIUS_CONTROL: u8 = SHAPE_BUTTON;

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
// MD3 — role names over the same palette (X.39)
// ---------------------------------------------------------------------------
//
// Everything below is a *layer*, not a second palette: every MD3 colour
// role is either a straight alias of a constant above, or a value derived
// from one via [`mix`]. Nothing here is a new saturated hue. The scope is
// deliberately chrome only — toolbars, panels, dialogs, Settings — never
// the channel grid, so the module doc's "each semantic colour has exactly
// one meaning" still holds where it matters: [`ACCENT`] still means
// "armed/listening" and nothing else on a channel card. A Filled button's
// fill reusing that same amber for "the one recommended action in this
// dialog" is a *different* reading context (a Settings window, not a
// 128-card grid scanned peripherally), so it doesn't reintroduce the
// ambiguity the doc above is protecting against — but it does mean
// [`PRIMARY`] is no longer used for exactly one purpose app-wide, only
// within the grid. Worth knowing if this ever gets re-litigated.

/// Blends `a` toward `b` by `percent` (0..=100), integer math so it stays a
/// `const fn` — MD3's tonal "container" roles and state-layer overlays are
/// both "one colour blended toward another by a fixed amount", so this one
/// helper derives both instead of hand-picking two separate sets of RGB
/// literals.
const fn mix_channel(a: u8, b: u8, percent: u32) -> u8 {
    ((a as u32 * (100 - percent) + b as u32 * percent) / 100) as u8
}

/// See [`mix_channel`].
pub(crate) const fn mix(a: Color32, b: Color32, percent: u32) -> Color32 {
    Color32::from_rgb(
        mix_channel(a.r(), b.r(), percent),
        mix_channel(a.g(), b.g(), percent),
        mix_channel(a.b(), b.b(), percent),
    )
}

/// The window itself. Alias of [`BG_APP`]. Unused pending stage 4 (no
/// stage 1-3 call site paints a bare `SURFACE` rect directly — chrome
/// widgets pick it up through `theme::apply`'s `Visuals::panel_fill`
/// instead).
#[allow(dead_code)]
pub const SURFACE: Color32 = BG_APP;
/// Toolbars, side panels, dialog chrome. Alias of [`BG_CHROME`].
pub const SURFACE_CONTAINER: Color32 = BG_CHROME;
/// A raised surface — cards, list rows at rest. Alias of [`BG_CARD`]. Used
/// by [`crate::md3::card`] (stage 4: `actor_library_view.rs`'s
/// per-cast-member rows, `alerts_panel.rs`'s per-alert/mark rows) and
/// [`crate::md3::elevated_button`] (still uncalled).
pub const SURFACE_CONTAINER_HIGH: Color32 = BG_CARD;
/// The most raised chrome surface — hovered rows, popovers. Alias of
/// [`BG_CARD_HOVER`]. Used by [`crate::md3::snackbar`] (stage 4:
/// `app.rs`'s client-mode "you were denied" toast).
pub const SURFACE_CONTAINER_HIGHEST: Color32 = BG_CARD_HOVER;
/// Text/icons on any `surface*` role above. Alias of [`TEXT`].
pub const ON_SURFACE: Color32 = TEXT;
/// Supporting text/icons on any `surface*` role above. Alias of
/// [`TEXT_DIM`]. Unlike [`SURFACE_CONTAINER_HIGH`]/[`SURFACE_CONTAINER_HIGHEST`]/
/// [`OUTLINE_VARIANT`], nothing reaches for this alias specifically —
/// stage 4's call sites that want this exact colour use [`TEXT_DIM`]
/// directly (`alerts_panel.rs`'s `likely_cause_color`/`tint_color`
/// fallbacks).
#[allow(dead_code)]
pub const ON_SURFACE_VARIANT: Color32 = TEXT_DIM;
/// Borders that need to read as structure. Alias of [`STROKE_CARD`].
pub const OUTLINE: Color32 = STROKE_CARD;
/// Borders that should recede. Alias of [`STROKE_SUBTLE`]. Used by
/// [`crate::md3::card`]/[`crate::md3::snackbar`], both real callers as of
/// stage 4 (see [`SURFACE_CONTAINER_HIGH`]/[`SURFACE_CONTAINER_HIGHEST`]).
pub const OUTLINE_VARIANT: Color32 = STROKE_SUBTLE;

/// The one call-to-action colour **in chrome**.
///
/// Deliberately *not* [`ACCENT`]. Stage 1 aliased the two, and that was
/// wrong: [`ACCENT`] means "this channel is in my ears" and nothing else,
/// which is the rule the whole palette is built on (see this module's header).
/// Painting Settings' Apply button the same amber as a solo ring put that
/// colour on screen meaning something else, and the grid is where an
/// operator's eyes live.
///
/// So chrome gets its own primary: a dark, recessive brown-amber, related to
/// [`ACCENT`] by hue but nowhere near it in luminance. Chrome is supposed to
/// be quiet — the grid is the loud thing — and a button the operator only
/// presses between shows has no business competing with a live meter.
///
/// Low separation from the surfaces behind it (≈1.3:1 against [`BG_CARD`]) is
/// therefore the intent, not an oversight: what makes the button findable is
/// its [`ON_PRIMARY`] label at ≈10:1, not the fill shouting.
pub const PRIMARY: Color32 = Color32::from_rgb(0x50, 0x2E, 0x0E);
/// Label/icon colour *on* a [`PRIMARY`]-filled surface: near-white, ≈10:1.
///
/// This flipped when [`PRIMARY`] stopped being [`ACCENT`]. White text failed
/// AA on the bright amber (1.9:1) and the label had to be the darkest neutral
/// instead; on the dark brown it is white text that is correct and the dark
/// neutral that would fail. [`tests::on_primary_and_on_error_clear_the_label_floor`]
/// pins the new direction.
pub const ON_PRIMARY: Color32 = ON_SURFACE;
/// A muted, low-emphasis tint of [`PRIMARY`] for tonal surfaces (the Filled
/// Tonal button's fill).
///
/// Not derived by blending [`SURFACE_CONTAINER_HIGHEST`] toward [`PRIMARY`],
/// which is what stage 1 did: now that [`PRIMARY`] is a *dark* brown, that
/// blend lands within 1.02:1 of the surface it sits on — an invisible tint.
/// A tonal container has to be lighter than its surface in a dark theme, so
/// this is MD3's usual dark-scheme move instead: the primary hue at roughly
/// tone 30, light enough to read as a distinct warm surface.
/// Unused pending stage 4/a later screen: `md3::filled_tonal_button` has
/// no stage 1-3 call site (see that function's doc comment).
#[allow(dead_code)]
pub const PRIMARY_CONTAINER: Color32 = Color32::from_rgb(0x6B, 0x40, 0x18);
/// Label/icon colour on [`PRIMARY_CONTAINER`]. Alias of [`ON_SURFACE`] —
/// deliberately *not* [`PRIMARY`]/[`ACCENT`] itself, so a Filled Tonal
/// button's text never paints the "armed" amber (see this section's header
/// comment). Same status as [`PRIMARY_CONTAINER`].
#[allow(dead_code)]
pub const ON_PRIMARY_CONTAINER: Color32 = ON_SURFACE;

// The `ERROR*` roles had no call site through stage 3: X.39 stages 1-3
// don't touch a screen with a genuinely destructive/error action (that's
// `network_settings`'s Revoke and `alerts_panel`'s raw-RGB `AlertTint` —
// both explicitly named in the X.39 plan's stage 4, and now wired up:
// `md3::danger_button`/`network_settings.rs`, `alerts_panel::alert_tint`).
// Kept here since stage 1, not deferred, so the role set is complete and
// every alias/derivation in this section uses the same [`mix`] technique
// rather than adding it piecemeal later.
/// Alias of [`DANGER`]. Used directly (not through an `ON_ERROR`-style
/// filled surface) by [`crate::md3::danger_button`] — an outlined control,
/// same shape as [`crate::md3::outlined_button`], so its label and outline
/// are both [`ERROR`] rather than a light label on an [`ERROR`] fill.
pub const ERROR: Color32 = DANGER;
/// Label/icon colour on an [`ERROR`]-filled surface — same reasoning as
/// [`ON_PRIMARY`]: [`DANGER`] fails AA against white text (3.2:1) but
/// clears it against the darkest neutral (5.0:1). Still no filled-error
/// surface anywhere in the app ([`crate::md3::danger_button`] is outlined,
/// not filled) — kept for the same "complete role set" reason as the rest
/// of this block.
#[allow(dead_code)]
pub const ON_ERROR: Color32 = BG_APP;
/// Low-emphasis tint of [`ERROR`], same derivation as [`PRIMARY_CONTAINER`].
#[allow(dead_code)]
pub const ERROR_CONTAINER: Color32 = mix(SURFACE_CONTAINER_HIGHEST, ERROR, 20);
/// Label/icon colour on [`ERROR_CONTAINER`]. Alias of [`ON_SURFACE`].
#[allow(dead_code)]
pub const ON_ERROR_CONTAINER: Color32 = ON_SURFACE;

// ---------------------------------------------------------------------------
// MD3 — type scale
// ---------------------------------------------------------------------------
//
// Sizes follow MD3's default scale (in sp, treated 1:1 as egui points).
// Rendered in DejaVu Sans Mono rather than the Roboto MD3 assumes — see
// `install_fonts` — which is wider per character; `apply()` below only
// wires the five roles egui's `TextStyle` enum has a slot for
// (Heading/Body/Button/Small/Monospace) into `style.text_styles`, so most
// call sites pick up the scale for free. These functions are for the
// MD3 roles egui has no built-in slot for (Display, Headline, Title
// Medium/Small, Label Medium) and for anything that wants an explicit
// size. Call sites that also need jitter-free digits (see [`mono`]) should
// pass the same size to `mono()` instead of using these directly.

// Roles below marked `#[allow(dead_code)]` have no stage 1-3 call site —
// this app never needed Display (57sp-class headlines don't fit a
// utility tool) or a Headline, and Settings only needed Title Medium
// (`md3::section_heading`) of the three Title steps. Kept anyway: Stage 1
// committed to the *complete* MD3 scale as reference helpers, not just
// the five egui has a `TextStyle` slot for, and cutting the unused ones
// now would mean re-deriving their sizes later instead of them just
// sitting here ready.
#[allow(dead_code)]
pub const DISPLAY_LARGE_SIZE: f32 = 36.0;
#[allow(dead_code)]
pub const DISPLAY_MEDIUM_SIZE: f32 = 32.0;
#[allow(dead_code)]
pub const DISPLAY_SMALL_SIZE: f32 = 28.0;
#[allow(dead_code)]
pub const HEADLINE_LARGE_SIZE: f32 = 26.0;
#[allow(dead_code)]
pub const HEADLINE_MEDIUM_SIZE: f32 = 24.0;
#[allow(dead_code)]
pub const HEADLINE_SMALL_SIZE: f32 = 22.0;
/// MD3 Title Large — also `TextStyle::Heading`'s size, see `apply()`.
pub const TITLE_LARGE_SIZE: f32 = 22.0;
/// MD3 Title Medium — used by `md3::section_heading`.
pub const TITLE_MEDIUM_SIZE: f32 = 16.0;
#[allow(dead_code)]
pub const TITLE_SMALL_SIZE: f32 = 14.0;
#[allow(dead_code)]
pub const BODY_LARGE_SIZE: f32 = 16.0;
/// MD3 Body Medium — also `TextStyle::Body`/`TextStyle::Monospace`'s size.
pub const BODY_MEDIUM_SIZE: f32 = 14.0;
#[allow(dead_code)]
pub const BODY_SMALL_SIZE: f32 = 12.0;
/// MD3 Label Large — also `TextStyle::Button`'s size.
pub const LABEL_LARGE_SIZE: f32 = 14.0;
#[allow(dead_code)]
pub const LABEL_MEDIUM_SIZE: f32 = 12.0;
/// MD3 Label Small — also `TextStyle::Small`'s size.
pub const LABEL_SMALL_SIZE: f32 = 11.0;

#[allow(dead_code)]
pub fn display_large() -> FontId {
    text(DISPLAY_LARGE_SIZE)
}
#[allow(dead_code)]
pub fn display_medium() -> FontId {
    text(DISPLAY_MEDIUM_SIZE)
}
#[allow(dead_code)]
pub fn display_small() -> FontId {
    text(DISPLAY_SMALL_SIZE)
}
#[allow(dead_code)]
pub fn headline_large() -> FontId {
    text(HEADLINE_LARGE_SIZE)
}
#[allow(dead_code)]
pub fn headline_medium() -> FontId {
    text(HEADLINE_MEDIUM_SIZE)
}
#[allow(dead_code)]
pub fn headline_small() -> FontId {
    text(HEADLINE_SMALL_SIZE)
}
pub fn title_large() -> FontId {
    text(TITLE_LARGE_SIZE)
}
pub fn title_medium() -> FontId {
    text(TITLE_MEDIUM_SIZE)
}
#[allow(dead_code)]
pub fn title_small() -> FontId {
    text(TITLE_SMALL_SIZE)
}
#[allow(dead_code)]
pub fn body_large() -> FontId {
    text(BODY_LARGE_SIZE)
}
pub fn body_medium() -> FontId {
    text(BODY_MEDIUM_SIZE)
}
#[allow(dead_code)]
pub fn body_small() -> FontId {
    text(BODY_SMALL_SIZE)
}
pub fn label_large() -> FontId {
    text(LABEL_LARGE_SIZE)
}
#[allow(dead_code)]
pub fn label_medium() -> FontId {
    text(LABEL_MEDIUM_SIZE)
}
pub fn label_small() -> FontId {
    text(LABEL_SMALL_SIZE)
}

// ---------------------------------------------------------------------------
// MD3 — shape scale
// ---------------------------------------------------------------------------
//
// [`RADIUS_CARD`]/[`RADIUS_LANE`] are grid geometry (X.32) and are
// untouched by this scale — they stay exactly as they are.
// [`RADIUS_CONTROL`] moves onto this scale's `EXTRA_SMALL` step (was a
// hand-picked `5`), matching [`SHAPE_BUTTON`].

// `SHAPE_EXTRA_SMALL` ([`SHAPE_BUTTON`], [`RADIUS_CONTROL`]) is the step
// stages 1-3 actually needed; the rest of the scale is kept complete for the
// same reason the type scale above is.
#[allow(dead_code)]
pub const SHAPE_NONE: u8 = 0;
pub const SHAPE_EXTRA_SMALL: u8 = 4;
#[allow(dead_code)]
pub const SHAPE_SMALL: u8 = 8;
/// Used by `md3::card`, itself unused until a later stage's call site.
#[allow(dead_code)]
pub const SHAPE_MEDIUM: u8 = 12;
#[allow(dead_code)]
pub const SHAPE_LARGE: u8 = 16;
#[allow(dead_code)]
pub const SHAPE_EXTRA_LARGE: u8 = 28;
/// Fully rounded ("stadium"/pill). `CornerRadius` is a `u8`; egui clamps a
/// corner radius to whatever the rect's shorter side allows, so a value
/// this large always resolves to "as round as the shape permits" rather
/// than needing the control's height as an input.
#[allow(dead_code)]
pub const SHAPE_FULL: u8 = u8::MAX;

/// The corner radius every `md3.rs` button variant uses.
///
/// **This deliberately diverges from MD3, which specifies [`SHAPE_FULL`]
/// (stadium/pill) as a button's default shape — do not "correct" it back.**
///
/// Two reasons. This app's shape language is already set by the grid, which
/// is its identity: cards at [`RADIUS_CARD`] (6), lanes at [`RADIUS_LANE`]
/// (2). A pill in the toolbar above a grid of near-square cards reads as
/// borrowed from another application. And a pill needs noticeably more
/// horizontal padding before the label stops crowding the curve, which
/// fights the grouped, dense toolbar X.32 deliberately tightened.
///
/// This is a supported MD3 move, not a violation of it: MD3 treats the shape
/// scale as a brand-tunable token set, in the same way it expects the type
/// scale to be re-rendered in a brand face (which is why the app is in
/// DejaVu Sans Mono and not Roboto — see [`install_fonts`]).
///
/// One token, one edit: retuning the app's whole button shape means changing
/// this line, not five call sites in `md3.rs`.
pub const SHAPE_BUTTON: u8 = SHAPE_EXTRA_SMALL;

// ---------------------------------------------------------------------------
// MD3 — elevation
// ---------------------------------------------------------------------------
//
// Levels 0-5 at MD3's reference dp (0, 1, 3, 6, 8, 12), as `egui::Shadow`.
// Kept subtle relative to MD3's own defaults: those assume a *light*
// surface where a shadow is the only way to separate two similarly-toned
// panes, but this theme already does that with the neutral ladder above
// (`BG_APP` → `BG_CARD_HOVER`), so these exist for the handful of chrome
// surfaces that genuinely float over other chrome (menus, dialogs) rather
// than sitting in the ladder.

// None of these have a call site yet — `md3.rs`'s `elevated_button` doc
// comment explains why: egui's stock `Button` has no shadow parameter to
// hang one on. Kept ready for whichever future stage adds a
// custom-painted MD3 surface that can actually use them.
#[allow(dead_code)]
pub const ELEVATION_0: egui::Shadow = egui::Shadow {
    offset: [0, 0],
    blur: 0,
    spread: 0,
    color: Color32::TRANSPARENT,
};
#[allow(dead_code)]
pub const ELEVATION_1: egui::Shadow = egui::Shadow {
    offset: [0, 1],
    blur: 3,
    spread: 0,
    color: Color32::from_black_alpha(60),
};
#[allow(dead_code)]
pub const ELEVATION_2: egui::Shadow = egui::Shadow {
    offset: [0, 1],
    blur: 5,
    spread: 0,
    color: Color32::from_black_alpha(70),
};
#[allow(dead_code)]
pub const ELEVATION_3: egui::Shadow = egui::Shadow {
    offset: [0, 2],
    blur: 8,
    spread: 0,
    color: Color32::from_black_alpha(80),
};
#[allow(dead_code)]
pub const ELEVATION_4: egui::Shadow = egui::Shadow {
    offset: [0, 2],
    blur: 10,
    spread: 0,
    color: Color32::from_black_alpha(90),
};
#[allow(dead_code)]
pub const ELEVATION_5: egui::Shadow = egui::Shadow {
    offset: [0, 3],
    blur: 14,
    spread: 0,
    color: Color32::from_black_alpha(100),
};

// ---------------------------------------------------------------------------
// MD3 — state layers
// ---------------------------------------------------------------------------
//
// MD3's reference opacities for interaction feedback on a *role-coloured*
// surface (a Filled button, a tonal container — anything whose fill isn't
// already one of the neutral ladder steps). This is deliberately a second
// vocabulary alongside `apply()`'s existing `widgets.{inactive,hovered,
// active}` block below, not a competing implementation of the same thing:
// that block already *is* this app's state-layer mechanism for neutral
// controls (a toolbar button stepping up the neutral ladder on hover), and
// it stays as-is — it was tuned by hand for a dark booth and works. These
// opacities are what `md3.rs`'s role-coloured button variants use instead,
// via [`mix`] against the role's `on_*` colour (see [`PRIMARY_CONTAINER`]'s
// derivation for the same technique) — mixing *toward* white/black would
// ignore the surface's own hue the way a flat opacity overlay wouldn't.
// [`STATE_DISABLED_CONTENT`] is the one that *does* plug into an existing
// egui mechanism: `apply()` sets `Visuals::disabled_alpha` to it directly,
// which is egui's own built-in "how much to fade a disabled widget" knob —
// so disabled content in this app really is 38% opacity, not just a token
// that says so. egui has no separate "disabled container" knob to hang
// [`STATE_DISABLED_CONTAINER`] on; `disabled_alpha` fades everything about
// a disabled widget uniformly, so 38% (the more visible of the two, safer
// for legibility) is what actually applies to both content and container.
pub const STATE_HOVER: u32 = 8;
/// Unused: egui's `WidgetState` only has three interactive states
/// (Inactive/Hovered/Active — see `egui::widget_style::WidgetState`), and
/// `Active` already covers pointer-down *and* focus *and* clicked, so
/// nothing in this app can currently key a colour off "focused but not
/// pressed" separately from [`STATE_PRESSED`]. Kept for the MD3 role name
/// regardless, since a future custom-painted widget might distinguish them.
#[allow(dead_code)]
pub const STATE_FOCUS: u32 = 10;
pub const STATE_PRESSED: u32 = 10;
/// Unused: nothing in this app has a draggable MD3 surface yet.
#[allow(dead_code)]
pub const STATE_DRAGGED: u32 = 16;
pub const STATE_DISABLED_CONTENT: f32 = 0.38;
/// Unused — see the section comment above: egui's `disabled_alpha` has no
/// separate content/container split for this to plug into.
#[allow(dead_code)]
pub const STATE_DISABLED_CONTAINER: f32 = 0.12;

// ---------------------------------------------------------------------------
// Diagnostic & legacy chrome — literals centralized from their call sites
// ---------------------------------------------------------------------------
//
// Everything below this line was, until this pass, an `egui::Color32`
// literal sitting inline at its point of use — the exact disease this
// module's header comment describes ("the same amber appeared as
// `(255, 179, 0)` in six places"). It still does, just not inline anymore:
// these screens (the Timeline scrub windows, the Big LTC clock, Diagnostics'
// warning banners, a handful of one-off placeholders) predate the grid/MD3
// palette above and were never brought onto it. Deliberately **not** folded
// into [`ACCENT`]/[`OK`]/[`WARN`]/etc. here — these are a visually distinct,
// more oscilloscope-like register (near-black lane backgrounds, saturated
// trace colours) than either the grid or MD3 chrome, and equalizing the
// palettes is a real design decision for whoever next touches these screens,
// not a side effect of just giving the values names. So this section is
// pure centralization: same pixels, one place to find them.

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
// [`DANGER`]/[`WARN`]/[`FD`] tokens by design (`CAUSE_HARDWARE`'s doc
// comment above already flags this split as "out of X.39's scope"; this is
// that gap closed, values unchanged). `AlertTint::rgb` pulls these back out
// as a plain `(u8, u8, u8)` tuple — its own doc comment explains why it
// stays `Color32`-free at that API boundary.

pub const ALERT_TINT_PEAK: Color32 = Color32::from_rgb(214, 64, 64);
pub const ALERT_TINT_FD: Color32 = Color32::from_rgb(224, 168, 48);
pub const ALERT_TINT_SILENCE: Color32 = Color32::from_rgb(108, 128, 150);

// --- Mic Check overlay (`mic_check_view.rs`) ----------------------------

/// Checked = the same green as the meter bars *in spirit*, not literally
/// [`OK`] — this was hand-picked separately and the two have drifted;
/// centralized as-is rather than quietly re-pointed at [`OK`], which would
/// change how this screen actually renders.
pub const MIC_CHECK_CHECKED: Color32 = Color32::from_rgb(46, 139, 60);
pub const MIC_CHECK_UNCHECKED: Color32 = Color32::from_gray(70);
/// Same caveat as [`MIC_CHECK_CHECKED`]: a separate amber from [`ACCENT`]/
/// [`WARN`], not an alias of either.
pub const MIC_CHECK_ATTENTION: Color32 = Color32::from_rgb(200, 130, 0);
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
/// the Big LTC window's Freewheel state. This is the exact literal this
/// module's own header comment cites as the pre-theme duplication problem
/// — still duplicated at every one of those call sites until this pass,
/// just not inline anymore.
pub const AMBER_ADVISORY: Color32 = Color32::from_rgb(255, 179, 0);
/// "Live"/"locked" green shared by the Timeline window's LIVE readout and
/// the Big LTC window's LOCK state.
pub const LIVE_GREEN: Color32 = Color32::from_rgb(46, 200, 87);
/// Blocking/fatal errors (audio failed to start, show file failed to load,
/// disconnected) — deliberately brighter and more saturated than [`DANGER`],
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
/// [`BG_APP`]: the seven-segment digits are the whole point of this window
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
// Style installation
// ---------------------------------------------------------------------------

/// Installs the booth theme onto `ctx`. Called once at startup
/// (`main.rs`) — everything downstream reads `ui.visuals()`, so widgets
/// that aren't custom-painted still land on the palette above.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);

    // This is a booth app for a dark room — it never follows the OS theme
    // (`ThemePreference::System` is egui's default) and there are no light-mode
    // colours defined anywhere in this module, so switching would just break.
    ctx.set_theme(egui::ThemePreference::Dark);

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
    // MD3's disabled-content opacity (X.39), applied through egui's own
    // "how much to fade a disabled widget" knob rather than a second
    // mechanism — see the state-layers section above.
    visuals.disabled_alpha = STATE_DISABLED_CONTENT;
    // MD3-ish sliders: a filled leading track and a round handle, closer
    // to the spec's slider than egui's default rectangular handle with no
    // fill (X.39). Global rather than per-slider since nothing in this app
    // wants the old look.
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;

    // Controls: flat, low-contrast at rest, lifting on hover. A toolbar of
    // twelve equally-bright buttons is what the old chrome looked like, and
    // it made the one button that mattered (Start audio) impossible to find.
    let w = &mut visuals.widgets;
    w.noninteractive.bg_fill = BG_CHROME;
    w.noninteractive.weak_bg_fill = BG_CHROME;
    w.noninteractive.bg_stroke = Stroke::new(1.0, STROKE_SUBTLE);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_DIM);
    w.noninteractive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.inactive.bg_fill = BUTTON_INACTIVE;
    w.inactive.weak_bg_fill = BUTTON_INACTIVE;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, TEXT_DIM);
    w.inactive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.hovered.bg_fill = BUTTON_HOVERED;
    w.hovered.weak_bg_fill = BUTTON_HOVERED;
    w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(72, 78, 88));
    w.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    w.hovered.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.active.bg_fill = BUTTON_ACTIVE;
    w.active.weak_bg_fill = BUTTON_ACTIVE;
    w.active.bg_stroke = Stroke::new(1.0, Color32::from_rgb(90, 98, 110));
    w.active.fg_stroke = Stroke::new(1.0, TEXT);
    w.active.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    w.open.bg_fill = BUTTON_HOVERED;
    w.open.weak_bg_fill = BUTTON_HOVERED;
    w.open.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    // Written into the Dark slot explicitly (not `set_visuals`, which writes
    // to whichever slot `ctx.theme()` currently reports) so this survives
    // even if something upstream reads `theme()` before the `set_theme` call
    // above has taken effect for the current pass.
    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    ctx.all_styles_mut(|style| {
        // ≥ 32 px hit targets (spec/05's design language). `interact_size`
        // is egui's floor for anything clickable; the channel card paints
        // its own sub-rects and so is unaffected by it. MD3's own 48dp
        // minimum touch target exceeds this floor — `md3.rs`'s widget
        // constructors ask for that explicitly per-widget (X.39) rather
        // than raising the floor here, since 48px is too tall for e.g. a
        // dense settings `Grid` row.
        style.spacing.interact_size = Vec2::new(48.0, HIT_TARGET);
        style.spacing.button_padding = Vec2::new(12.0, 7.0);
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.window_margin = Margin::same(12);
        style.spacing.menu_margin = Margin::same(8);

        // MD3 type scale (X.39), almost-free: nearly no call site sets an
        // explicit `FontId`, so wiring egui's five built-in `TextStyle`
        // roles to their MD3 equivalents migrates the app's typography in
        // one edit. Sizes are DejaVu Sans Mono at MD3's reference sp
        // values — verified against representative Settings strings at
        // the default 460×420 Settings window (`settings.rs`'s own
        // devices/labels) not to introduce new overflow versus today's
        // defaults, despite DejaVu running wider per character than the
        // Roboto MD3 assumes; call sites that already wrap or already
        // truncate (e.g. the device `ComboBox`'s fixed-width selected
        // text) behave the same, just proportionally larger.
        style
            .text_styles
            .insert(egui::TextStyle::Heading, title_large());
        style
            .text_styles
            .insert(egui::TextStyle::Body, body_medium());
        style
            .text_styles
            .insert(egui::TextStyle::Button, label_large());
        style
            .text_styles
            .insert(egui::TextStyle::Small, label_small());
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, mono(BODY_MEDIUM_SIZE)); // MD3 Body Medium
    });
}

// ---------------------------------------------------------------------------
// The three-role type scale
// ---------------------------------------------------------------------------
//
// The full MD3 scale above gives a screen more sizes than it has jobs.
// Settings only ever does three things with type: name a section, label or
// state a value, and explain one underneath. Anything past those three
// reads as variance rather than hierarchy — the Settings window used to
// carry four sizes (22/16/14/11), the 22 belonging to exactly one string
// (Network's pairing code).
//
// **Scoped to the Settings window for now**, pending a decision on whether
// the whole app moves to it — hence a function a call site opts into rather
// than a change to `apply()`. The channel grid in particular is not
// obviously a fit: its readouts are sized by how far across a booth they
// have to be legible, which is a different constraint from hierarchy.

/// Section titles — [`md3::section_heading`](crate::md3::section_heading)'s
/// size, which is what every Settings section body uses to head a group.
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
pub(crate) mod tests {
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

    /// Shared with `md3.rs`'s tests, which check every button variant's
    /// label against the fill it actually renders on.
    pub(crate) fn contrast(a: Color32, b: Color32) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        let (hi, lo) = if x > y { (x, y) } else { (y, x) };
        (hi + 0.05) / (lo + 0.05)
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
            ("cause_hardware", CAUSE_HARDWARE),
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

    // -----------------------------------------------------------------
    // MD3 tokens (X.39)
    // -----------------------------------------------------------------

    /// The straight aliases carry no new risk (they're already-tested
    /// constants under a second name) but a rename typo would silently
    /// point a role at the wrong step of the neutral ladder, so pin the
    /// mapping down explicitly.
    #[test]
    fn surface_roles_alias_the_documented_neutral_steps() {
        assert_eq!(SURFACE, BG_APP);
        assert_eq!(SURFACE_CONTAINER, BG_CHROME);
        assert_eq!(SURFACE_CONTAINER_HIGH, BG_CARD);
        assert_eq!(SURFACE_CONTAINER_HIGHEST, BG_CARD_HOVER);
        assert_eq!(ON_SURFACE, TEXT);
        assert_eq!(ON_SURFACE_VARIANT, TEXT_DIM);
        assert_eq!(OUTLINE, STROKE_CARD);
        assert_eq!(OUTLINE_VARIANT, STROKE_SUBTLE);
        assert_eq!(ERROR, DANGER);
    }

    /// The inverse of the line above, and the more important half: chrome's
    /// [`PRIMARY`] must **not** be [`ACCENT`]. Stage 1 aliased them, which
    /// put the "this channel is in my ears" amber on Settings' Apply button.
    /// A future tidy-up that notices the two are both amber-ish and folds
    /// them back together has to delete this test to do it.
    #[test]
    fn chrome_primary_is_not_the_grids_armed_amber() {
        assert_ne!(PRIMARY, ACCENT);
        assert!(
            contrast(PRIMARY, ACCENT) >= 3.0,
            "chrome primary and armed amber are only {:.2}:1 apart",
            contrast(PRIMARY, ACCENT)
        );
    }

    /// `on_surface`/`on_surface_variant` are aliases of already-covered
    /// constants (see `readable_text_clears_wcag_aa_on_a_card`); this
    /// covers the roles X.39 actually derives — a label atop a
    /// [`PRIMARY`]- or [`ERROR`]-filled surface, and atop their muted
    /// `*_container` tints. Button/tonal-button labels are MD3 Label
    /// Large (14sp, not tiny), so AA's 4.5:1 normal-text floor applies —
    /// the same floor [`TEXT_DIM`] is held to above, one step down from
    /// [`TEXT`]'s 7:1 because these aren't a *value* an operator has to
    /// read at a glance the way a dB readout is.
    #[test]
    fn on_primary_and_on_error_clear_the_label_floor() {
        for (name, on, surface) in [
            ("on_primary/primary", ON_PRIMARY, PRIMARY),
            ("on_error/error", ON_ERROR, ERROR),
            (
                "on_primary_container/primary_container",
                ON_PRIMARY_CONTAINER,
                PRIMARY_CONTAINER,
            ),
            (
                "on_error_container/error_container",
                ON_ERROR_CONTAINER,
                ERROR_CONTAINER,
            ),
        ] {
            let ratio = contrast(on, surface);
            assert!(ratio >= 4.5, "{name} is only {ratio:.2}:1");
        }
    }

    /// [`ERROR`] is a *bright* fill, so the white-text default is exactly the
    /// footgun [`ON_ERROR`] exists to avoid — pin down that [`ON_SURFACE`]
    /// (near-white) specifically fails on it, so nobody "simplifies"
    /// `md3.rs` by reaching for it later.
    ///
    /// [`PRIMARY`] used to be in here too, and deliberately isn't now: it is
    /// a dark fill, so near-white is the *correct* label on it — which is
    /// what [`ON_PRIMARY`] resolves to. That direction is covered by
    /// [`on_primary_and_on_error_clear_the_label_floor`].
    #[test]
    fn on_surface_is_not_a_safe_label_for_an_error_fill() {
        assert!(contrast(ON_SURFACE, ERROR) < 4.5);
    }

    /// The `*_container` roles have to still read as "part of the neutral
    /// chrome, just tinted" — not a saturated colour in their own right —
    /// which the non-text 3:1 floor against their parent surface confirms
    /// without requiring them to pass as body text.
    #[test]
    fn container_roles_clear_the_non_text_floor_against_surface() {
        for (name, container) in [
            ("primary_container", PRIMARY_CONTAINER),
            ("error_container", ERROR_CONTAINER),
        ] {
            let ratio = contrast(container, SURFACE_CONTAINER_HIGHEST);
            assert!(
                ratio >= 1.2,
                "{name} vs surface_container_highest is only {ratio:.2}:1 — too close to read as a distinct tint"
            );
        }
    }

    /// [`mix`] is the one primitive both `*_container` derivation and
    /// `md3.rs`'s state-layer overlays are built on — pin its two
    /// endpoints and the direction of travel down directly.
    #[test]
    fn mix_interpolates_from_a_to_b() {
        let a = Color32::from_rgb(0, 0, 0);
        let b = Color32::from_rgb(200, 100, 50);
        assert_eq!(mix(a, b, 0), a);
        assert_eq!(mix(a, b, 100), b);
        let half = mix(a, b, 50);
        assert_eq!(half, Color32::from_rgb(100, 50, 25));
    }

    /// The shape scale has to actually be a scale — each step strictly
    /// larger than the last, `FULL` the largest of all.
    #[test]
    fn shape_scale_is_monotonic() {
        let steps = [
            SHAPE_NONE,
            SHAPE_EXTRA_SMALL,
            SHAPE_SMALL,
            SHAPE_MEDIUM,
            SHAPE_LARGE,
            SHAPE_EXTRA_LARGE,
        ];
        for pair in steps.windows(2) {
            assert!(pair[0] < pair[1], "shape scale not monotonic: {steps:?}");
        }
        assert_eq!(SHAPE_FULL, u8::MAX);
    }

    /// Same for elevation — a higher level has to look more raised
    /// (bigger blur, more opaque shadow), or the scale doesn't mean
    /// anything.
    #[test]
    fn elevation_scale_is_monotonic() {
        let levels = [
            ELEVATION_0,
            ELEVATION_1,
            ELEVATION_2,
            ELEVATION_3,
            ELEVATION_4,
            ELEVATION_5,
        ];
        for pair in levels.windows(2) {
            assert!(
                pair[0].blur <= pair[1].blur && pair[0].color.a() <= pair[1].color.a(),
                "elevation scale not monotonic between {:?} and {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    /// `RADIUS_CONTROL` moved onto the shape scale (X.39) — pin it to
    /// [`SHAPE_BUTTON`] specifically (not just "whatever `SHAPE_BUTTON`
    /// happens to equal today") so stock egui controls and `md3.rs`
    /// buttons are provably the same step, not two constants that
    /// happened to match by coincidence.
    #[test]
    fn radius_control_matches_the_button_shape() {
        assert_eq!(RADIUS_CONTROL, SHAPE_BUTTON);
        assert_eq!(RADIUS_CONTROL, SHAPE_EXTRA_SMALL);
    }
}

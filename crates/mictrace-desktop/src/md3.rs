//! Material Design 3 widget constructors (X.39 stage 2) — thin, pre-styled
//! wrappers around **stock egui widgets**. No custom painting, no new
//! widget types: everything here is an `egui::Button`/`Checkbox`/
//! `ComboBox`/`Slider`/`Frame`/`Window` underneath, just built with the
//! role colours and shape scale `theme.rs` defines. If a component needs
//! painting egui's stock widgets can't do (a real track-and-thumb switch,
//! a drop shadow on a button), that's called out in its doc comment rather
//! than worked around — see [`switch`] and [`elevated_button`].
//!
//! ## The stroke *and* fill trap
//!
//! `theme.rs`'s module doc walks through why an MD3 outlined button can't
//! be built with `Button::stroke()` — it overrides the frame's stroke
//! *after* egui has already computed the frame's inner margin from the
//! `Style`'s per-state stroke width, so the two disagree and the button's
//! footprint becomes state-dependent (X.38's toolbar-jitter bug, again).
//!
//! `Button::fill()` doesn't have that specific footprint bug — fill
//! doesn't participate in the margin calculation — but egui's own doc on
//! both methods carries the same warning: *"Note that this will override
//! any on-hover effects."* A `Button::fill(PRIMARY)` filled button would
//! render the exact same colour whether it's resting, hovered, or pressed,
//! because the override replaces the frame's fill unconditionally instead
//! of per-state. That's a real regression from how every other button in
//! this app already behaves (`theme.rs`'s hand-tuned
//! `widgets.{inactive,hovered,active}` block lifts a control's fill on
//! hover specifically so the operator can tell where the pointer is).
//!
//! So every coloured variant below uses the same fix as the stroke case:
//! [`variant_button`] scopes a `Style` mutation over
//! `ui.style_mut().visuals.widgets.{inactive,hovered,active}` and adds a
//! plain `egui::Button` with no `.fill()`/`.stroke()` override at all. The
//! per-state colours it sets *are* what the frame's fill/stroke resolve
//! to, so hover/press feedback survives, and an outline's width is the
//! same constant across every state (0 for filled/tonal/elevated/text, 1
//! for outlined) so the X.38 margin compensation sees one consistent
//! value and the footprint never moves.

use crate::theme;
use egui::{Color32, Frame, RichText, Stroke, Vec2};

/// The floor every button in this module is laid out against: 48px wide,
/// [`theme::HIT_TARGET`] (32px) tall — i.e. exactly `theme.rs`'s app-wide
/// `style.spacing.interact_size`.
///
/// **This deliberately diverges from MD3's 48dp minimum touch target.** Stage
/// 2 used a square 48, which made an MD3 button visibly taller than the stock
/// egui control beside it in the same Settings row — the opposite of what this
/// module is for. Consolidating controls onto *one* size is the point of
/// X.39; a button that is a head taller than its neighbour is not consolidated
/// just because the number came from a spec.
///
/// 32px remains the normative floor: spec/05's design language says "hit
/// targets ≥ 32 px (techs wear gloves, use touchscreens)", and matching
/// `interact_size` means stock and MD3 controls clear it identically.
const MIN_TOUCH_TARGET: Vec2 = Vec2::new(48.0, theme::HIT_TARGET);

// ---------------------------------------------------------------------------
// Buttons
// ---------------------------------------------------------------------------
//
// Five MD3 emphasis levels, all built on [`variant_button`]. Convention:
// **at most one [`filled_button`] per view** — it marks the one
// recommended action, the same "don't make everything shout" reasoning
// `theme.rs`'s module doc gives for reserving colour for state on the
// channel grid.

/// Applies `fill`/`label` per interactive state via a scoped `Style`
/// mutation (see this module's header comment for why), adds a plain
/// `egui::Button`, and returns its `Response`. `outline` is `Some(width,
/// colour)` for a constant-width border across every state (never varied
/// by state — that's the part that keeps the footprint fixed).
///
/// `pub(crate)` (not just the five variants below built on it): `app.rs`'s
/// toolbar (X.39 stage 4) has several state-driven toggles — Start/Stop
/// audio, armed Solo, active Mic check, the Alerts badge — whose colour
/// communicates on/off rather than one of MD3's five emphasis levels, so
/// they call this directly rather than through a sixth named variant that
/// would only ever have one caller each. Same safety property either way:
/// no call site anywhere in the crate should reach for `Button::fill()`/
/// `::stroke()` directly (see this module's header).
pub(crate) fn variant_button(
    ui: &mut egui::Ui,
    label: impl Into<String>,
    fill: [Color32; 3],
    outline: Option<(f32, Color32)>,
    label_color: Color32,
) -> egui::Response {
    variant_button_sized(ui, label, fill, outline, label_color, MIN_TOUCH_TARGET)
}

/// [`variant_button`] with the touch-target floor exposed instead of fixed
/// at [`MIN_TOUCH_TARGET`]. `variant_button` itself is just this called with
/// that constant — every one of MD3's five emphasis levels and the app.rs
/// toolbar toggles (Start/Stop, Solo, Mic check, Alerts) want the MD3 floor,
/// but the toolbar's ⚙ Settings button (app.rs) carries a single glyph, not
/// a label, and wants the 28px-square footprint its neighbouring density
/// steppers use instead — same scoped-`Style` mechanism either way, so this
/// stays a size parameter rather than a second copy of the function body.
pub(crate) fn variant_button_sized(
    ui: &mut egui::Ui,
    label: impl Into<String>,
    fill: [Color32; 3],
    outline: Option<(f32, Color32)>,
    label_color: Color32,
    min_size: Vec2,
) -> egui::Response {
    let label = label.into();
    ui.scope(|ui| {
        let stroke = outline.map_or(Stroke::NONE, |(w, c)| Stroke::new(w, c));
        let w = &mut ui.style_mut().visuals.widgets;
        for (visuals, colour) in [
            (&mut w.inactive, fill[0]),
            (&mut w.hovered, fill[1]),
            (&mut w.active, fill[2]),
        ] {
            visuals.weak_bg_fill = colour;
            visuals.bg_fill = colour;
            visuals.bg_stroke = stroke;
            visuals.fg_stroke = Stroke::new(1.0, label_color);
            visuals.corner_radius = egui::CornerRadius::same(theme::SHAPE_BUTTON);
        }
        ui.add(
            egui::Button::new(RichText::new(label).color(label_color))
                .corner_radius(theme::SHAPE_BUTTON)
                .min_size(min_size),
        )
    })
    .inner
}

/// The one recommended action in the current view. Solid [`theme::PRIMARY`]
/// fill (the dark chrome brown-amber) with a near-white [`theme::ON_PRIMARY`]
/// label at ≈10:1 — see `theme::PRIMARY`'s doc comment for why chrome's
/// primary is deliberately dark and recessive rather than the grid's amber.
pub fn filled_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    variant_button(
        ui,
        label,
        [
            theme::PRIMARY,
            theme::mix(theme::PRIMARY, theme::ON_PRIMARY, theme::STATE_HOVER),
            theme::mix(theme::PRIMARY, theme::ON_PRIMARY, theme::STATE_PRESSED),
        ],
        None,
        theme::ON_PRIMARY,
    )
}

/// A secondary action with more emphasis than [`outlined_button`]/
/// [`text_button`] but less than [`filled_button`] — a muted tint of
/// [`theme::PRIMARY`] rather than the full-strength colour.
///
/// No stage 1-3 call site: `settings.rs` (this pass's one migrated
/// screen) only ever has one primary action (Apply) and one low-emphasis
/// cycling control, never a "secondary but still colour-committed" action
/// this variant is for. Exercised by this module's own tests in the
/// meantime; a later stage's screen with competing actions (a dialog's
/// "Save"/"Save As") is the natural first real caller.
#[allow(dead_code)]
pub fn filled_tonal_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    variant_button(
        ui,
        label,
        [
            theme::PRIMARY_CONTAINER,
            theme::mix(
                theme::PRIMARY_CONTAINER,
                theme::ON_PRIMARY_CONTAINER,
                theme::STATE_HOVER,
            ),
            theme::mix(
                theme::PRIMARY_CONTAINER,
                theme::ON_PRIMARY_CONTAINER,
                theme::STATE_PRESSED,
            ),
        ],
        None,
        theme::ON_PRIMARY_CONTAINER,
    )
}

/// A secondary action that wants to read as its own surface without a
/// [`filled_tonal_button`]'s colour commitment. MD3 pairs this with a drop
/// shadow that lifts on hover; egui's stock `Button` has no shadow
/// parameter to hang that on (`Frame::shadow` exists, but `Button` builds
/// its `Frame` internally and only exposes fill/stroke/corner_radius/
/// frame-on-off — see this crate's egui vendor copy,
/// `widgets/button.rs`), and painting one by hand would be exactly the
/// custom painting this module rules out. So this is `filled_button` with
/// a neutral surface instead of [`theme::PRIMARY`] and no shadow —
/// `theme::ELEVATION_1` sits in `theme.rs` unused for now, ready for
/// whichever future stage adds a custom-painted MD3 surface that can
/// actually use it. No stage 1-3 call site, same reason as
/// [`filled_tonal_button`].
#[allow(dead_code)]
pub fn elevated_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    variant_button(
        ui,
        label,
        [
            theme::SURFACE_CONTAINER_HIGH,
            theme::mix(
                theme::SURFACE_CONTAINER_HIGH,
                theme::PRIMARY,
                theme::STATE_HOVER,
            ),
            theme::mix(
                theme::SURFACE_CONTAINER_HIGH,
                theme::PRIMARY,
                theme::STATE_PRESSED,
            ),
        ],
        None,
        theme::ON_SURFACE,
    )
}

/// A secondary action with a visible boundary but no fill at rest — see
/// this module's header comment for why the boundary is a scoped `Style`
/// mutation and not `Button::stroke()`.
pub fn outlined_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    variant_button(
        ui,
        label,
        [
            Color32::TRANSPARENT,
            theme::mix(theme::SURFACE_CONTAINER, theme::PRIMARY, theme::STATE_HOVER),
            theme::mix(
                theme::SURFACE_CONTAINER,
                theme::PRIMARY,
                theme::STATE_PRESSED,
            ),
        ],
        Some((1.0, theme::OUTLINE)),
        theme::ON_SURFACE,
    )
}

/// A destructive action. Not one of MD3's five emphasis levels — MD3
/// reserves a separate `error` role precisely for this, layered on top of
/// whichever emphasis level a screen would otherwise use. This app only
/// has one shape that's ever wanted it so far
/// (`network_settings.rs`'s per-client Revoke, the first real caller), so
/// it's one constructor rather than an `error: bool` flag threaded through
/// all five: same shape as [`outlined_button`] (transparent at rest, an
/// outline that lifts on hover, never a solid fill) but in
/// [`theme::ERROR`] instead of [`theme::PRIMARY`] — a destructive control
/// shouldn't also claim a view's one-[`filled_button`] slot, especially
/// when several rows in the same list (one per paired client) each carry
/// one. `theme::ERROR`'s own doc comment covers why the label is the same
/// red as the outline here, unlike [`outlined_button`]'s neutral
/// [`theme::ON_SURFACE`] label: this control's entire point is to read as
/// "wrong/irreversible" at a glance, the same reasoning `theme::DANGER`
/// gets on the channel grid.
pub fn danger_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    variant_button(
        ui,
        label,
        [
            Color32::TRANSPARENT,
            theme::mix(theme::SURFACE_CONTAINER, theme::ERROR, theme::STATE_HOVER),
            theme::mix(theme::SURFACE_CONTAINER, theme::ERROR, theme::STATE_PRESSED),
        ],
        Some((1.0, theme::ERROR)),
        theme::ERROR,
    )
}

/// The lowest-emphasis action — no fill, no border, just a label that picks
/// up a faint tint on hover/press.
///
/// The label is [`theme::ON_SURFACE`], not [`theme::PRIMARY`] as MD3 would
/// have it. MD3 can use `primary` for a label on a transparent surface
/// because its dark schemes put `primary` at a *light* tone; this app's is
/// deliberately dark (see `theme::PRIMARY`), so the same role would render
/// this label at 1.5:1 — invisible. Same reasoning in [`outlined_button`]
/// and [`elevated_button`].
///
/// `settings.rs` (stage 3) had no call site — its one candidate
/// (`sound_row`'s Off/Soft/Loud cycling control) reads better as
/// [`outlined_button`]. `contribute_dialog.rs`'s "Cancel" (stage 4) is the
/// first real one: the dialog's one [`filled_button`] is Export, so Cancel
/// wants the lowest emphasis available, not a second bordered control
/// competing with Export's outline-adjacent weight.
pub fn text_button(ui: &mut egui::Ui, label: impl Into<String>) -> egui::Response {
    variant_button(
        ui,
        label,
        [
            Color32::TRANSPARENT,
            theme::mix(theme::SURFACE_CONTAINER, theme::PRIMARY, theme::STATE_HOVER),
            theme::mix(
                theme::SURFACE_CONTAINER,
                theme::PRIMARY,
                theme::STATE_PRESSED,
            ),
        ],
        None,
        theme::ON_SURFACE,
    )
}

/// One entry in a vertical navigation rail — MD3's navigation-drawer item.
/// Full-width (it takes whatever width the rail gives it, so every entry in
/// a rail is the same size regardless of label length) and taller than the
/// [`MIN_TOUCH_TARGET`] floor, since a rail is scanned and clicked far more
/// than it's read.
///
/// Built on [`variant_button_sized`] rather than delegating to
/// [`filled_tonal_button`]/[`outlined_button`] because those two fix the
/// footprint at `MIN_TOUCH_TARGET`, and a rail entry's whole point is that
/// it fills its column. The two colour sets are those variants' though:
/// selected reads as a tonal fill (the muted [`theme::PRIMARY_CONTAINER`]
/// tint), unselected as an outline with no fill, so "which section am I in"
/// is answered by fill weight and not by colour alone.
///
/// `settings::show_nav` is the only caller — the Settings window's section
/// rail.
pub fn nav_item(ui: &mut egui::Ui, selected: bool, label: impl Into<String>) -> egui::Response {
    let size = Vec2::new(ui.available_width(), 40.0);
    if selected {
        variant_button_sized(
            ui,
            label,
            [
                theme::PRIMARY_CONTAINER,
                theme::mix(
                    theme::PRIMARY_CONTAINER,
                    theme::ON_PRIMARY_CONTAINER,
                    theme::STATE_HOVER,
                ),
                theme::mix(
                    theme::PRIMARY_CONTAINER,
                    theme::ON_PRIMARY_CONTAINER,
                    theme::STATE_PRESSED,
                ),
            ],
            Some((1.0, theme::OUTLINE)),
            theme::ON_PRIMARY_CONTAINER,
            size,
        )
    } else {
        variant_button_sized(
            ui,
            label,
            [
                Color32::TRANSPARENT,
                theme::mix(theme::SURFACE_CONTAINER, theme::PRIMARY, theme::STATE_HOVER),
                theme::mix(
                    theme::SURFACE_CONTAINER,
                    theme::PRIMARY,
                    theme::STATE_PRESSED,
                ),
            ],
            Some((1.0, theme::OUTLINE_VARIANT)),
            theme::ON_SURFACE_VARIANT,
            size,
        )
    }
}

// ---------------------------------------------------------------------------
// Selection controls
// ---------------------------------------------------------------------------

/// A multi/either-way selection control — "pick this from a set of
/// options," where the choice is reviewed/confirmed as part of a larger
/// form rather than taking effect the instant it's toggled. Stock
/// `egui::Checkbox`, unstyled beyond what `theme::apply` already does
/// globally.
///
/// `settings.rs` (stage 3) had no call site — every toggle there turned
/// out to be immediate-effect state ([`switch`]), not selection.
/// `contribute_dialog.rs`'s "Include audio"/"I have the right to share
/// this recording" checks (stage 4) are the first real selection controls:
/// reviewed together as part of the consent form, not applied the instant
/// they're clicked.
pub fn checkbox<'a>(
    checked: &'a mut bool,
    label: impl Into<egui::WidgetText>,
) -> egui::Checkbox<'a> {
    egui::Checkbox::new(checked, label)
}

/// An immediate on/off *state*, independent of any other control — MD3
/// distinguishes this from [`checkbox`] (selection) with a track-and-thumb
/// pill that visibly slides between two positions.
///
/// **Known limitation:** egui ships no such widget, and painting one by
/// hand is exactly the custom painting this module's doc rules out for a
/// stage-2/3 pass. This is `egui::Checkbox` today — a real semantic
/// distinction at call sites (which is what actually matters for
/// `settings.rs`'s Auto/All toggles, both of which are immediate-effect
/// state, not multi-select) with no visual distinction yet. Worth flagging
/// to whoever reviews this: a real MD3 switch is either a small
/// custom-painted widget (contradicts "no custom painting" as currently
/// scoped) or an upstream egui feature request.
pub fn switch<'a>(checked: &'a mut bool, label: impl Into<egui::WidgetText>) -> egui::Checkbox<'a> {
    egui::Checkbox::new(checked, label)
}

/// The width every select field is laid out at: wider than egui's 100px
/// default (`Style::combo_width`), since MD3 select fields are sized for a
/// sentence, not a single word, and `settings.rs`'s device names run long.
const SELECT_WIDTH: f32 = 280.0;

/// A dropdown selection field — MD3's "Select" over a bare `ComboBox`,
/// [`SELECT_WIDTH`] wide with an arrow that points at the side the menu
/// will actually open on. Returns the `ComboBox` builder so callers keep
/// using `show_ui` for the option list exactly as before — this only
/// changes what gets constructed, not how it's populated.
///
/// **Takes `ui` only to predict the popup direction**, and it must be the
/// same `ui` the returned builder's `show_ui` is handed — that's what makes
/// [`select_opens_above`]'s id match the one `ComboBox::show_ui` derives
/// internally (`ui.make_persistent_id(egui::IdSalt::new(id_salt))`, hence the `Copy` bound so
/// the salt can be spent twice).
///
/// **This is the one place in this module that paints.** egui 0.35 draws an
/// unconditional down-triangle: it used to flip when the popup opened
/// upwards and the feature was removed as looking odd in edge cases
/// (emilk/egui#5713). Our selects sit at the bottom of the Patch Editor's
/// LTC strip, where the menu opens upwards essentially always, so a
/// permanent down-arrow points away from the menu every single time — the
/// edge case is the normal case here. [`select_opens_above`] replicates
/// egui's own placement decision rather than guessing, so the arrow can't
/// disagree with the popup.
pub fn select(
    ui: &egui::Ui,
    id_salt: impl egui::AsIdSalt + Copy,
    selected_text: impl Into<egui::WidgetText>,
) -> egui::ComboBox {
    let opens_above = select_opens_above(ui, select_button_id(ui, id_salt));
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected_text)
        .width(SELECT_WIDTH)
        .icon(
            move |ui: &egui::Ui, rect, visuals: &egui::style::WidgetVisuals, _open| {
                // egui's own icon geometry (`paint_default_icon`), mirrored
                // vertically when the menu is above.
                let rect = egui::Rect::from_center_size(
                    rect.center(),
                    Vec2::new(rect.width() * 0.7, rect.height() * 0.45),
                );
                let points = if opens_above {
                    vec![rect.left_bottom(), rect.right_bottom(), rect.center_top()]
                } else {
                    vec![rect.left_top(), rect.right_top(), rect.center_bottom()]
                };
                ui.painter().add(egui::Shape::convex_polygon(
                    points,
                    visuals.fg_stroke.color,
                    Stroke::NONE,
                ));
            },
        )
}

/// The `Id` `ComboBox` will give this select's *button* — the one its
/// popup's own id and last frame's laid-out rect both hang off.
///
/// The `IdSalt::new` wrapper is load-bearing, not decoration:
/// `ComboBox::from_id_salt` stores `IdSalt::new(salt)` and *then* derives
/// the button id with `ui.make_persistent_id(that_salt)`, so the salt gets
/// hashed twice. Deriving it here with one hash (`make_persistent_id(salt)`)
/// yields a different id, every lookup misses, and the arrow silently never
/// flips — which is exactly the bug this went out with the first time.
fn select_button_id(ui: &egui::Ui, id_salt: impl egui::AsIdSalt) -> egui::Id {
    ui.make_persistent_id(egui::IdSalt::new(id_salt))
}

/// Will this select's popup open above the field rather than below it?
///
/// Re-runs the placement search `Popup::menu` will run when the menu opens,
/// on the same inputs: last frame's button rect as the anchor, the popup
/// `Area`'s last known size, zero gap, and `BOTTOM_START` first with its
/// symmetries and then `MENU_ALIGNS` as fallbacks. Same inputs, same
/// answer — so this can't drift out of sync with where the menu lands.
///
/// Returns `false` (arrow down) on the first frame a select is laid out, or
/// before its menu has ever been opened — which is exactly what egui does
/// too, since it falls back to a zero-height popup that always "fits" below.
fn select_opens_above(ui: &egui::Ui, button_id: egui::Id) -> bool {
    let ctx = ui.ctx();
    let Some(anchor) = ctx.read_response(button_id).map(|r| r.rect) else {
        return false;
    };
    let popup_size = egui::AreaState::load(ctx, button_id.with("popup"))
        .and_then(|area| area.size)
        .unwrap_or_else(|| Vec2::new(SELECT_WIDTH, 0.0));
    popup_lands_above(ctx.content_rect(), anchor, popup_size)
}

/// The geometry half of [`select_opens_above`], split out so it can be
/// tested without driving a real popup open across frames.
fn popup_lands_above(content_rect: egui::Rect, anchor: egui::Rect, popup_size: Vec2) -> bool {
    let align = egui::RectAlign::find_best_align(
        std::iter::once(egui::RectAlign::BOTTOM_START)
            .chain(egui::RectAlign::BOTTOM_START.symmetries())
            .chain(egui::RectAlign::MENU_ALIGNS),
        content_rect,
        anchor,
        0.0,
        popup_size,
    )
    .unwrap_or_default();
    // The menu is above iff its *bottom* edge is pinned to the field —
    // which is what distinguishes `TOP_*` from both `BOTTOM_*` and the
    // sideways fallbacks.
    align.child.y() == egui::Align::Max
}

/// A continuous-value control. Stock `egui::Slider` — the MD3 look (filled
/// leading track, round handle) comes from `theme::apply`'s global
/// `Visuals::slider_trailing_fill`/`handle_shape`, so every slider in the
/// app already has it; this constructor exists so call sites reach for
/// `md3::slider` alongside the other `md3::*` constructors instead of
/// `egui::Slider` directly, keeping `settings.rs` (and whatever migrates
/// next) consistent about where its widgets come from.
pub fn slider<Num: egui::emath::Numeric>(
    value: &mut Num,
    range: std::ops::RangeInclusive<Num>,
) -> egui::Slider<'_> {
    egui::Slider::new(value, range)
}

/// The inner padding [`text_field`]/[`text_area`] give their text.
///
/// egui's stock `TextEdit` uses `Margin::symmetric(4, 2)` — 4px of vertical
/// padding in total, which leaves a single-line field noticeably shorter
/// than the [`MIN_TOUCH_TARGET`] button standing beside it in the same
/// Settings/Patch Editor row. A field is as much a hit target as a button
/// (you click it to focus it), and spec/05's "hit targets ≥ 32 px — techs
/// wear gloves, use touchscreens" doesn't stop applying because the widget
/// happens to contain text.
///
/// The value is chosen so a one-row field lands on [`theme::HIT_TARGET`],
/// not picked by eye — [`tests::a_text_field_is_as_tall_as_the_button_beside_it`]
/// measures a real one against a real [`filled_button`] and fails if the
/// type scale, DejaVu's metrics or this constant drift apart.
pub const FIELD_MARGIN: egui::Margin = egui::Margin::symmetric(8, 8);

/// A single-line text input at [`FIELD_MARGIN`].
///
/// Every text input in the app should come from here rather than
/// `ui.text_edit_singleline` / `egui::TextEdit::singleline`, which is the
/// only way to get a consistent field height: `TextEdit`'s margin is a
/// per-widget builder option with no `Style` hook behind it, so unlike the
/// rest of the theme it can't be installed once in `theme::apply` and
/// inherited by everything downstream.
pub fn text_field(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).margin(FIELD_MARGIN)
}

/// [`text_field`]'s multi-line counterpart, same padding.
#[allow(dead_code)]
pub fn text_area(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::multiline(text).margin(FIELD_MARGIN)
}

// ---------------------------------------------------------------------------
// Surfaces
// ---------------------------------------------------------------------------

/// A raised chrome surface — not used by the channel grid (`channel_card.rs`
/// keeps its own custom-painted card geometry per X.32) but available for
/// chrome that wants a card-like grouping. No stage 1-3 call site;
/// `actor_library_view.rs`'s per-cast-member rows (stage 4) are the first
/// real caller — one raised card per person, in place of a bare
/// `horizontal_top` and a trailing hairline `ui.separator()`.
pub fn card() -> Frame {
    Frame::new()
        .fill(theme::SURFACE_CONTAINER_HIGH)
        .stroke(Stroke::new(1.0, theme::OUTLINE_VARIANT))
        .corner_radius(theme::SHAPE_MEDIUM)
        .inner_margin(egui::Margin::same(12))
}

/// A single-row list entry: horizontal content, MD3's ~48dp row height,
/// consistent padding. Stock `Frame` + `Ui::horizontal`. No stage 1-3
/// call site (`settings.rs` uses `egui::Grid` rows, not a list) —
/// `mic_asset_view.rs`'s per-advisory rows (stage 4) are the first real
/// caller.
pub fn list_item<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    Frame::new()
        .inner_margin(egui::Margin::symmetric(16, 8))
        .show(ui, |ui| {
            ui.set_min_height(theme::HIT_TARGET.max(48.0));
            ui.horizontal(|ui| add_contents(ui)).inner
        })
}

// A `dialog()` constructor (`egui::Window` with non-collapsible/
// non-resizable MD3 defaults) lived here through stage 4, when
// `contribute_dialog.rs` was its only caller. That dialog moved into its own
// deferred OS viewport once the Timeline — itself a separate window — grew a
// `[Contribute…]` entry point, which left this with no call sites at all:
// every other window in the app (`about_window.rs`, `connect_window.rs`,
// Settings, Patch Editor, …) is already a deferred viewport with no
// `egui::Window` for such a constructor to wrap. Removed rather than kept as
// speculative API; `git log` has it if an inline modal ever earns its place
// back.

/// A row of mutually-exclusive selectable labels with the clicked index
/// returned, if any — `ui.selectable_label` in a loop, the same pattern
/// `settings::show_appearance`'s zoom stepper and photo style pickers used
/// inline before this pass; named for what it is so later call sites reach
/// for one shared helper instead of re-deriving the loop each time.
pub fn tabs(ui: &mut egui::Ui, selected: usize, labels: &[&str]) -> Option<usize> {
    let mut clicked = None;
    ui.horizontal(|ui| {
        for (i, label) in labels.iter().enumerate() {
            if ui.selectable_label(i == selected, *label).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// A transient bottom-anchored status strip — MD3's Snackbar. Stock
/// `egui::Area` + `Frame`; callers still own *when* to show one and for
/// how long (`deny_toast.rs`'s `DenyToast` already tracks exactly that
/// visible-window logic for the one snackbar-shaped thing in the app
/// today — wiring it through this constructor is Stage 4's job, not this
/// one's).
///
/// Uses the same neutral-surface roles as [`card`] rather than MD3's
/// literal "inverse surface" token: this theme has no inverse-neutral
/// ladder defined (the whole palette is built around one dark booth, not
/// a light/dark pair to invert between — see `theme.rs`'s module doc), and
/// `SURFACE_CONTAINER_HIGHEST` already reads as distinctly raised against
/// the rest of the dark chrome. No stage 1-3 call site — `app.rs`'s
/// client-mode "you were denied" toast (spec/03 §3.6, stage 4) is the
/// first real one, replacing an inline `colored_label` that reflowed the
/// toolbar column beneath it every time a denial arrived or expired.
pub fn snackbar(ctx: &egui::Context, id_salt: impl egui::AsId, message: &str) {
    egui::Area::new(egui::Id::new(id_salt))
        .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            Frame::new()
                .fill(theme::SURFACE_CONTAINER_HIGHEST)
                .stroke(Stroke::new(1.0, theme::OUTLINE_VARIANT))
                .corner_radius(theme::SHAPE_EXTRA_SMALL)
                .inner_margin(egui::Margin::symmetric(16, 12))
                .show(ui, |ui| {
                    ui.label(RichText::new(message).color(theme::ON_SURFACE));
                });
        });
}

/// [`theme::title_large`] etc. return a bare `FontId`; this is the same
/// idea for the one MD3 label role most likely to want an icon-sized
/// glyph next to it (kept here rather than in `theme.rs` since it's a
/// widget-construction concern, not a token).
pub fn section_heading(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(
        RichText::new(text.into())
            .font(theme::title_medium())
            .color(theme::ON_SURFACE),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> egui::Context {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx
    }

    /// A field and the button beside it are both hit targets and both sit in
    /// the same row, so a field visibly shorter than its neighbour reads as a
    /// mistake — and at egui's stock `Margin::symmetric(4, 2)` it also misses
    /// spec/05's 32px floor outright. This is what [`FIELD_MARGIN`] is tuned
    /// against, so a move in the type scale or in DejaVu's metrics fails here
    /// rather than quietly going lopsided in a screen nobody screenshots.
    #[test]
    fn a_text_field_is_as_tall_as_the_button_beside_it() {
        let ctx = ctx();
        let mut text = String::new();
        let (mut field, mut button) = (0.0, 0.0);
        for _ in 0..2 {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        field = ui.add(text_field(&mut text)).rect.height();
                        button = filled_button(ui, "Apply").rect.height();
                    });
                });
            });
        }
        assert!(
            field >= theme::HIT_TARGET,
            "a text field is {field}px, below spec/05's {}px hit-target floor",
            theme::HIT_TARGET
        );
        assert!(
            (field - button).abs() <= 2.0,
            "a text field ({field}px) and the button beside it ({button}px) \
             are more than 2px apart"
        );
    }

    /// The stroke/fill trap this module's header comment walks through:
    /// an MD3 outlined button's footprint must not move when the pointer
    /// enters it. Modelled directly on `app.rs`'s
    /// `solo_button_footprint_does_not_move_on_hover` (X.38) — the toolbar's
    /// original footprint-jitter regression test, `connect_button_footprint
    /// _does_not_move_on_hover`, was deleted along with `connect_button`
    /// itself when Connect moved from a toolbar button to a menu item
    /// (TODO X.46); Solo's test covers the identical `md3::variant_button`
    /// path and was never removed.
    #[test]
    fn outlined_button_footprint_does_not_move_on_hover() {
        fn measure(hover: bool) -> (f32, bool) {
            let ctx = ctx();
            let mut rect = egui::Rect::NOTHING;
            let mut hovered = false;
            for _ in 0..3 {
                let mut input = egui::RawInput::default();
                if hover && rect.is_finite() {
                    input.events.push(egui::Event::PointerMoved(rect.center()));
                }
                let _ = ctx.run_ui(input, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let response = outlined_button(ui, "Outlined");
                        rect = response.rect;
                        hovered = response.hovered();
                    });
                });
            }
            (rect.width(), hovered)
        }

        let (at_rest, _) = measure(false);
        let (under_pointer, hovered) = measure(true);
        assert!(hovered, "pointer never hovered the button");
        assert_eq!(at_rest, under_pointer, "outlined button resized on hover");
    }

    /// Same footprint guarantee for every other variant. Most of them are
    /// cheaper than the outlined case since they never touch
    /// `bg_stroke.width` at all (constant `0.0` in every state), but
    /// [`danger_button`] has the identical constant-nonzero-width outline
    /// [`outlined_button`] does (both built the same way, just a different
    /// colour), so it belongs in this list for the same reason, not the
    /// dedicated test above: pinning down that `variant_button`'s shared
    /// plumbing doesn't regress for any of them.
    #[test]
    fn every_button_variant_footprint_does_not_move_on_hover() {
        type Variant = fn(&mut egui::Ui, &str) -> egui::Response;
        let variants: [(&str, Variant); 8] = [
            ("filled", |ui, s| filled_button(ui, s)),
            ("filled_tonal", |ui, s| filled_tonal_button(ui, s)),
            ("elevated", |ui, s| elevated_button(ui, s)),
            ("outlined", |ui, s| outlined_button(ui, s)),
            ("danger", |ui, s| danger_button(ui, s)),
            ("text", |ui, s| text_button(ui, s)),
            // Both states of the rail entry: an entry must not shift the
            // four below it as the pointer travels down the rail, and the
            // selected one must not shift them either.
            ("nav_item selected", |ui, s| nav_item(ui, true, s)),
            ("nav_item unselected", |ui, s| nav_item(ui, false, s)),
        ];
        for (name, make) in variants {
            fn measure(make: Variant, hover: bool) -> (f32, bool) {
                let ctx = ctx();
                let mut rect = egui::Rect::NOTHING;
                let mut hovered = false;
                for _ in 0..3 {
                    let mut input = egui::RawInput::default();
                    if hover && rect.is_finite() {
                        input.events.push(egui::Event::PointerMoved(rect.center()));
                    }
                    let _ = ctx.run_ui(input, |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            let response = make(ui, "Label");
                            rect = response.rect;
                            hovered = response.hovered();
                        });
                    });
                }
                (rect.width(), hovered)
            }
            let (at_rest, _) = measure(make, false);
            let (under_pointer, hovered) = measure(make, true);
            assert!(hovered, "{name}: pointer never hovered");
            assert_eq!(at_rest, under_pointer, "{name}: resized on hover");
        }
    }

    /// `min_size` enforces the hit-target floor regardless of how short the
    /// label is — 48px wide, [`theme::HIT_TARGET`] tall.
    ///
    /// The height floor is spec/05's 32px, not MD3's 48dp; see
    /// [`MIN_TOUCH_TARGET`] for why matching `interact_size` beats matching
    /// MD3 here. The width floor stays 48 — that one costs nothing.
    #[test]
    fn buttons_meet_the_minimum_hit_target() {
        let ctx = ctx();
        let mut rect = egui::Rect::NOTHING;
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                rect = filled_button(ui, "Go").rect;
            });
        });
        assert!(rect.width() >= 48.0, "width {}", rect.width());
        assert!(
            rect.height() >= theme::HIT_TARGET,
            "height {} is under spec/05's 32px floor",
            rect.height()
        );
    }

    /// Every variant's label has to be readable on the fill it actually
    /// sits on.
    ///
    /// This is the test that was missing when chrome's `PRIMARY` went from
    /// the bright grid amber to a dark brown: `outlined_button`,
    /// `text_button` and `elevated_button` all used `PRIMARY` as their
    /// *label* colour — correct under MD3, whose dark schemes make `primary`
    /// a light tone, and unreadable at 1.3-1.5:1 under ours, which makes it
    /// a dark one. `outlined_button` was already live in `settings.rs`, so
    /// this shipped broken for exactly as long as nothing checked it.
    ///
    /// Transparent-filled variants are checked against the chrome surface
    /// they're drawn over, which is what "transparent" resolves to in every
    /// panel this module is used in.
    #[test]
    fn every_variant_label_is_readable_on_its_own_fill() {
        for (name, label, fill) in [
            ("filled", theme::ON_PRIMARY, theme::PRIMARY),
            (
                "filled_tonal",
                theme::ON_PRIMARY_CONTAINER,
                theme::PRIMARY_CONTAINER,
            ),
            ("elevated", theme::ON_SURFACE, theme::SURFACE_CONTAINER_HIGH),
            ("outlined", theme::ON_SURFACE, theme::SURFACE_CONTAINER),
            ("danger", theme::ERROR, theme::SURFACE_CONTAINER),
            ("text", theme::ON_SURFACE, theme::SURFACE_CONTAINER),
            // The rail's unselected entries: a dimmer label than every
            // other variant's, so it's the one most worth pinning — an
            // unselected section name still has to be *readable*, not just
            // visibly quieter than the selected one. (Selected reuses
            // `filled_tonal`'s pairing, already covered above.)
            (
                "nav_item unselected",
                theme::ON_SURFACE_VARIANT,
                theme::SURFACE_CONTAINER,
            ),
        ] {
            let ratio = theme::tests::contrast(label, fill);
            assert!(
                ratio >= 4.5,
                "{name} button's label is only {ratio:.2}:1 on its fill"
            );
        }
    }

    /// The consolidation X.39 is actually for: an MD3 button and the stock
    /// egui control beside it in the same Settings row have to be the same
    /// height. Stage 2's square-48 target made the MD3 one a head taller.
    #[test]
    fn md3_and_stock_buttons_are_the_same_height() {
        let ctx = ctx();
        let (mut md3_h, mut stock_h) = (0.0, 0.0);
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                md3_h = filled_button(ui, "Go").rect.height();
                stock_h = ui.button("Go").rect.height();
            });
        });
        assert_eq!(md3_h, stock_h, "md3 {md3_h} vs stock {stock_h}");
    }

    /// Smoke-tests for the constructors `settings.rs` doesn't exercise
    /// (Stage 3 only needs buttons/checkbox/switch/select/slider) — these
    /// are lower-confidence than the button/footprint tests above until a
    /// later stage actually renders one in the app, but this at least
    /// proves each one builds and shows without panicking.
    #[test]
    fn surface_constructors_show_without_panicking() {
        let ctx = ctx();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                card().show(ui, |ui| {
                    ui.label("card");
                });
                list_item(ui, |ui| {
                    ui.label("list item");
                });
                let _ = tabs(ui, 0, &["One", "Two"]);
                section_heading(ui, "Heading");
            });
        });
        snackbar(&ctx, "test-snackbar", "Denied");
    }

    #[test]
    fn checkbox_and_switch_are_addable_widgets() {
        let ctx = ctx();
        let mut a = false;
        let mut b = true;
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add(checkbox(&mut a, "Checkbox"));
                ui.add(switch(&mut b, "Switch"));
            });
        });
        assert!(!a);
        assert!(b);
    }

    #[test]
    fn slider_and_select_build_without_panicking() {
        let ctx = ctx();
        let mut value = 5_i32;
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add(slider(&mut value, 0..=10));
                select(ui, "test-select", "Choice").show_ui(ui, |ui| {
                    ui.label("Option");
                });
            });
        });
    }

    /// [`select_opens_above`] can only see the popup it's predicting if
    /// [`select_button_id`] derives the same `Id` `ComboBox` does — and
    /// that derivation is a double hash of the salt, which is easy to get
    /// wrong in a way nothing else notices: a mismatched id just makes
    /// every lookup miss and the arrow point down forever (X.50).
    ///
    /// So this drives a real select open with a real click and asks *egui*
    /// whether the popup behind our id is the one that opened.
    #[test]
    fn our_select_id_is_the_one_egui_gives_the_combo_box() {
        let ctx = ctx();
        let mut button_id = None;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 300.0));
        let mut frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    button_id = Some(select_button_id(ui, "test-select"));
                    select(ui, "test-select", "Choice").show_ui(ui, |ui| {
                        ui.label("Option");
                    });
                });
            });
        };
        frame(vec![]);
        // The select is the panel's first widget, so its button is under
        // the panel's top-left corner.
        let pos = screen.min + Vec2::new(30.0, 20.0);
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(vec![egui::Event::PointerMoved(pos), click(true)]);
        frame(vec![click(false)]);

        let button_id = button_id.expect("the select was laid out");
        assert!(
            egui::ComboBox::is_open(&ctx, button_id),
            "clicking the select opened a popup egui doesn't file under the id \
             we predict its placement with"
        );
    }

    /// The arrow has to agree with the popup: a select low enough that its
    /// menu can't fit below gets an up-arrow, and one with room below keeps
    /// the down-arrow (X.50).
    #[test]
    fn select_arrow_follows_the_popup() {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(480.0, 560.0));
        let field = |top: f32| {
            egui::Rect::from_min_size(egui::pos2(20.0, top), Vec2::new(SELECT_WIDTH, 32.0))
        };
        let menu = Vec2::new(SELECT_WIDTH, 160.0);

        // Bottom of the window (where the LTC strip's selects live): no
        // room for 160px of menu below 500, so it opens upwards.
        assert!(popup_lands_above(screen, field(500.0), menu));
        // Top of the window: fits below, arrow stays down.
        assert!(!popup_lands_above(screen, field(40.0), menu));
        // Never-opened menu — egui assumes zero height, which always fits
        // below, so we must not pre-emptively flip the arrow.
        assert!(!popup_lands_above(
            screen,
            field(500.0),
            Vec2::new(SELECT_WIDTH, 0.0)
        ));
    }
}

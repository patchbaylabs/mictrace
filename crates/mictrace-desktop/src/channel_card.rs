//! The channel card's geometry and painting (spec/05-desktop-ui.md §5.2).
//!
//! `app.rs` owns *interaction* — clicks, the moded solo/timeline split, the
//! context menu, the photo texture cache — and this module owns everything
//! the card looks like. Both card paths (`show_card` in server mode,
//! `show_network_card` in client mode) paint through exactly these
//! functions, which is what keeps spec/05 §5.2's "client-mode card parity"
//! true by construction rather than by two code paths agreeing to match.
//!
//! ## Why the card is laid out, not stacked
//!
//! The card used to be an `egui::Frame` wrapping a `vertical()` of widgets,
//! with each row's height inferred from its content and the waveform handed
//! whatever vertical space happened to be left. That made the card's fixed
//! square footprint an emergent property of nine separate widgets, defended
//! by a unit test and a 30-line comment explaining the arithmetic.
//!
//! [`CardLayout::new`] instead divides the square top-down, in one place, and
//! hands back a rect per element. Nothing can overflow the card because
//! nothing is allowed to size itself, adding a zoom level is a table entry
//! rather than a re-derivation, and every element is painted with `Painter`
//! — which spec/05 §5.10 already asks for on the custom-drawn parts, and
//! which is what makes 128 cards at 30 Hz cheap.
//!
//! ## Reading the card
//!
//! ```text
//! ┌──────────────────────────────┐
//! │▎ANNA REYES              12   │  who — the one thing read at distance
//! │▎Lav 1                    ●   │  what — channel name, mic-check pip
//! │▎▇▇▇▇▇▇▇▇▏░░░░░░┊     -18.2   │  level — zone meter, peak tick, dB
//! │▎▁▂▄▆▄▂▁▁▁▃▅▂▁▁▁▂▄▂▁▁▄▆▄▂▁    │  ~60 s of audio
//! │▎▁▁▂▁▆▁▁▁▁▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁    │  fault-detection score
//! │▎▂▄▆ ▂▃▁  A◯ B⬤      ▇▇▇ 74%  │  RF · antenna · battery
//! └──────────────────────────────┘
//! ```
//!
//! Top-to-bottom is identity → level → history → radio, i.e. ordered by how
//! often an operator needs it mid-show. The old card interleaved them
//! ("-120.0 dB pk -120.0" sat between the name and the waveform) and spent
//! three labelled rows — `FD`, `RF`, `BATT` — on telemetry that is absent on
//! most channels of most shows, so those rows read as three dashes.

use egui::{pos2, vec2, Color32, FontId, Painter, Rect, Stroke, StrokeKind, Ui, Vec2};

use crate::theme;
use crate::viewmodel::{CardMicCheck, ChannelCardVm, ListenState, PatchState};
use mictrace_core::groups::GroupColor;

/// spec/05 §5.2's "Sized to fit (4 zoom levels: micro = meter + name only …
/// large = full card)".
///
/// This is the grid's density control, and at 128 channels it is the
/// difference between a scrollable wall and a room-readable one: a 1512 px
/// wide window fits 8 cards per row at [`CardZoom::Normal`] but 19 at
/// [`CardZoom::Micro`], which is a whole 128-channel show on one screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum CardZoom {
    /// Name + meter. spec/05 §5.2's "micro zoom drops the photo either way".
    Micro,
    /// Adds the dB readout and the audio history lane.
    Small,
    /// Everything. The default.
    #[default]
    Normal,
    /// Everything, larger — a mix-position screen, or a show small enough
    /// that the grid has room to spare.
    Large,
}

impl CardZoom {
    pub const ALL: [CardZoom; 4] = [
        CardZoom::Micro,
        CardZoom::Small,
        CardZoom::Normal,
        CardZoom::Large,
    ];

    pub fn label(self) -> &'static str {
        match self {
            CardZoom::Micro => "Micro",
            CardZoom::Small => "Small",
            CardZoom::Normal => "Normal",
            CardZoom::Large => "Large",
        }
    }

    /// The card's footprint.
    ///
    /// Square from [`CardZoom::Small`] up (spec/05 §5.2's mock). **Micro is
    /// deliberately a wide strip**: it carries only a name and a meter, and
    /// a square micro card spent half its height on nothing — while the
    /// name, the only text on it, truncated to about six characters. Same
    /// area per card, spent on the axis that carries the information.
    pub fn size(self) -> Vec2 {
        match self {
            CardZoom::Micro => vec2(124.0, 46.0),
            CardZoom::Small => Vec2::splat(128.0),
            CardZoom::Normal => Vec2::splat(168.0),
            CardZoom::Large => Vec2::splat(232.0),
        }
    }

    pub fn next_larger(self) -> Option<CardZoom> {
        match self {
            CardZoom::Micro => Some(CardZoom::Small),
            CardZoom::Small => Some(CardZoom::Normal),
            CardZoom::Normal => Some(CardZoom::Large),
            CardZoom::Large => None,
        }
    }

    pub fn next_smaller(self) -> Option<CardZoom> {
        match self {
            CardZoom::Micro => None,
            CardZoom::Small => Some(CardZoom::Micro),
            CardZoom::Normal => Some(CardZoom::Small),
            CardZoom::Large => Some(CardZoom::Normal),
        }
    }

    /// spec/05 §5.2: "Micro zoom drops the photo either way."
    pub fn shows_photo(self) -> bool {
        self != CardZoom::Micro
    }

    /// The channel index on the card face — only at the zooms that have a
    /// second identity row to put it on (see [`CardLayout::index`]). Sharing
    /// the name's row costs the name about a third of its width, which at
    /// these sizes is the difference between "Marcus Webb" and "Marcus…".
    pub fn shows_index(self) -> bool {
        self.shows_channel_name()
    }

    /// The channel's own name, under the actor's. Dropped at the two small
    /// zooms, where the actor name is the only identity there's room for and
    /// the header tooltip still carries both.
    pub fn shows_channel_name(self) -> bool {
        matches!(self, CardZoom::Normal | CardZoom::Large)
    }

    pub fn shows_level_readout(self) -> bool {
        self != CardZoom::Micro
    }

    pub fn shows_waveform(self) -> bool {
        self != CardZoom::Micro
    }

    /// FD sparkline + the RF/quality/battery strip. Both are per-channel
    /// diagnostics rather than "is this mic live", so they're what the
    /// smaller zooms trade away first.
    pub fn shows_diagnostics(self) -> bool {
        matches!(self, CardZoom::Normal | CardZoom::Large)
    }

    fn name_size(self) -> f32 {
        match self {
            CardZoom::Micro => 11.0,
            CardZoom::Small => 12.0,
            CardZoom::Normal => 13.5,
            CardZoom::Large => 17.0,
        }
    }

    fn detail_size(self) -> f32 {
        match self {
            CardZoom::Micro => 9.0,
            CardZoom::Small => 9.5,
            CardZoom::Normal => 10.5,
            CardZoom::Large => 12.5,
        }
    }

    fn readout_size(self) -> f32 {
        match self {
            CardZoom::Micro => 9.0,
            CardZoom::Small => 10.0,
            CardZoom::Normal => 12.0,
            CardZoom::Large => 15.0,
        }
    }

    fn padding(self) -> f32 {
        match self {
            CardZoom::Micro => 5.0,
            CardZoom::Small => 7.0,
            CardZoom::Normal => 9.0,
            CardZoom::Large => 12.0,
        }
    }

    fn meter_height(self) -> f32 {
        match self {
            // Micro's meter is the card's only graphic, so it gets the
            // height the waveform would have taken at the larger zooms.
            CardZoom::Micro => 11.0,
            CardZoom::Small => 9.0,
            CardZoom::Normal => 11.0,
            CardZoom::Large => 14.0,
        }
    }

    fn fd_height(self) -> f32 {
        match self {
            CardZoom::Large => 18.0,
            _ => 12.0,
        }
    }

    fn telemetry_height(self) -> f32 {
        match self {
            CardZoom::Large => 16.0,
            _ => 13.0,
        }
    }
}

/// Width of the group-colour stripe down the card's left edge (spec/05
/// §5.2's "group color on the edge").
const GROUP_EDGE_W: f32 = 4.0;
/// Gap between stacked elements inside the card.
const GAP: f32 = 4.0;

/// Every sub-rect of one card, resolved in one pass so nothing can overflow
/// the square. Absent elements are `None` rather than zero-sized rects, so a
/// painter can't accidentally draw a 0 px lane.
pub struct CardLayout {
    pub outer: Rect,
    pub group_edge: Rect,
    pub name: Rect,
    /// Right-aligned channel index. `None` at [`CardZoom::Micro`], which
    /// spec/05 §5.2 defines as "meter + name only" — at 76 px a card cannot
    /// carry a name, an index and a mic-check pip on one row without the
    /// name truncating to two characters, and the name is the half an
    /// operator reads by. The index stays in the header tooltip.
    pub index: Option<Rect>,
    pub channel_name: Option<Rect>,
    /// Mic-check pip, top-right corner of the card.
    pub pip: Rect,
    /// OSC focus-pin badge (spec/03 §3.8, spec/05 §5.2, TODO M5.15),
    /// top-left corner — mirrors `pip`'s corner-badge sizing/inset on the
    /// opposite side, offset past the group-edge strip so it never sits on
    /// top of that color.
    pub focus_badge: Rect,
    pub meter: Rect,
    /// dB readout, right-aligned on the meter's row (the meter is narrowed
    /// to make room). `None` at micro zoom, where the meter takes the row.
    pub readout: Option<Rect>,
    pub waveform: Option<Rect>,
    pub fd: Option<Rect>,
    pub telemetry: Option<Rect>,
}

impl CardLayout {
    /// Divides `outer` top-down. The one place card geometry is decided.
    pub fn new(outer: Rect, zoom: CardZoom) -> Self {
        let pad = zoom.padding();
        let content = Rect::from_min_max(
            pos2(outer.left() + GROUP_EDGE_W + pad, outer.top() + pad),
            pos2(outer.right() - pad, outer.bottom() - pad),
        );

        let group_edge =
            Rect::from_min_max(outer.min, pos2(outer.left() + GROUP_EDGE_W, outer.bottom()));

        let name_h = zoom.name_size() * 1.35;
        let detail_h = zoom.detail_size() * 1.4;
        // A fixed-width right-hand gutter for the channel index, so a long
        // actor name truncates against it instead of colliding with it.
        let index_w = (zoom.detail_size() * 2.4).max(16.0);

        // The pip sits in the card's corner rather than in the flow — it is
        // a status mark on the card, not a row of it — so whatever shares
        // the top row with it has to keep clear of its gutter.
        let pip_r = (zoom.detail_size() * 0.42).max(3.5);
        let pip_inset = pad.min(7.0) + pip_r;
        let pip = Rect::from_center_size(
            pos2(outer.right() - pip_inset, outer.top() + pip_inset),
            Vec2::splat(pip_r * 2.0),
        );
        let pip_gutter = outer.right() - (pip.left() - GAP);
        let focus_badge = Rect::from_center_size(
            pos2(
                outer.left() + GROUP_EDGE_W + pip_inset,
                outer.top() + pip_inset,
            ),
            Vec2::splat(pip_r * 2.0),
        );

        // Where the index goes depends on whether there's a second identity
        // row to put it on. Given one, it pairs with the channel name and
        // the actor name gets the whole top row — which is the row read at
        // distance, so it should be the row that truncates last. Without one
        // it shares the top row, keeping clear of the pip's corner.
        let mut y = content.top();
        // The actor name always owns the top row outright, taking everything
        // the mic-check pip's corner doesn't — it is the row read at
        // distance, so it should be the last thing to truncate. The index,
        // where shown, pairs with the channel name on the row below.
        let name = Rect::from_min_size(
            pos2(content.left(), y),
            vec2((content.width() - pip_gutter).max(1.0), name_h),
        );
        let index = zoom.shows_index().then(|| {
            Rect::from_min_size(
                pos2(content.right() - index_w, y + name_h),
                vec2(index_w, detail_h),
            )
        });
        y += name_h;

        let channel_name = zoom.shows_channel_name().then(|| {
            let r = Rect::from_min_size(
                pos2(content.left(), y),
                vec2((content.width() - index_w - GAP).max(1.0), detail_h),
            );
            y += detail_h;
            r
        });

        // Bottom-up: the fixed-height diagnostics rows are reserved before
        // the waveform, so the waveform absorbs the slack instead of the
        // telemetry strip falling off the bottom of the card.
        let mut bottom = content.bottom();
        let telemetry = zoom.shows_diagnostics().then(|| {
            let h = zoom.telemetry_height();
            let r = Rect::from_min_size(pos2(content.left(), bottom - h), vec2(content.width(), h));
            bottom -= h + GAP;
            r
        });
        let fd = zoom.shows_diagnostics().then(|| {
            let h = zoom.fd_height();
            let r = Rect::from_min_size(pos2(content.left(), bottom - h), vec2(content.width(), h));
            bottom -= h + GAP;
            r
        });

        let meter_h = zoom.meter_height();
        let meter_top = y + GAP;
        let readout_w = if zoom.shows_level_readout() {
            zoom.readout_size() * 3.4
        } else {
            0.0
        };
        let meter = Rect::from_min_size(
            pos2(content.left(), meter_top),
            vec2(
                (content.width() - readout_w - if readout_w > 0.0 { GAP } else { 0.0 }).max(1.0),
                meter_h,
            ),
        );
        let readout = zoom.shows_level_readout().then(|| {
            Rect::from_min_size(
                pos2(content.right() - readout_w, meter_top),
                vec2(readout_w, meter_h),
            )
        });

        let waveform_top = meter_top + meter_h + GAP;
        let waveform = (zoom.shows_waveform() && bottom - waveform_top >= 8.0).then(|| {
            Rect::from_min_max(
                pos2(content.left(), waveform_top),
                pos2(content.right(), bottom),
            )
        });

        Self {
            outer,
            group_edge,
            name,
            index,
            channel_name,
            pip,
            focus_badge,
            meter,
            readout,
            waveform,
            fd,
            telemetry,
        }
    }
}

/// The card's base surface, painted first — the headshot overlay and then
/// [`paint_alert_tint`] go on top of it, in that order, which is what makes
/// spec/05 §5.2's "alert tints composite _above_ the photo" fall out of the
/// call order rather than needing any z-index bookkeeping.
pub fn paint_base(painter: &Painter, rect: Rect, hovered: bool) {
    let base = if hovered {
        theme::BG_CARD_HOVER
    } else {
        theme::BG_CARD
    };
    painter.rect_filled(rect, theme::RADIUS_CARD, base);
}

/// The card's hairline border, painted last so neither the headshot nor the
/// content can bleed over the card's edge.
pub fn paint_border(painter: &Painter, layout: &CardLayout) {
    painter.rect_stroke(
        layout.outer,
        theme::RADIUS_CARD,
        Stroke::new(1.0, theme::STROKE_CARD),
        StrokeKind::Inside,
    );
}

/// spec/05 §5.2's "alert states tint the whole card" (peak = red flash,
/// FD = amber, silence = blue-grey).
///
/// Deliberately *not* the flat 35 %-alpha wash this used to be. That wash sat
/// over the headshot and the metrics equally, so a card in alert was a card
/// you could no longer read the level off — exactly when the level is the
/// thing you need. It now reads as a saturated top bar plus a coloured
/// border with only a light wash behind: unmistakable across a booth, and
/// every number underneath still legible.
///
/// `pulse` is 0..=1; the caller animates it for the peak alert's "flash"
/// and holds it steady for the others.
pub fn paint_alert_tint(painter: &Painter, rect: Rect, rgb: (u8, u8, u8), pulse: f32) {
    let (r, g, b) = rgb;
    let pulse = pulse.clamp(0.0, 1.0);
    let color = Color32::from_rgb(r, g, b);
    painter.rect_filled(
        rect,
        theme::RADIUS_CARD,
        Color32::from_rgba_unmultiplied(r, g, b, (pulse * 46.0) as u8),
    );
    // Top bar: the alert's loudest, cheapest signal. Inset by the corner
    // radius so the card's rounded corners stay clean.
    let bar = Rect::from_min_max(
        pos2(
            rect.left() + f32::from(theme::RADIUS_CARD),
            rect.top() + 1.0,
        ),
        pos2(
            rect.right() - f32::from(theme::RADIUS_CARD),
            rect.top() + 4.0,
        ),
    );
    painter.rect_filled(bar, 0.0, color);
    painter.rect_stroke(
        rect,
        theme::RADIUS_CARD,
        Stroke::new(1.5, color.gamma_multiply(0.45 + 0.55 * pulse)),
        StrokeKind::Inside,
    );
}

/// spec/04 §4.1's "color-inherit-from-group" as a stripe down the card's
/// left edge. Ungrouped channels paint nothing at all — never a fake default
/// swatch.
pub fn paint_group_edge(painter: &Painter, layout: &CardLayout, color: Option<GroupColor>) {
    let Some(color) = color else { return };
    // The stripe can't round its own corners to match the card's. It is
    // [`GROUP_EDGE_W`] (4 px) wide and the card's corners are
    // [`theme::RADIUS_CARD`] (6 px), and egui clamps a corner radius to half
    // the rect's shortest side — so asking for a 6 px curve on a 4 px-wide
    // rect yielded a 2 px one, and the stripe's nearly-square top-left
    // poked out past the card's much rounder corner.
    //
    // So paint the *card's* shape in the group colour and clip it to the
    // stripe's column: the outer edge is the card's own curve by
    // construction rather than an approximation of it, and can't drift if
    // either constant changes. The stripe tapers away over the corner
    // exactly as the card's fill does.
    //
    // Intersecting with the painter's existing clip rect rather than
    // replacing it — `with_clip_rect` overwrites, and the grid scrolls, so
    // replacing would let a half-scrolled card paint its stripe outside the
    // viewport.
    let clip = layout.group_edge.intersect(painter.clip_rect());
    painter.with_clip_rect(clip).rect_filled(
        layout.outer,
        theme::RADIUS_CARD,
        Color32::from_rgba_unmultiplied(color.r, color.g, color.b, color.a),
    );
}

/// A single line of text, truncated with an ellipsis rather than wrapped —
/// a card is one line tall per field, and a wrapped actor name would push
/// the meter off the bottom of a fixed-size card.
fn single_line(
    ui: &Ui,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id: font,
            color,
            ..Default::default()
        },
    );
    job.wrap = egui::text::TextWrapping {
        max_width,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.painter().layout_job(job)
}

/// The identity block: who, then what, then which strip on the console.
///
/// The channel index moved out of a hover tooltip and back onto the card as
/// a faint right-aligned number. A tooltip is the wrong home for it — the
/// index is what a tech is given over comms ("check thirty-seven"), so it
/// has to be findable by scanning, but it is *not* what they think in, so it
/// stays [`theme::TEXT_FAINT`] and never competes with the name.
#[allow(clippy::too_many_arguments)]
pub fn paint_header(
    ui: &Ui,
    layout: &CardLayout,
    zoom: CardZoom,
    lead: &str,
    channel_name: &str,
    channel_index: u32,
    spare: bool,
    dimmed: bool,
) {
    let painter = ui.painter();
    let alpha = if dimmed { 0.45 } else { 1.0 };

    // spec/04 §4.1's SPARE badge: the only visual difference on a spare
    // card (never dimmed). Skipped when the name rect is too narrow to
    // spare the room — the header tooltip says "spare" in that case.
    let mut name_width = layout.name.width();
    if spare {
        let badge = single_line(
            ui,
            "SPARE",
            theme::mono(zoom.detail_size()),
            theme::TEXT_DIM.gamma_multiply(alpha),
            f32::INFINITY,
        );
        let badge_w = badge.size().x + 8.0;
        if layout.name.width() > badge_w * 2.5 {
            let rect = Rect::from_min_size(
                pos2(
                    layout.name.right() - badge_w,
                    layout.name.center().y - badge.size().y / 2.0 - 1.0,
                ),
                egui::vec2(badge_w, badge.size().y + 2.0),
            );
            painter.rect_stroke(
                rect,
                theme::RADIUS_LANE,
                Stroke::new(1.0, theme::TEXT_FAINT.gamma_multiply(alpha)),
                StrokeKind::Inside,
            );
            painter.galley(
                pos2(rect.left() + 4.0, rect.top() + 1.0),
                badge,
                theme::TEXT_DIM,
            );
            name_width -= badge_w + 4.0;
        }
    }

    let name = single_line(
        ui,
        lead,
        theme::text(zoom.name_size()),
        theme::TEXT.gamma_multiply(alpha),
        name_width,
    );
    painter.galley(
        pos2(
            layout.name.left(),
            layout.name.center().y - name.size().y / 2.0,
        ),
        name,
        theme::TEXT,
    );

    if let Some(rect) = layout.index {
        let index = single_line(
            ui,
            &format!("{channel_index}"),
            theme::mono(zoom.detail_size()),
            theme::TEXT_FAINT.gamma_multiply(alpha),
            rect.width(),
        );
        painter.galley(
            pos2(
                rect.right() - index.size().x,
                rect.center().y - index.size().y / 2.0,
            ),
            index,
            theme::TEXT_FAINT,
        );
    }

    if let Some(rect) = layout.channel_name {
        let galley = single_line(
            ui,
            channel_name,
            theme::text(zoom.detail_size()),
            theme::TEXT_DIM.gamma_multiply(alpha),
            rect.width(),
        );
        painter.galley(
            pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
            galley,
            theme::TEXT_DIM,
        );
    }
}

/// spec/04 §4.2's tri-state mic-check mark: orange unchecked, green checked,
/// red attention. Unchecked is painted too, so a card still waiting on its
/// check is visible at a glance.
pub fn paint_mic_check_pip(painter: &Painter, layout: &CardLayout, state: CardMicCheck) {
    let color = match state {
        CardMicCheck::Unchecked => theme::MIC_CHECK_PIP_UNCHECKED,
        CardMicCheck::Checked => theme::OK,
        CardMicCheck::Attention => theme::MIC_CHECK_PIP_ATTENTION,
    };
    let c = layout.pip.center();
    let r = layout.pip.width() / 2.0;
    // Dark halo first: the pip has to survive landing on a bright patch of
    // headshot.
    painter.circle_filled(c, r + 1.5, theme::MIC_CHECK_PIP_HALO);
    painter.circle_filled(c, r, color);
}

/// The OSC focus pin (spec/03 §3.8, spec/05 §5.2, TODO M5.15) — painted last
/// in `paint_channel_card`'s layering order (after
/// [`paint_listen_ring`](paint_listen_ring)), so it sits above every alert
/// tint/listen ring, same "survives a bright headshot" dark-halo-first shape
/// as [`paint_mic_check_pip`]. A no-op when this channel isn't the one
/// currently pinned (the caller checks `layout`'s owning card's channel
/// against `MictraceApp::focus_pin` — this function only draws, it doesn't
/// decide *which* card gets called).
pub fn paint_focus_pin(painter: &Painter, layout: &CardLayout) {
    let c = layout.focus_badge.center();
    let r = layout.focus_badge.width() / 2.0;
    painter.circle_filled(c, r + 1.5, theme::MIC_CHECK_PIP_HALO);
    painter.circle_filled(c, r, theme::FOCUS_PIN);
}

/// The level meter (spec/05 §5.2's "live RMS bar, value, peak-hold").
///
/// Three things in one strip:
/// - **Length** is the RMS level, on [`theme`]'s -60..0 dBFS scale.
/// - **Colour** comes from the scale *position*, not the level, so the green
///   → amber → red boundaries sit at fixed x — see
///   [`theme::meter_zone_color`] for why that's what makes a wall of meters
///   scannable.
/// - **The tick** is peak-hold. It used to be the text "pk -120.0" beside
///   the RMS number, which cost a whole card row to say something a 2 px
///   line says better and in-place.
pub fn paint_meter(painter: &Painter, rect: Rect, rms_db: f32, peak_db: f32, clip: bool) {
    painter.rect_filled(rect, theme::RADIUS_LANE, theme::BG_SUNKEN);

    let w = rect.width();
    let fill = theme::meter_fraction(rms_db) * w;
    if fill > 0.5 {
        let warn_x = theme::meter_fraction(theme::METER_WARN_DB) * w;
        let danger_x = theme::meter_fraction(theme::METER_DANGER_DB) * w;
        for (from, to, color) in [
            (0.0, warn_x, theme::OK),
            (warn_x, danger_x, theme::WARN),
            (danger_x, w, theme::DANGER),
        ] {
            let end = fill.min(to);
            if end <= from {
                break;
            }
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left() + from, rect.top()),
                    pos2(rect.left() + end, rect.bottom()),
                ),
                theme::RADIUS_LANE,
                color,
            );
        }
    }

    // Peak-hold, drawn bright rather than coloured: it has to be findable
    // against whichever zone colour it happens to land on.
    let peak = theme::meter_fraction(peak_db);
    if peak > 0.0 {
        let x = rect.left() + peak * w;
        painter.rect_filled(
            Rect::from_min_max(pos2(x - 1.0, rect.top()), pos2(x + 1.0, rect.bottom())),
            0.0,
            theme::TEXT,
        );
    }

    if clip {
        // A solid cap on the meter's right end. The old card printed the
        // word "CLIP" on its own row, which both cost a row and moved every
        // row below it the moment a channel clipped.
        let cap = Rect::from_min_max(pos2(rect.right() - 4.0, rect.top()), rect.max);
        painter.rect_filled(cap, theme::RADIUS_LANE, theme::DANGER);
    }
}

/// The card's patch-state marker centred on the meter's track (spec/05
/// §5.2): "UNPATCHED" when no patch entry feeds the card, "NO INPUT n" when
/// it's patched to an input the interface doesn't have. Plain text on the
/// sunken track, no alert tint, painted into rects the layout already
/// reserves, so nothing moves between states. Unpatched is the quiet register
/// of the "--" readout; a missing input is the advisory amber (the card was
/// patched on purpose and is silent for a fixable reason).
pub fn paint_patch_state(ui: &Ui, rect: Rect, zoom: CardZoom, dimmed: bool, state: PatchState) {
    let Some(label) = state.label() else {
        return;
    };
    let color = match state {
        PatchState::MissingInput(_) => theme::AMBER_ADVISORY,
        _ => theme::TEXT_FAINT,
    };
    let alpha = if dimmed { 0.45 } else { 1.0 };
    let size = (zoom.readout_size() * 0.85).min(rect.height());
    let galley = single_line(
        ui,
        &label,
        theme::mono(size),
        color.gamma_multiply(alpha),
        (rect.width() - 4.0).max(1.0),
    );
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
}

/// The dB readout beside the meter, in tabular monospace so it holds still
/// while the level moves (see [`theme::mono`]).
pub fn paint_readout(ui: &Ui, rect: Rect, zoom: CardZoom, rms_db: f32, dimmed: bool) {
    let alpha = if dimmed { 0.45 } else { 1.0 };
    // Below the meter's floor there is no level to report, and "-120.0"
    // is six characters of false precision saying "silent".
    let (label, color) = if rms_db <= theme::METER_FLOOR_DB {
        ("--".to_string(), theme::TEXT_FAINT)
    } else {
        // Only the meter's top zone recolours the number. Tinting it across
        // the whole range would make the readout a second, redundant copy of
        // the meter's colour instead of a value you read.
        let zone = theme::meter_zone_color(rms_db);
        let color = if zone == theme::DANGER {
            theme::DANGER
        } else {
            theme::TEXT
        };
        (format!("{rms_db:.1}"), color)
    };
    let galley = single_line(
        ui,
        &label,
        theme::mono(zoom.readout_size()),
        color.gamma_multiply(alpha),
        rect.width(),
    );
    ui.painter().galley(
        pos2(
            rect.right() - galley.size().x,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
}

/// How a history lane renders its background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneStyle {
    /// A recessed well — the audio half-waveform, which is the card's one
    /// large graphic and earns being cut into the surface.
    Well,
    /// Baseline only, painted straight onto the card. The FD sparkline uses
    /// this: a second filled dark rectangle directly under the first made
    /// the card read as a stack of holes rather than a signal above a
    /// diagnostic.
    Open,
}

/// A history lane — the half-waveform and the FD sparkline are the same
/// widget with different data, scale, colour and background.
///
/// `values` are already decimated to one entry per pixel column by the
/// caller (spec/05 §5.10: "Decimated data arrives pre-shaped … so painting
/// is O(columns), never O(samples)"), and `full_scale` is the value that
/// fills the lane's height.
pub fn paint_history_lane(
    painter: &Painter,
    rect: Rect,
    values: &[f32],
    full_scale: f32,
    color: Color32,
    style: LaneStyle,
    dimmed: bool,
) {
    if style == LaneStyle::Well {
        painter.rect_filled(rect, theme::RADIUS_LANE, theme::BG_SUNKEN);
    }
    // A baseline, always — an empty lane has to read as "a lane, with
    // nothing in it yet" rather than as a hole in the card. Before this the
    // pre-session grid was 24 cards of stacked black rectangles.
    painter.line_segment(
        [
            pos2(rect.left(), rect.bottom() - 0.5),
            pos2(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0, theme::STROKE_SUBTLE),
    );
    if values.is_empty() || full_scale <= 0.0 {
        return;
    }
    let color = if dimmed {
        color.gamma_multiply(0.4)
    } else {
        color
    };
    let count = values.len() as f32;
    let usable = rect.height() - 1.0;
    let stroke = Stroke::new(1.0, color);
    for (i, &v) in values.iter().enumerate() {
        let h = (v / full_scale).clamp(0.0, 1.0) * usable;
        if h <= 0.0 {
            continue;
        }
        let x = rect.left() + (i as f32 + 0.5) * rect.width() / count;
        painter.line_segment(
            [pos2(x, rect.bottom() - 0.5), pos2(x, rect.bottom() - h)],
            stroke,
        );
    }
}

/// RF · diversity antenna · battery, in one strip (spec/05 §5.2).
///
/// The spec mock labels these rows `RF` and `🔋`; this doesn't. Those labels
/// are constant across all 128 cards, so they carry no information once the
/// card has been read twice — and dropping them is what buys the whole strip
/// enough width to be legible at [`CardZoom::Normal`]. Shape and colour do
/// the disambiguating instead: blue vertical bars are RF, a labelled pair of
/// circles is the diversity antenna, a horizontal pill with a percentage is
/// the battery. The strip carries a hover tooltip for anyone reading the
/// card for the first time.
///
/// ## The strip's contents depend on the receiver family
///
/// Which fields are drawn comes from [`ChannelCardVm::telemetry_profile`],
/// not from which happen to be populated — see [`TelemetryProfile`].
///
/// The distinction matters most for quality. ULX-D/QLX-D and SLX-D report
/// no quality property at all; `shure_slp::derive_quality` synthesises one
/// from dBm using (its own comment) "the same thresholds the reference
/// implementation uses for its 5-bar RF display", so drawing it would put
/// the RF bar's own number next to the RF bar. Axient Digital *does* report
/// a real 0-5 value, so its profile draws the dots — and the ULX-D profile
/// spends that space on the diversity antenna instead, which is a genuinely
/// separate signal that ULX-D reports and AD also has.
///
/// `quality` is untouched and still populated on every family: `alerts.rs`'s
/// RF-correlation fusion reads it (spec/08 §8.3's "quality drop" clause), so
/// what a profile draws never changes what alerts see.
///
/// An unbound channel — no telemetry source, or no reading yet — gets a
/// faint baseline rather than fake zeroed bars, so "this receiver says the
/// battery is flat" and "nothing is telling me about this channel" can never
/// look alike.
pub fn paint_telemetry(painter: &Painter, ui: &Ui, rect: Rect, card: &ChannelCardVm, dimmed: bool) {
    if !card.has_telemetry() {
        let y = rect.center().y;
        painter.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(1.0, theme::STROKE_SUBTLE),
        );
        return;
    }

    let alpha = if dimmed { 0.45 } else { 1.0 };
    let h = rect.height();
    let mut x = rect.left();

    // RF: one vertical bar per antenna. Carrier-absent dims them rather than
    // hiding them — the last reading is still informative, just stale in a
    // nameable way.
    let rf_color = if card.carrier == Some(false) {
        theme::INFO.gamma_multiply(0.4)
    } else {
        theme::INFO
    }
    .gamma_multiply(alpha);
    for dbm in [card.rf_a_dbm, card.rf_b_dbm].into_iter().flatten() {
        let bar = Rect::from_min_size(pos2(x, rect.top()), vec2(4.0, h));
        painter.rect_filled(bar, 1, theme::BG_SUNKEN);
        let filled = theme::rf_fraction(dbm) * h;
        if filled > 0.0 {
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(x, rect.bottom() - filled),
                    pos2(x + 4.0, rect.bottom()),
                ),
                1,
                rf_color,
            );
        }
        x += 5.5;
    }

    // Quality: five dots, the one place the spec's own glyph vocabulary
    // survives — painted, not typed, because egui's bundled font has no ●.
    //
    // Only for families whose quality is their own measurement
    // (`TelemetryProfile::shows_quality`). On ULX-D/QLX-D and SLX-D the
    // value exists but is `derive_quality` re-encoding the RF bar beside
    // it, so drawing it would be the same number twice.
    if let Some(quality) = card
        .quality
        .filter(|_| card.telemetry_profile.shows_quality())
    {
        x += 4.0;
        let r = (h * 0.16).clamp(1.8, 2.6);
        let step = r * 2.0 + 2.0;
        for i in 0..5u8 {
            let c = pos2(x + r + step * f32::from(i), rect.center().y);
            if i < quality.min(5) {
                painter.circle_filled(c, r, theme::OK.gamma_multiply(alpha));
            } else {
                painter.circle_stroke(
                    c,
                    r,
                    Stroke::new(1.0, theme::TEXT_FAINT.gamma_multiply(alpha)),
                );
            }
        }
        x += step * 5.0;
    }

    // Diversity antenna: `A◯ B⬤`, filled = the antenna the receiver is
    // currently listening on. Labelled beside each circle rather than above
    // it — the strip is 13 px tall, and a stacked label would leave both
    // rows under 7 px.
    //
    // Sampled at the RF poll's 1 Hz, far slower than the receiver actually
    // switches, so this reads as "which antenna is carrying this pack" and
    // not as a faithful trace of every flip.
    if let Some(antennas) = card
        .antennas
        .filter(|_| card.telemetry_profile.shows_antennas())
    {
        x += 4.0;
        let r = (h * 0.22).clamp(2.4, 3.4);
        let font = theme::mono((h * 0.62).clamp(8.0, 10.0));
        for (label, active) in [("A", antennas.a), ("B", antennas.b)] {
            let galley = single_line(
                ui,
                label,
                font.clone(),
                theme::TEXT_FAINT.gamma_multiply(alpha),
                rect.width(),
            );
            let text_w = galley.size().x;
            painter.galley(
                pos2(x, rect.center().y - galley.size().y / 2.0),
                galley,
                theme::TEXT_FAINT.gamma_multiply(alpha),
            );
            let c = pos2(x + text_w + 2.0 + r, rect.center().y);
            if active {
                painter.circle_filled(c, r, theme::INFO.gamma_multiply(alpha));
            } else {
                painter.circle_stroke(
                    c,
                    r,
                    Stroke::new(1.0, theme::TEXT_FAINT.gamma_multiply(alpha)),
                );
            }
            x += text_w + 2.0 + r * 2.0 + 5.0;
        }
    }

    // Battery: right-aligned, so it lands in the same place on every card
    // regardless of how much RF/quality the receiver reported.
    if let Some(pct) = card.battery {
        let color = theme::battery_color(pct).gamma_multiply(alpha);
        let font = theme::mono((h * 0.72).clamp(8.0, 11.0));
        let text = format!("{pct}%");
        let galley = single_line(ui, &text, font, color, rect.width());
        let text_x = rect.right() - galley.size().x;
        painter.galley(
            pos2(text_x, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );

        let pill_w = (h * 1.9).min((text_x - x - 4.0).max(0.0));
        if pill_w > 6.0 {
            let pill = Rect::from_min_size(
                pos2(text_x - 4.0 - pill_w, rect.center().y - h * 0.30),
                vec2(pill_w, h * 0.60),
            );
            painter.rect_filled(pill, 1, theme::BG_SUNKEN);
            let mut filled = pill;
            filled.set_width(pill_w * f32::from(pct.min(100)) / 100.0);
            painter.rect_filled(filled, 1, color);
        }
    }

    ui.interact(
        rect,
        ui.scope_id().with(("telemetry", card.channel)),
        egui::Sense::hover(),
    )
    .on_hover_text(
        "RF level per antenna · which diversity antenna is active · transmitter battery",
    );
}

/// spec/05 §5.2's "bright accent highlight ring around every solo'd card so
/// the current listen set is legible across the whole grid at a glance".
///
/// Drawn *outside* the card's own border rather than over it, so the ring
/// reads as a halo around the card instead of recolouring its edge — at
/// micro zoom, where a card is 76 px, an inside ring ate a visible fraction
/// of the card's content.
pub fn paint_listen_ring(painter: &Painter, layout: &CardLayout, listen: ListenState) {
    let color = match listen {
        ListenState::None => return,
        ListenState::Soloed => theme::ACCENT,
        ListenState::Multi => theme::ACCENT_MULTI,
    };
    let rect = layout.outer;
    painter.rect_stroke(
        rect.shrink(1.0),
        theme::RADIUS_CARD,
        Stroke::new(2.0, color),
        StrokeKind::Inside,
    );
    painter.rect_stroke(
        rect.expand(1.5),
        theme::RADIUS_CARD + 1,
        Stroke::new(1.0, color.gamma_multiply(0.35)),
        StrokeKind::Outside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_at(zoom: CardZoom) -> CardLayout {
        CardLayout::new(Rect::from_min_size(pos2(0.0, 0.0), zoom.size()), zoom)
    }

    /// `paint_group_edge` clips the card's own rounded shape to the stripe
    /// column instead of rounding the stripe itself, which only works while
    /// the stripe shares the card's left, top and bottom edges — offset any
    /// of them and the clipped curve stops being the card's curve.
    #[test]
    fn the_group_stripe_is_flush_with_the_card_edges_it_borrows_the_curve_from() {
        for zoom in CardZoom::ALL {
            let l = layout_at(zoom);
            assert_eq!(l.group_edge.left(), l.outer.left(), "{zoom:?}");
            assert_eq!(l.group_edge.top(), l.outer.top(), "{zoom:?}");
            assert_eq!(l.group_edge.bottom(), l.outer.bottom(), "{zoom:?}");
            assert_eq!(l.group_edge.width(), GROUP_EDGE_W, "{zoom:?}");
        }
    }

    /// Why the clip exists at all. egui clamps a corner radius to half the
    /// rect's shortest side, so a stripe this narrow can never render the
    /// card's radius itself — it rendered a squarer corner that jutted out
    /// past the card's rounded one. If the stripe ever gets wide enough to
    /// round itself honestly, this fails and the clip can be reconsidered.
    #[test]
    fn the_stripe_is_too_narrow_to_round_itself_to_the_cards_radius() {
        assert!(
            GROUP_EDGE_W / 2.0 < f32::from(theme::RADIUS_CARD),
            "a {GROUP_EDGE_W} px stripe clamps to {} px of radius, not {}",
            GROUP_EDGE_W / 2.0,
            theme::RADIUS_CARD
        );
    }

    /// Nothing may be laid out past the square the grid reserved for it —
    /// the failure this replaces was a battery row hanging outside the
    /// card's own border.
    #[test]
    fn every_element_stays_inside_the_card_at_every_zoom() {
        for zoom in CardZoom::ALL {
            let l = layout_at(zoom);
            let mut rects = vec![("name", l.name), ("pip", l.pip), ("meter", l.meter)];
            for (label, r) in [
                ("index", l.index),
                ("channel_name", l.channel_name),
                ("readout", l.readout),
                ("waveform", l.waveform),
                ("fd", l.fd),
                ("telemetry", l.telemetry),
            ] {
                if let Some(r) = r {
                    rects.push((label, r));
                }
            }
            for (label, r) in rects {
                assert!(
                    l.outer.contains_rect(r),
                    "{zoom:?}: {label} {r:?} escapes card {:?}",
                    l.outer
                );
                assert!(
                    r.width() > 0.0 && r.height() > 0.0,
                    "{zoom:?}: {label} is degenerate ({r:?})"
                );
            }
        }
    }

    /// Stacked elements must not overlap each other — an overlap is how a
    /// long name ends up painted through the meter.
    #[test]
    fn stacked_rows_do_not_overlap_at_any_zoom() {
        for zoom in CardZoom::ALL {
            let l = layout_at(zoom);
            let mut rows: Vec<(&str, Rect)> = vec![("name", l.name)];
            for (label, r) in [
                ("channel_name", l.channel_name),
                ("waveform", l.waveform),
                ("fd", l.fd),
                ("telemetry", l.telemetry),
            ] {
                if let Some(r) = r {
                    rows.push((label, r));
                }
            }
            rows.push(("meter", l.meter));
            rows.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
            for pair in rows.windows(2) {
                let (above, below) = (pair[0], pair[1]);
                assert!(
                    above.1.bottom() <= below.1.top() + 0.01,
                    "{zoom:?}: {} (bottom {}) overlaps {} (top {})",
                    above.0,
                    above.1.bottom(),
                    below.0,
                    below.1.top()
                );
            }
        }
    }

    /// The name has to keep a usable share of the card's width once the
    /// index gutter is taken out of it, at every zoom — otherwise the
    /// header truncates to "A…" on the very cards a tech reads at distance.
    /// The actor name is the card's headline and must never be squeezed by
    /// the furniture around it — this is the regression guard for the
    /// header layout, which previously handed a third of the top row to the
    /// channel index and truncated "Marcus Webb" to "Marcus…" at two of the
    /// four zooms.
    #[test]
    fn the_name_owns_the_top_row_at_every_zoom() {
        for zoom in CardZoom::ALL {
            let l = layout_at(zoom);
            let content = zoom.size().x - GROUP_EDGE_W - 2.0 * zoom.padding();
            let share = l.name.width() / content;
            assert!(
                share >= 0.75,
                "{zoom:?}: name gets only {:.0}% of the content width",
                share * 100.0
            );
            // Whatever else lands on the top row must stay clear of it.
            assert!(
                l.name.right() <= l.pip.left() + 0.01,
                "{zoom:?}: name runs into the mic-check pip"
            );
            if let Some(index) = l.index {
                assert!(
                    index.top() >= l.name.bottom() - 0.01,
                    "{zoom:?}: the index is on the name's row"
                );
            }
        }
    }

    /// Zooms with no second identity row drop the index rather than
    /// shrinking the name to fit it (see `CardZoom::shows_index`).
    #[test]
    fn the_index_only_appears_where_it_has_its_own_row() {
        for zoom in CardZoom::ALL {
            let l = layout_at(zoom);
            assert_eq!(
                l.index.is_some(),
                l.channel_name.is_some(),
                "{zoom:?}: index and channel-name row disagree"
            );
            if let (Some(index), Some(name)) = (l.index, l.channel_name) {
                assert!(
                    name.right() <= index.left() + 0.01,
                    "{zoom:?}: channel name overlaps the index"
                );
            }
        }
    }

    /// spec/05 §5.2's zoom ladder, in order, with micro dropping the photo.
    #[test]
    fn zoom_levels_are_ordered_and_micro_drops_the_photo() {
        let areas: Vec<f32> = CardZoom::ALL
            .iter()
            .map(|z| z.size().x * z.size().y)
            .collect();
        assert!(
            areas.windows(2).all(|w| w[0] < w[1]),
            "zoom footprints are not strictly increasing: {areas:?}"
        );
        // Everything but micro is square (spec/05 §5.2's mock); micro is a
        // wide strip on purpose — see `CardZoom::size`.
        for zoom in &CardZoom::ALL[1..] {
            let s = zoom.size();
            assert_eq!(s.x, s.y, "{zoom:?} is not square");
        }
        assert!(CardZoom::Micro.size().x > CardZoom::Micro.size().y);
        assert!(!CardZoom::Micro.shows_photo());
        assert!(CardZoom::ALL[1..].iter().all(|z| z.shows_photo()));
    }

    #[test]
    fn zoom_stepping_saturates_at_both_ends() {
        assert_eq!(CardZoom::Micro.next_smaller(), None);
        assert_eq!(CardZoom::Large.next_larger(), None);
        let mut z = CardZoom::Micro;
        for expected in &CardZoom::ALL[1..] {
            z = z.next_larger().expect("should step up");
            assert_eq!(z, *expected);
        }
    }

    /// Micro is "meter + name only" per spec/05 §5.2 — if it grew a
    /// waveform or a telemetry strip it would stop being the density
    /// setting that makes 128 channels fit one screen.
    #[test]
    fn micro_zoom_is_name_and_meter_only() {
        let l = layout_at(CardZoom::Micro);
        assert!(l.channel_name.is_none());
        assert!(l.waveform.is_none());
        assert!(l.fd.is_none());
        assert!(l.telemetry.is_none());
        assert!(l.readout.is_none());
        assert!(l.index.is_none());
    }

    /// The meter and its readout share one row and must not collide.
    #[test]
    fn the_readout_sits_beside_the_meter_not_on_it() {
        for zoom in [CardZoom::Small, CardZoom::Normal, CardZoom::Large] {
            let l = layout_at(zoom);
            let readout = l.readout.expect("zoom shows a readout");
            assert!(
                l.meter.right() <= readout.left() + 0.01,
                "{zoom:?}: meter overlaps its readout"
            );
            assert!((l.meter.top() - readout.top()).abs() < 0.01);
        }
    }
}

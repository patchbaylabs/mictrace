//! Card photo styles (spec/05-desktop-ui.md §5.2, §5.9, TODO M5.12): the
//! headshot overlay's layer math (pure, unit-tested below) plus the
//! per-path `egui::TextureHandle` cache that turns an actor's headshot file
//! into pixels. `app.rs::show_card`/`show_network_card` only call
//! [`paint`] and hand it the rect to fill — everything about *how* the
//! layers stack lives here, thin painting stays in `app.rs`.
//!
//! ## What spec/05 §5.2 says, verbatim
//!
//! > Headshot comes from the channel's `ActorProfile` photo ... Channels
//! > without an actor show an initials placeholder. This is an overlay on
//! > the entire card that has a global adjustable opacity
//! >
//! > **Card photo style** (global appearance setting): **thumbnail**
//! > (default, as drawn above) or **full-bleed** — the headshot fills the
//! > whole card and every metric paints on top. Full-bleed rules:
//! > opacity/dim is one _global_ slider (never per-card, so the grid stays
//! > uniformly scannable); a dark scrim gradient sits between photo and
//! > content, strongest behind the meter/waveform/telemetry rows, so
//! > metric contrast is guaranteed regardless of photo brightness; alert
//! > tints composite _above_ the photo so a red flash reads over any
//! > image. Micro zoom drops the photo either way. (egui: Painter draws
//! > the texture alpha-tinted, then widgets on top — no extra machinery.)
//!
//! ## Reading (documented interpretation, not spec-unambiguous)
//!
//! The "overlay on the entire card" sentence sits outside either style's
//! bullet, and "thumbnail (default, as drawn above)" points straight at
//! the §5.2 mockup, whose own top-line annotation reads "Headshot/image
//! fills entire card" — so both styles paint the photo full-card at the
//! one global opacity slider. What `FullBleed` alone adds is the
//! contrast-guaranteeing scrim gradient ([`PhotoStyle::has_scrim`]);
//! `Thumbnail` has no scrim and instead relies on a modest default opacity
//! ([`DEFAULT_PHOTO_OPACITY`]) to stay out of the metrics' way. Grid zoom
//! levels (spec/05 §5.2's "4 zoom levels: micro ... large", and this
//! section's own "micro zoom drops the photo either way") don't exist yet
//! — `app.rs::CARD_SIZE` is still one fixed constant — so there's nothing
//! here to drop a photo *from* at micro zoom; same cut as §5.9's "grid
//! zoom default" knob, left out of [`AppearanceSettings`] until zoom
//! levels land.
//!
//! ## Paint order
//!
//! `alert_tint` (spec/05 §5.2's pre-existing "alert states tint the whole
//! card", landed before this task) already renders as `egui::Frame`'s own
//! fill+stroke, which egui paints *behind* everything the frame's content
//! closure draws (`Frame::begin` reserves a background `Shape::Noop`
//! before content runs, then backfills it in `Frame::end` — painting
//! anything else onto the same `Painter` *before* `Frame::show` is called
//! therefore always ends up behind that fill+stroke). So `show_card`/
//! `show_network_card` call [`paint`] (photo, then scrim) *before*
//! building the card's `Frame` — that single ordering rule is what makes
//! "alert tints composite above the photo" (and the scrim) fall out for
//! free, no separate z-index bookkeeping, matching §5.2's own "no extra
//! machinery" implementation note.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Settings→Appearance (spec/05 §5.9): "card photo style (thumbnail /
/// full-bleed) + global photo opacity, grid zoom default" — everything but
/// the zoom-default knob (see this module's doc comment for why that's
/// deferred). Persisted in the show file
/// (`show_file::ShowFile::appearance_settings`) the same way
/// `settings::AudioSettings`/`network_settings::ListenSettings` are: those
/// structs' own doc comments cover why even machine-flavored desktop
/// settings live there rather than a separate per-machine config file this
/// codebase doesn't have yet — a "global appearance setting" (§5.2's own
/// words) fits the same shape, so it follows the same convention rather
/// than inventing a third persistence story.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AppearanceSettings {
    pub photo_style: PhotoStyle,
    /// 0.0 (fully transparent, no overlay at all) ..= 1.0 (opaque) —
    /// §5.2's "global adjustable opacity" / §5.9's "global photo opacity"
    /// slider. One value for the whole grid, never per-card, in both
    /// styles (§5.2's full-bleed rule "never per-card, so the grid stays
    /// uniformly scannable" — there's no reason `Thumbnail` should be less
    /// uniform than `FullBleed` on this point).
    pub photo_opacity: f32,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            photo_style: PhotoStyle::default(),
            photo_opacity: DEFAULT_PHOTO_OPACITY,
        }
    }
}

/// A restrained default — `Thumbnail` has no scrim to guarantee contrast
/// (see this module's doc comment), so the shipped default opacity leans
/// low enough that the RMS/waveform/telemetry rows stay legible against an
/// arbitrary headshot without one.
pub const DEFAULT_PHOTO_OPACITY: f32 = 0.35;
pub const PHOTO_OPACITY_RANGE: std::ops::RangeInclusive<f32> = 0.0..=1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PhotoStyle {
    #[default]
    Thumbnail,
    FullBleed,
}

impl PhotoStyle {
    pub fn label(self) -> &'static str {
        match self {
            PhotoStyle::Thumbnail => "Thumbnail",
            PhotoStyle::FullBleed => "Full-bleed",
        }
    }

    /// §5.2's full-bleed-only "dark scrim gradient ... so metric contrast
    /// is guaranteed regardless of photo brightness" — `Thumbnail` skips
    /// it (this module's doc comment covers why that's still legible).
    pub fn has_scrim(self) -> bool {
        matches!(self, PhotoStyle::FullBleed)
    }
}

/// Converts Settings→Appearance's `0.0..=1.0` opacity slider into the
/// `0..=255` alpha `Painter::image`'s tint color wants (§5.2's
/// implementation note: "Painter draws the texture alpha-tinted").
pub fn photo_alpha(opacity: f32) -> u8 {
    (opacity.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// The scrim's floor (top of the card, behind the actor name/header row) —
/// never fully transparent, so even the least-darkened band still helps a
/// little, but light enough that the name stays legible against the photo
/// itself rather than a near-black band.
const SCRIM_ALPHA_MIN: f32 = 40.0;
/// The scrim's ceiling (bottom of the card, behind the meter/waveform/
/// telemetry rows) — deliberately close to opaque: §5.2 calls this
/// "guaranteed regardless of photo brightness", not "usually enough".
const SCRIM_ALPHA_MAX: f32 = 190.0;

/// Full-bleed's scrim gradient alpha at a given vertical position
/// (`fraction_from_top`: `0.0` = card top/name row, `1.0` = card bottom/
/// telemetry row) — §5.2: "strongest behind the meter/waveform/telemetry
/// rows" (the card's bottom majority), so this ramps up monotonically from
/// [`SCRIM_ALPHA_MIN`] to [`SCRIM_ALPHA_MAX`]. Independent of
/// [`photo_opacity`]/[`AppearanceSettings::photo_opacity`] by design — the
/// scrim's whole job is to counteract whatever brightness the photo
/// happens to have, at whatever opacity the operator chose, not to fade
/// alongside it.
pub fn scrim_alpha_at(fraction_from_top: f32) -> u8 {
    let t = fraction_from_top.clamp(0.0, 1.0);
    (SCRIM_ALPHA_MIN + (SCRIM_ALPHA_MAX - SCRIM_ALPHA_MIN) * t).round() as u8
}

/// Computed initials for the placeholder shown whenever no headshot
/// renders (§5.2: "Channels without an actor show an initials
/// placeholder") — both because the channel truly has no actor bound, and
/// because it has one but no photo uploaded yet, or (client mode) because
/// headshot bytes never ride the wire at all
/// (`mictrace_proto::types::ChannelSnapshot::actor`'s own doc comment).
/// Prefers `actor_name` (trimmed); falls back to `channel_name` so a card
/// is never blank just because nobody's typed an actor name yet — mirrors
/// `mictrace_core::actor::ActorProfile::is_empty`'s doc comment ("the card
/// grid uses this to decide 'show the initials placeholder' vs. 'this
/// channel has a real actor bound'"), extended one step further: even a
/// "no real actor bound" card still shows *something* identifying rather
/// than an empty placeholder. Up to two initials, uppercased, taken from
/// the first two whitespace-separated words of whichever name wins (a
/// single-word name yields one initial: "Anna" -> "A", "Lav 12" -> "L").
pub fn initials_for(actor_name: Option<&str>, channel_name: &str) -> String {
    let source = actor_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| channel_name.trim());
    source
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

/// Per-absolute-path `egui::TextureHandle` cache for actor headshots
/// (server mode only — `ChannelCardVm::photo_path`'s doc comment covers
/// why client mode never has a path to look up here). A failed decode
/// caches as `None` too, so a corrupt/unsupported file is only ever read
/// off disk once per session rather than every frame it's on screen.
#[derive(Default)]
pub struct PhotoTextureCache {
    textures: HashMap<PathBuf, Option<egui::TextureHandle>>,
}

impl PhotoTextureCache {
    /// Looks up (or loads and caches) the texture for `path`. `ctx` is
    /// only used on a cache miss (`egui::Context::load_texture`).
    pub fn get_or_load(&mut self, ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
        if let Some(cached) = self.textures.get(path) {
            return cached.clone();
        }
        let loaded = load_texture(ctx, path);
        if loaded.is_none() {
            tracing::warn!(
                path = %path.display(),
                "failed to decode actor headshot for card display"
            );
        }
        self.textures.insert(path.to_path_buf(), loaded.clone());
        loaded
    }
}

fn load_texture(ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
    let bytes = std::fs::read(path).ok()?;
    let decoded = image::load_from_memory(&bytes).ok()?.into_rgba8();
    let (width, height) = decoded.dimensions();
    let color_image = egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        decoded.as_raw(),
    );
    Some(ctx.load_texture(
        path.to_string_lossy().to_string(),
        color_image,
        egui::TextureOptions::LINEAR,
    ))
}

/// Paints the card photo overlay into `rect` — shared by `app.rs::
/// show_card` and `show_network_card` so both styles apply identically in
/// both modes (spec/05 §5.2's client-mode card parity, extended to the
/// photo overlay the same way `card_waveform_amplitudes`/`fd_amplitudes`
/// etc. already are: `photo_path` is simply always `None` in client mode,
/// so this always falls through to the initials placeholder there — see
/// `ChannelCardVm::photo_relative`'s doc comment). **Must be called before the
/// card's `egui::Frame` is built** — see this module's "Paint order" doc
/// comment for why that single call-site rule is what puts the alert tint
/// (and, in full-bleed, the scrim) above the photo for free.
#[allow(clippy::too_many_arguments)]
pub fn paint(
    textures: &mut PhotoTextureCache,
    ctx: &egui::Context,
    painter: &egui::Painter,
    rect: egui::Rect,
    settings: &AppearanceSettings,
    actor_name: Option<&str>,
    channel_name: &str,
    photo_path: Option<&Path>,
) {
    let alpha = photo_alpha(settings.photo_opacity);
    if alpha == 0 {
        // Opacity all the way down means "no overlay at all" -- not even
        // the initials placeholder or (in full-bleed) a scrim with
        // nothing under it to guarantee contrast against.
        return;
    }
    let texture = photo_path.and_then(|path| textures.get_or_load(ctx, path));
    match texture {
        Some(texture) => {
            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::from_white_alpha(alpha),
            );
        }
        None => paint_initials_placeholder(painter, rect, actor_name, channel_name, alpha),
    }
    if settings.photo_style.has_scrim() {
        paint_scrim(painter, rect);
    }
}

/// A muted panel behind big, legible initials — the placeholder shown
/// whenever there's no headshot texture to draw (see [`paint`]'s doc
/// comment for every case that lands here). Uses the same overlay alpha as
/// a real photo would, so toggling the opacity slider to 0 hides this too
/// (handled by [`paint`]'s early return) rather than leaving a placeholder
/// behind that a real photo wouldn't be.
fn paint_initials_placeholder(
    painter: &egui::Painter,
    rect: egui::Rect,
    actor_name: Option<&str>,
    channel_name: &str,
    alpha: u8,
) {
    let initials = initials_for(actor_name, channel_name);
    if initials.is_empty() {
        return;
    }
    painter.rect_filled(
        rect,
        4.0,
        egui::Color32::from_rgba_unmultiplied(60, 64, 70, alpha),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initials,
        egui::FontId::proportional((rect.height() * 0.28).max(10.0)),
        egui::Color32::from_rgba_unmultiplied(220, 222, 226, alpha),
    );
}

/// Full-bleed's scrim gradient (§5.2), approximated as a fixed number of
/// horizontal bands rather than a true per-pixel gradient — cheap (a
/// handful of `rect_filled` calls per card, same cost class as the
/// half-waveform/FD sparkline column loops already painted every frame)
/// and visually indistinguishable at card size.
const SCRIM_BANDS: u32 = 12;

fn paint_scrim(painter: &egui::Painter, rect: egui::Rect) {
    let band_height = rect.height() / SCRIM_BANDS as f32;
    for i in 0..SCRIM_BANDS {
        let t0 = i as f32 / SCRIM_BANDS as f32;
        let t1 = (i + 1) as f32 / SCRIM_BANDS as f32;
        // Sampled at the band's midpoint so the discrete steps straddle
        // the true continuous ramp rather than under/over-shooting it.
        let alpha = scrim_alpha_at((t0 + t1) / 2.0);
        let band = egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.top() + rect.height() * t0),
            egui::pos2(
                rect.right(),
                rect.top() + rect.height() * t0 + band_height + 0.5,
            ),
        );
        painter.rect_filled(band, 0.0, egui::Color32::from_black_alpha(alpha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_appearance_settings_are_thumbnail_at_a_restrained_opacity() {
        let settings = AppearanceSettings::default();
        assert_eq!(settings.photo_style, PhotoStyle::Thumbnail);
        assert_eq!(settings.photo_opacity, DEFAULT_PHOTO_OPACITY);
        assert!(PHOTO_OPACITY_RANGE.contains(&settings.photo_opacity));
    }

    #[test]
    fn thumbnail_has_no_scrim_full_bleed_does() {
        assert!(!PhotoStyle::Thumbnail.has_scrim());
        assert!(PhotoStyle::FullBleed.has_scrim());
    }

    #[test]
    fn photo_alpha_clamps_and_scales_opacity_to_a_byte() {
        assert_eq!(photo_alpha(0.0), 0);
        assert_eq!(photo_alpha(1.0), 255);
        assert_eq!(photo_alpha(0.5), 128);
        // Out-of-range input (a corrupt show file, a future slider bug)
        // clamps rather than wrapping/panicking.
        assert_eq!(photo_alpha(-1.0), 0);
        assert_eq!(photo_alpha(2.0), 255);
    }

    #[test]
    fn scrim_alpha_ramps_from_a_low_floor_to_a_near_opaque_ceiling() {
        assert_eq!(scrim_alpha_at(0.0), SCRIM_ALPHA_MIN as u8);
        assert_eq!(scrim_alpha_at(1.0), SCRIM_ALPHA_MAX as u8);
        let mid = scrim_alpha_at(0.5);
        assert!(mid > SCRIM_ALPHA_MIN as u8 && mid < SCRIM_ALPHA_MAX as u8);
    }

    #[test]
    fn scrim_alpha_is_monotonically_non_decreasing_top_to_bottom() {
        // "Strongest behind the meter/waveform/telemetry rows" (§5.2) —
        // the card's bottom majority -- must never get *lighter* than a
        // point above it.
        let mut prev = scrim_alpha_at(0.0);
        let mut t = 0.05;
        while t <= 1.0 {
            let alpha = scrim_alpha_at(t);
            assert!(alpha >= prev, "scrim darkened going down the card at t={t}");
            prev = alpha;
            t += 0.05;
        }
    }

    #[test]
    fn scrim_alpha_clamps_out_of_range_fractions() {
        assert_eq!(scrim_alpha_at(-1.0), scrim_alpha_at(0.0));
        assert_eq!(scrim_alpha_at(2.0), scrim_alpha_at(1.0));
    }

    #[test]
    fn initials_prefer_the_actor_name_over_the_channel_name() {
        assert_eq!(initials_for(Some("Anna Smith"), "Lav 12"), "AS");
        assert_eq!(initials_for(Some("Anna"), "Lav 12"), "A");
    }

    #[test]
    fn initials_fall_back_to_the_channel_name_with_no_real_actor_bound() {
        // Both "no actor at all" and "actor present but every field
        // blank" reach here as `actor_name: None`/`Some("")` — see
        // `ChannelCardVm::actor_name`'s doc comment.
        assert_eq!(initials_for(None, "Lav 12"), "L1");
        assert_eq!(initials_for(Some(""), "Lav 12"), "L1");
        assert_eq!(initials_for(Some("   "), "Anna"), "A");
    }

    #[test]
    fn initials_are_uppercased_even_from_lowercase_input() {
        assert_eq!(initials_for(Some("anna smith"), "lav 12"), "AS");
    }

    #[test]
    fn initials_are_empty_only_when_both_names_are_empty() {
        assert_eq!(initials_for(Some(""), ""), "");
        assert_eq!(initials_for(None, ""), "");
    }
}

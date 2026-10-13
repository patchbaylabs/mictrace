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
//! levels (spec/05 §5.2's "4 zoom levels: micro ... large") live in
//! [`crate::channel_card::CardZoom`]; §5.2's "micro zoom drops the photo
//! either way" is enforced at the call site, which simply doesn't call
//! [`paint`] at that zoom.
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

use crate::theme;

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
    /// Which half of an actor's identity the card header leads with
    /// (spec/05 §5.2/§5.11) — one setting for the whole grid, toggled from
    /// the Actor Library window. `#[serde(default)]` so shows saved before
    /// this existed still load, leading with the name as they always did.
    #[serde(default)]
    pub card_label: CardLabel,
    /// spec/05 §5.9's "grid zoom default" — the card size the grid opens at
    /// and the toolbar's zoom control writes back to. Persisted per-show
    /// like the rest of this struct, so a 128-channel show reopens at the
    /// density its operator actually works it at rather than resetting to
    /// the default every launch.
    #[serde(default)]
    pub card_zoom: crate::channel_card::CardZoom,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            photo_style: PhotoStyle::default(),
            photo_opacity: DEFAULT_PHOTO_OPACITY,
            card_label: CardLabel::default(),
            card_zoom: crate::channel_card::CardZoom::default(),
        }
    }
}

/// A restrained default — `Thumbnail` has no scrim to guarantee contrast
/// (see this module's doc comment), so the shipped default opacity leans
/// low enough that the RMS/waveform/telemetry rows stay legible against an
/// arbitrary headshot without one.
pub const DEFAULT_PHOTO_OPACITY: f32 = 0.35;
pub const PHOTO_OPACITY_RANGE: std::ops::RangeInclusive<f32> = 0.0..=1.0;

/// What a card header shows in place of the channel index once an actor is
/// assigned (spec/05 §5.2): the person's **name**, or the **role** they
/// play. One global choice, never per-card, for the same reason the photo
/// opacity slider is global — a grid where different cards label themselves
/// differently stops being scannable. Toggled from the Actor Library window
/// (spec/05 §5.11), since that's where an operator is already thinking
/// about which of the two they read by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CardLabel {
    /// "Anna Reyes — Lav 12". The default: a name is how a tech is asked
    /// for a channel over comms.
    #[default]
    ActorName,
    /// "Lead — Lav 12". Useful on shows where the operator thinks in parts
    /// rather than people (understudies, doubled tracks, a touring cast
    /// that changes weekly).
    ActorRole,
}

impl CardLabel {
    pub fn label(self) -> &'static str {
        match self {
            CardLabel::ActorName => "Actor name",
            CardLabel::ActorRole => "Role",
        }
    }
}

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

/// Longest side, in pixels, a headshot is scaled down to before becoming a
/// texture.
///
/// **This is a crash guard, not just a memory optimization.**
/// `egui::Context::load_texture` *panics* on an image whose side exceeds the
/// backend's maximum texture side, and the guaranteed floor for that is
/// 2048 — while a headshot straight off a phone camera roll (the expected
/// source, per `actor_photo::copy_into_project_dir`'s own "a different
/// show's anna.jpg off a phone camera roll" note) is routinely 3000-4000 px
/// tall. Found by a real 1737x3088 upload panicking the test harness; it
/// survived a desktop GPU only because that backend happens to allow far
/// more than the floor, so this would have crashed on someone else's
/// machine rather than the author's.
///
/// 1024 is comfortably above what a card ever paints (the largest zoom's
/// card is 232 points, the Actor Library thumbnail 72) while staying under the
/// floor with room to spare, and it keeps 128 simultaneous headshots from
/// costing hundreds of MB of VRAM.
const MAX_TEXTURE_SIDE: u32 = 1024;

/// The dimensions an image of `width`x`height` should be uploaded at:
/// unchanged when it already fits [`MAX_TEXTURE_SIDE`], otherwise scaled by
/// the *longer* side so the aspect ratio survives (a portrait headshot
/// squashed to a square would be worse than not showing it at all). Never
/// returns a zero side — an extreme aspect ratio rounds down to 1 px rather
/// than to an image the texture upload would reject.
fn texture_dimensions(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= MAX_TEXTURE_SIDE || longest == 0 {
        return (width, height);
    }
    let scale = f64::from(MAX_TEXTURE_SIDE) / f64::from(longest);
    (
        ((f64::from(width) * scale).round() as u32).max(1),
        ((f64::from(height) * scale).round() as u32).max(1),
    )
}

/// Scales `image` down so neither side exceeds [`MAX_TEXTURE_SIDE`].
/// Images already within the limit are returned untouched — no resample, no
/// quality loss for the common case.
///
/// `imageops::resize` scales to *exact* dimensions (unlike
/// `DynamicImage::resize`, which fits within a box), so the aspect-ratio
/// arithmetic is [`texture_dimensions`]' job, done separately and tested.
fn downscale_to_limit(image: image::RgbaImage) -> image::RgbaImage {
    let (width, height) = image.dimensions();
    let (target_width, target_height) = texture_dimensions(width, height);
    if (target_width, target_height) == (width, height) {
        return image;
    }
    image::imageops::resize(
        &image,
        target_width,
        target_height,
        image::imageops::FilterType::Triangle,
    )
}

/// Client-mode counterpart of [`PhotoTextureCache`]: textures for headshots
/// the server sent over the wire (spec/03 §3.2 "Actor photo transfer"),
/// keyed by `ActorProfileEntry::photo_id` instead of a path. A failed decode
/// caches as `None` so a corrupt payload is only attempted once. Ids are
/// version keys — a replaced photo arrives under a new id — so entries never
/// go stale and the cache needn't be reset on reconnect.
#[derive(Default)]
pub struct ClientPhotoTextures {
    textures: HashMap<u64, Option<egui::TextureHandle>>,
}

impl ClientPhotoTextures {
    /// The cached texture for `photo_id`, decoding `bytes` on first sight.
    pub fn get_or_load(
        &mut self,
        ctx: &egui::Context,
        photo_id: u64,
        bytes: &[u8],
    ) -> Option<egui::TextureHandle> {
        self.textures
            .entry(photo_id)
            .or_insert_with(|| {
                let loaded = texture_from_bytes(ctx, format!("wire-photo-{photo_id:016x}"), bytes);
                if loaded.is_none() {
                    tracing::warn!(photo_id, "failed to decode server-sent actor headshot");
                }
                loaded
            })
            .clone()
    }
}

fn load_texture(ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
    let bytes = std::fs::read(path).ok()?;
    texture_from_bytes(ctx, path.to_string_lossy().to_string(), &bytes)
}

fn texture_from_bytes(
    ctx: &egui::Context,
    name: String,
    bytes: &[u8],
) -> Option<egui::TextureHandle> {
    let decoded = downscale_to_limit(image::load_from_memory(bytes).ok()?.into_rgba8());
    let (width, height) = decoded.dimensions();
    let color_image = egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        decoded.as_raw(),
    );
    Some(ctx.load_texture(name, color_image, egui::TextureOptions::LINEAR))
}

/// Paints the card photo overlay into `rect` — shared by `app.rs::
/// show_card` and `show_network_card` so both styles apply identically in
/// both modes (spec/05 §5.2's client-mode card parity, extended to the
/// photo overlay the same way `card_waveform_amplitudes`/`fd_amplitudes`
/// etc. already are). `texture` is `None` whenever there's no headshot to
/// draw — no photo set, still downloading in client mode, or undecodable —
/// and the initials placeholder is painted instead. **Must be called before the
/// card's `egui::Frame` is built** — see this module's "Paint order" doc
/// comment for why that single call-site rule is what puts the alert tint
/// (and, in full-bleed, the scrim) above the photo for free.
#[allow(clippy::too_many_arguments)]
pub fn paint(
    painter: &egui::Painter,
    rect: egui::Rect,
    settings: &AppearanceSettings,
    actor_name: Option<&str>,
    channel_name: &str,
    texture: Option<&egui::TextureHandle>,
) {
    let alpha = photo_alpha(settings.photo_opacity);
    if alpha == 0 {
        // Opacity all the way down means "no overlay at all" -- not even
        // the initials placeholder or (in full-bleed) a scrim with
        // nothing under it to guarantee contrast against.
        return;
    }
    match texture {
        Some(texture) => {
            // A textured rounded rect rather than `painter.image`, whose
            // square corners poked out past the card's rounded ones.
            painter.add(
                egui::epaint::RectShape::filled(
                    rect,
                    theme::RADIUS_CARD,
                    egui::Color32::from_white_alpha(alpha),
                )
                .with_texture(
                    texture.id(),
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                ),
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
        theme::RADIUS_CARD,
        theme::with_alpha(theme::PHOTO_PLACEHOLDER_BG, alpha),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initials,
        // Sized to stay a *watermark*. At 0.28 of a large card this was
        // set bigger than the actor's own name, so the fallback for "no
        // headshot yet" outshouted the identity it was standing in for.
        theme::text((rect.height() * 0.21).max(9.0)),
        theme::with_alpha(theme::PHOTO_PLACEHOLDER_TEXT, alpha),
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
        // The first/last bands carry the card's rounded corners so the
        // scrim doesn't poke out past them.
        let r = theme::RADIUS_CARD;
        let rounding = egui::CornerRadius {
            nw: if i == 0 { r } else { 0 },
            ne: if i == 0 { r } else { 0 },
            sw: if i + 1 == SCRIM_BANDS { r } else { 0 },
            se: if i + 1 == SCRIM_BANDS { r } else { 0 },
        };
        painter.rect_filled(band, rounding, egui::Color32::from_black_alpha(alpha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The crash guard: a phone-camera headshot must come back within the
    /// texture-side limit, aspect ratio intact. 1737x3088 is the real
    /// upload that panicked `Context::load_texture` and found this.
    #[test]
    fn an_oversized_headshot_is_scaled_under_the_texture_limit() {
        let (width, height) = texture_dimensions(1737, 3088);
        assert!(width <= MAX_TEXTURE_SIDE && height <= MAX_TEXTURE_SIDE);
        assert_eq!(height, MAX_TEXTURE_SIDE, "the longer side sets the scale");
        // Aspect ratio preserved to within a rounded pixel.
        let before = 1737.0 / 3088.0;
        let after = f64::from(width) / f64::from(height);
        assert!(
            (before - after).abs() < 0.001,
            "aspect ratio drifted: {before} -> {after}"
        );
    }

    #[test]
    fn a_landscape_headshot_scales_by_its_width() {
        let (width, height) = texture_dimensions(4000, 2000);
        assert_eq!((width, height), (MAX_TEXTURE_SIDE, MAX_TEXTURE_SIDE / 2));
    }

    /// An image already within the limit is passed through untouched — no
    /// needless resample of a headshot someone sized correctly.
    #[test]
    fn an_image_within_the_limit_is_left_alone() {
        assert_eq!(texture_dimensions(800, 600), (800, 600));
        assert_eq!(
            texture_dimensions(MAX_TEXTURE_SIDE, MAX_TEXTURE_SIDE),
            (MAX_TEXTURE_SIDE, MAX_TEXTURE_SIDE)
        );
    }

    /// A pathological aspect ratio must not round a side to zero — a
    /// zero-sided texture is rejected by the upload just like an oversized
    /// one.
    #[test]
    fn an_extreme_aspect_ratio_never_rounds_a_side_to_zero() {
        let (width, height) = texture_dimensions(20_000, 3);
        assert_eq!(width, MAX_TEXTURE_SIDE);
        assert!(height >= 1);
    }

    #[test]
    fn downscaling_actually_resizes_the_pixels() {
        let oversized = image::RgbaImage::new(1737, 3088);
        let scaled = downscale_to_limit(oversized);
        assert_eq!(scaled.dimensions(), texture_dimensions(1737, 3088));
    }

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

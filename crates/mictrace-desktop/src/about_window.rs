//! The "About mictrace" window: name/version/build, a one-line license
//! summary, and the trademark / non-affiliation disclaimer. Reachable from
//! the Help menu on Windows/Linux (`app.rs`'s in-window egui menu bar) and
//! from the app menu on macOS (`native_menu.rs`).
//!
//! The disclaimer text lives here as a single constant ([`NON_AFFILIATION`])
//! and is mirrored verbatim in the README's "Trademarks and non-affiliation"
//! section — a `tests/` guard keeps the two from drifting. Keeping the
//! wording in one place is the point: it's a legal notice, not decorative
//! copy, so it should read identically wherever it appears.

/// Trademark / non-affiliation notice shown in the About window and mirrored
/// in `README.md`. Naming the manufacturers here is deliberate: mictrace
/// interoperates with their receivers, so nominative use is expected, but the
/// notice makes explicit that using those names implies no endorsement.
pub const NON_AFFILIATION: &str = "mictrace is an independent, community-developed project. \
It is not affiliated with, authorized by, sponsored by, or endorsed by Shure, Sennheiser, \
Audinate (Dante), or any other manufacturer. Product and company names are trademarks or \
registered trademarks of their respective owners, and are used here only to describe \
interoperability — never to imply any affiliation or endorsement.";

/// One-line license summary, matching the split documented in the README and
/// each crate's `Cargo.toml`.
pub const LICENSE_SUMMARY: &str = "GPL-3.0-or-later for the applications; \
mictrace-engine and mictrace-proto are MIT OR Apache-2.0.";

/// Renders the About window body into `ui`. Pure paint from constants plus
/// build-time [`crate::version`] info — no `&mut self`, so the deferred
/// viewport closure in `app.rs` can call it without capturing the app.
pub fn show(ui: &mut egui::Ui) {
    ui.vertical_centered(|ui| {
        ui.add_space(8.0);
        // A one-off MD3 Title Large rather than `ui.heading` (which already
        // renders at that size via `theme::apply`'s `TextStyle::Heading`
        // wiring) — this label sits inside a `vertical_centered` block next
        // to plain body text, not at the top of a panel, so it wants to be
        // reached for explicitly rather than inherit whatever the ambient
        // heading style happens to be (X.39).
        ui.label(
            egui::RichText::new("mictrace")
                .font(crate::theme::title_large())
                .color(crate::theme::ON_SURFACE),
        );
        ui.label(format!(
            "{} ({} build)",
            crate::version::VERSION,
            crate::version::BUILD_KIND
        ));
        ui.add_space(4.0);
        ui.label("Open-source wireless-microphone monitoring for live production.");
    });

    ui.add_space(12.0);
    ui.separator();
    ui.add_space(12.0);

    ui.label(NON_AFFILIATION);

    ui.add_space(12.0);
    ui.separator();
    ui.add_space(12.0);

    ui.label(LICENSE_SUMMARY);
    ui.add_space(4.0);
    ui.hyperlink_to(
        "github.com/mictrace/mictrace",
        "https://github.com/mictrace/mictrace",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collapses runs of whitespace to single spaces so a comparison ignores
    /// how the two copies happen to wrap (the const is one long line; the
    /// README wraps at prose width).
    fn normalize(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn non_affiliation_names_the_manufacturers_and_disclaims_endorsement() {
        for needle in ["Shure", "Sennheiser", "Dante"] {
            assert!(
                NON_AFFILIATION.contains(needle),
                "disclaimer should name {needle} so nominative use is explicit"
            );
        }
        assert!(
            NON_AFFILIATION.contains("not affiliated"),
            "disclaimer must explicitly deny affiliation"
        );
    }

    /// The README mirrors this exact notice (see the module docs). If either
    /// copy is edited without the other, this fails — the whole point of
    /// keeping the wording in one authoritative constant.
    #[test]
    fn readme_mirrors_the_non_affiliation_notice() {
        let readme = include_str!("../../../README.md");
        assert!(
            normalize(readme).contains(&normalize(NON_AFFILIATION)),
            "README.md must contain the NON_AFFILIATION notice verbatim \
             (whitespace-insensitive); update both copies together"
        );
    }
}

//! The fonts the App draws with (D37), compiled in so a frame never depends on
//! what is installed.
//!
//! UI text is RznSans (Regular and Medium). The toolkit's second role, mono, is
//! RobotoMono Nerd Font Mono and is there only because the toolkit's Codicon
//! glyphs live in it; no App text uses the mono role.

use lune_ui::text::TextCache;

/// The family UI text resolves to.
pub const UI_FAMILY: &str = "RznSans";
/// The family of the toolkit's mono role (the Codicon glyphs).
pub const MONO_FAMILY: &str = "RobotoMono Nerd Font Mono";

/// The font files, in the order they are loaded.
const FONTS: [&[u8]; 3] = [
    include_bytes!("../../assets/fonts/RobotoMonoNerdFontMono-Regular.ttf"),
    include_bytes!("../../assets/fonts/RznSans-Regular.ttf"),
    include_bytes!("../../assets/fonts/RznSans-Medium.ttf"),
];

/// A text cache holding the App's fonts.
#[must_use]
pub fn text_cache() -> TextCache {
    TextCache::new(&FONTS, UI_FAMILY, MONO_FAMILY)
}

#[cfg(test)]
mod tests {
    use lune_ui::color::Rgba;
    use lune_ui::text::{Spec, Style, TextSystem};

    use super::*;

    fn width(text: &mut TextCache, style: Style) -> f32 {
        text.measure(&Spec::plain("Mount chonkfs images", style), 1.0)
            .0
    }

    #[test]
    fn the_ui_role_has_both_weights_and_text_has_a_width() {
        let mut text = text_cache();
        let ink: Rgba = [255; 4];
        let regular = width(&mut text, Style::ui(13.0, ink));
        let mut medium_style = Style::ui(13.0, ink);
        medium_style.weight = 500;
        let medium = width(&mut text, medium_style);
        assert!(regular > 50.0, "regular width {regular}");
        assert!(medium > 50.0, "medium width {medium}");
        assert!(
            (regular - medium).abs() > 0.01,
            "Medium is not Regular: {regular} {medium}"
        );
    }

    #[test]
    fn the_mono_role_resolves_to_a_font() {
        let mut text = text_cache();
        let w = width(&mut text, Style::mono(13.0, 17.0, [255; 4]));
        assert!(w > 50.0, "mono width {w}");
    }
}

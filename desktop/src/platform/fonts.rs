//! Where each OS keeps the fonts the UI asks for by family.
//!
//! The only place font paths (and the `cfg(target_os)` that picks them) are
//! allowed to live (architecture §10). Terminal icon glyphs are bundled so
//! remote viewers do not depend on their OS having a patched Nerd Font.

// `candidates` stays for a bundled subset later; the slots resolve by name.
#![allow(dead_code)]

/// Symbols-only fallback, applied by Rune only to private-use glyphs. Keeping
/// it out of `AppSpec::fonts` preserves the built-in UI fonts and punctuation.
pub fn terminal_icons() -> &'static [&'static [u8]] {
    &[include_bytes!(
        "../../assets/fonts/nerd-symbols/SymbolsNerdFontMono-Regular.ttf"
    )]
}

/// The families the app draws with (`ui/text.rs` names them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontRole {
    /// Latin and CJK in one face, so mixed lines share a baseline.
    Ui,
    /// Code, paths, tool names.
    Mono,
    /// Serif with CJK coverage, for editorial headlines (Home's greeting).
    #[allow(dead_code)]
    Display,
}

/// Files to try, in order, for `role` on this OS. The first that loads wins.
pub fn candidates(role: FontRole) -> &'static [&'static str] {
    #[cfg(target_os = "linux")]
    {
        match role {
            FontRole::Ui => &[
                "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
            ],
            FontRole::Mono => &[
                "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
                "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMonoNerdFont-Regular.ttf",
            ],
            FontRole::Display => &[
                "/usr/share/fonts/noto-cjk/NotoSerifCJK-Medium.ttc",
                "/usr/share/fonts/opentype/noto/NotoSerifCJK-Medium.ttc",
                "/usr/share/fonts/google-noto-cjk/NotoSerifCJK-Medium.ttc",
            ],
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = role;
        &[]
    }
}

/// The family list a slot asks for by `role`, CSS style: the embedded face
/// first, then what the platform resolves when it is missing.
pub fn family(role: FontRole) -> &'static str {
    match role {
        // Rune's default UI face; CJK comes through its script fallbacks, so
        // the sans slot is left alone (naming a CJK family here would put
        // its Latin in front of Inter's wherever Inter is not installed).
        FontRole::Ui => "Inter",
        FontRole::Mono => {
            "JetBrainsMono Nerd Font, JetBrainsMono NF, JetBrains Mono, Noto Sans Mono CJK SC, Noto Sans Mono CJK TC, Noto Sans Mono CJK JP, monospace, ui-monospace"
        }
        FontRole::Display => "Noto Serif CJK SC, Inter",
    }
}

/// The two slot families (`AppSpec::families`): the UI face and the mono
/// face. Names, not bytes: a face registered through `AppSpec::fonts` joins
/// the glyph fallback chain of every text, which put the mono face's
/// punctuation into UI labels; fontconfig resolves the names instead and
/// `ui-monospace` is the platform's own monospace where the Nerd Font is
/// not installed.
pub fn families() -> (&'static str, &'static str) {
    (family(FontRole::Ui), family(FontRole::Mono))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_icons_render_without_installed_fonts_and_preserve_text() {
        use rune::text::{FontConfig, PositionedItem, TextSystem};

        let config = || {
            FontConfig::new()
                .families(family(FontRole::Ui), family(FontRole::Mono))
                .system_fonts(false)
        };
        let mut text = TextSystem::with_config(config().lazy_pua_fonts(terminal_icons()));
        let mut baseline = TextSystem::with_config(config());
        let mono = rune::TextStyle::new(13.0, 400.0).mono();
        let plain = "ry 0123456789 (main) -> file.rs";
        let before = text.layout_rich(plain, &[], mono, 1.0, None).width();
        // LazyGit v0.67's Nerd Font v3 commit, branch, merge, worktree, stash
        // and GitHub icons cover both BMP and supplementary private-use planes.
        for ch in [
            '\u{f0718}',
            '\u{f062c}',
            '\u{f062d}',
            '\u{f0339}',
            '\u{f01c}',
            '\u{e709}',
        ] {
            let sample = ch.to_string();
            for weight in [400.0, 700.0] {
                let style = rune::TextStyle::new(13.0, weight).mono();
                let layout = text.layout_rich(&sample, &[], style, 1.0, None);
                let mut glyphs = 0;
                for line in layout.lines() {
                    for item in line.items() {
                        if let PositionedItem::GlyphRun(run) = item {
                            for glyph in run.glyphs() {
                                assert_ne!(glyph.id, 0, "missing icon U+{:X}", ch as u32);
                                glyphs += 1;
                            }
                        }
                    }
                }
                assert_eq!(glyphs, 1, "icon must shape as one glyph");
                let mut quads = Vec::new();
                text.glyphs(&sample, style, 1.0, [0.0, 0.0], &mut quads);
                assert!(!quads.is_empty(), "icon must rasterize");
            }
        }
        let after = text.layout_rich(plain, &[], mono, 1.0, None).width();
        assert_eq!(
            before, after,
            "loading icons must not change terminal text width"
        );
        let sans = rune::TextStyle::new(13.0, 400.0);
        assert_eq!(
            text.layout_rich(plain, &[], sans, 1.0, None).width(),
            baseline.layout_rich(plain, &[], sans, 1.0, None).width(),
            "UI punctuation must keep the original face"
        );
    }

    #[test]
    fn mono_family_resolves_monospace_advance() {
        let (ui, mono) = families();
        let _guard = rune::text::with_families(ui, mono);
        let w_digits = rune::text::advance("0123456789", rune::TextStyle::new(13.0, 400.0).mono());
        let cw = w_digits / 10.0;
        assert!(cw > 6.0 && cw < 9.0, "unexpected cell width: {cw}");
        let w_c = rune::text::advance("c", rune::TextStyle::new(13.0, 400.0).mono());
        let w_l = rune::text::advance("l", rune::TextStyle::new(13.0, 400.0).mono());
        assert!(
            (w_c - w_l).abs() < 0.1,
            "monospace glyph advances should match"
        );
    }
}

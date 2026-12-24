//! The desktop's material language on top of a rune-kit [`Kit`]: glass
//! panels, light from behind, glow on what is lit, springy entrances.
//!
//! Every colour here is a kit token at some alpha, so a theme pack drives the
//! whole look. [`Look::of`] reads the owner's accessibility choices: with
//! "reduce transparency" panels turn solid, with "reduce motion" entrances and
//! pulses hold still (Rune's loops already honour the system setting; this
//! honours the app's own switch too).

use rune::{el, El, Shadow, Spring, Transition};
use rune_kit::Kit;

use crate::config::{Appearance, TextContrast};

/// What the materials may do this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub glass: bool,
    /// The window is see-through: the frame around the sidebar and the
    /// main card shows the desktop (glass on a platform that can).
    pub see_through: bool,
    /// Backdrop blur is allowed: glass, the window is small enough that
    /// Rune's blur textures stay within [`BLUR_PIXEL_BUDGET`], and not
    /// see-through (the compositor blurs the desktop behind it then, and the
    /// app's own frost pass would be a second, paid one).
    pub blur: bool,
    pub motion: bool,
    /// Theme ambient weather, parallax, shader borders, and interactive bursts
    /// (`!reduced_motion && theme_effects && !gpu_lost()`).
    pub effects: bool,
    /// Explicit focus border shader opted in (`Settings → Appearance → Focus border`).
    /// Off by default so composers stay clean and borderless unless chosen.
    pub focus_border: bool,
    /// Inset HUD inner shader rim inside the focused split pane (`Split pane inner border`).
    pub split_focus_border: bool,
    pub dark: bool,
    /// User's custom global desktop opacity (`0.0..=1.0`), when configured
    /// and transparency is not reduced.
    pub opacity: Option<f32>,
    /// Effective low-opacity text legibility strength (`0.0..=1.0`): drives
    /// ink contrast polarity pull, subtle optical stroke thickening, and
    /// GPU glyph/icon contrast cushions.
    pub text_contrast: f32,
    /// Progressive micro-stroke ramp (`0.0..=1.0`) engaging automatically below
    /// `38%` window opacity so dark and light text stay legible simultaneously
    /// over both bright highlights and pure-black shadows of moving wallpapers.
    pub ultra_sheer: f32,
    pub text_style: TextContrast,
}

/// The most device pixels a window may have before frosted panels fall back
/// to a translucent fill. While any element blurs its backdrop Rune keeps a
/// window-sized copy of the frame per target format (4 or 8 bytes a pixel)
/// plus a half-resolution float pyramid, never freed for the rest of the run,
/// and each new resource class commits another allocator block (64 MiB on
/// NVIDIA). A large window therefore pays ~130 MiB for the frost; a small one
/// shares blocks the frame already holds. 3 Mpx is a 1600×1200 window at 1×
/// or a 1200×800 one at 2×; the owner's full-width 2542×1396 stays above it.
pub const BLUR_PIXEL_BUDGET: f32 = 3_000_000.0;

/// A soft, slightly bouncy spring for things that arrive.
pub const ARRIVE: Spring = Spring::new(0.42, 0.18);
/// A tight spring for things that move between places.
pub const MOVE: Spring = Spring::new(0.36, 0.1);
/// How long emphasis takes to move between things (a split pane's focus):
/// a short cross-fade, instant under reduce motion.
const FOCUS_FADE: Spring = Spring::new(0.15, 0.0);

/// Harmonized rounded-stroke directional chevrons matching Muqun's monoline
/// icon family (16×16 viewbox, 1.55pt round caps/joins, optically centered at
/// `(8, 8)` so quarter-turn rotations align identically with fixed directions).
pub static CHEVRON_RIGHT: rune::Icon = rune::Icon {
    name: "muqun-chevron-right",
    view: 16.0,
    body: r#"<path d="M6.25 4.25L10 8L6.25 11.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
pub static CHEVRON_DOWN: rune::Icon = rune::Icon {
    name: "muqun-chevron-down",
    view: 16.0,
    body: r#"<path d="M4.25 6.25L8 10L11.75 6.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
pub static CHEVRON_UP: rune::Icon = rune::Icon {
    name: "muqun-chevron-up",
    view: 16.0,
    body: r#"<path d="M4.25 9.75L8 6L11.75 9.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Apply the owner's text size, density and corner profile to a kit: every
/// type token scales, compact density tightens line heights, and the radii
/// follow the shape. Shape and size are the owner's choices, never a theme's.
pub fn tune_kit(k: &mut Kit, appearance: &Appearance) {
    k.glyph.caret_right = &CHEVRON_RIGHT;
    k.glyph.triangle_right = &CHEVRON_RIGHT;
    k.glyph.chevron_down = &CHEVRON_DOWN;
    k.glyph.triangle_down = &CHEVRON_DOWN;
    k.glyph.chevron_up = &CHEVRON_UP;

    let scale = appearance.text_scale();
    let lines = if appearance.density == crate::config::Density::Compact {
        0.92
    } else {
        1.0
    };
    let style = |t: &mut rune::TextStyle| {
        t.size *= scale;
        if t.line_height > 0.0 {
            t.line_height *= scale * lines;
        }
    };
    let ty = &mut k.ty;
    for t in [
        &mut ty.ui,
        &mut ty.ui_medium,
        &mut ty.ui_compact,
        &mut ty.small,
        &mut ty.small_medium,
        &mut ty.body,
        &mut ty.body_medium,
        &mut ty.text_small,
        &mut ty.text_small_medium,
        &mut ty.text_xsmall,
        &mut ty.text_xsmall_medium,
        &mut ty.mono,
    ] {
        style(t);
    }
    let f = appearance.shape.factor();
    let r = &mut k.radius;
    r.xs = 4.0 * f;
    r.sm = 6.0 * f;
    r.md = 8.0 * f;
    r.lg = 12.0 * f;
    r.xl = 16.0 * f;
}

/// Harmonize every in-page surface token with the active glass opacity while
/// keeping transient popup menus opaque enough to obscure underlying text, and
/// boost ink contrast + optical font weight when window opacity is low.
pub fn tune_kit_for_look(k: &mut Kit, _appearance: &Appearance, look: &Look) {
    let raw_layer_01 = k.c.layer_01.alpha(1.0);
    let raw_layer_02 = k.c.layer_02.alpha(1.0);
    let raw_raised = k.c.surface_raised_base.alpha(1.0);

    if look.glass && !look.solid_panels() {
        // Keep transient anchored dropdown menus, selects, and popovers
        // comfortably translucent (never 100% brick-opaque and never unreadably
        // sheer), tracking window opacity within a readable glass band.
        let popup_alpha = look.popup_alpha();
        let sigma = if look.blur { 20.0 } else { 0.0 };
        k.metrics.popup_backdrop = Some(rune_kit::PopupBackdrop::tinted(
            sigma,
            raw_raised.alpha(popup_alpha),
        ));
        if look.see_through {
            k.blend_over = None;
        }

        // Unify in-page nested cards, user bubbles, code blocks, neutral
        // buttons, and callouts so none paint solid alpha=1.0 slabs on glass.
        let a1 = look.nested_alpha(if look.dark { 0.62 } else { 0.68 });
        let a2 = look.nested_alpha(if look.dark { 0.68 } else { 0.74 });
        k.c.layer_01 = raw_layer_01.alpha(a1);
        k.c.layer_02 = raw_layer_02.alpha(a2);
        k.c.bg_button_neutral = raw_layer_01.alpha(a2);
        k.c.surface_weak = raw_layer_01.alpha((a1 * 0.88).clamp(0.0, 1.0));
        k.c.surface_base = raw_layer_02.alpha(a1);
        k.c.surface_raised = raw_raised.alpha(a2);
        k.c.surface_raised_base = raw_raised.alpha(a2);
    }

    let t = look.text_contrast;
    if t <= 0.01 {
        return;
    }

    // Subtle optical weight thickening prevents 1px glyph stems from breaking
    // over high-frequency wallpaper edges at ultra-low window opacity.
    let boost_weight = |s: &mut rune::TextStyle| {
        if s.weight < 620.0 {
            s.weight = (s.weight + 55.0 * t).min(640.0);
        }
    };
    let ty = &mut k.ty;
    for style in [
        &mut ty.ui,
        &mut ty.ui_medium,
        &mut ty.ui_compact,
        &mut ty.small,
        &mut ty.small_medium,
        &mut ty.body,
        &mut ty.body_medium,
        &mut ty.text_small,
        &mut ty.text_small_medium,
        &mut ty.text_xsmall,
        &mut ty.text_xsmall_medium,
    ] {
        boost_weight(style);
    }

    // Pull primary, muted, faint, icon, and status inks out of the mid-gray
    // washout zone in OKLab while preserving the active theme's hue tint across
    // both custom packs and system Omarchy palettes.
    let pull_ink = |ink: rune::Color, min_l: f32, max_l: f32, strength: f32| -> rune::Color {
        let [l, a, b, _] = ink.to_oklab();
        let target_l = l.clamp(min_l, max_l);
        let next_l = l + (target_l - l) * strength;
        rune::Color::from_oklab([next_l, a, b, 1.0])
    };
    if look.dark {
        k.c.text_base = pull_ink(k.c.text_base, 0.96, 1.0, 0.80 * t);
        k.c.text_strong = pull_ink(k.c.text_strong, 0.97, 1.0, 0.80 * t);
        k.c.std_text = k.c.text_base;
        k.c.icon_base = k.c.text_base;
        k.c.text_muted = pull_ink(k.c.text_muted, 0.86, 0.95, 0.84 * t);
        k.c.text_weak = k.c.text_muted;
        k.c.icon_muted = pull_ink(k.c.icon_muted, 0.88, 0.96, 0.86 * t);
        k.c.std_icon = k.c.icon_muted;
        k.c.text_faint = pull_ink(k.c.text_faint, 0.76, 0.89, 0.82 * t);
        k.c.icon_faint = pull_ink(k.c.icon_faint, 0.80, 0.92, 0.85 * t);
        k.c.icon_weaker = k.c.icon_faint;
        k.c.success.fg = pull_ink(k.c.success.fg, 0.78, 0.92, 0.85 * t);
        k.c.warning.fg = pull_ink(k.c.warning.fg, 0.80, 0.93, 0.85 * t);
        k.c.danger.fg = pull_ink(k.c.danger.fg, 0.76, 0.90, 0.85 * t);
        k.c.info.fg = pull_ink(k.c.info.fg, 0.78, 0.92, 0.85 * t);
        k.c.hover = k.c.white.alpha(0.08 + 0.08 * t);
        k.c.pressed = k.c.white.alpha(0.12 + 0.10 * t);
        let b_scale = (0.30 + 0.70 * (1.0 - t)).clamp(0.30, 1.0);
        k.c.border_weak = k.c.border_weak.alpha(k.c.border_weak.a * b_scale);
        // Keep top-level panel rims (`border_muted` on `tile-outline`, `sidebar-panel`,
        // `card-floor`) as a smooth anti-aliased glass specular edge so Wayland's
        // integer-pixel `wl_region` blur steps never show jagged corner teeth.
        k.c.border_muted = k.c.border_muted.mix(k.c.white.alpha(0.22), 0.55 * t);
    } else {
        k.c.text_base = pull_ink(k.c.text_base, 0.0, 0.13, 0.82 * t);
        k.c.text_strong = pull_ink(k.c.text_strong, 0.0, 0.11, 0.82 * t);
        k.c.std_text = k.c.text_base;
        k.c.icon_base = k.c.text_base;
        k.c.text_muted = pull_ink(k.c.text_muted, 0.0, 0.22, 0.85 * t);
        k.c.text_weak = k.c.text_muted;
        k.c.icon_muted = pull_ink(k.c.icon_muted, 0.0, 0.19, 0.88 * t);
        k.c.std_icon = k.c.icon_muted;
        k.c.text_faint = pull_ink(k.c.text_faint, 0.0, 0.31, 0.82 * t);
        k.c.icon_faint = pull_ink(k.c.icon_faint, 0.0, 0.25, 0.86 * t);
        k.c.icon_weaker = k.c.icon_faint;
        k.c.success.fg = pull_ink(k.c.success.fg, 0.18, 0.34, 0.86 * t);
        k.c.warning.fg = pull_ink(k.c.warning.fg, 0.20, 0.36, 0.86 * t);
        k.c.danger.fg = pull_ink(k.c.danger.fg, 0.20, 0.38, 0.86 * t);
        k.c.info.fg = pull_ink(k.c.info.fg, 0.18, 0.36, 0.86 * t);
        k.c.hover = k.c.white.alpha(0.28 * t).mix(k.c.hover, 1.0 - 0.5 * t);
        k.c.pressed = k.c.white.alpha(0.38 * t).mix(k.c.pressed, 1.0 - 0.6 * t);
        let b_scale = (0.30 + 0.70 * (1.0 - t)).clamp(0.30, 1.0);
        k.c.border_weak = k.c.border_weak.alpha(k.c.border_weak.a * b_scale);
        let glass_rim =
            k.c.surface_raised_base
                .alpha(1.0)
                .mix(k.c.white, 0.55)
                .alpha(0.38);
        k.c.border_muted = k.c.border_muted.mix(glass_rim, 0.65 * t);
    }
    let accent_ink = look.accent_ink(k);
    k.c.text_accent = accent_ink;
    k.c.icon_accent = accent_ink;
}

/// The most opacity a picture of unknown content may have over `base` while
/// every `(ink, minimum ratio)` keeps its contrast (the App's
/// `safeArtworkOpacity`): composited art lies anywhere between `base` dimmed
/// toward black and toward white, and the worst case is the luminance closest
/// to the ink. At most `requested`.
pub fn safe_art_opacity(base: rune::Color, inks: &[(rune::Color, f32)], requested: f32) -> f32 {
    if requested.is_nan() || requested <= 0.0 {
        return 0.0;
    }
    let lum = |r: f32, g: f32, b: f32| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let safe = |o: f32| {
        let low = lum(base.r * (1.0 - o), base.g * (1.0 - o), base.b * (1.0 - o));
        let high = lum(
            base.r * (1.0 - o) + o,
            base.g * (1.0 - o) + o,
            base.b * (1.0 - o) + o,
        );
        inks.iter().all(|(ink, minimum)| {
            let v = ink.luminance();
            let closest = v.clamp(low, high);
            (v.max(closest) + 0.05) / (v.min(closest) + 0.05) >= *minimum
        })
    };
    let requested = requested.min(1.0);
    if !safe(0.0) {
        return 0.0;
    }
    if safe(requested) {
        return requested;
    }
    let (mut lo, mut hi) = (0.0, requested);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if safe(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

impl Look {
    /// Decides whether backdrop blur fits the budget from the window's device
    /// pixels (`ui::fx::viewport_pixels`, 0 before the first frame). Glass goes
    /// solid once the GPU refused an allocation, so the window keeps drawing.
    pub fn of(appearance: &Appearance, dark: bool) -> Self {
        let lost = crate::ui::fx::gpu_lost();
        let pixels = crate::ui::fx::viewport_pixels();
        let glass = !appearance.reduced_transparency && !lost;
        let see_through = glass && crate::platform::see_through_window();
        let opacity = if glass {
            appearance.custom_opacity()
        } else {
            None
        };
        let solid_panels = see_through && !crate::platform::compositor_blur();
        let effective_alpha = if !glass || solid_panels {
            1.0
        } else {
            opacity.unwrap_or(if dark { 0.82 } else { 0.86 })
        };
        let auto_exposure = ((0.80 - effective_alpha) / 0.72).clamp(0.0, 1.0);
        let ultra_sheer = if !glass || solid_panels {
            0.0
        } else {
            ((0.38 - effective_alpha) / 0.38).clamp(0.0, 1.0)
        };
        let text_contrast = if !glass || solid_panels {
            0.0
        } else {
            match appearance.text_contrast {
                TextContrast::Auto => auto_exposure,
                TextContrast::Halo => auto_exposure.max(0.85),
                TextContrast::Outline => auto_exposure.max(0.90),
                TextContrast::Off => 0.0,
            }
        };
        Self {
            glass,
            see_through,
            blur: glass && !see_through && pixels > 0.0 && pixels <= BLUR_PIXEL_BUDGET,
            motion: !appearance.reduced_motion,
            effects: !appearance.reduced_motion && appearance.theme_effects && !lost,
            focus_border: appearance.focus_border_enabled(),
            split_focus_border: appearance.focus_border_enabled() && appearance.split_focus_border,
            dark,
            opacity,
            text_contrast,
            ultra_sheer,
            text_style: appearance.text_contrast,
        }
    }

    /// On a platform with no compositor blur behind the window (Windows) a
    /// translucent see-through panel shows a sharp desktop through the theme
    /// artwork. Paint the panels solid over the theme colour instead; the
    /// window stays transparent only in the gaps between panels.
    pub fn solid_panels(&self) -> bool {
        self.see_through && !crate::platform::compositor_blur()
    }

    /// Unified surface alpha across panels, cards, tiles, and drawers.
    /// Returns `1.0` under reduce transparency, the user's custom opacity when
    /// set, or `default_alpha` otherwise.
    pub fn surface_alpha(&self, default_alpha: f32) -> f32 {
        if !self.glass {
            return 1.0;
        }
        match self.opacity {
            Some(custom) => custom.clamp(Appearance::MIN_OPACITY, 1.0),
            None => default_alpha,
        }
    }

    /// Sidebar and secondary chrome alpha: tracks custom desktop opacity all the
    /// way down to `0%` glass while preserving a touch more translucency than
    /// the main card (solid at `100%`).
    pub fn sidebar_alpha(&self, default_alpha: f32) -> f32 {
        if !self.glass {
            return 1.0;
        }
        match self.opacity {
            Some(custom) if custom >= 0.995 => 1.0,
            Some(custom) => (custom * 0.92).clamp(0.0, 1.0),
            None => default_alpha,
        }
    }

    /// Proportional alpha for nested cards, bubbles, code blocks, and pills
    /// sitting inside an already-tinted panel floor: smoothly scales from
    /// `default_alpha` at `DEFAULT_OPACITY` (`86%`) down to `0.0` crystal glass
    /// at `0%`, and turns `1.0` solid at `100%` or under Reduce Transparency.
    pub fn nested_alpha(&self, default_alpha: f32) -> f32 {
        if !self.glass {
            return 1.0;
        }
        match self.opacity {
            Some(custom) if custom >= 0.995 => 1.0,
            Some(custom) => {
                (custom * (default_alpha / Appearance::DEFAULT_OPACITY)).clamp(0.0, 0.98)
            }
            None => default_alpha,
        }
    }

    /// Tints an in-page surface colour according to [`Self::nested_alpha`].
    pub fn tint(&self, color: rune::Color, default_alpha: f32) -> rune::Color {
        let opaque = color.alpha(1.0);
        if !self.glass || self.solid_panels() {
            return opaque;
        }
        opaque.alpha(self.nested_alpha(default_alpha))
    }

    /// Balanced frosted-glass opacity for transient popups, `@` / `/` menus,
    /// model pickers, dropdowns, and modals: visibly translucent so popups
    /// never feel like opaque bricks over low-opacity windows, while keeping a
    /// comfortable legibility floor (`~0.72..0.75`) over underlying text.
    pub fn popup_alpha(&self) -> f32 {
        if !self.glass {
            return 1.0;
        }
        match self.opacity {
            Some(custom) if custom >= 0.995 => 1.0,
            _ => {
                let w = self
                    .opacity
                    .unwrap_or(if self.dark { 0.82 } else { 0.86 })
                    .clamp(0.0, 1.0);
                let floor = match (self.blur, self.dark) {
                    (true, true) => 0.66,
                    (true, false) => 0.70,
                    (false, true) => 0.72,
                    (false, false) => 0.75,
                };
                let ceil = if self.dark { 0.88 } else { 0.90 };
                (floor + (ceil - floor) * w).clamp(floor, ceil)
            }
        }
    }

    /// Frosted glass fill for small pills floating directly over scrolling
    /// timeline content (`↓ Latest`, message action chips, in-session search):
    /// tracks `window_opacity` while maintaining enough body over text below.
    pub fn floating_pill_fill(&self, k: &Kit) -> rune::Color {
        let base = k.c.surface_raised_base.alpha(1.0);
        if !self.glass {
            return base;
        }
        let alpha = match self.opacity {
            Some(custom) if custom >= 0.995 => 1.0,
            Some(custom) => (custom + 0.38).clamp(0.62, 0.95),
            None => {
                if self.dark {
                    0.86
                } else {
                    0.90
                }
            }
        };
        if self.solid_panels() {
            k.c.bg_deep.alpha(1.0).mix(base, alpha)
        } else {
            base.alpha(alpha)
        }
    }

    /// Contrast-safe foreground accent ink derived from the theme's accent hue
    /// (deep jewel-tone in Light mode, luminous pastel in Dark mode), distinct
    /// from [`Self::highlight_colors`] shader glow stops.
    pub fn accent_ink(&self, k: &Kit) -> rune::Color {
        let [glow, _, _] = self.highlight_colors(k);
        let [l, a, b, _] = glow.to_oklab();
        let t = self.text_contrast;
        let target_l = if self.dark {
            l.clamp(0.75 + 0.08 * t, 0.93)
        } else {
            l.clamp(0.22, 0.44 - 0.10 * t)
        };
        rune::Color::from_oklab([target_l, a, b, 1.0])
    }

    /// Compact memo key capturing all active glyph legibility parameters so
    /// virtualized timeline rows and memoized code/terminal views invalidate
    /// live as the user adjusts opacity or text contrast mode.
    pub fn legibility_memo_key(&self) -> (u8, u8, bool, TextContrast) {
        (
            (self.text_contrast * 100.0).round() as u8,
            (self.ultra_sheer * 100.0).round() as u8,
            self.dark,
            self.text_style,
        )
    }

    fn halo_color(&self, k: &Kit) -> rune::Color {
        if self.dark {
            k.c.bg_deep.alpha(1.0).mix(k.c.black, 0.82)
        } else {
            k.c.surface_raised_base.alpha(1.0).mix(k.c.white, 0.78)
        }
    }

    fn apply_text_effect(&self, el: &mut El, halo: rune::Color) {
        let t = self.text_contrast;
        el.clear_text_shadows();
        el.set_text_stroke(0.0, rune::Color::TRANSPARENT);
        match self.text_style {
            TextContrast::Off => {}
            TextContrast::Auto | TextContrast::Halo => {
                // Pure multi-scale Gaussian glyph shadows avoid hard sub-pixel stroke
                // stair-stepping on small diagonal stems (`4`, `%`, `x`) while lifting
                // glyphs cleanly off both dark and bright moving wallpapers.
                let boost = if matches!(self.text_style, TextContrast::Auto) {
                    0.06 * self.ultra_sheer
                } else {
                    0.0
                };
                if self.dark {
                    el.add_text_shadow(rune::el::TextShadow::new(
                        0.0,
                        0.5,
                        2.2,
                        halo.alpha((0.88 + boost).min(0.96) * t),
                    ));
                    el.add_text_shadow(rune::el::TextShadow::new(
                        0.0,
                        1.0,
                        7.0,
                        halo.alpha((0.62 + boost).min(0.76) * t),
                    ));
                } else {
                    el.add_text_shadow(rune::el::TextShadow::new(
                        0.0,
                        0.0,
                        2.4,
                        halo.alpha((0.90 + boost).min(0.97) * t),
                    ));
                    el.add_text_shadow(rune::el::TextShadow::new(
                        0.0,
                        0.0,
                        7.5,
                        halo.alpha((0.64 + boost).min(0.78) * t),
                    ));
                }
            }
            TextContrast::Outline => {
                el.set_text_stroke(1.0 * t, halo.alpha(0.92 * t));
                el.add_text_shadow(rune::el::TextShadow::new(
                    0.0,
                    0.0,
                    4.5,
                    halo.alpha(0.54 * t),
                ));
            }
        }
    }

    fn apply_icon_effect(&self, el: &mut El, halo: rune::Color) {
        if !el.vis.cold.shadows.is_empty() {
            return;
        }
        let t = self.text_contrast;
        let (blur, alpha) = match self.text_style {
            TextContrast::Off => return,
            TextContrast::Outline => (1.8, 0.90 * t),
            TextContrast::Auto | TextContrast::Halo => (2.4, 0.84 * t),
        };
        // Alpha-cast drop shadow hugs the icon's actual SVG vector strokes
        // seamlessly like `text_shadow` rather than painting a round spotlight orb.
        let taken = std::mem::replace(el, rune::el());
        *el = taken.drop_shadow(0.0, 0.0, blur, halo.alpha(alpha));
    }

    /// Applies the active glyph contrast style (`Halo`, `Outline`, `Shadow`, or
    /// `Auto`) to a standalone text element.
    pub fn legible_text(&self, k: &Kit, mut e: El) -> El {
        if self.text_contrast <= 0.02 || matches!(self.text_style, TextContrast::Off) {
            return e;
        }
        let halo = self.halo_color(k);
        self.apply_text_effect(&mut e, halo);
        e
    }

    /// Centralized tree pass: walks a built UI subtree and applies the active
    /// polarity-matched contrast cushion / stroke to every text and icon node
    /// sitting on translucent glass, automatically expanding anonymous
    /// `Markdown` cache placeholders while skipping interiors of dense opaque
    /// containers (`fill.a * opacity >= 0.72`, such as Primary buttons,
    /// dropdown popups, and floating windows).
    pub fn stylize_tree(&self, k: &Kit, el: &mut El) {
        if self.text_contrast <= 0.02 || matches!(self.text_style, TextContrast::Off) {
            return;
        }
        let halo = self.halo_color(k);
        self.stylize_node(el, halo);
    }

    fn stylize_node(&self, el: &mut El, halo: rune::Color) {
        if el.vis.fill.a * el.vis.opacity >= 0.72 {
            return;
        }
        if el.memo_built().is_some_and(|b| b.identity.is_none()) {
            el.expand_memo();
        }
        if el.text.is_some() {
            self.apply_text_effect(el, halo);
        } else if el.role == rune::el::RoleTag::ICON && el.vis.fill.a < 0.25 {
            self.apply_icon_effect(el, halo);
        }
        for child in &mut el.children {
            self.stylize_node(child, halo);
        }
    }

    /// Marks an independent top-level panel (sidebar, main card floor, split/floating
    /// tile, or right drawer) as a per-element backdrop blur region on Linux Wayland
    /// (`ext_background_effect_v1` / `org_kde_kwin_blur`). This restricts compositor
    /// blur strictly to each panel's rounded bounds so `alpha = 0` `split_gap` strips
    /// between panels show sharp, unblurred desktop wallpaper just like separate native
    /// OS windows. Scoped to Linux so macOS keeps custom theme fills instead of
    /// replacing them with `NSVisualEffectView`.
    pub fn window_panel_material(&self, e: El) -> El {
        if crate::platform::uses_per_panel_blur_material() {
            return e.system_material(rune::SystemMaterial::Popover);
        }
        e
    }

    /// The rim light on a panel's top edge.
    fn rim(&self, k: &Kit) -> (rune::Color, rune::Color) {
        if self.dark {
            (k.c.white.alpha(0.16), k.c.white.alpha(0.04))
        } else {
            (k.c.white.alpha(0.9), k.c.black.alpha(0.08))
        }
    }

    /// A translucent panel over the page (a frosted sheet over the theme's
    /// artwork when the window is within the blur budget, a translucent fill
    /// otherwise), with a top-lit rim. Solid under reduce transparency. At
    /// most four blurred panels per frame read their backdrop.
    pub fn panel(&self, k: &Kit, e: El, radius: f32) -> El {
        let e = e
            .radius(radius)
            .clip_rounded(radius)
            .fill(self.panel_fill(k))
            .border(0.0, k.c.bg_accent.alpha(0.0));
        if self.glass && self.blur {
            e.backdrop_blur(18.0)
        } else {
            e
        }
    }

    /// Dense frosted card surface for floating windows (`lazygit`, popped-out
    /// panes, floating tile layout) hovering directly over other in-app text
    /// panes: maintains >= 88-95% opacity (plus wgpu `backdrop_blur` when
    /// within budget) even when the workspace floor is set to `0%` glass, so
    /// underlying chat text never bleeds through a floating window.
    pub fn floating_window(&self, k: &Kit, e: El, radius: f32) -> El {
        let raw_raised = k.c.surface_raised_base.alpha(1.0);
        let fill = if !self.glass {
            raw_raised
        } else {
            let min_alpha = match (self.blur, self.dark) {
                (true, true) => 0.86,
                (true, false) => 0.90,
                (false, true) => 0.90,
                (false, false) => 0.92,
            };
            let alpha = match self.opacity {
                Some(custom) if custom >= 0.995 => 1.0,
                Some(custom) => custom.clamp(min_alpha, 0.98),
                None => min_alpha,
            };
            if self.solid_panels() {
                k.c.bg_deep.alpha(1.0).mix(raw_raised, alpha)
            } else {
                raw_raised.alpha(alpha)
            }
        };
        let e = e
            .radius(radius)
            .clip_rounded(radius)
            .fill(fill)
            .border(1.0, k.c.border_muted);
        if self.glass && self.blur {
            e.backdrop_blur(20.0)
        } else {
            e
        }
    }

    /// Unified floating surface for dropdown popups, anchored pickers, modals,
    /// and overlays: a denser raised fill (so underlying text never bleeds
    /// through in Light or Dark mode), rounded clip, hairline border, and
    /// standard overlay elevation shadow layers.
    pub fn floating_surface(&self, k: &Kit, e: El, radius: f32) -> El {
        let raw_raised = k.c.surface_raised_base.alpha(1.0);
        let fill = if self.glass {
            let alpha = self.popup_alpha();
            if self.solid_panels() {
                k.c.bg_deep.alpha(1.0).mix(raw_raised, alpha)
            } else {
                raw_raised.alpha(alpha)
            }
        } else {
            raw_raised
        };
        let mut e = e
            .radius(radius)
            .clip_rounded(radius)
            .fill(fill)
            .border(1.0, k.c.border_muted);
        if self.glass && self.blur {
            e = e.backdrop_blur(20.0);
        }
        for shadow in k.shadow_layers(&k.elevation.overlay) {
            e = e.box_shadow(shadow);
        }
        e
    }

    /// Unified backdrop scrim behind centered modals and command sheets.
    pub fn modal_scrim(&self, k: &Kit, key: impl Into<String>) -> El {
        rune::el()
            .key(key.into())
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(k.c.black.alpha(if self.dark { 0.45 } else { 0.24 }))
            .token_motion(k.motion.overlay)
            .a11y_hidden()
    }

    /// A [`Look::panel`]'s fill: the raised surface, translucent on glass
    /// (denser without the blur, which then carries the frost).
    pub fn panel_fill(&self, k: &Kit) -> rune::Color {
        let raw_raised = k.c.surface_raised_base.alpha(1.0);
        if !self.glass {
            return raw_raised;
        }
        let default_tint = match (self.blur, self.dark) {
            (true, true) => 0.62,
            (true, false) => 0.70,
            (false, true) => 0.86,
            (false, false) => 0.90,
        };
        let alpha = self.surface_alpha(default_tint);
        if self.solid_panels() {
            return k.c.bg_deep.alpha(1.0).mix(raw_raised, alpha);
        }
        raw_raised.alpha(alpha)
    }

    /// A quieter card for list items: borderless layer fill.
    pub fn row_card(&self, k: &Kit, e: El, radius: f32) -> El {
        let raw_layer = k.c.layer_01.alpha(1.0);
        let fill = if self.glass {
            let default_alpha = if self.dark { 0.55 } else { 0.65 };
            let alpha = self.nested_alpha(default_alpha);
            if self.solid_panels() {
                k.c.bg_deep.alpha(1.0).mix(raw_layer, alpha)
            } else {
                raw_layer.alpha(alpha)
            }
        } else {
            raw_layer
        };
        e.radius(radius).fill(fill)
    }

    /// Light coming through from behind `e`: two soft shadow layers in
    /// `color`, `strength` 0..=1.
    pub fn glow(&self, e: El, color: rune::Color, strength: f32) -> El {
        let s = strength.clamp(0.0, 1.0);
        if s <= 0.0 {
            return e;
        }
        // Light themes show a coloured shadow more readily: keep it softer.
        let s = if self.dark { s } else { s * 0.7 };
        e.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 36.0,
            spread: 2.0,
            color: color.alpha(0.30 * s),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 10.0,
            spread: 0.0,
            color: color.alpha(0.35 * s),
            inset: false,
        })
    }

    /// The surface of something emphasised (the focused composer, a card
    /// waiting on the owner, a selected item) given its resting `surface`:
    /// a faint shift toward `tone` that keeps the surface's own alpha. No
    /// light, rim or outline; the shift is the whole mark. Pass the accent
    /// for focus and selection, a status colour for what wants the owner.
    pub fn emphasis(&self, surface: rune::Color, tone: rune::Color) -> rune::Color {
        // In OKLab, so the step is as faint over a dark surface as a light one.
        let shift = if self.dark { 0.06 } else { 0.05 };
        let [l, a, b, _] = surface.to_oklab();
        let [tl, ta, tb, _] = tone.to_oklab();
        let m = |x: f32, y: f32| x + (y - x) * shift;
        rune::Color::from_oklab([m(l, tl), m(a, ta), m(b, tb), surface.a])
    }

    /// The spring emphasis moves between things on: a ~150 ms cross-fade,
    /// none under reduce motion.
    pub fn focus_fade(&self) -> Spring {
        if self.motion {
            FOCUS_FADE
        } else {
            Spring::NONE
        }
    }

    /// A panel's rim with a hint of `color` along its top edge: lit, not
    /// outlined (an outline in the accent reads as a warning in light themes).
    pub fn accent_rim(&self, k: &Kit, e: El, color: rune::Color) -> El {
        let (light_top, bottom) = self.rim(k);
        if self.dark {
            e.border_gradient(1.0, color.alpha(0.55), bottom)
        } else {
            // A hint of the accent mixed into the light rim, not a coloured outline.
            e.border_gradient(1.0, light_top.mix(color, 0.18).alpha(0.8), bottom)
        }
    }

    /// Vivid 3-stop theme highlight palette `[primary, secondary, bridge]` for
    /// borderless gradient glows and animated focus auras.
    ///
    /// Some light themes (such as `scene-voyager`) intentionally use near-black
    /// ink as `bg_accent`; painting a translucent glow in ink looks like muddy
    /// grey soot. When `bg_accent` lacks chroma, we pull the theme's authentic
    /// vivid cursor/link/ANSI accents instead.
    pub fn highlight_colors(&self, k: &Kit) -> [rune::Color; 3] {
        highlight_colors_for(k, self.dark)
    }

    /// Borderless lit glass chrome shared by workspace windows and the input
    /// deck: zero hard outline; active focus is carried by soft ambient theme
    /// luminescence and depth shadow.
    pub fn luminous(&self, k: &Kit, e: El, active: bool) -> El {
        let [accent, _, _] = self.highlight_colors(k);
        let e = e.border(0.0, accent.alpha(0.0)).box_shadow(Shadow {
            x: 0.0,
            y: 12.0,
            blur: 36.0,
            spread: -8.0,
            color: k.c.black.alpha(if self.dark { 0.48 } else { 0.10 }),
            inset: false,
        });
        self.glow(e, accent, if active { 0.42 } else { 0.0 })
    }

    /// A two-tone edge light; glows smoothly in the theme's highlight gradient.
    #[allow(dead_code)]
    pub fn energy_line(&self, k: &Kit, key: &str, busy: bool) -> El {
        let [c0, c1, _] = self.highlight_colors(k);
        let line = el()
            .w_full()
            .h(2.0)
            .linear_gradient(
                std::f32::consts::FRAC_PI_2,
                [
                    (0.0, c0.alpha(0.0)),
                    (0.20, c0),
                    (0.55, c1),
                    (0.80, c0),
                    (1.0, c0.alpha(0.0)),
                ],
            )
            .a11y_hidden();
        let line = el()
            .key(key.to_string())
            .w_full()
            .h(2.0)
            .a11y_hidden()
            .child(self.spark(line, c0));
        if busy && self.motion {
            self.pulse(line)
        } else {
            line
        }
    }

    /// A small lit mark (a status dot): a tight glow sized for it.
    pub fn spark(&self, e: El, color: rune::Color) -> El {
        e.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 12.0,
            spread: 1.0,
            color: color.alpha(if self.dark { 0.55 } else { 0.35 }),
            inset: false,
        })
    }

    /// A soft ambient light pinned behind a stage, centred at `center`
    /// (0..=1 of the stage) in `color`.
    pub fn light(&self, key: &str, center: [f32; 2], radius: [f32; 2], color: rune::Color) -> El {
        let peak = if self.dark { 0.26 } else { 0.20 };
        el().key(key.to_string())
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radial_gradient(
                center,
                radius,
                [
                    (0.0, color.alpha(peak)),
                    (0.55, color.alpha(peak * 0.35)),
                    (1.0, color.alpha(0.0)),
                ],
            )
            .a11y_hidden()
    }

    /// Effective entrance spring, honoring the active theme's `desktop.effects.spring`
    /// preset (`crisp`, `balanced`, `bouncy`) when motion is enabled.
    pub fn arrive_spring(&self) -> Spring {
        match super::apply::desktop().and_then(|d| d.spring) {
            Some(super::pack::DesktopSpringPreset::Crisp) => Spring::new(0.24, 0.0),
            Some(super::pack::DesktopSpringPreset::Bouncy) => Spring::new(0.48, 0.28),
            _ => ARRIVE,
        }
    }

    /// An element arriving: slides up a little and fades, `i` steps late.
    pub fn arrive(&self, e: El, i: usize) -> El {
        if !self.motion {
            return e.transition(Transition::opacity());
        }
        e.transition(
            Transition::offset(0.0, 14.0)
                .combined(Transition::opacity())
                .combined(Transition::scale(0.985)),
        )
        .motion(self.arrive_spring())
        .enter_delay(0.045 * i as f32)
    }

    /// Shared dialog entrance/exit: scale and rise, with the same spring for
    /// command, shortcut and pairing surfaces. Reduced motion keeps a fade.
    pub fn dialog_motion(&self, panel: El) -> El {
        if !self.motion {
            return panel.transition(Transition::opacity());
        }
        panel
            .transition(
                Transition::opacity()
                    .combined(Transition::offset(0.0, 12.0))
                    .combined(Transition::scale(0.96)),
            )
            .motion(Spring::new(0.32, 0.16))
    }

    /// A gentle breathing pulse on `e` (opacity 0.55..1 over 1.8 s); still
    /// under reduce motion. Uses bounded `Cycle` fps so working sidebar dots
    /// never spin 60/120 Hz full-window redraws on 4K displays.
    pub fn pulse(&self, e: El) -> El {
        if !self.motion {
            return e;
        }
        e.a11y_hidden().cycle(rune::Cycle {
            period: 1.8,
            phase: 0.0,
            stops: &[(0.0, 0.55), (0.5, 1.0), (1.0, 0.55)],
            still: 1.0,
            fps: 12.0,
        })
    }

    /// A slower, softer breath for a mark that waits (opacity 0.4..1 over
    /// 2.8 s); still under reduce motion.
    pub fn breathe(&self, e: El) -> El {
        if !self.motion {
            return e;
        }
        e.a11y_hidden().cycle(rune::Cycle {
            period: 2.8,
            phase: 0.0,
            stops: &[(0.0, 0.4), (0.5, 1.0), (1.0, 0.4)],
            still: 1.0,
            fps: 12.0,
        })
    }

    /// The kit's hover and press overlays on a card, with a slight press
    /// shrink.
    pub fn pressable(&self, k: &Kit, e: El) -> El {
        let e = k.interactive(e);
        if self.motion {
            e.press_scale(0.985)
        } else {
            e
        }
    }
}

fn oklab_chroma(c: rune::Color) -> f32 {
    let [_, a, b, _] = c.to_oklab();
    (a * a + b * b).sqrt()
}

fn oklab_rotate(c: rune::Color, radians: f32) -> rune::Color {
    let [l, a, b, alpha] = c.to_oklab();
    let (sin, cos) = radians.sin_cos();
    rune::Color::from_oklab([l, a * cos - b * sin, a * sin + b * cos, alpha])
}

fn lift_luminous(c: rune::Color, dark: bool) -> rune::Color {
    let [l, a, b, _] = c.to_oklab();
    let target_l = if dark {
        l.clamp(0.62, 0.84)
    } else {
        l.clamp(0.54, 0.72)
    };
    let chroma = (a * a + b * b).sqrt();
    let scale = if chroma > 0.001 && chroma < 0.12 {
        (0.12 / chroma).min(1.25)
    } else {
        1.0
    };
    rune::Color::from_oklab([target_l, a * scale, b * scale, 1.0])
}

fn shift_tonal(c: rune::Color, delta_l: f32, delta_hue_rad: f32) -> rune::Color {
    let rotated = oklab_rotate(c, delta_hue_rad);
    let [l, a, b, alpha] = rotated.to_oklab();
    rune::Color::from_oklab([(l + delta_l).clamp(0.30, 0.82), a, b, alpha])
}

/// Extract a harmonious 3-stop highlight spectrum `[c0, c1, c2]` strictly from
/// the current theme's primary accent (never mixing unrelated terminal ANSI
/// rainbow hues or hardcoded fallback colours).
pub fn highlight_colors_for(k: &Kit, dark: bool) -> [rune::Color; 3] {
    let scheme = if dark {
        crate::theme::color_scheme::ColorScheme::Dark
    } else {
        crate::theme::color_scheme::ColorScheme::Light
    };
    let term_cursor = crate::theme::apply::terminal(scheme)
        .as_ref()
        .and_then(|t| rune::color::hex(&t.cursor));

    let raw_c0 = if oklab_chroma(k.c.bg_accent) >= 0.03 {
        k.c.bg_accent
    } else if oklab_chroma(k.c.text_accent) >= 0.03 {
        k.c.text_accent
    } else if let Some(c) = term_cursor.filter(|c| oklab_chroma(*c) >= 0.03) {
        c
    } else {
        // Genuinely neutral/monochrome theme: stay neutral using its own border/muted ink.
        k.c.border_strong.mix(k.c.text_muted, 0.45)
    };

    companion_highlight_colors(raw_c0, dark)
}

/// Companion theme highlight stops `[c0, c1, c2]` for a GPU shader given `c0`
/// (linear RGB) and the current light/dark scheme: stays strictly inside the
/// theme's own hue family via subtle tonal/analogous shifts.
pub fn companion_highlight_colors(c0: rune::Color, dark: bool) -> [rune::Color; 3] {
    let base = lift_luminous(c0, dark);
    let c1 = shift_tonal(base, 0.04, 0.14);
    let c2 = shift_tonal(base, if dark { -0.07 } else { -0.06 }, -0.12);
    [base, c1, c2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Color;

    /// Composited art lies between `base` dimmed toward black and toward
    /// white; at the opacity returned, every ink keeps its ratio against both.
    #[test]
    fn art_opacity_keeps_text_contrast_over_any_picture() {
        let lum = |c: Color| c.luminance();
        let ratio = |a: f32, b: f32| (a.max(b) + 0.05) / (a.min(b) + 0.05);
        let white = Color::WHITE;
        let ink = Color::BLACK.mix(white, 0.18);
        for requested in [0.2, 0.6, 1.0] {
            let o = safe_art_opacity(white, &[(ink, 4.5)], requested);
            assert!(o <= requested);
            let darkest = lum(white) * (1.0 - o);
            assert!(ratio(lum(ink), darkest) >= 4.5 - 1e-3, "{requested}: {o}");
        }
        // Light art cannot hurt dark text on white much; a full black picture can.
        assert!(safe_art_opacity(white, &[(ink, 4.5)], 1.0) < 1.0);
        assert_eq!(safe_art_opacity(white, &[(ink, 4.5)], 0.0), 0.0);
    }

    #[test]
    fn custom_window_opacity_applies_uniformly_and_respects_reduce_transparency() {
        let mut ap = Appearance::default();
        assert_eq!(ap.custom_opacity(), None);
        let default_look = Look::of(&ap, true);
        assert_eq!(default_look.surface_alpha(0.82), 0.82);

        ap.window_opacity = Some(0.60);
        let custom_look = Look::of(&ap, true);
        assert!((custom_look.surface_alpha(0.82) - 0.60).abs() < 1e-4);
        assert!((custom_look.panel_fill(&Kit::neutral(true)).a - 0.60).abs() < 1e-4);
        assert!(custom_look.sidebar_alpha(0.50) < 0.60);

        // Values down to 0% glass work seamlessly; negative values clamp to 0%.
        ap.window_opacity = Some(0.0);
        assert_eq!(ap.custom_opacity(), Some(0.0));
        let zero = Look::of(&ap, false);
        assert_eq!(zero.surface_alpha(0.86), 0.0);
        assert_eq!(zero.sidebar_alpha(0.50), 0.0);
        assert_eq!(zero.nested_alpha(0.68), 0.0);
        assert!(zero.text_contrast > 0.99, "auto legibility maximizes at 0%");
        // Floating windows over active panes keep an opaque frosted floor even at 0% workspace opacity.
        let float_el = zero.floating_window(&Kit::neutral(false), rune::el(), 12.0);
        assert!(
            float_el.vis.fill.a >= 0.86,
            "floating windows must mask underlying pane text even at 0% window opacity"
        );
        let popup_el = zero.floating_surface(&Kit::neutral(false), rune::el(), 12.0);
        assert!(
            (0.66..=0.82).contains(&popup_el.vis.fill.a),
            "popups stay visibly translucent without turning unreadably sheer"
        );

        let mut low_kit = Kit::neutral(false);
        let orig_muted_l = low_kit.c.text_muted.to_oklab()[0];
        tune_kit_for_look(&mut low_kit, &ap, &zero);
        assert_eq!(
            low_kit.c.layer_02.a, 0.0,
            "nested user bubbles/cards reach 0% fill at 0% window opacity"
        );
        assert!(
            low_kit.c.text_muted.to_oklab()[0] < orig_muted_l,
            "light-theme muted text darkens for legibility at low opacity"
        );

        // Centralized tree pass styles translucent text & icons automatically (including
        // progressive micro-stroke at ultra-sheer 0%..38% opacity) while skipping opaque surfaces.
        let mut root = rune::col()
            .child(rune::text("glass prose"))
            .child(rune::icon(&CHEVRON_RIGHT, 14.0))
            .child(
                rune::el()
                    .fill(Color::BLACK.alpha(0.95))
                    .child(rune::text("opaque button")),
            );
        zero.stylize_tree(&low_kit, &mut root);
        assert!(
            root.children[0]
                .text
                .as_ref()
                .is_some_and(|t| !t.cold.text_shadows.is_empty() && t.cold.text_stroke.is_none()),
            "Auto mode uses smooth anti-aliased Gaussian glyph shadows without jagged sub-pixel stroke"
        );
        assert!(
            root.children[1].vis.cold.shadow_is_alpha_cast(0),
            "Centralized tree pass attaches stroke-hugging alpha-cast drop_shadow to icons"
        );
        assert!(
            root.children[2].children[0]
                .text
                .as_ref()
                .is_some_and(|t| t.cold.text_shadows.is_empty()),
            "Opaque surfaces (>= 0.72 alpha) skip wallpaper-rescue glyph shadows"
        );

        ap.text_contrast = TextContrast::Off;
        assert_eq!(Look::of(&ap, false).text_contrast, 0.0);
        ap.text_contrast = TextContrast::Halo;
        ap.window_opacity = Some(0.90);
        assert!(Look::of(&ap, true).text_contrast >= 0.85);

        ap.window_opacity = Some(1.0);
        ap.text_contrast = TextContrast::Auto;
        let solid_custom = Look::of(&ap, true);
        assert_eq!(solid_custom.surface_alpha(0.82), 1.0);
        assert_eq!(solid_custom.sidebar_alpha(0.50), 1.0);
        assert_eq!(solid_custom.text_contrast, 0.0);

        // Reduce transparency overrides custom opacity back to solid 1.0.
        ap.window_opacity = Some(0.50);
        ap.reduced_transparency = true;
        let reduced = Look::of(&ap, true);
        assert_eq!(reduced.surface_alpha(0.82), 1.0);
        assert_eq!(reduced.sidebar_alpha(0.50), 1.0);
        assert_eq!(reduced.panel_fill(&Kit::neutral(true)).a, 1.0);
    }

    #[test]
    fn highlight_colors_stay_within_theme_hue_and_neutral_themes_stay_neutral() {
        // A blue theme accent keeps all three aura stops inside the blue hue family
        // rather than mixing unrelated magenta/amber terminal ANSI colours.
        let blue = Color {
            r: 0.15,
            g: 0.26,
            b: 1.0,
            a: 1.0,
        };
        let mut blue_kit = Kit::neutral(false);
        blue_kit.c.bg_accent = blue;
        blue_kit.c.text_accent = blue;
        let [c0, c1, c2] = highlight_colors_for(&blue_kit, false);
        let hue_cos = |x: Color, y: Color| {
            let [_, xa, xb, _] = x.to_oklab();
            let [_, ya, yb, _] = y.to_oklab();
            (xa * ya + xb * yb) / ((xa * xa + xb * xb).sqrt() * (ya * ya + yb * yb).sqrt())
        };
        assert!(hue_cos(blue, c0) > 0.99, "c0 drifted from theme accent");
        assert!(hue_cos(c0, c1) > 0.95, "c1 drifted out of theme hue");
        assert!(hue_cos(c0, c2) > 0.95, "c2 drifted out of theme hue");

        // A genuinely neutral/monochrome accent stays neutral instead of inventing orange.
        let gray = Color {
            r: 0.5,
            g: 0.5,
            b: 0.5,
            a: 1.0,
        };
        let [n0, n1, n2] = companion_highlight_colors(gray, true);
        for c in [n0, n1, n2] {
            assert!(
                oklab_chroma(c) < 0.01,
                "neutral theme glow should stay neutral, got chroma {}",
                oklab_chroma(c)
            );
        }
    }

    #[test]
    fn tune_kit_replaces_filled_triangles_with_harmonized_stroke_chevrons() {
        let mut k = Kit::neutral(true);
        tune_kit(&mut k, &Appearance::default());
        for glyph in [
            k.glyph.caret_right,
            k.glyph.triangle_right,
            k.glyph.chevron_down,
            k.glyph.triangle_down,
            k.glyph.chevron_up,
        ] {
            assert!(
                glyph.name.starts_with("muqun-chevron-"),
                "expected unified stroke chevron, got {}",
                glyph.name
            );
            assert!(
                glyph.body.contains(r#"fill="none""#)
                    && glyph.body.contains(r#"stroke="currentColor""#)
                    && glyph.body.contains(r#"stroke-linecap="round""#),
                "{} must be a rounded-stroke chevron rather than a filled wedge",
                glyph.name
            );
        }
    }
}

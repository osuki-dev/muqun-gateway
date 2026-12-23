//! Theme artwork drawn through Rune's [`ImageCache`], placed as the pack asks
//! (`fit`, `opacity`, `focalPoint` of its decoration slots).
//!
//! The cache shares a decoded texture by content, so a pack that names one
//! picture in several slots (Home and the window backdrop, say) uploads it
//! once, and a slot that stops drawing releases it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use rune::{el, Color, El, ImageCache, SurfaceFit};

use crate::theme::apply::{self, Art};

pub enum ActivityMark {
    Compact,
    Inline,
    Standalone,
}

impl ActivityMark {
    /// Animated folded ribbons in a fixed square. Reduced motion holds the two-tone silhouette.
    pub fn build(self, k: &rune_kit::Kit) -> El {
        let size = match self {
            Self::Compact => 12.0,
            Self::Inline => 16.0,
            Self::Standalone => 20.0,
        };
        use super::icons::catalog::{MUQUN_RIBBON_LEFT as LEFT, MUQUN_RIBBON_RIGHT as RIGHT};
        let second = if k.c.icon_accent == k.c.info.icon {
            k.c.text_base
        } else {
            k.c.info.icon
        };
        let accent = k.c.icon_accent;
        let inset = size * 0.07;
        let ribbon = size - 2.0 * inset;
        let glow = el()
            .absolute(0.0, 0.0)
            .size(size, size)
            .radial_gradient(
                [0.5, 0.5],
                size * 0.5,
                [
                    (0.0, second.alpha(0.28)),
                    (0.55, accent.alpha(0.14)),
                    (1.0, accent.alpha(0.0)),
                ],
            )
            // Use Cycle (bounded fps) instead of unbounded LoopSpec::opacity so
            // Rune does not wake 60/120 Hz full-window redraws while working.
            .cycle(rune::Cycle {
                period: 1.6,
                phase: 0.0,
                stops: &[(0.0, 0.36), (0.5, 1.0), (1.0, 0.36)],
                still: 0.68,
                fps: 15.0,
            })
            .a11y_hidden();
        let mut mark = el()
            .size(size, size)
            .role("progressbar")
            .label("Loading")
            .child(glow);
        for (face, phase) in [(&LEFT, 0.0), (&RIGHT, 0.5)] {
            let layer = |color| {
                rune::icon(face, ribbon)
                    .absolute(inset, inset)
                    .color(color)
                    .a11y_hidden()
            };
            let flash = layer(second.mix(k.c.white, 0.22)).cycle(rune::Cycle {
                period: 1.6,
                phase,
                stops: &[
                    (0.0, 0.003),
                    (0.18, 0.003),
                    (0.46, 1.0),
                    (0.66, 0.92),
                    (0.95, 0.003),
                    (1.0, 0.003),
                ],
                still: 2.0 * phase,
                fps: 15.0,
            });
            mark = mark.child(layer(accent)).child(flash);
        }
        mark
    }
}

/// Decode `bytes` through `images` into a fitted picture element.
pub fn picture(images: &ImageCache, bytes: impl Into<Arc<[u8]>>, fit: SurfaceFit) -> El {
    let image = images.load(bytes);
    el().pixels_fit(image.pixels(), fit)
}

/// The decoded handle for a theme picture. Looking a picture up in the
/// cache hashes all its bytes, megabytes for a wallpaper, and the view runs
/// on every keystroke; this remembers the handle per picture instead. A
/// picture the current theme no longer holds is let go on the next miss.
pub fn image(images: &ImageCache, bytes: &Arc<[u8]>) -> rune::Image {
    type Handles = HashMap<usize, (Arc<[u8]>, rune::Image)>;
    thread_local! {
        static HANDLES: std::cell::RefCell<Handles> = Default::default();
    }
    let key = Arc::as_ptr(bytes) as *const u8 as usize;
    HANDLES.with_borrow_mut(|handles| {
        if let Some((_, image)) = handles.get(&key) {
            return image.clone();
        }
        handles.retain(|_, (held, _)| Arc::strong_count(held) > 1);
        let image = images.load(bytes.clone());
        handles.insert(key, (bytes.clone(), image.clone()));
        image
    })
}

/// `art` placed in a `w`×`h` box as the pack asks: covering it (cropped)
/// or contained (whole), either way positioned by the focal point, so the
/// subject stays in view (CSS `object-fit` with `object-position` at the
/// focal point). Clipped hard; a caller softens any edge with `clip_fade`.
pub fn place(images: &ImageCache, art: &Art, key: &str, w: f32, h: f32) -> El {
    let image = image(images, &art.bytes);
    let [iw, ih] = art.size;
    let scale = if art.look.cover {
        (w / iw).max(h / ih)
    } else {
        (w / iw).min(h / ih)
    };
    let (dw, dh) = (iw * scale, ih * scale);
    let [fx, fy] = art.look.focal;
    let picture = el()
        .w(dw)
        .h(dh)
        .pixels_fit(image.pixels(), SurfaceFit::Fill);
    // A contained picture ends inside the box: its edges dissolve rather
    // than stop on a line.
    let picture = if art.look.cover {
        picture.absolute((w - dw) * fx, (h - dh) * fy)
    } else {
        let fade = dw.min(dh) * 0.14;
        el().absolute((w - dw) * fx, (h - dh) * fy)
            .w(dw)
            .h(dh)
            .clip_fade(fade, fade, fade, fade)
            .child(picture)
    };
    el().key(key.to_string())
        .w(w)
        .h(h)
        .clip_fade(0.0, 0.0, 0.0, 0.0)
        .a11y_hidden()
        .child(picture)
}

/// [`place`] as a cover whatever the pack's fit: for a band a painting
/// must fill edge to edge.
pub fn cover(images: &ImageCache, art: &Art, key: &str, w: f32, h: f32) -> El {
    let mut art = art.clone();
    art.look.cover = true;
    place(images, &art, key, w, h)
}

/// `art` fitted whole inside `w`×`h`, and its drawn size. The picture is
/// a child, so a `clip_fade` on the returned box softens its edges.
pub fn contained(images: &ImageCache, art: &Art, w: f32, h: f32) -> (El, [f32; 2]) {
    let [iw, ih] = art.size;
    let scale = (w / iw).min(h / ih);
    let (dw, dh) = (iw * scale, ih * scale);
    let image = image(images, &art.bytes);
    (
        el().w(dw).h(dh).a11y_hidden().child(
            el().w(dw)
                .h(dh)
                .pixels_fit(image.pixels(), SurfaceFit::Fill),
        ),
        [dw, dh],
    )
}

/// The pack's glyph `name` at `size` points, drawn in `color` when it is a
/// template (its alpha is the shape), as it is otherwise. `None` keeps the
/// built-in icon.
pub fn glyph(images: &ImageCache, name: &str, size: f32, color: Color) -> Option<El> {
    glyph_toward(images, name, size, color, None)
}

/// [`glyph`] turned to point `toward` (radians clockwise from right). A
/// directional glyph whose drawn direction the pack does not state keeps
/// the built-in icon rather than point the wrong way.
pub fn glyph_toward(
    images: &ImageCache,
    name: &str,
    size: f32,
    color: Color,
    toward: Option<f32>,
) -> Option<El> {
    let g = apply::glyph(name)?;
    let turn = match toward {
        Some(want) => want - g.direction?,
        None => 0.0,
    };
    // Named, not called inline: the colour-literal lint reads a call to it
    // as a CSS colour function.
    let from_pixels = ImageCache::rgba;
    let image = if g.template {
        from_pixels(images, g.width, g.height, tinted(&g, color))
    } else {
        from_pixels(images, g.width, g.height, g.rgba.clone())
    };
    Some(
        el().key(format!("glyph-{name}"))
            .size(size, size)
            .pixels_fit(image.pixels(), SurfaceFit::Fit)
            .rotate(turn)
            .a11y_hidden(),
    )
}

/// A template glyph recoloured, cached by glyph and colour so a frame does
/// not repaint it.
fn tinted(g: &apply::Glyph, color: Color) -> Arc<[u8]> {
    type Key = (usize, [u8; 4]);
    static CACHE: OnceLock<Mutex<HashMap<Key, Arc<[u8]>>>> = OnceLock::new();
    let enc = |c: f32| (rune::color::srgb_encode(c.clamp(0.0, 1.0)) * 255.0).round() as u8;
    let rgba = [
        enc(color.r),
        enc(color.g),
        enc(color.b),
        (color.a.clamp(0.0, 1.0) * 255.0).round() as u8,
    ];
    let key = (Arc::as_ptr(&g.rgba) as *const u8 as usize, rgba);
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
    if let Some(bytes) = cache.get(&key) {
        return bytes.clone();
    }
    // A theme switch leaves old glyphs behind; a handful of colours per glyph
    // is all a session ever asks for.
    if cache.len() > 64 {
        cache.clear();
    }
    let bytes: Arc<[u8]> = g
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let a = (p[3] as u16 * rgba[3] as u16 / 255) as u8;
            [rgba[0], rgba[1], rgba[2], a]
        })
        .collect();
    cache.insert(key, bytes.clone());
    bytes
}

/// Active theme replacement glyph `name` at `size` points when images are
/// mounted, falling back from `"chrome.conversation"` to `"home.arrow"`
/// rotated upward (`-FRAC_PI_2`) to match the Mobile App icon contract.
pub fn themed_glyph(s: &super::UiState, name: &str, size: f32, color: Color) -> Option<El> {
    let images = s.images.as_ref()?;
    glyph(images, name, size, color).or_else(|| {
        (name == "chrome.conversation")
            .then(|| {
                glyph_toward(
                    images,
                    "home.arrow",
                    size,
                    color,
                    Some(-std::f32::consts::FRAC_PI_2),
                )
            })
            .flatten()
    })
}

/// Active theme replacement glyph `name` at `size` points when present, or the
/// built-in vector `fallback` tinted in `color` otherwise.
pub fn icon_or_glyph(
    s: &super::UiState,
    name: &str,
    fallback: &'static rune::Icon,
    size: f32,
    color: Color,
) -> El {
    themed_glyph(s, name, size, color).unwrap_or_else(|| rune::icon(fallback, size).color(color))
}

/// An [`IconButton`](rune_kit::IconButton) showing the active theme's replacement
/// glyph `name` when present, or the built-in vector `fallback` otherwise.
pub fn icon_button(
    s: &super::UiState,
    k: &rune_kit::Kit,
    name: &str,
    fallback: &'static rune::Icon,
    size: rune_kit::ControlSize,
    color: Color,
) -> rune_kit::IconButton {
    let icon_sz = k
        .metrics
        .icon_button
        .unwrap_or_else(|| rune_kit::IconButtonMetrics::kit(k))
        .get(size)
        .icon;
    match themed_glyph(s, name, icon_sz, color) {
        Some(el) => rune_kit::IconButton::from_el(el),
        None => rune_kit::IconButton::new(fallback),
    }
    .control_size(size)
}

/// A header [`IconButton`](rune_kit::IconButton) matching [`super::icons::header_button`]
/// while honoring the active theme's replacement glyph `name` when present.
pub fn header_button(
    s: &super::UiState,
    k: &rune_kit::Kit,
    name: &str,
    fallback: &'static rune::Icon,
    label: impl Into<String>,
) -> rune_kit::IconButton {
    let label = label.into();
    icon_button(
        s,
        k,
        name,
        fallback,
        rune_kit::ControlSize::Regular,
        k.c.icon_muted,
    )
    .variant(rune_kit::IconButtonVariant::GhostMuted)
    .label(label.clone())
    .help(label)
}

/// Theme directional artwork, normalized by its declared direction, then native
/// rounded-stroke chevron fallback when the active theme has no `home.arrow`.
pub fn directional_arrow(
    s: &super::UiState,
    _k: &rune_kit::Kit,
    size: f32,
    toward: f32,
    color: rune::Color,
) -> El {
    s.images
        .as_ref()
        .and_then(|images| glyph_toward(images, "home.arrow", size, color, Some(toward)))
        .unwrap_or_else(|| {
            rune::icon(&crate::theme::look::CHEVRON_RIGHT, size.max(11.5))
                .color(color)
                .rotate(toward)
        })
        .key("direction-arrow")
        .rotate_motion(s.look().focus_fade())
}

/// A directional button with the same native activation semantics as the other Kit buttons.
pub fn direction_button(
    s: &super::UiState,
    k: &rune_kit::Kit,
    label: impl Into<String>,
    toward: f32,
) -> rune_kit::Button {
    let arrow = directional_arrow(s, k, 12.0, toward, k.c.icon_muted);
    rune_kit::Button::new(label).label_with(move |_, _| arrow)
}

/// Shared theme-aware empty-state hero stage.
///
/// Renders the active theme's `"empty.artwork"` slot fitted inside `116 × 116`
/// over a soft radial backlight when transparency is permitted, or falls back
/// to a sculpted frosted-glass and still liquid-metal emblem stage.
pub fn empty_hero(
    s: &super::UiState,
    k: &rune_kit::Kit,
    key: &str,
    fallback: &'static rune::Icon,
    tint: rune::Color,
) -> rune::El {
    let look = s.look();
    if !s.cfg.appearance.reduced_transparency {
        if let (Some(images), Some(art)) =
            (s.images.as_ref(), apply::art("empty.artwork", s.scheme()))
        {
            if art.size[0] > 0.0 && art.size[1] > 0.0 {
                let (pic, [dw, dh]) = contained(images, &art, 116.0, 116.0);
                return el()
                    .key(key.to_string())
                    .size(148.0, 136.0)
                    .center()
                    .a11y_hidden()
                    .child(look.light(&format!("{key}-glow"), [0.5, 0.52], [68.0, 58.0], tint))
                    .child(
                        pic.key(format!("{key}-art"))
                            .clip_fade(dw * 0.08, dh * 0.06, dw * 0.08, dh * 0.10)
                            .opacity(art.look.opacity),
                    );
            }
        }
    }

    let mut badge = look
        .panel(
            k,
            el().key(format!("{key}-badge")).size(60.0, 60.0).center(),
            k.radius.xl,
        )
        .border(1.0, tint.alpha(if look.dark { 0.34 } else { 0.24 }))
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 8.0,
            blur: 24.0,
            spread: -6.0,
            color: k.c.black.alpha(if look.dark { 0.40 } else { 0.10 }),
            inset: false,
        });
    if s.fx_on() {
        badge = badge.child(
            super::fx::metal(&format!("{key}-metal"), 60.0, k.radius.xl, tint, 0.0)
                .opacity(if look.dark { 0.22 } else { 0.14 })
                .absolute(0.0, 0.0),
        );
    }
    badge = badge.child(rune::icon(fallback, 26.0).color(tint));

    let mut stage = el()
        .key(key.to_string())
        .size(96.0, 88.0)
        .center()
        .a11y_hidden();
    if look.glass {
        stage = stage.child(look.light(&format!("{key}-glow"), [0.5, 0.5], [46.0, 42.0], tint));
    }
    stage.child(badge)
}

#[cfg(test)]
pub(crate) fn with_test_theme<R>(f: impl FnOnce() -> R) -> R {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    struct ResetDefault;
    impl Drop for ResetDefault {
        fn drop(&mut self) {
            if let Some(pack) = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID) {
                let _ = apply::activate(apply::AppliedTheme {
                    manifest: Arc::new(pack.manifest.clone()),
                    scheme: crate::config::Scheme::Dark,
                    images: std::collections::BTreeMap::new(),
                    sizes: std::collections::BTreeMap::new(),
                    glyphs: std::collections::BTreeMap::new(),
                    requested: std::time::Instant::now(),
                });
            }
        }
    }
    let _guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _reset = ResetDefault;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::Instant;

    fn sample_glyph(direction: Option<f32>) -> apply::Glyph {
        apply::Glyph {
            width: 2,
            height: 2,
            rgba: Arc::from([255u8; 16]),
            template: true,
            direction,
        }
    }

    #[test]
    fn icon_or_glyph_supports_conversation_arrow_fallback_and_vector_default() {
        with_test_theme(|| {
            let pack = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID).unwrap();
            let (tx, _rx) = crate::model::commands::channel();
            let mut s = crate::ui::UiState::new(tx);
            s.images = Some(ImageCache::new(Arc::new(|| {})));

            // 1. Default theme with no custom glyphs falls back to vector icon.
            apply::activate(apply::AppliedTheme {
                manifest: Arc::new(pack.manifest.clone()),
                scheme: crate::config::Scheme::Dark,
                images: BTreeMap::new(),
                sizes: BTreeMap::new(),
                glyphs: BTreeMap::new(),
                requested: Instant::now(),
            })
            .unwrap();
            assert!(themed_glyph(&s, "chrome.conversation", 16.0, Color::WHITE).is_none());

            // 2. Theme providing `home.arrow` (pointing right = 0.0 rad) without
            //    `chrome.conversation` renders `glyph-home.arrow` rotated upward.
            let mut arrow_only = BTreeMap::new();
            arrow_only.insert("home.arrow".into(), sample_glyph(Some(0.0)));
            apply::activate(apply::AppliedTheme {
                manifest: Arc::new(pack.manifest.clone()),
                scheme: crate::config::Scheme::Dark,
                images: BTreeMap::new(),
                sizes: BTreeMap::new(),
                glyphs: arrow_only,
                requested: Instant::now(),
            })
            .unwrap();

            let mut rt = rune::Runtime::new(
                s,
                |s: &crate::ui::UiState, _| {
                    icon_or_glyph(
                        s,
                        "chrome.conversation",
                        &crate::ui::composer::SEND,
                        16.0,
                        Color::WHITE,
                    )
                },
                (64.0, 64.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let keys: Vec<_> = rt.elements().into_iter().filter_map(|e| e.key).collect();
            assert!(
                keys.iter().any(|k| k == "glyph-home.arrow"),
                "expected upward home.arrow fallback for chrome.conversation, got {keys:?}"
            );

            // 3. Explicit `chrome.conversation` wins over `home.arrow`.
            let mut explicit = BTreeMap::new();
            explicit.insert("home.arrow".into(), sample_glyph(Some(0.0)));
            explicit.insert("chrome.conversation".into(), sample_glyph(None));
            apply::activate(apply::AppliedTheme {
                manifest: Arc::new(pack.manifest.clone()),
                scheme: crate::config::Scheme::Dark,
                images: BTreeMap::new(),
                sizes: BTreeMap::new(),
                glyphs: explicit,
                requested: Instant::now(),
            })
            .unwrap();
            rt.invalidate();
            rt.frame(0.016);
            let keys: Vec<_> = rt.elements().into_iter().filter_map(|e| e.key).collect();
            assert!(
                keys.iter().any(|k| k == "glyph-chrome.conversation"),
                "expected explicit glyph-chrome.conversation, got {keys:?}"
            );
        });
    }

    #[test]
    fn empty_hero_renders_theme_artwork_fallback_badge_and_respects_reduced_transparency() {
        with_test_theme(|| {
            let pack = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID).unwrap();
            let render_keys = |reduced_transparency: bool| -> Vec<String> {
                let (tx, _rx) = crate::model::commands::channel();
                let mut s = crate::ui::UiState::new(tx);
                s.images = Some(ImageCache::new(Arc::new(|| {})));
                s.cfg.appearance.reduced_transparency = reduced_transparency;
                let mut rt = rune::Runtime::new(
                    s,
                    |s: &crate::ui::UiState, _| {
                        let k = rune_kit::Kit::neutral(s.dark);
                        empty_hero(s, &k, "hero", &crate::ui::icons::INBOX, k.c.text_accent)
                    },
                    (240.0, 200.0),
                    rune::Env::new(true, 1.0),
                );
                rt.frame(0.0);
                rt.elements().into_iter().filter_map(|e| e.key).collect()
            };

            // 1. Theme without `empty.artwork` renders the sculpted glass + metal badge.
            apply::activate(apply::AppliedTheme {
                manifest: Arc::new(pack.manifest.clone()),
                scheme: crate::config::Scheme::Dark,
                images: BTreeMap::new(),
                sizes: BTreeMap::new(),
                glyphs: BTreeMap::new(),
                requested: Instant::now(),
            })
            .unwrap();

            let keys = render_keys(false);
            assert!(keys.iter().any(|k| k == "hero"), "got {keys:?}");
            assert!(keys.iter().any(|k| k == "hero-badge"), "got {keys:?}");
            assert!(keys.iter().any(|k| k == "hero-glow"), "got {keys:?}");
            assert!(!keys.iter().any(|k| k == "hero-art"), "got {keys:?}");

            // 2. Theme supplying `empty.artwork` renders `hero-art` and `hero-glow`.
            let mut manifest = pack.manifest.clone();
            let slot: crate::theme::pack::Slot =
                serde_json::from_value(serde_json::json!({ "asset": "empty-pic" })).unwrap();
            manifest
                .decoration
                .insert("empty.artwork".into(), Some(slot));
            let mut images = BTreeMap::new();
            images.insert("empty-pic".into(), crate::branding::app_mark_png());
            let mut sizes = BTreeMap::new();
            sizes.insert("empty-pic".into(), [128, 128]);
            apply::activate(apply::AppliedTheme {
                manifest: Arc::new(manifest),
                scheme: crate::config::Scheme::Dark,
                images,
                sizes,
                glyphs: BTreeMap::new(),
                requested: Instant::now(),
            })
            .unwrap();

            let keys = render_keys(false);
            assert!(keys.iter().any(|k| k == "hero-art"), "got {keys:?}");
            assert!(keys.iter().any(|k| k == "hero-glow"), "got {keys:?}");
            assert!(!keys.iter().any(|k| k == "hero-badge"), "got {keys:?}");

            // 3. `reduced_transparency = true` suppresses `empty.artwork` and glow,
            //    falling back to the solid badge.
            let keys = render_keys(true);
            assert!(keys.iter().any(|k| k == "hero-badge"), "got {keys:?}");
            assert!(!keys.iter().any(|k| k == "hero-art"), "got {keys:?}");
            assert!(!keys.iter().any(|k| k == "hero-glow"), "got {keys:?}");
            assert!(!keys.iter().any(|k| k == "hero-metal"), "got {keys:?}");
        });
    }
}

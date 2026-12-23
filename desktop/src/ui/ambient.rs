//! Window-wide ambient weather and atmosphere (`effects.ambient` / `appearance.ambient_fx`).
//!
//! Renders the eight visible atmosphere modes (`Scanlines`, `Bloom`, `Stars`,
//! `Snow`, `Embers`, `Dust`, `Particles`, `Rain`) across the entire desktop
//! window (`"window-ambient"`):
//! * **Snow**: 4-depth optical snowfall featuring real 6-branch hexagonal vector
//!   ice crystals (`SNOW_DENDRITE`, `SNOW_HEXPLATE`, `SNOW_FERN`, `SNOW_STARLET`)
//!   gently spinning (`LoopSpec::rotation`) and swaying in the wind, paired with
//!   a continuous anti-aliased procedural 3D snowdrift heightfield along the
//!   bottom window sill (`"ambient-snowbank"`) and pillowy snow cushions on the
//!   Home composer top rim (`"home-composer-snowcap"`).
//! * **Rain**: Specular slanted rain streaks across 2 speed planes with hollow
//!   puddle ripple rings along a subtle wet-sill mist.
//! * **Stars**: Vector 4-point and 6-point diffraction stars (`✦`) mixed with
//!   twinkling celestial pinpoints.
//! * **Embers**: White-hot rising forge sparks with warm amber-orange fire halos
//!   and a subtle hearth underglow.
//! * **Particles & Dust**: Bioluminescent core-and-halo spirit orbs and lazy
//!   Tyndall dust motes drifting across diagonal sunbeam shafts.
//!
//! Power discipline:
//! * `Scanlines` is purely static (0 wakeups).
//! * Animated modes attach paced `Cycle` / `LoopSpec` tracks (`12–20 Hz`) only
//!   while `look.effects` is enabled, `eff.speed > 0.0`, and the window holds
//!   focus (`window_focused()`), so idle, unfocused, reduced-motion, or
//!   effect-disabled windows stay at strictly 0 FPS.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rune::image::ImageCache;
use rune::{
    el, icon, Color, Cycle, Easing, El, Icon, LineCap, LoopSpec, Shadow, Shape, Spring, SurfaceFit,
};
use rune_kit::Kit;

use super::UiState;
use crate::theme::pack::{AmbientEffects, AmbientKind, EffectPaletteRole};

const BLOOM_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.65), (0.5, 1.0), (1.0, 0.65)];
const STAR_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.22), (0.5, 1.0), (1.0, 0.22)];
const EMBER_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.42), (0.48, 1.0), (1.0, 0.42)];
const PARTICLE_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.50), (0.5, 1.0), (1.0, 0.50)];
const RAIN_SPLASH_STOPS: &[(f32, f32)] = &[(0.0, 0.06), (0.34, 0.92), (1.0, 0.06)];
const SNOWBANK_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.96), (0.5, 1.0), (1.0, 0.96)];

/// Classic 6-arm Stellar Dendrite snowflake (`❄️`) with exact 60° hexagonal symmetry
/// and double V-chevron branches on every arm.
static SNOW_DENDRITE: Icon = Icon {
    name: "muqun-snow-dendrite",
    view: 24.0,
    body: r#"<path d="M12 1.5L12 22.5M2.91 17.25L21.09 6.75M2.91 6.75L21.09 17.25M9.4 3.7L12 5.2L14.6 3.7M9.4 20.3L12 18.8L14.6 20.3M17.89 5.6L17.89 8.6L20.49 10.1M20.49 13.9L17.89 15.4L17.89 18.4M3.51 13.9L6.11 15.4L6.11 18.4M6.11 5.6L6.11 8.6L3.51 10.1M10.18 6.95L12 8L13.82 6.95M10.18 17.05L12 16L13.82 17.05M15.46 7.9L15.46 10L17.28 11.05M17.28 12.95L15.46 14L15.46 16.1M6.72 12.95L8.54 14L8.54 16.1M8.54 7.9L8.54 10L6.72 11.05" fill="none" stroke="currentColor" stroke-width="1.38" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// 6-arm Stellar Hexagonal Plate snowflake with faceted inner crystal hexagon and outer tips.
static SNOW_HEXPLATE: Icon = Icon {
    name: "muqun-snow-hexplate",
    view: 24.0,
    body: r#"<path d="M12 1.6L12 22.4M2.99 17.2L21.01 6.8M2.99 6.8L21.01 17.2M12 8.8L14.77 10.4L14.77 13.6L12 15.2L9.23 13.6L9.23 10.4Z" fill="none" stroke="currentColor" stroke-width="1.32" stroke-linecap="round" stroke-linejoin="round"/><path d="M9.6 4.0L12 5.4L14.4 4.0M9.6 20.0L12 18.6L14.4 20.0M17.72 5.9L17.72 8.7L20.14 10.1M20.14 13.9L17.72 15.3L17.72 18.1M3.86 13.9L6.28 15.3L6.28 18.1M6.28 5.9L6.28 8.7L3.86 10.1" fill="none" stroke="currentColor" stroke-width="1.32" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// 12-ray Fernlike Ice Crystal with 6 long branched arms, 6 shorter inter-arms, and core dot.
static SNOW_FERN: Icon = Icon {
    name: "muqun-snow-fern",
    view: 24.0,
    body: r#"<path d="M12 1.4L12 22.6M2.82 17.3L21.18 6.7M2.82 6.7L21.18 17.3M6.8 12L17.2 12M9.4 7.5L14.6 16.5M14.6 7.5L9.4 16.5M9.5 3.6L12 5.1L14.5 3.6M9.5 20.4L12 18.9L14.5 20.4M17.98 5.65L17.98 8.55L20.48 10.0M20.48 14.0L17.98 15.45L17.98 18.35M3.52 14.0L6.02 15.45L6.02 18.35M6.02 5.65L6.02 8.55L3.52 10.0" fill="none" stroke="currentColor" stroke-width="1.28" stroke-linecap="round" stroke-linejoin="round"/><circle cx="12" cy="12" r="1.35" fill="currentColor" stroke="none"/>"#,
};

/// Crisp 6-ray Ice Starlet for smaller mid-far crystals (`8–12pt`).
static SNOW_STARLET: Icon = Icon {
    name: "muqun-snow-starlet",
    view: 24.0,
    body: r#"<path d="M12 2.2L12 21.8M3.51 16.9L20.49 7.1M3.51 7.1L20.49 16.9M9.9 4.8L12 6.1L14.1 4.8M9.9 19.2L12 17.9L14.1 19.2M17.1 6.7L17.1 9.05L19.15 10.25M19.15 13.75L17.1 14.95L17.1 17.3M4.85 13.75L6.9 14.95L6.9 17.3M6.9 6.7L6.9 9.05L4.85 10.25" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// 4-point celestial diffraction star (`✦`) for `AmbientKind::Stars`.
static STAR_SPARKLE_4: Icon = Icon {
    name: "muqun-star-sparkle-4",
    view: 24.0,
    body: r#"<path d="M12 1.6Q12 12 22.4 12Q12 12 12 22.4Q12 12 1.6 12Q12 12 12 1.6Z" fill="currentColor" stroke="none"/>"#,
};

static SNOW_CRYSTALS: [&Icon; 4] = [&SNOW_DENDRITE, &SNOW_HEXPLATE, &SNOW_FERN, &SNOW_STARLET];

/// Duration in seconds over which falling snow accumulates from fresh dusting (`14%`)
/// into deep settled bottom drifts (`100%`).
const SNOW_ACCUMULATION_SECS: f32 = 70.0;
/// Settled snowdrift depth under `reduced_motion` or static previews.
const SNOW_SETTLED_PROGRESS: f32 = 0.55;
/// Particle alpha multiplier on non-Home workspaces so text and code remain 100% legible
/// while real crystalline snowflakes remain clearly visible across the window.
const WORKSPACE_CONTENT_SCALE: f32 = 0.78;

/// Tracks `(session_key, started_at)` while `AmbientKind::Snow` is active so snowdrifts
/// accumulate gradually in real time and reset cleanly when switching away from snow.
static SNOW_ACCUMULATION: Mutex<Option<(String, Instant)>> = Mutex::new(None);

pub(crate) fn clear_snow_accumulation() {
    if let Ok(mut guard) = SNOW_ACCUMULATION.lock() {
        *guard = None;
    }
}

/// Smooth ease-out accumulation curve mapping `0..=70s` onto `0.14..=1.0`.
#[inline]
pub(crate) fn snow_progress_for_elapsed(elapsed_secs: f32) -> f32 {
    let u = if elapsed_secs.is_finite() {
        (elapsed_secs / SNOW_ACCUMULATION_SECS).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (0.14 + 0.86 * (1.0 - (1.0 - u).powi(2))).clamp(0.14, 1.0)
}

fn snow_session_key(s: &UiState) -> String {
    format!(
        "{}\u{1f}{}",
        s.cfg.appearance.theme_id,
        s.cfg.appearance.ambient_fx.as_deref().unwrap_or("")
    )
}

/// Return current snowbank accumulation progress (`0.14..=1.0`, or `0.55` under
/// `reduced_motion`), clearing the timer whenever the active ambient is not `Snow`.
pub(crate) fn snow_accumulation_progress(s: &UiState, eff: &AmbientEffects) -> f32 {
    if eff.ambient != AmbientKind::Snow {
        clear_snow_accumulation();
        return 0.0;
    }
    let session_key = snow_session_key(s);
    let now = Instant::now();
    let elapsed = if let Ok(mut guard) = SNOW_ACCUMULATION.lock() {
        match guard.as_ref() {
            Some((existing, started_at)) if existing == &session_key => {
                started_at.elapsed().as_secs_f32()
            }
            _ => {
                *guard = Some((session_key, now));
                0.0
            }
        }
    } else {
        0.0
    };
    if s.cfg.appearance.reduced_motion {
        SNOW_SETTLED_PROGRESS
    } else {
        snow_progress_for_elapsed(elapsed)
    }
}

/// Resolve the active window-wide [`AmbientEffects`], honoring user `ambient_fx`
/// overrides as well as `theme_effects` and `reduced_transparency` gates.
pub fn effective_ambient(s: &UiState) -> Option<AmbientEffects> {
    if !s.cfg.appearance.theme_effects || s.cfg.appearance.reduced_transparency {
        return None;
    }
    if let Some(ref word) = s.cfg.appearance.ambient_fx {
        if word == "none" {
            return None;
        }
        let ambient = AmbientKind::from_word(word);
        if ambient == AmbientKind::None {
            return None;
        }
        return Some(AmbientEffects {
            ambient,
            intensity: 0.84,
            speed: 1.0,
            density: 0.92,
            size: 1.08,
            palette: Vec::new(),
            direction: None,
        });
    }
    crate::theme::apply::ambient(s.scheme()).filter(AmbientEffects::is_visible)
}

/// Build the ambient atmosphere layer for a bounded stage.
#[cfg_attr(not(test), allow(dead_code))]
pub fn view(s: &UiState, k: &Kit, stage_size: [f32; 2], parallax_offset: [f32; 2]) -> Option<El> {
    if !stage_size[0].is_finite()
        || !stage_size[1].is_finite()
        || stage_size[0] <= 1.0
        || stage_size[1] <= 1.0
    {
        return None;
    }
    let Some(eff) = effective_ambient(s) else {
        clear_snow_accumulation();
        return None;
    };
    if !eff.is_visible() {
        clear_snow_accumulation();
        return None;
    }
    let snow_progress = snow_accumulation_progress(s, &eff);
    let animate = s.look().effects
        && eff.speed > 0.0
        && !eff.ambient.is_static()
        && crate::platform::notify::window_focused();
    build_with_images(
        &eff,
        k,
        s.images.as_ref(),
        stage_size,
        parallax_offset,
        animate,
        snow_progress,
        1.0,
    )
}

/// Build the window-wide ambient weather and atmosphere layer across every desktop mode.
pub fn window_view(s: &UiState, k: &Kit, window_size: [f32; 2]) -> Option<El> {
    if !window_size[0].is_finite()
        || !window_size[1].is_finite()
        || window_size[0] <= 1.0
        || window_size[1] <= 1.0
    {
        return None;
    }
    let Some(eff) = effective_ambient(s) else {
        clear_snow_accumulation();
        return None;
    };
    if !eff.is_visible() {
        clear_snow_accumulation();
        return None;
    }
    let snow_progress = snow_accumulation_progress(s, &eff);
    let animate = s.look().effects
        && eff.speed > 0.0
        && !eff.ambient.is_static()
        && crate::platform::notify::window_focused();
    let is_home = s.mode == crate::ui::Mode::Home;
    let parallax = if is_home {
        s.home_parallax_offset(6.5, 4.5)
    } else {
        [0.0, 0.0]
    };
    let content_scale = if is_home {
        1.0
    } else {
        WORKSPACE_CONTENT_SCALE
    };
    build_with_images(
        &eff,
        k,
        s.images.as_ref(),
        window_size,
        parallax,
        animate,
        snow_progress,
        content_scale,
    )
    .map(|layer| layer.key("window-ambient").inert().a11y_hidden())
}

/// Pillowy anti-aliased snow cushions perched along the left and right top rim
/// of the Home composer card while snow is falling, leaving the center editor clear.
pub fn composer_snowcap(s: &UiState, k: &Kit, dock_w: f32) -> Option<El> {
    if s.mode != crate::ui::Mode::Home || !dock_w.is_finite() || dock_w <= 120.0 {
        return None;
    }
    let eff = effective_ambient(s)?;
    if eff.ambient != AmbientKind::Snow || !eff.is_visible() {
        return None;
    }
    let snow_progress = snow_accumulation_progress(s, &eff).clamp(0.0, 1.0);
    if snow_progress <= 0.01 {
        return None;
    }
    let size_scale = if eff.size.is_finite() {
        eff.size.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let cap_h = ((4.5 + 8.5 * snow_progress) * size_scale).clamp(4.0, 18.0);
    let left_w = (dock_w * 0.22).clamp(64.0, 180.0);
    let right_w = (dock_w * 0.26).clamp(72.0, 210.0);
    let rim_inset = 18.0_f32.min(dock_w * 0.06);

    let mut wrap = el()
        .key("home-composer-snowcap")
        .absolute(0.0, 0.0)
        .size(dock_w, 0.0)
        .inert()
        .a11y_hidden();

    if let Some(images) = s.images.as_ref() {
        let step = (snow_progress * 20.0).round() as u8;
        let left_bytes = cached_snowcap_rgba(step, k.dark, 0);
        let right_bytes = cached_snowcap_rgba(step, k.dark, 1);
        let from_pixels = ImageCache::rgba;
        let left_img = from_pixels(images, SNOWCAP_TEX_W, SNOWCAP_TEX_H, left_bytes);
        let right_img = from_pixels(images, SNOWCAP_TEX_W, SNOWCAP_TEX_H, right_bytes);

        wrap = wrap
            .child(
                el().key("home-composer-snowcap-0")
                    .absolute(rim_inset, -cap_h * 0.68)
                    .size(left_w, cap_h)
                    .pixels_fit(left_img.pixels(), SurfaceFit::Fill)
                    .inert()
                    .a11y_hidden(),
            )
            .child(
                el().key("home-composer-snowcap-1")
                    .absolute((dock_w - rim_inset - right_w).max(rim_inset), -cap_h * 0.72)
                    .size(right_w, cap_h * 1.06)
                    .pixels_fit(right_img.pixels(), SurfaceFit::Fill)
                    .inert()
                    .a11y_hidden(),
            );
    } else {
        let frost = snow_crystal_colors(&eff, k)[0];
        wrap = wrap
            .child(
                el().key("home-composer-snowcap-0")
                    .absolute(rim_inset, -cap_h * 0.5)
                    .size(left_w, cap_h)
                    .radial_gradient(
                        [0.5, 0.75],
                        [left_w * 0.5, cap_h * 0.75],
                        [(0.0, frost.alpha(0.75)), (1.0, frost.alpha(0.0))],
                    )
                    .inert()
                    .a11y_hidden(),
            )
            .child(
                el().key("home-composer-snowcap-1")
                    .absolute((dock_w - rim_inset - right_w).max(rim_inset), -cap_h * 0.5)
                    .size(right_w, cap_h)
                    .radial_gradient(
                        [0.5, 0.75],
                        [right_w * 0.5, cap_h * 0.75],
                        [(0.0, frost.alpha(0.78)), (1.0, frost.alpha(0.0))],
                    )
                    .inert()
                    .a11y_hidden(),
            );
    }

    Some(wrap)
}

fn role_color(role: EffectPaletteRole, k: &Kit) -> Color {
    match role {
        EffectPaletteRole::Primary => k.c.bg_accent,
        EffectPaletteRole::Text => k.c.text_base,
        EffectPaletteRole::TextMuted => k.c.text_muted,
        EffectPaletteRole::Info => k.c.info.icon,
        EffectPaletteRole::Success => k.c.success.icon,
        EffectPaletteRole::Warning => k.c.warning.icon,
    }
}

pub(crate) fn resolve_colors(eff: &AmbientEffects, k: &Kit) -> Option<Vec<Color>> {
    if eff.ambient == AmbientKind::None {
        return None;
    }
    if !eff.palette.is_empty() {
        return Some(eff.palette.iter().map(|&r| role_color(r, k)).collect());
    }
    let single = match eff.ambient {
        AmbientKind::Rain | AmbientKind::Dust => k.c.text_muted,
        AmbientKind::Particles | AmbientKind::Bloom => k.c.bg_accent,
        AmbientKind::Embers => k.c.warning.icon,
        AmbientKind::Snow | AmbientKind::Stars | AmbientKind::Scanlines => k.c.text_base,
        AmbientKind::None => return None,
    };
    Some(vec![single])
}

/// High-albedo ice-crystal palette for `AmbientKind::Snow`: ensures snowflakes
/// shine pure snow-white + frost-ice blue on dark themes (never muddy green/gray)
/// and crisp glacier-blue-white on light themes so crystals stand out against cream paper.
fn snow_crystal_colors(eff: &AmbientEffects, k: &Kit) -> [Color; 2] {
    let base = resolve_colors(eff, k)
        .and_then(|v| v.into_iter().next())
        .unwrap_or(k.c.white);
    let ice_tint = k.c.white.mix(k.c.info.icon, 0.22);
    let glacier_light = k.c.info.icon.mix(k.c.white, 0.28);
    if k.dark {
        [base.mix(k.c.white, 0.88), ice_tint.mix(k.c.white, 0.55)]
    } else {
        [
            base.mix(glacier_light, 0.62).mix(k.c.white, 0.22),
            glacier_light.mix(k.c.white, 0.36),
        ]
    }
}

/// Deterministic `[0.0, 1.0)` hash from an item index and mode salt.
#[inline]
fn det01(index: usize, salt: u32) -> f32 {
    let mut x = (index as u32).wrapping_mul(0x9E37_79B9).wrapping_add(salt);
    x ^= x >> 16;
    x = x.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 13;
    x = x.wrapping_mul(0xC2B2_AE35);
    x ^= x >> 16;
    (x >> 8) as f32 / ((1u32 << 24) as f32)
}

/// Quasi-random 2D low-discrepancy R2 point in `[margin_x..1-margin_x] × [margin_y..1-margin_y]`.
#[inline]
fn quasi_pos(index: usize, salt: u32, margin_x: f32, margin_y: f32) -> [f32; 2] {
    let n = (index as f32) + 1.0;
    let ox = det01(0, salt);
    let oy = det01(1, salt ^ 0x5A5A_5A5A);
    let ux = (ox + n * 0.754_877_7).fract();
    let uy = (oy + n * 0.569_840_3).fract();
    [
        margin_x + ux * (1.0 - 2.0 * margin_x),
        margin_y + uy * (1.0 - 2.0 * margin_y),
    ]
}

/// Pure element builder for a resolved [`AmbientEffects`] configuration.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build(
    eff: &AmbientEffects,
    k: &Kit,
    stage_size: [f32; 2],
    parallax_offset: [f32; 2],
    animate: bool,
) -> Option<El> {
    build_with_state(
        eff,
        k,
        stage_size,
        parallax_offset,
        animate,
        SNOW_SETTLED_PROGRESS,
        1.0,
    )
}

/// Pure element builder for [`AmbientEffects`] parameterized by live snow accumulation
/// (`snow_progress` in `0.0..=1.0`) and workspace particle alpha `content_scale`.
pub(crate) fn build_with_state(
    eff: &AmbientEffects,
    k: &Kit,
    stage_size: [f32; 2],
    parallax_offset: [f32; 2],
    animate: bool,
    snow_progress: f32,
    content_scale: f32,
) -> Option<El> {
    build_with_images(
        eff,
        k,
        None,
        stage_size,
        parallax_offset,
        animate,
        snow_progress,
        content_scale,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_with_images(
    eff: &AmbientEffects,
    k: &Kit,
    images: Option<&ImageCache>,
    stage_size: [f32; 2],
    parallax_offset: [f32; 2],
    animate: bool,
    snow_progress: f32,
    content_scale: f32,
) -> Option<El> {
    if !eff.is_visible()
        || !stage_size[0].is_finite()
        || !stage_size[1].is_finite()
        || stage_size[0] <= 1.0
        || stage_size[1] <= 1.0
    {
        return None;
    }
    let colors = resolve_colors(eff, k)?;
    let [w, h] = stage_size;
    let intensity = if eff.intensity.is_finite() {
        eff.intensity.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let density = if eff.density.is_finite() {
        eff.density.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let size_scale = if eff.size.is_finite() {
        eff.size.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let speed = if eff.speed.is_finite() {
        eff.speed.clamp(0.25, 2.0)
    } else {
        1.0
    };
    let snow_progress = if snow_progress.is_finite() {
        snow_progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let content_scale = if content_scale.is_finite() {
        content_scale.clamp(0.1, 1.2)
    } else {
        1.0
    };
    let scaled_intensity = (intensity * content_scale).clamp(0.0, 1.0);
    let animate = animate && !eff.ambient.is_static() && eff.speed > 0.0;

    let mut root = el()
        .key("home-ambient")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .clip_soft(0.0)
        .inert()
        .a11y_hidden();
    let mut sky = el()
        .key("ambient-sky")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .offset(parallax_offset[0], parallax_offset[1])
        .offset_motion(Spring::new(0.34, 0.0))
        .inert()
        .a11y_hidden();
    if !animate {
        root = root.instant_changes();
        sky = sky.instant_changes();
    }
    let area_scale = ((w * h) / (1280.0 * 820.0)).sqrt().clamp(0.90, 1.85);
    let scaled_count = |base: f32, max_cap: usize| -> usize {
        ((base * density * area_scale).ceil() as usize).clamp(1, max_cap)
    };
    let mut floor_layer: Option<El> = None;

    match eff.ambient {
        AmbientKind::None => return None,
        AmbientKind::Scanlines => {
            let count = (12.0 * density.clamp(0.1, 1.0)).ceil() as usize;
            let line_h = (1.0 * size_scale).clamp(1.0, 2.2);
            for i in 0..count {
                let jitter = (det01(i, 0x5CA0) - 0.5) * (0.28 / count.max(1) as f32);
                let fy = ((i as f32 + 0.5) / count.max(1) as f32 + jitter).clamp(0.04, 0.96);
                let y = (h * fy).round();
                let color = colors[i % colors.len()];
                let alpha =
                    (0.11 * scaled_intensity * (0.78 + 0.22 * det01(i, 0x5CA1))).clamp(0.0, 1.0);
                sky = sky.child(
                    el().key(format!("ambient-scanline-{i}"))
                        .absolute(0.0, y)
                        .size(w, line_h)
                        .linear_gradient(
                            std::f32::consts::FRAC_PI_2,
                            [
                                (0.0, color.alpha(0.0)),
                                (0.12, color.alpha(alpha)),
                                (0.88, color.alpha(alpha)),
                                (1.0, color.alpha(0.0)),
                            ],
                        )
                        .a11y_hidden(),
                );
            }
        }
        AmbientKind::Bloom => {
            let orb_count = colors.len().clamp(1, 4);
            let dir = eff.direction.map_or([0.0, 0.0], |d| d.vector());
            let rx = (w * 0.38 * size_scale).max(140.0);
            let ry = (h * 0.36 * size_scale).max(120.0);
            let peak_base = (0.25 * scaled_intensity / (orb_count as f32).sqrt()).clamp(0.0, 0.52);
            for (i, &color) in colors.iter().take(orb_count).enumerate() {
                let shift = if orb_count <= 1 {
                    0.0
                } else {
                    (i as f32 / (orb_count - 1) as f32 - 0.5) * 0.30
                };
                let v_shift = if orb_count <= 1 {
                    0.0
                } else {
                    ((i % 2) as f32 - 0.5) * 0.08
                };
                let cx = (0.5 + shift + dir[0] * 0.06).clamp(0.15, 0.85);
                let cy = (0.56 + v_shift + dir[1] * 0.05).clamp(0.18, 0.86);
                let mut orb = el()
                    .key(format!("ambient-bloom-{i}"))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radial_gradient(
                        [cx, cy],
                        [rx, ry],
                        [
                            (0.0, color.alpha(peak_base)),
                            (0.52, color.alpha(peak_base * 0.40)),
                            (1.0, color.alpha(0.0)),
                        ],
                    )
                    .a11y_hidden();
                if animate {
                    orb = orb.cycle(Cycle {
                        period: 6.0 / speed,
                        phase: i as f32 / orb_count as f32,
                        stops: BLOOM_CYCLE_STOPS,
                        still: 0.84,
                        fps: 15.0,
                    });
                } else {
                    orb = orb.opacity(0.84).instant_changes();
                }
                sky = sky.child(orb);
            }
        }
        AmbientKind::Stars => {
            let count = scaled_count(32.0, 58);
            for i in 0..count {
                let fx =
                    (0.04 + ((i as f32 + 1.0) * 0.618_033_95).fract() * 0.92).clamp(0.03, 0.97);
                let fy = (0.04 + ((i as f32 + 1.0) * 0.754_877_7).fract() * 0.86).clamp(0.03, 0.93);
                let hero = i % 3 == 0;
                let base_color = colors[i % colors.len()];
                let star_color = if k.dark {
                    base_color.mix(k.c.white, 0.72)
                } else {
                    base_color.mix(k.c.info.icon, 0.50)
                };
                // Boost visibility smoothly even for modest theme intensity.
                let vis = (0.32 + 0.68 * scaled_intensity).clamp(0.20, 1.0);
                let alpha = (vis * (0.48 + 0.46 * det01(i, 0x57A3))).clamp(0.12, 0.96);

                let mut star = if hero {
                    let d = ((8.5 + 6.5 * det01(i, 0x57A2)) * size_scale).clamp(6.0, 18.0);
                    let x = fx * w - d * 0.5;
                    let y = fy * h - d * 0.5;
                    let ray_len = (d * 1.9).max(10.0);
                    let ray_thick = 1.2;
                    let spike_alpha = (alpha * 0.52).clamp(0.06, 0.72);
                    let glyph = if i % 6 == 0 {
                        &SNOW_STARLET
                    } else {
                        &STAR_SPARKLE_4
                    };
                    el().key(format!("ambient-star-{i}"))
                        .absolute(x, y)
                        .size(d, d)
                        .center()
                        .a11y_hidden()
                        .child(
                            el().absolute(-d * 0.6, -d * 0.6)
                                .size(d * 2.2, d * 2.2)
                                .radial_gradient(
                                    [0.5, 0.5],
                                    d * 1.1,
                                    [
                                        (0.0, star_color.alpha((alpha * 0.36).clamp(0.0, 0.48))),
                                        (1.0, star_color.alpha(0.0)),
                                    ],
                                )
                                .a11y_hidden(),
                        )
                        .child(
                            el().key(format!("ambient-star-spike-h-{i}"))
                                .absolute((d - ray_len) * 0.5, (d - ray_thick) * 0.5)
                                .size(ray_len, ray_thick)
                                .linear_gradient(
                                    std::f32::consts::FRAC_PI_2,
                                    [
                                        (0.0, star_color.alpha(0.0)),
                                        (0.5, star_color.alpha(spike_alpha)),
                                        (1.0, star_color.alpha(0.0)),
                                    ],
                                )
                                .a11y_hidden(),
                        )
                        .child(
                            el().key(format!("ambient-star-spike-v-{i}"))
                                .absolute((d - ray_thick) * 0.5, (d - ray_len) * 0.5)
                                .size(ray_thick, ray_len)
                                .linear_gradient(
                                    std::f32::consts::PI,
                                    [
                                        (0.0, star_color.alpha(0.0)),
                                        (0.5, star_color.alpha(spike_alpha)),
                                        (1.0, star_color.alpha(0.0)),
                                    ],
                                )
                                .a11y_hidden(),
                        )
                        .child(
                            icon(glyph, d * 0.86)
                                .color(star_color.alpha(alpha))
                                .a11y_hidden(),
                        )
                } else {
                    let d = ((2.0 + 2.2 * det01(i, 0x57A2)) * size_scale).clamp(1.6, 5.5);
                    let x = fx * w - d * 0.5;
                    let y = fy * h - d * 0.5;
                    el().key(format!("ambient-star-{i}"))
                        .absolute(x, y)
                        .size(d, d)
                        .radius(d * 0.5)
                        .fill(star_color.alpha(alpha * 0.82))
                        .box_shadow(Shadow {
                            x: 0.0,
                            y: 0.0,
                            blur: d * 2.2,
                            spread: 0.2,
                            color: star_color.alpha((alpha * 0.42).clamp(0.0, 0.48)),
                            inset: false,
                        })
                        .a11y_hidden()
                };

                if animate {
                    star = star.cycle(Cycle {
                        period: (2.4 + 2.4 * det01(i, 0x57A4)) / speed,
                        phase: det01(i, 0x57A5),
                        stops: STAR_CYCLE_STOPS,
                        still: 0.76,
                        fps: 15.0,
                    });
                } else {
                    star = star.opacity(0.76).instant_changes();
                }
                sky = sky.child(star);
            }
        }
        AmbientKind::Snow => {
            let count = scaled_count(36.0, 68).max(8);
            let raw_dir = eff.direction.map_or([0.13, 1.0], |d| d.vector());
            let snow_colors = snow_crystal_colors(eff, k);
            // Themes like `christmas-snow-post` declare `intensity: 0.5` for subtle dots;
            // normalize crystal albedo so real `❄️` snowflakes are crisp and unmistakable.
            let snow_vis = ((0.44 + 0.56 * intensity) * content_scale).clamp(0.28, 1.0);
            sky = build_snowfall(
                sky,
                count,
                w,
                h,
                raw_dir,
                speed,
                size_scale,
                snow_vis,
                animate,
                &snow_colors,
            );
            if snow_progress > 0.01 {
                let is_home_stage = content_scale >= 0.95;
                let bank_vis = (0.72 + 0.28 * intensity).clamp(0.68, 1.0);
                floor_layer = Some(build_snowbank(
                    k,
                    images,
                    w,
                    size_scale,
                    bank_vis,
                    speed,
                    snow_progress,
                    parallax_offset[0] * 0.35,
                    is_home_stage,
                    animate,
                    snow_colors[0],
                ));
            }
        }
        AmbientKind::Embers => {
            let count = scaled_count(24.0, 44);
            let raw_dir = eff.direction.map_or([0.16, -1.0], |d| d.vector());
            let hot_core = k.c.white.mix(k.c.warning.icon, 0.24);
            let flame_mid =
                k.c.warning
                    .icon
                    .mix(k.c.danger.icon, 0.34)
                    .mix(colors[0], 0.28);
            let ember_vis = (0.36 + 0.64 * scaled_intensity).clamp(0.22, 1.0);
            sky = build_embers(
                sky,
                count,
                w,
                h,
                raw_dir,
                [8.8 / speed, 6.2 / speed],
                size_scale,
                ember_vis,
                animate,
                hot_core,
                flame_mid,
            );
            let bed_alpha = (0.20 * ember_vis).clamp(0.0, 0.36);
            let mut bed = el()
                .key("ambient-ember-bed")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(28.0)
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, flame_mid.alpha(0.0)),
                        (1.0, flame_mid.alpha(bed_alpha)),
                    ],
                )
                .inert()
                .a11y_hidden();
            if animate {
                bed = bed.cycle(Cycle {
                    period: 4.2 / speed,
                    phase: 0.15,
                    stops: EMBER_CYCLE_STOPS,
                    still: 0.80,
                    fps: 15.0,
                });
            } else {
                bed = bed.opacity(0.80).instant_changes();
            }
            floor_layer = Some(bed);
        }
        AmbientKind::Dust => {
            let count = scaled_count(24.0, 44);
            let raw_dir = eff.direction.map_or([0.42, -0.22], |d| d.vector());
            let dust_vis = (0.34 + 0.66 * scaled_intensity).clamp(0.18, 0.95);
            let beam_color = colors[0].mix(k.c.white, if k.dark { 0.45 } else { 0.15 });
            let beam_alpha = (0.048 * dust_vis).clamp(0.0, 0.085);
            sky = sky.child(
                el().key("ambient-dust-beam-0")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .linear_gradient(
                        0.68,
                        [
                            (0.0, beam_color.alpha(0.0)),
                            (0.28, beam_color.alpha(beam_alpha)),
                            (0.54, beam_color.alpha(0.0)),
                            (0.76, beam_color.alpha(beam_alpha * 0.72)),
                            (1.0, beam_color.alpha(0.0)),
                        ],
                    )
                    .a11y_hidden(),
            );
            let dust_colors = [
                colors[0].mix(k.c.white, if k.dark { 0.60 } else { 0.10 }),
                colors[colors.len() - 1].mix(k.c.warning.icon.mix(k.c.white, 0.55), 0.35),
            ];
            sky = build_drifting_motes(
                sky,
                DriftingSpec {
                    tag: "dust",
                    salt: 0xD057,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [16.0 / speed, 12.0 / speed],
                    size_range: [2.0 * size_scale, 4.4 * size_scale],
                    alpha_range: [0.22 * dust_vis, 0.50 * dust_vis],
                    glow: true,
                    core_halo: false,
                    white: k.c.white,
                    cycle_stops: Some(PARTICLE_CYCLE_STOPS),
                    animate,
                },
                &dust_colors,
            );
        }
        AmbientKind::Particles => {
            let count = scaled_count(24.0, 44);
            let raw_dir = eff.direction.map_or([0.22, -0.68], |d| d.vector());
            let orb_vis = (0.36 + 0.64 * scaled_intensity).clamp(0.22, 1.0);
            sky = build_drifting_motes(
                sky,
                DriftingSpec {
                    tag: "particle",
                    salt: 0x9A27,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [12.5 / speed, 8.8 / speed],
                    size_range: [5.5 * size_scale, 12.5 * size_scale],
                    alpha_range: [0.34 * orb_vis, 0.74 * orb_vis],
                    glow: true,
                    core_halo: true,
                    white: k.c.white,
                    cycle_stops: Some(PARTICLE_CYCLE_STOPS),
                    animate,
                },
                &colors,
            );
        }
        AmbientKind::Rain => {
            let count = scaled_count(40.0, 74);
            let raw_dir = eff.direction.map_or([0.18, 1.0], |d| d.vector());
            let rain_vis = (0.38 + 0.62 * scaled_intensity).clamp(0.24, 1.0);
            let silver_ice = k.c.white.mix(k.c.info.icon, 0.24);
            let rain_colors = [
                colors[0].mix(silver_ice, if k.dark { 0.68 } else { 0.42 }),
                k.c.white.mix(k.c.info.icon, 0.14),
            ];
            sky = build_rain(
                sky,
                count,
                w,
                h,
                raw_dir,
                [2.15 / speed, 1.45 / speed],
                size_scale,
                rain_vis,
                animate,
                &rain_colors,
            );
            floor_layer = Some(build_rain_floor(
                w,
                size_scale,
                rain_vis,
                speed,
                animate,
                &rain_colors,
            ));
        }
    }

    root = root.child(sky);
    if let Some(floor) = floor_layer {
        root = root.child(floor);
    }
    Some(root)
}

/// 4-depth optical snowfall with real 6-branch vector ice crystals (`❄️`):
/// - Plane 0 (far atmospheric powder): `2.2..3.8pt` soft snow grains, slow `15.0 / speed`;
/// - Plane 1 (mid-far ice crystals `❄️`): `8.5..12.8pt` rotating hexagonal starlets & plates, `10.8 / speed`;
/// - Plane 2 (hero dendritic snowflakes `❄️`): `13.5..20.5pt` rotating stellar dendrites & ferns swaying in wind (`7.8 / speed`);
/// - Plane 3 (near lens bokeh crystals `❄️`): `22.5..29.0pt` soft-alpha foreground crystals (`5.8 / speed`).
#[allow(clippy::too_many_arguments)]
fn build_snowfall(
    mut sky: El,
    count: usize,
    w: f32,
    h: f32,
    raw_dir: [f32; 2],
    speed: f32,
    size_scale: f32,
    intensity: f32,
    animate: bool,
    colors: &[Color; 2],
) -> El {
    let count_powder = (count * 2 / 5).max(4);
    let count_mid_far = (count * 2 / 5).max(5);
    let count_hero = (count * 2 / 5).max(6);
    let count_near = (count / 5).clamp(2, 5);
    let (disp, vertical_primary) = seamless_displacement(w, h, raw_dir);
    let slide_to = [disp[0] / w, disp[1] / h];

    #[derive(Clone, Copy)]
    enum FlakeStyle {
        Powder,
        Crystal { hero: bool, bokeh: bool },
    }

    struct PlaneCfg {
        count: usize,
        salt: u32,
        period: f32,
        size_range: [f32; 2],
        alpha_range: [f32; 2],
        extra_margin: f32,
        style: FlakeStyle,
        flutter: bool,
    }

    let planes = [
        PlaneCfg {
            count: count_powder,
            salt: 0x5E10,
            period: 15.0 / speed,
            size_range: [4.2 * size_scale, 7.6 * size_scale],
            alpha_range: [0.52 * intensity, 0.82 * intensity],
            extra_margin: 10.0,
            style: FlakeStyle::Powder,
            flutter: false,
        },
        PlaneCfg {
            count: count_mid_far,
            salt: 0x5E20,
            period: 10.8 / speed,
            size_range: [8.8 * size_scale, 13.0 * size_scale],
            alpha_range: [0.46 * intensity, 0.68 * intensity],
            extra_margin: 16.0,
            style: FlakeStyle::Crystal {
                hero: false,
                bokeh: false,
            },
            flutter: false,
        },
        PlaneCfg {
            count: count_hero,
            salt: 0x5E30,
            period: 7.9 / speed,
            size_range: [14.0 * size_scale, 20.8 * size_scale],
            alpha_range: [0.60 * intensity, 0.88 * intensity],
            extra_margin: 0.022 * w + 24.0,
            style: FlakeStyle::Crystal {
                hero: true,
                bokeh: false,
            },
            flutter: true,
        },
        PlaneCfg {
            count: count_near,
            salt: 0x5E40,
            period: 5.8 / speed,
            size_range: [22.5 * size_scale, 29.0 * size_scale],
            alpha_range: [0.22 * intensity, 0.34 * intensity],
            extra_margin: 34.0,
            style: FlakeStyle::Crystal {
                hero: true,
                bokeh: true,
            },
            flutter: false,
        },
    ];

    let mut flake_idx = 0usize;
    for (plane_idx, cfg) in planes.into_iter().enumerate() {
        let mut children = Vec::with_capacity(cfg.count * 2);
        for local_i in 0..cfg.count {
            let [fx, fy] = quasi_pos(local_i, cfg.salt, 0.015, 0.015);
            let x0 = fx * w;
            let y0 = fy * h;
            let t_size = det01(local_i, cfg.salt.wrapping_add(1));
            let d = (cfg.size_range[0] + (cfg.size_range[1] - cfg.size_range[0]) * t_size)
                .clamp(1.5, 38.0);
            let t_alpha = det01(local_i, cfg.salt.wrapping_add(2));
            let alpha = (cfg.alpha_range[0] + (cfg.alpha_range[1] - cfg.alpha_range[0]) * t_alpha)
                .clamp(0.04, 0.94);
            let color = colors[flake_idx % colors.len()];
            let base_angle = det01(local_i, cfg.salt.wrapping_add(3)) * std::f32::consts::TAU;
            let spin_secs = (13.0 + 12.0 * det01(local_i, cfg.salt.wrapping_add(4))) / speed;
            let glyph = match cfg.style {
                FlakeStyle::Powder => &SNOW_STARLET,
                FlakeStyle::Crystal { hero: true, .. } => {
                    SNOW_CRYSTALS[flake_idx % 3] // DENDRITE, HEXPLATE, FERN
                }
                FlakeStyle::Crystal { hero: false, .. } => {
                    if local_i % 2 == 0 {
                        &SNOW_STARLET
                    } else {
                        &SNOW_HEXPLATE
                    }
                }
            };

            let copies = lattice_copies(
                [x0, y0],
                [w, h],
                disp,
                vertical_primary,
                d * 1.6 + cfg.extra_margin,
                animate,
            );
            for (copy_idx, (cx, cy, primary)) in copies.into_iter().enumerate() {
                let key = if primary {
                    format!("ambient-snow-{flake_idx}")
                } else {
                    format!("ambient-snow-{flake_idx}-wrap-{copy_idx}")
                };
                let flake = match cfg.style {
                    FlakeStyle::Powder => {
                        let mut puff = el()
                            .key(key)
                            .absolute(cx - d * 0.5, cy - d * 0.5)
                            .size(d, d)
                            .radial_gradient(
                                [0.5, 0.5],
                                d * 0.5,
                                [
                                    (0.0, color.alpha(alpha)),
                                    (0.52, color.alpha(alpha * 0.56)),
                                    (1.0, color.alpha(0.0)),
                                ],
                            )
                            .a11y_hidden();
                        if !animate {
                            puff = puff.instant_changes();
                        }
                        puff
                    }
                    FlakeStyle::Crystal { hero, bokeh } => {
                        let mut crystal = icon(glyph, d)
                            .color(color.alpha(alpha))
                            .rotate(base_angle)
                            .a11y_hidden();
                        if animate {
                            crystal = crystal.looping(
                                LoopSpec::rotation(f64::from(spin_secs.max(3.0))).fps(20.0),
                            );
                        } else {
                            crystal = crystal.instant_changes();
                        }
                        let halo_alpha = if bokeh {
                            (alpha * 0.38).clamp(0.0, 0.26)
                        } else if hero {
                            (alpha * 0.24).clamp(0.0, 0.28)
                        } else {
                            0.0
                        };
                        let mut holder = el()
                            .key(key)
                            .absolute(cx - d * 0.5, cy - d * 0.5)
                            .size(d, d)
                            .center()
                            .a11y_hidden();
                        if halo_alpha > 0.01 {
                            holder = holder.child(
                                el().absolute(-d * 0.25, -d * 0.25)
                                    .size(d * 1.5, d * 1.5)
                                    .radial_gradient(
                                        [0.5, 0.5],
                                        d * 0.75,
                                        [(0.0, color.alpha(halo_alpha)), (1.0, color.alpha(0.0))],
                                    )
                                    .a11y_hidden(),
                            );
                        }
                        if !animate {
                            holder = holder.instant_changes();
                        }
                        holder.child(crystal)
                    }
                };
                children.push(flake);
            }
            flake_idx += 1;
        }

        let mut plane = el()
            .key(format!("ambient-snow-plane-{plane_idx}"))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .children(children)
            .a11y_hidden();
        if animate {
            plane = plane.looping(
                LoopSpec::slide(f64::from(cfg.period.max(0.5)), [0.0, 0.0], slide_to)
                    .easing(Easing::LINEAR)
                    .fps(20.0),
            );
        } else {
            plane = plane.instant_changes();
        }

        if cfg.flutter {
            let mut flutter = el()
                .key("ambient-snow-flutter")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .child(plane)
                .a11y_hidden();
            if animate {
                flutter = flutter.looping(
                    LoopSpec::slide(
                        f64::from((4.5 / speed).max(0.5)),
                        [-0.018, 0.0],
                        [0.018, 0.0],
                    )
                    .fps(20.0),
                );
            } else {
                flutter = flutter.instant_changes();
            }
            sky = sky.child(flutter);
        } else {
            sky = sky.child(plane);
        }
    }

    sky
}

const SNOWBANK_TEX_W: u32 = 1536;
const SNOWBANK_TEX_H: u32 = 72;
const SNOWCAP_TEX_W: u32 = 320;
const SNOWCAP_TEX_H: u32 = 28;

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-5)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Smooth 1D value noise in `[-1.0, 1.0]` with quintic C2 interpolation so snow
/// dunes have natural wind-sculpted irregularity with zero polygonal kinks.
#[inline]
fn vnoise1d(x: f32, salt: u32) -> f32 {
    let xi = x.floor();
    let f = x - xi;
    let u = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
    let i0 = (xi as i32) as usize;
    let i1 = (xi as i32).wrapping_add(1) as usize;
    let a = det01(i0, salt) * 2.0 - 1.0;
    let b = det01(i1, salt) * 2.0 - 1.0;
    a + (b - a) * u
}

/// 6-octave Fractional Brownian Motion (FBM) 1D height noise in `[-1.0, 1.0]`.
fn fbm1d(x: f32, salt: u32) -> f32 {
    let mut sum = 0.0_f32;
    let mut amp = 0.52_f32;
    let mut freq = 1.0_f32;
    let mut norm = 0.0_f32;
    for oct in 0..6u32 {
        sum += amp
            * vnoise1d(
                x * freq + oct as f32 * 3.17,
                salt.wrapping_add(oct * 0x9E37),
            );
        norm += amp;
        freq *= 2.07;
        amp *= 0.50;
    }
    (sum / norm.max(1e-4)).clamp(-1.0, 1.0)
}

/// Evaluate front, mid, and back normalized snowdrift ridge heights `(front, mid, back, slope)`
/// across normalized window width `u` in `[0.0, 1.0]`.
///
/// Maintains a continuous, undulating multi-ridge snowpack across 100% of the
/// window bottom (never dropping to zero in the middle), banking naturally deeper
/// toward the left and right window corners.
fn snowbank_profile(u: f32, progress: f32, deep_home: bool) -> (f32, f32, f32, f32) {
    let eps = 0.0025;
    let corner_span = if deep_home { 0.24 } else { 0.14 };
    let eval_front = |pos: f32| -> f32 {
        let left_corner = (1.0 - (pos / corner_span).min(1.0)).powi(2);
        let right_corner = (((pos - (1.0 - corner_span)) / corner_span).max(0.0)).powi(2);
        let corner_bank = if deep_home {
            0.22 * (left_corner * 0.95 + right_corner * 1.06)
        } else {
            0.34 * (left_corner * 0.95 + right_corner * 1.06)
        };
        let base_sill = if deep_home { 0.50 } else { 0.30 };
        let dune_amp = if deep_home { 0.15 } else { 0.11 };
        let dune =
            dune_amp * fbm1d(pos * 5.2 + 1.3, 0x51A1) + 0.05 * fbm1d(pos * 14.0 + 4.7, 0x51B2);
        (base_sill + dune + corner_bank).clamp(0.18, 0.86)
    };

    let scale = 0.42 + 0.58 * progress;
    let f0 = eval_front(u);
    let f_hi = eval_front((u + eps).min(1.0));
    let f_lo = eval_front((u - eps).max(0.0));
    let slope = (f_hi - f_lo) / (2.0 * eps);

    let mid_span = if deep_home { 0.26 } else { 0.16 };
    let left_c = (1.0 - (u / mid_span).min(1.0)).powi(2);
    let right_c = (((u - (1.0 - mid_span)) / mid_span).max(0.0)).powi(2);
    let mid_raw = ((if deep_home { 0.56 } else { 0.36 })
        + 0.13 * fbm1d(u * 4.1 + 7.9, 0x52C3)
        + 0.22 * (left_c + right_c))
        .clamp(0.22, 0.88);
    let back_raw = ((if deep_home { 0.62 } else { 0.41 })
        + 0.12 * fbm1d(u * 3.3 + 15.2, 0x53D4)
        + 0.20 * (left_c * 1.08 + right_c * 0.92))
        .clamp(0.26, 0.90);

    (
        (f0 * scale).clamp(0.14, 0.86),
        (mid_raw * scale).clamp(0.18, 0.88),
        (back_raw * scale).clamp(0.21, 0.90),
        slope,
    )
}

fn cached_snowbank_rgba(step: u8, dark: bool, deep_home: bool) -> Arc<[u8]> {
    type Key = (u8, bool, bool);
    static CACHE: OnceLock<Mutex<HashMap<Key, Arc<[u8]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&(step, dark, deep_home)) {
            return hit.clone();
        }
    }

    let progress = (f32::from(step) / 24.0).clamp(0.14, 1.0);
    let (w, h) = (SNOWBANK_TEX_W as usize, SNOWBANK_TEX_H as usize);
    let hf = h as f32;
    let mut buf = vec![0u8; w * h * 4];

    for x in 0..w {
        let u = x as f32 / (w.saturating_sub(1).max(1)) as f32;
        let (front_n, mid_n, back_n, slope) = snowbank_profile(u, progress, deep_home);
        let front_top = hf * (1.0 - front_n);
        let mid_top = hf * (1.0 - mid_n);
        let back_top = hf * (1.0 - back_n);
        // Directional top-left winter sunlight across the FBM snow dune slope.
        let sun = (0.56 - 0.34 * slope).clamp(0.18, 0.96);
        let micro_powder = fbm1d(u * 68.0, 0x5EED);

        for y in 0..h {
            let yf = y as f32 + 0.5;
            let back_cov = smoothstep(back_top - 1.5, back_top + 1.2, yf);
            let mid_cov = smoothstep(mid_top - 1.35, mid_top + 1.05, yf);
            let front_cov = smoothstep(front_top - 1.2, front_top + 0.95, yf);
            if back_cov <= 1e-3 && mid_cov <= 1e-3 && front_cov <= 1e-3 {
                continue;
            }

            // 1. Far snowdrift ridge: cool misty alpine ice-blue shadow.
            let back_d = ((yf - back_top) / (hf - back_top).max(1.0)).clamp(0.0, 1.0);
            let (mut r, mut g, mut b, mut a) = if dark {
                (
                    188.0 - 18.0 * back_d,
                    214.0 - 14.0 * back_d,
                    240.0 - 8.0 * back_d,
                    back_cov * 0.62,
                )
            } else {
                (
                    182.0 - 14.0 * back_d,
                    208.0 - 10.0 * back_d,
                    236.0 - 6.0 * back_d,
                    back_cov * 0.64,
                )
            };

            // 2. Mid snowbank fold: soft pearl-blue snowpack with sunlit rim.
            if mid_cov > 1e-3 {
                let mid_dist = (yf - mid_top).max(0.0);
                let mid_d = (mid_dist / (hf - mid_top).max(1.0)).clamp(0.0, 1.0);
                let mid_rim = (1.0 - (mid_dist / 2.6).min(1.0)).powi(2);
                let mr = (218.0 + 30.0 * mid_rim - 20.0 * mid_d).clamp(0.0, 255.0);
                let mg = (234.0 + 18.0 * mid_rim - 14.0 * mid_d).clamp(0.0, 255.0);
                let mb = (249.0 + 6.0 * mid_rim - 6.0 * mid_d).clamp(0.0, 255.0);
                let ma = mid_cov * 0.84;
                let out_a = (ma + a * (1.0 - ma)).clamp(1e-4, 1.0);
                r = (mr * ma + r * a * (1.0 - ma)) / out_a;
                g = (mg * ma + g * a * (1.0 - ma)) / out_a;
                b = (mb * ma + b * a * (1.0 - ma)) / out_a;
                a = out_a;
            }

            // 3. Foreground fresh-powder snowdrift: high-albedo opaque snowpack
            //    (`alpha ~0.95`), glistening pure-white powder crest, and subtle
            //    cool blue subsurface shadow pockets.
            if front_cov > 1e-3 {
                let dist = (yf - front_top).max(0.0);
                let depth = (dist / (hf - front_top).max(1.0)).clamp(0.0, 1.0);
                let crest = (1.0 - (dist / 3.4).min(1.0)).powi(2);
                let powder = micro_powder * 4.5 * (1.0 - depth * 0.6);
                let sparkle =
                    if dist < 7.0 && det01(x * 97 + y * 251, 0x5F09 ^ u32::from(step)) > 0.978 {
                        14.0
                    } else {
                        0.0
                    };
                let shade = 0.55 + 0.45 * sun;
                let fr = (234.0 + 21.0 * crest * shade - 22.0 * depth * (1.15 - 0.3 * sun)
                    + powder
                    + sparkle)
                    .clamp(0.0, 255.0);
                let fg = (244.0 + 11.0 * crest * shade - 13.0 * depth * (1.10 - 0.25 * sun)
                    + powder * 0.8
                    + sparkle)
                    .clamp(0.0, 255.0);
                let fb = (253.0 + 2.0 * crest - 4.0 * depth + sparkle).clamp(0.0, 255.0);
                let fa = front_cov * (0.93 + 0.05 * crest);
                let out_a = (fa + a * (1.0 - fa)).clamp(1e-4, 1.0);
                r = (fr * fa + r * a * (1.0 - fa)) / out_a;
                g = (fg * fa + g * a * (1.0 - fa)) / out_a;
                b = (fb * fa + b * a * (1.0 - fa)) / out_a;
                a = out_a;
            }

            // Guarantee zero alpha along the top rows of the texture (`y = 0..3`)
            // so scaling the quad can never produce a straight horizontal cutoff line.
            a *= smoothstep(3.0, 11.0, yf);
            if a > 1e-4 {
                let idx = (y * w + x) * 4;
                buf[idx] = r.round().clamp(0.0, 255.0) as u8;
                buf[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
                buf[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
                buf[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let arc: Arc<[u8]> = buf.into();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 32 {
            guard.clear();
        }
        guard.insert((step, dark, deep_home), arc.clone());
    }
    arc
}

fn cached_snowcap_rgba(step: u8, dark: bool, variant: u8) -> Arc<[u8]> {
    type CapKey = (u8, bool, u8);
    static CACHE: OnceLock<Mutex<HashMap<CapKey, Arc<[u8]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&(step, dark, variant)) {
            return hit.clone();
        }
    }

    let progress = (f32::from(step) / 20.0).clamp(0.14, 1.0);
    let (w, h) = (SNOWCAP_TEX_W as usize, SNOWCAP_TEX_H as usize);
    let hf = h as f32;
    let salt = if variant == 0 { 0xCA90_u32 } else { 0xCA91_u32 };
    let mut buf = vec![0u8; w * h * 4];

    for x in 0..w {
        let u = x as f32 / (w.saturating_sub(1).max(1)) as f32;
        // Organic FBM snow pillow tapering cleanly to 0 at both ends.
        let envelope = (std::f32::consts::PI * u).sin().max(0.0).powf(1.25);
        let dune = 1.0 + 0.24 * fbm1d(u * 3.6 + f32::from(variant) * 5.1, salt);
        let thick = (envelope * dune * (0.52 + 0.42 * progress)).clamp(0.0, 0.95);
        if thick <= 0.012 {
            continue;
        }
        let base_y = hf * 0.84;
        let top_y = (base_y - hf * 0.78 * thick).max(0.5);
        let bot_y = (base_y + hf * 0.14 * envelope).min(hf - 0.5);

        for y in 0..h {
            let yf = y as f32 + 0.5;
            let top_cov = smoothstep(top_y - 1.15, top_y + 0.95, yf);
            let bot_cov = 1.0 - smoothstep(bot_y - 1.15, bot_y + 0.95, yf);
            let cov = (top_cov * bot_cov).clamp(0.0, 1.0);
            if cov <= 1e-3 {
                continue;
            }
            let dist = (yf - top_y).max(0.0);
            let depth = (dist / (bot_y - top_y).max(1.0)).clamp(0.0, 1.0);
            let crest = (1.0 - (dist / 2.8).min(1.0)).powi(2);
            let (r, g, b, a) = if dark {
                (
                    238.0 + 17.0 * crest - 20.0 * depth,
                    246.0 + 9.0 * crest - 12.0 * depth,
                    254.0 + 1.0 * crest - 4.0 * depth,
                    cov * (0.91 + 0.06 * crest),
                )
            } else {
                (
                    226.0 + 28.0 * crest - 16.0 * depth,
                    238.0 + 16.0 * crest - 10.0 * depth,
                    251.0 + 4.0 * crest - 4.0 * depth,
                    cov * (0.88 + 0.08 * crest),
                )
            };
            let idx = (y * w + x) * 4;
            buf[idx] = r.round().clamp(0.0, 255.0) as u8;
            buf[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            buf[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            buf[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    let arc: Arc<[u8]> = buf.into();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 32 {
            guard.clear();
        }
        guard.insert((step, dark, variant), arc.clone());
    }
    arc
}

/// Continuous anti-aliased 3D bottom snowdrift (`"ambient-snowbank"`) with upward
/// frost glow, 3-layer FBM wind-blown powder dunes, settled corner `❄️` crystals,
/// and twinkling diamond ice-glints.
#[allow(clippy::too_many_arguments)]
fn build_snowbank(
    k: &Kit,
    images: Option<&ImageCache>,
    w: f32,
    size_scale: f32,
    intensity: f32,
    speed: f32,
    snow_progress: f32,
    parallax_x: f32,
    deep_home: bool,
    animate: bool,
    snow_color: Color,
) -> El {
    // On Home (`deep_home = true`), build a lush deep snowfield (`14..42pt`) beneath
    // the floating composer; on workspace tabs, build a crisp low window-sill snowbank
    // (`6..18pt`, deeper in the far corners, clean below the composer footer pills).
    let ridge_h = if deep_home {
        ((18.0 + 30.0 * snow_progress) * size_scale).clamp(15.0, 62.0)
    } else {
        ((7.5 + 10.5 * snow_progress) * size_scale).clamp(6.5, 22.0)
    };
    let bank_box_h = ridge_h + (4.0 + 5.0 * snow_progress) * size_scale;

    let mut bank = el()
        .key("ambient-snowbank")
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(bank_box_h)
        .offset(parallax_x, 0.0)
        .offset_motion(Spring::new(0.34, 0.0))
        .inert()
        .a11y_hidden();

    // Only emit atmospheric upward mist on Home where the composer floats high
    // above the floor; on workspace tabs a full-width mist band washes across
    // the bottom footer pills and creates a visible horizontal box boundary.
    if deep_home {
        let mist_alpha = (0.08 * intensity * snow_progress).clamp(0.0, 0.16);
        bank = bank.child(
            el().key("ambient-snow-mist")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, snow_color.alpha(0.0)),
                        (1.0, snow_color.alpha(mist_alpha)),
                    ],
                )
                .a11y_hidden(),
        );
    }

    if let Some(cache) = images {
        let step = (snow_progress * 24.0).round() as u8;
        let rgba = cached_snowbank_rgba(step, k.dark, deep_home);
        let from_pixels = ImageCache::rgba;
        let img = from_pixels(cache, SNOWBANK_TEX_W, SNOWBANK_TEX_H, rgba);
        bank = bank.child(
            el().key("ambient-snow-mound-0")
                .absolute(-18.0, bank_box_h - ridge_h)
                .size(w + 36.0, ridge_h)
                .pixels_fit(img.pixels(), SurfaceFit::Fill)
                .opacity(intensity.clamp(0.65, 1.0))
                .a11y_hidden(),
        );
    } else {
        let crest = snow_color.mix(k.c.white, 0.85);
        bank = bank.child(
            el().key("ambient-snow-mound-0")
                .absolute(0.0, bank_box_h - ridge_h)
                .size(w, ridge_h)
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, crest.alpha(0.0)),
                        (0.32, crest.alpha((0.55 * intensity).clamp(0.10, 0.82))),
                        (1.0, crest.alpha((0.85 * intensity).clamp(0.18, 0.94))),
                    ],
                )
                .a11y_hidden(),
        );
    }

    // Settled miniature `❄️` crystals & diamond ice-glints resting on the drift crest.
    if snow_progress > 0.22 {
        for (idx, u) in [0.028_f32, 0.095, 0.905, 0.972].into_iter().enumerate() {
            let (front_n, _, _, _) = snowbank_profile(u, snow_progress, deep_home);
            let sz = (9.5 + 3.5 * det01(idx, 0x5B21)) * size_scale;
            let cx = u * w - sz * 0.5;
            let cy = (bank_box_h - ridge_h * front_n - sz * 0.52).max(0.0);
            let glyph = SNOW_CRYSTALS[idx % 3];
            bank = bank.child(
                el().key(format!("ambient-snow-settled-{idx}"))
                    .absolute(cx, cy)
                    .size(sz, sz)
                    .center()
                    .child(
                        icon(glyph, sz)
                            .color(
                                snow_color
                                    .mix(k.c.white, 0.88)
                                    .alpha((0.76 * intensity * snow_progress).clamp(0.20, 0.92)),
                            )
                            .rotate(det01(idx, 0x5B22) * std::f32::consts::TAU)
                            .a11y_hidden(),
                    )
                    .a11y_hidden(),
            );
        }

        for i in 0..8 {
            let u = (0.04 + (i as f32 + 0.45 * det01(i, 0x5B11)) / 8.5 * 0.92).clamp(0.03, 0.97);
            let (front_n, _, _, _) = snowbank_profile(u, snow_progress, deep_home);
            let d = (5.0 + 2.4 * det01(i, 0x5B10)) * size_scale;
            let gx = u * w;
            let gy = bank_box_h - ridge_h * front_n * (0.68 + 0.20 * det01(i, 0x5B12));
            let glint_color = snow_color.mix(k.c.white, 0.94);
            let glint_alpha = (0.72 * intensity * snow_progress).clamp(0.14, 0.92);
            let mut glint = el()
                .key(format!("ambient-snow-glint-{i}"))
                .absolute(gx - d * 0.5, gy - d * 0.5)
                .size(d, d)
                .center()
                .child(
                    icon(&STAR_SPARKLE_4, d)
                        .color(glint_color.alpha(glint_alpha))
                        .a11y_hidden(),
                )
                .a11y_hidden();
            if animate {
                glint = glint.cycle(Cycle {
                    period: (2.6 + 1.8 * det01(i, 0x5B13)) / speed,
                    phase: det01(i, 0x5B14),
                    stops: STAR_CYCLE_STOPS,
                    still: 0.72,
                    fps: 12.0,
                });
            } else {
                glint = glint.opacity(0.72).instant_changes();
            }
            bank = bank.child(glint);
        }
    }

    if animate && snow_progress < 0.995 {
        bank = bank.cycle(Cycle {
            period: 3.2,
            phase: 0.0,
            stops: SNOWBANK_CYCLE_STOPS,
            still: 1.0,
            fps: 12.0,
        });
    } else if !animate {
        bank = bank.instant_changes();
    }

    bank
}

/// Rising white-hot forge embers (`"ambient-ember-{i}"`) surrounded by warm
/// amber-crimson fire halos.
#[allow(clippy::too_many_arguments)]
fn build_embers(
    mut root: El,
    count: usize,
    w: f32,
    h: f32,
    raw_dir: [f32; 2],
    periods: [f32; 2],
    size_scale: f32,
    intensity: f32,
    animate: bool,
    hot_core: Color,
    flame_halo: Color,
) -> El {
    let (disp, vertical_primary) = seamless_displacement(w, h, raw_dir);
    let mut plane_children: [Vec<El>; 2] = [Vec::new(), Vec::new()];

    for i in 0..count {
        let plane_idx = i % 2;
        let [fx, fy] = quasi_pos(i, 0xE3B1, 0.03, 0.03);
        let x0 = fx * w;
        let y0 = fy * h;
        let core_d =
            ((2.2 + 2.4 * det01(i, 0xE3B2) + 0.8 * plane_idx as f32) * size_scale).clamp(1.8, 7.5);
        let halo_d = core_d * 3.8;
        let alpha = (intensity * (0.48 + 0.44 * det01(i, 0xE3B3))).clamp(0.14, 0.95);
        let copies = lattice_copies(
            [x0, y0],
            [w, h],
            disp,
            vertical_primary,
            halo_d + 8.0,
            animate,
        );
        for (copy_idx, (cx, cy, primary)) in copies.into_iter().enumerate() {
            let key = if primary {
                format!("ambient-ember-{i}")
            } else {
                format!("ambient-ember-{i}-wrap-{copy_idx}")
            };
            let mut ember = el()
                .key(key)
                .absolute(cx - halo_d * 0.5, cy - halo_d * 0.5)
                .size(halo_d, halo_d)
                .radial_gradient(
                    [0.5, 0.5],
                    halo_d * 0.5,
                    [
                        (0.0, flame_halo.alpha((alpha * 0.56).clamp(0.0, 0.68))),
                        (0.55, flame_halo.alpha((alpha * 0.22).clamp(0.0, 0.30))),
                        (1.0, flame_halo.alpha(0.0)),
                    ],
                )
                .center()
                .child(
                    el().size(core_d, core_d)
                        .radius(core_d * 0.5)
                        .fill(hot_core.alpha(alpha))
                        .a11y_hidden(),
                )
                .a11y_hidden();
            if animate {
                ember = ember.cycle(Cycle {
                    period: (1.6 + 1.5 * det01(i, 0xE3B4)).max(0.7),
                    phase: det01(i, 0xE3B5),
                    stops: EMBER_CYCLE_STOPS,
                    still: 0.85,
                    fps: 15.0,
                });
            } else {
                ember = ember.instant_changes();
            }
            plane_children[plane_idx].push(ember);
        }
    }

    let slide_to = [disp[0] / w, disp[1] / h];
    for (idx, children) in plane_children.into_iter().enumerate() {
        let mut plane = el()
            .key(format!("ambient-ember-plane-{idx}"))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .children(children)
            .a11y_hidden();
        if animate {
            let period = f64::from(periods[idx].max(0.5));
            plane = plane.looping(
                LoopSpec::slide(period, [0.0, 0.0], slide_to)
                    .easing(Easing::LINEAR)
                    .fps(20.0),
            );
        } else {
            plane = plane.instant_changes();
        }
        root = root.child(plane);
    }
    root
}

/// Wet-glass bottom mist (`"ambient-rain-mist"`) + 6 hollow puddle ripple rings
/// (`"ambient-rain-splash-{i}"`) along the bottom window sill.
fn build_rain_floor(
    w: f32,
    size_scale: f32,
    intensity: f32,
    speed: f32,
    animate: bool,
    colors: &[Color],
) -> El {
    let mist_h = (22.0 * size_scale).clamp(16.0, 36.0);
    let base_color = colors[0];
    let mist_alpha = (0.11 * intensity).clamp(0.0, 0.24);

    let mut mist = el()
        .key("ambient-rain-mist")
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(mist_h)
        .linear_gradient(
            std::f32::consts::PI,
            [
                (0.0, base_color.alpha(0.0)),
                (1.0, base_color.alpha(mist_alpha)),
            ],
        )
        .inert()
        .a11y_hidden();
    if !animate {
        mist = mist.instant_changes();
    }

    for i in 0..6 {
        let splash_w = (22.0 + 18.0 * det01(i, 0x2A31)) * size_scale;
        let splash_h = (4.5 + 2.5 * det01(i, 0x2A32)) * size_scale;
        let jitter = (det01(i, 0x2A36) - 0.5) * 0.08;
        let fx = (0.08 + ((i as f32 + 0.5) / 6.0) * 0.84 + jitter).clamp(0.05, 0.95);
        let x = fx * w - splash_w * 0.5;
        let bottom_offset = (3.5 + 7.5 * det01(i, 0x2A33)) * size_scale;
        let y = (mist_h - bottom_offset - splash_h * 0.5).max(0.0);
        let color = colors[i % colors.len()];
        let ring_alpha = (0.38 * intensity).clamp(0.08, 0.65);

        let mut splash = el()
            .key(format!("ambient-rain-splash-{i}"))
            .absolute(x, y)
            .size(splash_w, splash_h)
            .radius(splash_h * 0.5)
            .border(1.0, color.alpha(ring_alpha))
            .fill(Color::TRANSPARENT)
            .a11y_hidden();
        if animate {
            splash = splash.cycle(Cycle {
                period: (1.25 + 0.85 * det01(i, 0x2A34)) / speed,
                phase: det01(i, 0x2A35),
                stops: RAIN_SPLASH_STOPS,
                still: 0.36,
                fps: 15.0,
            });
        } else {
            splash = splash.opacity(0.36).instant_changes();
        }
        mist = mist.child(splash);
    }

    mist
}

/// Seamless periodic displacement `[dx, dy]` over one plane period, paired with
/// lattice twin generator so `phase: 1.0 -> 0.0` wraps with zero visual seam.
fn seamless_displacement(w: f32, h: f32, raw_dir: [f32; 2]) -> ([f32; 2], bool) {
    let [vx, vy] = if raw_dir[0].abs() < 1e-4 && raw_dir[1].abs() < 1e-4 {
        [0.0, 1.0]
    } else {
        raw_dir
    };
    if vy.abs() >= vx.abs() {
        let sy = if vy >= 0.0 { 1.0 } else { -1.0 };
        let dy = sy * h;
        let dx = (sy * (vx / vy) * h).clamp(-0.92 * w, 0.92 * w);
        ([dx, dy], true)
    } else {
        let sx = if vx >= 0.0 { 1.0 } else { -1.0 };
        let dx = sx * w;
        let dy = (sx * (vy / vx) * w).clamp(-0.92 * h, 0.92 * h);
        ([dx, dy], false)
    }
}

/// Lattice copies `(x, y, is_primary)` for a base point `pos` in `[0, w) × [0, h)`.
/// When `animate` is `false`, returns only the primary `(x0, y0)` copy.
fn lattice_copies(
    pos: [f32; 2],
    stage: [f32; 2],
    disp: [f32; 2],
    vertical_primary: bool,
    margin: f32,
    animate: bool,
) -> Vec<(f32, f32, bool)> {
    let ([x0, y0], [w, h]) = (pos, stage);
    if !animate {
        return vec![(x0, y0, true)];
    }
    let [dx, dy] = disp;
    let mut out = Vec::with_capacity(3);
    if vertical_primary {
        for b in [-1i32, 0] {
            let bf = b as f32;
            let y = y0 + bf * dy;
            for a in [-1i32, 0, 1] {
                let x = x0 + (a as f32) * w + bf * dx;
                let x_end = x + dx;
                let min_x = x.min(x_end);
                let max_x = x.max(x_end);
                let primary = a == 0 && b == 0;
                if primary || (max_x >= -margin && min_x <= w + margin) {
                    out.push((x, y, primary));
                }
            }
        }
    } else {
        for a in [-1i32, 0] {
            let af = a as f32;
            let x = x0 + af * dx;
            for b in [-1i32, 0, 1] {
                let y = y0 + (b as f32) * h + af * dy;
                let y_end = y + dy;
                let min_y = y.min(y_end);
                let max_y = y.max(y_end);
                let primary = a == 0 && b == 0;
                if primary || (max_y >= -margin && min_y <= h + margin) {
                    out.push((x, y, primary));
                }
            }
        }
    }
    out
}

struct DriftingSpec<'a> {
    tag: &'a str,
    salt: u32,
    count: usize,
    w: f32,
    h: f32,
    raw_dir: [f32; 2],
    periods: [f32; 2],
    size_range: [f32; 2],
    alpha_range: [f32; 2],
    glow: bool,
    core_halo: bool,
    white: Color,
    cycle_stops: Option<&'static [(f32, f32)]>,
    animate: bool,
}

fn build_drifting_motes(mut root: El, spec: DriftingSpec<'_>, colors: &[Color]) -> El {
    let (disp, vertical_primary) = seamless_displacement(spec.w, spec.h, spec.raw_dir);
    let mut plane_children: [Vec<El>; 2] = [Vec::new(), Vec::new()];

    for i in 0..spec.count {
        let plane_idx = i % 2;
        let depth = plane_idx as f32;
        let [fx, fy] = quasi_pos(i, spec.salt, 0.03, 0.03);
        let x0 = fx * spec.w;
        let y0 = fy * spec.h;
        let t_size = (0.25 * depth + 0.75 * det01(i, spec.salt.wrapping_add(1))).clamp(0.0, 1.0);
        let d = (spec.size_range[0] + (spec.size_range[1] - spec.size_range[0]) * t_size)
            .clamp(1.2, 24.0);
        let t_alpha = (0.2 * depth + 0.8 * det01(i, spec.salt.wrapping_add(2))).clamp(0.0, 1.0);
        let alpha = (spec.alpha_range[0] + (spec.alpha_range[1] - spec.alpha_range[0]) * t_alpha)
            .clamp(0.0, 0.94);
        let color = colors[i % colors.len()];
        let copies = lattice_copies(
            [x0, y0],
            [spec.w, spec.h],
            disp,
            vertical_primary,
            d * 2.0 + 8.0,
            spec.animate,
        );
        for (copy_idx, (cx, cy, primary)) in copies.into_iter().enumerate() {
            let key = if primary {
                format!("ambient-{}-{i}", spec.tag)
            } else {
                format!("ambient-{}-{i}-wrap-{copy_idx}", spec.tag)
            };
            let mut mote = if spec.core_halo {
                let core_d = (d * 0.28).clamp(2.0, 5.0);
                let pearl = color.mix(spec.white, 0.65);
                el().key(key)
                    .absolute(cx - d * 0.5, cy - d * 0.5)
                    .size(d, d)
                    .radial_gradient(
                        [0.5, 0.5],
                        d * 0.5,
                        [
                            (0.0, color.alpha((alpha * 0.52).clamp(0.0, 0.62))),
                            (0.62, color.alpha((alpha * 0.18).clamp(0.0, 0.26))),
                            (1.0, color.alpha(0.0)),
                        ],
                    )
                    .center()
                    .child(
                        el().size(core_d, core_d)
                            .radius(core_d * 0.5)
                            .fill(pearl.alpha(alpha))
                            .a11y_hidden(),
                    )
                    .a11y_hidden()
            } else {
                let mut dot = el()
                    .key(key)
                    .absolute(cx - d * 0.5, cy - d * 0.5)
                    .size(d, d)
                    .radius(d * 0.5)
                    .fill(color.alpha(alpha))
                    .a11y_hidden();
                if spec.glow && i % 2 == 0 {
                    dot = dot.box_shadow(Shadow {
                        x: 0.0,
                        y: 0.0,
                        blur: d * 2.2,
                        spread: 0.3,
                        color: color.alpha((alpha * 0.45).clamp(0.0, 0.45)),
                        inset: false,
                    });
                }
                dot
            };
            if let Some(stops) = spec.cycle_stops.filter(|_| spec.animate && i % 2 == 0) {
                mote = mote.cycle(Cycle {
                    period: (2.2 + 1.8 * det01(i, spec.salt.wrapping_add(3))).max(0.8),
                    phase: det01(i, spec.salt.wrapping_add(4)),
                    stops,
                    still: 0.85,
                    fps: 15.0,
                });
            } else if !spec.animate {
                mote = mote.instant_changes();
            }
            plane_children[plane_idx].push(mote);
        }
    }

    let slide_to = [disp[0] / spec.w, disp[1] / spec.h];
    for (idx, children) in plane_children.into_iter().enumerate() {
        let mut plane = el()
            .key(format!("ambient-{}-plane-{idx}", spec.tag))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .children(children)
            .a11y_hidden();
        if spec.animate {
            let period = f64::from(spec.periods[idx].max(0.5));
            plane = plane.looping(
                LoopSpec::slide(period, [0.0, 0.0], slide_to)
                    .easing(Easing::LINEAR)
                    .fps(20.0),
            );
        } else {
            plane = plane.instant_changes();
        }
        root = root.child(plane);
    }
    root
}

#[allow(clippy::too_many_arguments)]
fn build_rain(
    mut root: El,
    count: usize,
    w: f32,
    h: f32,
    raw_dir: [f32; 2],
    periods: [f32; 2],
    size_scale: f32,
    intensity: f32,
    animate: bool,
    colors: &[Color],
) -> El {
    let (disp, vertical_primary) = seamless_displacement(w, h, raw_dir);
    let len_norm = disp[0].hypot(disp[1]).max(1e-3);
    let ux = disp[0] / len_norm;
    let uy = disp[1] / len_norm;

    let mut plane_children: [Vec<El>; 2] = [Vec::new(), Vec::new()];

    for i in 0..count {
        let plane_idx = i % 2;
        let [fx, fy] = quasi_pos(i, 0x2A1E, 0.02, 0.02);
        let x0 = fx * w;
        let y0 = fy * h;
        let stroke_w = ((1.05 + 0.45 * plane_idx as f32) * size_scale).clamp(0.9, 2.5);
        let streak_len = ((18.0 + 18.0 * det01(i, 0x2A1F) + 8.0 * plane_idx as f32) * size_scale)
            .clamp(12.0, 56.0);
        let alpha = (intensity * (0.24 + 0.24 * det01(i, 0x2A20) + 0.08 * plane_idx as f32))
            .clamp(0.08, 0.64);
        let color = colors[i % colors.len()];
        let dx_seg = ux * streak_len;
        let dy_seg = uy * streak_len;
        let pad = stroke_w + 1.0;
        let box_w = dx_seg.abs() + pad * 2.0;
        let box_h = dy_seg.abs() + pad * 2.0;
        let ax = if dx_seg >= 0.0 { pad } else { pad - dx_seg };
        let ay = if dy_seg >= 0.0 { pad } else { pad - dy_seg };
        // Two-segment tapered raindrop: fainter trailing tail + brighter leading head.
        let mid_x = ax + dx_seg * 0.52;
        let mid_y = ay + dy_seg * 0.52;
        let seg_shape = Shape::new()
            .segment(
                [ax, ay],
                [mid_x, mid_y],
                stroke_w * 0.72,
                LineCap::Round,
                color.alpha(alpha * 0.45),
            )
            .segment(
                [mid_x, mid_y],
                [ax + dx_seg, ay + dy_seg],
                stroke_w,
                LineCap::Round,
                color.alpha(alpha),
            );

        let copies = lattice_copies(
            [x0, y0],
            [w, h],
            disp,
            vertical_primary,
            streak_len + 10.0,
            animate,
        );
        for (copy_idx, (cx, cy, primary)) in copies.into_iter().enumerate() {
            let key = if primary {
                format!("ambient-rain-{i}")
            } else {
                format!("ambient-rain-{i}-wrap-{copy_idx}")
            };
            let mut drop_el = el()
                .key(key)
                .absolute(cx - box_w * 0.5, cy - box_h * 0.5)
                .size(box_w, box_h)
                .shape(seg_shape.clone())
                .a11y_hidden();
            if !animate {
                drop_el = drop_el.instant_changes();
            }
            plane_children[plane_idx].push(drop_el);
        }
    }

    let slide_to = [disp[0] / w, disp[1] / h];
    for (idx, children) in plane_children.into_iter().enumerate() {
        let mut plane = el()
            .key(format!("ambient-rain-plane-{idx}"))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .children(children)
            .a11y_hidden();
        if animate {
            let period = f64::from(periods[idx].max(0.35));
            plane = plane.looping(
                LoopSpec::slide(period, [0.0, 0.0], slide_to)
                    .easing(Easing::LINEAR)
                    .fps(20.0),
            );
        } else {
            plane = plane.instant_changes();
        }
        root = root.child(plane);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::pack::EffectDirection;

    fn sample_effects(kind: AmbientKind) -> AmbientEffects {
        AmbientEffects {
            ambient: kind,
            intensity: 0.65,
            speed: 1.0,
            density: 1.0,
            size: 1.0,
            palette: Vec::new(),
            direction: None,
        }
    }

    #[test]
    fn all_eight_ambient_kinds_render_expected_keyed_trees_and_respect_zero_fps_when_still() {
        let cases: &[(AmbientKind, &str, usize)] = &[
            (AmbientKind::Scanlines, "ambient-scanline-", 12),
            (AmbientKind::Bloom, "ambient-bloom-", 1),
            (AmbientKind::Stars, "ambient-star-", 24),
            (AmbientKind::Snow, "ambient-snow-", 20),
            (AmbientKind::Embers, "ambient-ember-", 20),
            (AmbientKind::Dust, "ambient-dust-", 20),
            (AmbientKind::Particles, "ambient-particle-", 20),
            (AmbientKind::Rain, "ambient-rain-", 30),
        ];

        for &(kind, prefix, expected_primary) in cases {
            // 1. Static / unfocused (`animate = false`): strictly 0 FPS (`!rt.animating && rt.ambient.is_none()`).
            let mut rt_still = rune::Runtime::new(
                kind,
                |&k_kind: &AmbientKind, _| {
                    let kit = Kit::neutral(true);
                    let eff = sample_effects(k_kind);
                    el().w_full().h_full().children(build(
                        &eff,
                        &kit,
                        [1200.0, 800.0],
                        [0.0, 0.0],
                        false,
                    ))
                },
                (1200.0, 800.0),
                rune::Env::new(true, 1.0),
            );
            rt_still.frame(0.0);
            assert!(
                !rt_still.animating && rt_still.ambient.is_none(),
                "{kind:?} must remain at 0 FPS when animate=false (animating={}, ambient={:?})",
                rt_still.animating,
                rt_still.ambient
            );
            let keys: Vec<String> = rt_still
                .elements()
                .into_iter()
                .filter_map(|e| e.key)
                .collect();
            assert!(keys.iter().any(|k| k == "home-ambient"));
            for idx in 0..expected_primary {
                let target = format!("{prefix}{idx}");
                assert!(
                    keys.iter().any(|k| k == &target),
                    "{kind:?} missing primary element {target}"
                );
            }

            // 2. Active focused (`animate = true`): Scanlines stays static 0 FPS; dynamic modes
            //    use paced ambient wake timers (`rt.ambient.is_some()`) without 60/120 Hz busy spinning (`!rt.animating`).
            let mut rt_live = rune::Runtime::new(
                kind,
                |&k_kind: &AmbientKind, _| {
                    let kit = Kit::neutral(true);
                    let eff = sample_effects(k_kind);
                    el().w_full().h_full().children(build(
                        &eff,
                        &kit,
                        [1200.0, 800.0],
                        [6.0, -4.0],
                        true,
                    ))
                },
                (1200.0, 800.0),
                rune::Env::new(true, 1.0),
            );
            rt_live.frame(0.0);
            assert!(
                !rt_live.animating,
                "{kind:?} must never spin unthrottled display-rate frames"
            );
            if kind.is_static() {
                assert!(
                    rt_live.ambient.is_none(),
                    "static {kind:?} must not arm ambient timers"
                );
            } else {
                assert!(
                    rt_live.ambient.is_some(),
                    "animated {kind:?} should arm paced ambient wakeups"
                );
            }
        }
    }

    #[test]
    fn snow_renders_four_planes_crystalline_icons_and_procedural_snowbank() {
        // Verify procedural RGBA snowbank and snowcap textures generate anti-aliased non-empty pixels.
        let bank_tex = cached_snowbank_rgba(16, true, true);
        assert_eq!(
            bank_tex.len(),
            (SNOWBANK_TEX_W * SNOWBANK_TEX_H * 4) as usize
        );
        assert!(
            bank_tex
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 180 && px[0] > 225),
            "snowbank texture must contain bright snow-white crest pixels"
        );
        let cap_tex = cached_snowcap_rgba(14, true, 0);
        assert_eq!(cap_tex.len(), (SNOWCAP_TEX_W * SNOWCAP_TEX_H * 4) as usize);
        // Both extreme left/right ends of snowcap pillow taper cleanly to transparent (no square edges).
        for y in 0..SNOWCAP_TEX_H as usize {
            let left_a = cap_tex[(y * SNOWCAP_TEX_W as usize) * 4 + 3];
            let right_a =
                cap_tex[(y * SNOWCAP_TEX_W as usize + (SNOWCAP_TEX_W as usize - 1)) * 4 + 3];
            assert_eq!(left_a, 0, "left snowcap edge must taper to 0 alpha");
            assert_eq!(right_a, 0, "right snowcap edge must taper to 0 alpha");
        }

        let mut prev_bank_h = 0.0_f32;
        let mut prev_mound_h = 0.0_f32;

        for progress in [0.15_f32, 0.40, 0.70, 1.0] {
            let mut rt = rune::Runtime::new(
                progress,
                |&p: &f32, _| {
                    let kit = Kit::neutral(true);
                    let eff = sample_effects(AmbientKind::Snow);
                    el().w_full().h_full().children(build_with_state(
                        &eff,
                        &kit,
                        [1280.0, 820.0],
                        [0.0, 0.0],
                        false,
                        p,
                        1.0,
                    ))
                },
                (1280.0, 820.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let elements = rt.elements();
            let keys: Vec<&str> = elements.iter().filter_map(|e| e.key.as_deref()).collect();
            assert!(keys.contains(&"ambient-snow-plane-0"));
            assert!(keys.contains(&"ambient-snow-plane-1"));
            assert!(keys.contains(&"ambient-snow-plane-2"));
            assert!(keys.contains(&"ambient-snow-plane-3"));
            assert!(keys.contains(&"ambient-snow-flutter"));

            let bank = elements
                .iter()
                .find(|e| e.key.as_deref() == Some("ambient-snowbank"))
                .expect("ambient-snowbank");
            let mound0 = elements
                .iter()
                .find(|e| e.key.as_deref() == Some("ambient-snow-mound-0"))
                .expect("ambient-snow-mound-0");
            assert!(
                bank.rect[3] > prev_bank_h,
                "snowbank height ({}) at progress={progress} must exceed previous ({prev_bank_h})",
                bank.rect[3]
            );
            assert!(
                mound0.rect[3] > prev_mound_h,
                "mound-0 height ({}) at progress={progress} must exceed previous ({prev_mound_h})",
                mound0.rect[3]
            );
            prev_bank_h = bank.rect[3];
            prev_mound_h = mound0.rect[3];
        }

        // Verify upgraded physical weather floor/diffraction elements across Rain, Embers, Stars, Dust.
        for (kind, required_keys) in [
            (
                AmbientKind::Rain,
                &[
                    "ambient-rain-mist",
                    "ambient-rain-splash-0",
                    "ambient-rain-splash-5",
                ][..],
            ),
            (AmbientKind::Embers, &["ambient-ember-bed"][..]),
            (
                AmbientKind::Stars,
                &["ambient-star-spike-h-0", "ambient-star-spike-v-0"][..],
            ),
            (AmbientKind::Dust, &["ambient-dust-beam-0"][..]),
        ] {
            let mut rt = rune::Runtime::new(
                kind,
                |&k_kind: &AmbientKind, _| {
                    let kit = Kit::neutral(true);
                    let eff = sample_effects(k_kind);
                    el().w_full().h_full().children(build_with_state(
                        &eff,
                        &kit,
                        [1280.0, 820.0],
                        [0.0, 0.0],
                        false,
                        0.6,
                        1.0,
                    ))
                },
                (1280.0, 820.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let keys: Vec<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
            for &expected in required_keys {
                assert!(
                    keys.iter().any(|k| k == expected),
                    "{kind:?} missing upgraded physical weather element {expected}"
                );
            }
        }

        let p0 = snow_progress_for_elapsed(0.0);
        let p_mid = snow_progress_for_elapsed(35.0);
        let p_full = snow_progress_for_elapsed(70.0);
        assert!((p0 - 0.14).abs() < 1e-4);
        assert!(p_mid > p0 && p_mid < p_full);
        assert!((p_full - 1.0).abs() < 1e-4);
    }

    #[test]
    fn effective_ambient_and_window_view_span_all_modes_and_honor_user_override() {
        crate::ui::art::with_test_theme(|| {
            let (tx, _) = crate::model::commands::channel();
            let mut s = UiState::new(tx);
            let kit = Kit::neutral(true);

            let base_pack = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID).unwrap();
            let mut manifest = base_pack.manifest.clone();
            manifest.effects = Some(sample_effects(AmbientKind::Rain));
            crate::theme::apply::activate(crate::theme::apply::AppliedTheme {
                manifest: Arc::new(manifest),
                scheme: crate::config::Scheme::Dark,
                images: Default::default(),
                sizes: Default::default(),
                glyphs: Default::default(),
                requested: Instant::now(),
            })
            .unwrap();

            s.cfg.appearance.ambient_fx = None;
            assert_eq!(
                effective_ambient(&s).map(|e| e.ambient),
                Some(AmbientKind::Rain)
            );

            s.cfg.appearance.ambient_fx = Some("snow".into());
            assert_eq!(
                effective_ambient(&s).map(|e| e.ambient),
                Some(AmbientKind::Snow)
            );
            s.mode = crate::ui::Mode::Home;
            assert!(composer_snowcap(&s, &kit, 960.0).is_some());

            for mode in [
                crate::ui::Mode::Home,
                crate::ui::Mode::Session,
                crate::ui::Mode::Settings,
            ] {
                s.mode = mode;
                let mut rt = rune::Runtime::new(
                    s.clone_for_ambient_test(mode),
                    |st: &AmbientModeFixture, _| {
                        let kit = Kit::neutral(true);
                        el().w_full()
                            .h_full()
                            .children(window_view(&st.0, &kit, [1280.0, 820.0]))
                    },
                    (1280.0, 820.0),
                    rune::Env::new(true, 1.0),
                );
                rt.frame(0.0);
                let keys: Vec<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
                assert!(
                    keys.iter().any(|k| k == "window-ambient"),
                    "window-ambient must render in {mode:?}"
                );
                assert!(
                    keys.iter().any(|k| k == "ambient-snowbank"),
                    "ambient-snowbank must render in {mode:?}"
                );
            }

            s.cfg.appearance.ambient_fx = Some("none".into());
            assert!(effective_ambient(&s).is_none());
            assert!(window_view(&s, &kit, [1280.0, 820.0]).is_none());
        });
    }

    struct AmbientModeFixture(UiState);

    impl UiState {
        fn clone_for_ambient_test(&self, mode: crate::ui::Mode) -> AmbientModeFixture {
            let (tx, _) = crate::model::commands::channel();
            let mut next = UiState::new(tx);
            next.cfg = self.cfg.clone();
            next.mode = mode;
            AmbientModeFixture(next)
        }
    }

    #[test]
    fn palette_roles_and_multi_orb_bloom_resolve_against_kit_tokens() {
        let kit = Kit::neutral(true);
        let mut eff = sample_effects(AmbientKind::Bloom);
        eff.palette = vec![
            EffectPaletteRole::Primary,
            EffectPaletteRole::Info,
            EffectPaletteRole::Success,
            EffectPaletteRole::Warning,
        ];
        let colors = resolve_colors(&eff, &kit).unwrap();
        assert_eq!(
            colors,
            vec![
                kit.c.bg_accent,
                kit.c.info.icon,
                kit.c.success.icon,
                kit.c.warning.icon
            ]
        );

        let mut rt = rune::Runtime::new(
            eff,
            |eff: &AmbientEffects, _| {
                let kit = Kit::neutral(true);
                el().w_full().h_full().children(build(
                    eff,
                    &kit,
                    [1000.0, 700.0],
                    [0.0, 0.0],
                    false,
                ))
            },
            (1000.0, 700.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let bloom_count = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with("ambient-bloom-"))
            .count();
        assert_eq!(bloom_count, 4);
    }

    #[test]
    fn seamless_lattice_wraps_identically_across_all_eight_directions() {
        let (w, h) = (1200.0, 800.0);
        for dir in [
            EffectDirection::Up,
            EffectDirection::Down,
            EffectDirection::Left,
            EffectDirection::Right,
            EffectDirection::UpLeft,
            EffectDirection::UpRight,
            EffectDirection::DownLeft,
            EffectDirection::DownRight,
        ] {
            let (disp, vertical_primary) = seamless_displacement(w, h, dir.vector());
            let (x0, y0) = (137.0, 291.0);
            let copies = lattice_copies([x0, y0], [w, h], disp, vertical_primary, 16.0, true);
            let landed = copies
                .iter()
                .filter(|&&(cx, cy, _)| {
                    (cx + disp[0] - x0).abs() < 1e-3 && (cy + disp[1] - y0).abs() < 1e-3
                })
                .count();
            assert_eq!(landed, 1, "direction {dir:?} failed seamless wrap landing");
        }
    }

    #[test]
    fn view_gates_on_theme_effects_reduced_transparency_and_stage_bounds() {
        crate::ui::art::with_test_theme(|| {
            let (tx, _) = crate::model::commands::channel();
            let mut s = UiState::new(tx);
            let kit = Kit::neutral(true);

            let base_pack = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID).unwrap();
            let mut manifest = base_pack.manifest.clone();
            manifest.effects = Some(sample_effects(AmbientKind::Rain));
            crate::theme::apply::activate(crate::theme::apply::AppliedTheme {
                manifest: Arc::new(manifest),
                scheme: crate::config::Scheme::Dark,
                images: Default::default(),
                sizes: Default::default(),
                glyphs: Default::default(),
                requested: Instant::now(),
            })
            .unwrap();

            assert!(view(&s, &kit, [1200.0, 800.0], [0.0, 0.0]).is_some());
            assert!(view(&s, &kit, [1.0, 800.0], [0.0, 0.0]).is_none());
            assert!(view(&s, &kit, [1200.0, 0.5], [0.0, 0.0]).is_none());

            s.cfg.appearance.theme_effects = false;
            assert!(view(&s, &kit, [1200.0, 800.0], [0.0, 0.0]).is_none());

            s.cfg.appearance.theme_effects = true;
            s.cfg.appearance.reduced_transparency = true;
            assert!(view(&s, &kit, [1200.0, 800.0], [0.0, 0.0]).is_none());
        });
    }
}

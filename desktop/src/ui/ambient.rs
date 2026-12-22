//! Window-wide ambient weather and atmosphere (`effects.ambient` / `appearance.ambient_fx`).
//!
//! Renders the eight visible atmosphere modes (`Scanlines`, `Bloom`, `Stars`,
//! `Snow`, `Embers`, `Dust`, `Particles`, `Rain`) across the entire desktop
//! window (`"window-ambient"`), with 3-layer optical snowfall, real 70-second
//! bottom snowdrift accumulation (`"ambient-snowbank"`), Home composer rim
//! snow cushions (`"home-composer-snowcap"`), wet-glass rain mist & puddle
//! splashes, smoldering ember floor underglow, and 4-point star diffraction
//! spikes.
//!
//! Power discipline:
//! * `Scanlines` is purely static (0 wakeups).
//! * Animated modes attach paced `Cycle` / `LoopSpec::slide` tracks (`12–20 Hz`)
//!   only while `look.effects` is enabled, `eff.speed > 0.0`, and the window
//!   holds focus (`window_focused()`), so idle, unfocused, reduced-motion, or
//!   effect-disabled windows stay at strictly 0 FPS.

use std::sync::Mutex;
use std::time::Instant;

use rune::{el, Cycle, Easing, El, LineCap, LoopSpec, Shadow, Shape, Spring};
use rune_kit::Kit;

use super::UiState;
use crate::theme::pack::{AmbientEffects, AmbientKind, EffectPaletteRole};

const BLOOM_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.65), (0.5, 1.0), (1.0, 0.65)];
const STAR_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.25), (0.5, 1.0), (1.0, 0.25)];
const EMBER_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.45), (0.5, 1.0), (1.0, 0.45)];
const PARTICLE_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.55), (0.5, 1.0), (1.0, 0.55)];
const RAIN_SPLASH_STOPS: &[(f32, f32)] = &[(0.0, 0.10), (0.36, 0.95), (1.0, 0.10)];
const SNOWBANK_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.96), (0.5, 1.0), (1.0, 0.96)];

/// Duration in seconds over which falling snow accumulates from fresh dusting (`14%`)
/// into deep settled bottom drifts (`100%`).
const SNOW_ACCUMULATION_SECS: f32 = 70.0;
/// Settled snowdrift depth under `reduced_motion` or static previews.
const SNOW_SETTLED_PROGRESS: f32 = 0.55;
/// Particle alpha multiplier on non-Home workspaces so text and code remain 100% legible.
const WORKSPACE_CONTENT_SCALE: f32 = 0.62;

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
            intensity: 0.78,
            speed: 1.0,
            density: 0.90,
            size: 1.05,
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
    build_with_state(
        &eff,
        k,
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
    build_with_state(
        &eff,
        k,
        window_size,
        parallax,
        animate,
        snow_progress,
        content_scale,
    )
    .map(|layer| layer.key("window-ambient").inert().a11y_hidden())
}

/// Delicate low-profile snow cushions perched along the left and right top rim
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
    let colors = resolve_colors(&eff, k)?;
    let snow_color = colors[0];
    let intensity = if eff.intensity.is_finite() {
        eff.intensity.clamp(0.0, 1.0)
    } else {
        0.75
    };
    let size_scale = if eff.size.is_finite() {
        eff.size.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let base_cap_h = (2.5 + 6.5 * snow_progress) * size_scale;
    let max_side = (dock_w * 0.24).max(40.0);

    // 5 overlapping cushions: 2 on the left top rim, 3 on the right top rim.
    let w0 = (dock_w * 0.13).clamp(32.0, 118.0).min(max_side);
    let w1 = (dock_w * 0.085).clamp(24.0, 82.0).min(max_side * 0.75);
    let w2 = (dock_w * 0.14).clamp(34.0, 126.0).min(max_side);
    let w3 = (dock_w * 0.095).clamp(26.0, 88.0).min(max_side * 0.8);
    let w4 = (dock_w * 0.06).clamp(18.0, 58.0).min(max_side * 0.6);

    let rim_inset = 16.0_f32.min(dock_w * 0.06);
    let specs: [(f32, f32, f32, bool); 5] = [
        (rim_inset, w0, 1.0, true),
        (rim_inset + w0 * 0.58, w1, 0.78, false),
        (dock_w - rim_inset - w2, w2, 1.04, true),
        (dock_w - rim_inset - w2 - w3 * 0.52, w3, 0.84, false),
        (
            dock_w - rim_inset - w2 - w3 * 0.52 - w4 * 0.55,
            w4,
            0.66,
            true,
        ),
    ];

    let mut wrap = el()
        .key("home-composer-snowcap")
        .absolute(0.0, 0.0)
        .size(dock_w, 0.0)
        .inert()
        .a11y_hidden();

    for (i, (x, cw, h_scale, front)) in specs.into_iter().enumerate() {
        let cap_h = (base_cap_h * h_scale).max(2.0);
        let y = -cap_h * 0.58;
        let top_r = cap_h * 0.82;
        let bot_r = cap_h * 0.36;
        let fill = if front {
            snow_color
                .mix(k.c.white, 0.52)
                .alpha(((0.38 + 0.28 * snow_progress) * intensity).clamp(0.08, 0.86))
        } else {
            snow_color
                .mix(k.c.bg_accent, 0.14)
                .alpha(((0.26 + 0.20 * snow_progress) * intensity).clamp(0.06, 0.72))
        };
        let mut cushion = el()
            .key(format!("home-composer-snowcap-{i}"))
            .absolute(x, y)
            .size(cw, cap_h)
            .corners([top_r, top_r, bot_r, bot_r])
            .fill(fill)
            .inert()
            .a11y_hidden();
        if front {
            cushion = cushion.box_shadow(Shadow {
                x: 0.0,
                y: -1.0,
                blur: cap_h * 1.4,
                spread: 0.2,
                color: snow_color
                    .mix(k.c.white, 0.6)
                    .alpha(((0.18 + 0.16 * snow_progress) * intensity).clamp(0.0, 0.45)),
                inset: false,
            });
        }
        wrap = wrap.child(cushion);
    }

    Some(wrap)
}

fn role_color(role: EffectPaletteRole, k: &Kit) -> rune::Color {
    match role {
        EffectPaletteRole::Primary => k.c.bg_accent,
        EffectPaletteRole::Text => k.c.text_base,
        EffectPaletteRole::TextMuted => k.c.text_muted,
        EffectPaletteRole::Info => k.c.info.icon,
        EffectPaletteRole::Success => k.c.success.icon,
        EffectPaletteRole::Warning => k.c.warning.icon,
    }
}

pub(crate) fn resolve_colors(eff: &AmbientEffects, k: &Kit) -> Option<Vec<rune::Color>> {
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
    let mut floor_layer: Option<El> = None;

    match eff.ambient {
        AmbientKind::None => return None,
        AmbientKind::Scanlines => {
            let count = (10.0 * density.clamp(0.1, 1.0)).ceil() as usize;
            let line_h = (1.0 * size_scale).clamp(1.0, 2.5);
            for i in 0..count {
                let jitter = (det01(i, 0x5CA0) - 0.5) * (0.32 / count.max(1) as f32);
                let fy = ((i as f32 + 0.5) / count.max(1) as f32 + jitter).clamp(0.04, 0.96);
                let y = (h * fy).round();
                let color = colors[i % colors.len()];
                let alpha =
                    (0.09 * scaled_intensity * (0.78 + 0.22 * det01(i, 0x5CA1))).clamp(0.0, 1.0);
                sky = sky.child(
                    el().key(format!("ambient-scanline-{i}"))
                        .absolute(0.0, y)
                        .size(w, line_h)
                        .linear_gradient(
                            std::f32::consts::FRAC_PI_2,
                            [
                                (0.0, color.alpha(0.0)),
                                (0.14, color.alpha(alpha)),
                                (0.86, color.alpha(alpha)),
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
            let rx = (w * 0.36 * size_scale).max(120.0);
            let ry = (h * 0.34 * size_scale).max(100.0);
            let peak_base = (0.22 * scaled_intensity / (orb_count as f32).sqrt()).clamp(0.0, 0.48);
            for (i, &color) in colors.iter().take(orb_count).enumerate() {
                let shift = if orb_count <= 1 {
                    0.0
                } else {
                    (i as f32 / (orb_count - 1) as f32 - 0.5) * 0.28
                };
                let v_shift = if orb_count <= 1 {
                    0.0
                } else {
                    ((i % 2) as f32 - 0.5) * 0.06
                };
                let cx = (0.5 + shift + dir[0] * 0.06).clamp(0.15, 0.85);
                let cy = (0.58 + v_shift + dir[1] * 0.05).clamp(0.18, 0.86);
                let mut orb = el()
                    .key(format!("ambient-bloom-{i}"))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radial_gradient(
                        [cx, cy],
                        [rx, ry],
                        [
                            (0.0, color.alpha(peak_base)),
                            (0.52, color.alpha(peak_base * 0.38)),
                            (1.0, color.alpha(0.0)),
                        ],
                    )
                    .a11y_hidden();
                if animate {
                    orb = orb.cycle(Cycle {
                        period: 6.0 / speed,
                        phase: i as f32 / orb_count as f32,
                        stops: BLOOM_CYCLE_STOPS,
                        still: 0.82,
                        fps: 15.0,
                    });
                } else {
                    orb = orb.opacity(0.82).instant_changes();
                }
                sky = sky.child(orb);
            }
        }
        AmbientKind::Stars => {
            let count = ((28.0 * density).ceil() as usize).clamp(1, 28);
            for i in 0..count {
                let fx =
                    (0.05 + ((i as f32 + 1.0) * 0.618_033_95).fract() * 0.90).clamp(0.03, 0.97);
                let fy = (0.04 + ((i as f32 + 1.0) * 0.754_877_7).fract() * 0.84).clamp(0.03, 0.93);
                let hero = i % 4 == 0;
                let d = ((if hero { 2.6 } else { 1.6 } + 2.4 * det01(i, 0x57A2)) * size_scale)
                    .clamp(1.2, 8.5);
                let x = fx * w - d * 0.5;
                let y = fy * h - d * 0.5;
                let color = colors[i % colors.len()];
                let alpha = (scaled_intensity * (0.42 + 0.48 * det01(i, 0x57A3))).clamp(0.05, 0.96);
                let mut star = el()
                    .key(format!("ambient-star-{i}"))
                    .absolute(x, y)
                    .size(d, d)
                    .radius(d * 0.5)
                    .fill(color.alpha(alpha))
                    .a11y_hidden();
                if hero {
                    let ray_len = (d * 4.2).max(6.0);
                    let ray_thick = (d * 0.34).clamp(1.0, 1.8);
                    let spike_alpha = (alpha * 0.64).clamp(0.04, 0.88);
                    star = star
                        .box_shadow(Shadow {
                            x: 0.0,
                            y: 0.0,
                            blur: d * 3.2,
                            spread: 0.75,
                            color: color.alpha((alpha * 0.58).clamp(0.0, 0.65)),
                            inset: false,
                        })
                        .child(
                            el().key(format!("ambient-star-spike-h-{i}"))
                                .absolute((d - ray_len) * 0.5, (d - ray_thick) * 0.5)
                                .size(ray_len, ray_thick)
                                .linear_gradient(
                                    std::f32::consts::FRAC_PI_2,
                                    [
                                        (0.0, color.alpha(0.0)),
                                        (0.5, color.alpha(spike_alpha)),
                                        (1.0, color.alpha(0.0)),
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
                                        (0.0, color.alpha(0.0)),
                                        (0.5, color.alpha(spike_alpha)),
                                        (1.0, color.alpha(0.0)),
                                    ],
                                )
                                .a11y_hidden(),
                        );
                }
                if animate {
                    star = star.cycle(Cycle {
                        period: (2.6 + 2.2 * det01(i, 0x57A4)) / speed,
                        phase: det01(i, 0x57A5),
                        stops: STAR_CYCLE_STOPS,
                        still: 0.72,
                        fps: 15.0,
                    });
                } else {
                    star = star.opacity(0.72).instant_changes();
                }
                sky = sky.child(star);
            }
        }
        AmbientKind::Snow => {
            let count = ((20.0 * density).ceil() as usize).clamp(2, 20);
            let raw_dir = eff.direction.map_or([0.14, 1.0], |d| d.vector());
            sky = build_snowfall(
                sky,
                count,
                w,
                h,
                raw_dir,
                speed,
                size_scale,
                scaled_intensity,
                animate,
                &colors,
            );
            if snow_progress > 0.01 {
                let bank_scale = (0.72 + 0.28 * content_scale).clamp(0.4, 1.0);
                floor_layer = Some(build_snowbank(
                    k,
                    w,
                    size_scale,
                    intensity * bank_scale,
                    speed,
                    snow_progress,
                    parallax_offset[0] * 0.35,
                    animate,
                    colors[0],
                ));
            }
        }
        AmbientKind::Embers => {
            let count = ((16.0 * density).ceil() as usize).clamp(1, 16);
            let raw_dir = eff.direction.map_or([0.12, -1.0], |d| d.vector());
            sky = build_drifting_motes(
                sky,
                DriftingSpec {
                    tag: "ember",
                    salt: 0xE3B1,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [9.5 / speed, 6.8 / speed],
                    size_range: [2.0 * size_scale, 4.6 * size_scale],
                    alpha_range: [0.26 * scaled_intensity, 0.62 * scaled_intensity],
                    glow: true,
                    cycle_stops: Some(EMBER_CYCLE_STOPS),
                    animate,
                },
                &colors,
            );
            let bed_color = colors[0];
            let bed_alpha = (0.15 * scaled_intensity).clamp(0.0, 0.42);
            let mut bed = el()
                .key("ambient-ember-bed")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(42.0)
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, bed_color.alpha(0.0)),
                        (1.0, bed_color.alpha(bed_alpha)),
                    ],
                )
                .inert()
                .a11y_hidden();
            if animate {
                bed = bed.cycle(Cycle {
                    period: 4.6 / speed,
                    phase: 0.15,
                    stops: EMBER_CYCLE_STOPS,
                    still: 0.78,
                    fps: 15.0,
                });
            } else {
                bed = bed.opacity(0.78).instant_changes();
            }
            floor_layer = Some(bed);
        }
        AmbientKind::Dust => {
            let count = ((16.0 * density).ceil() as usize).clamp(1, 16);
            let raw_dir = eff.direction.map_or([0.42, -0.22], |d| d.vector());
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
                    size_range: [1.5 * size_scale, 3.4 * size_scale],
                    alpha_range: [0.12 * scaled_intensity, 0.34 * scaled_intensity],
                    glow: false,
                    cycle_stops: None,
                    animate,
                },
                &colors,
            );
        }
        AmbientKind::Particles => {
            let count = ((16.0 * density).ceil() as usize).clamp(1, 16);
            let raw_dir = eff.direction.map_or([0.22, -0.68], |d| d.vector());
            sky = build_drifting_motes(
                sky,
                DriftingSpec {
                    tag: "particle",
                    salt: 0x9A27,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [12.5 / speed, 9.0 / speed],
                    size_range: [2.2 * size_scale, 5.2 * size_scale],
                    alpha_range: [0.22 * scaled_intensity, 0.54 * scaled_intensity],
                    glow: true,
                    cycle_stops: Some(PARTICLE_CYCLE_STOPS),
                    animate,
                },
                &colors,
            );
        }
        AmbientKind::Rain => {
            let count = ((28.0 * density).ceil() as usize).clamp(1, 28);
            let raw_dir = eff.direction.map_or([0.20, 1.0], |d| d.vector());
            sky = build_rain(
                sky,
                count,
                w,
                h,
                raw_dir,
                [2.4 / speed, 1.65 / speed],
                size_scale,
                scaled_intensity,
                animate,
                &colors,
            );
            floor_layer = Some(build_rain_floor(
                w,
                size_scale,
                scaled_intensity,
                speed,
                animate,
                &colors,
            ));
        }
    }

    root = root.child(sky);
    if let Some(floor) = floor_layer {
        root = root.child(floor);
    }
    Some(root)
}

/// 3-plane optical snowfall:
/// - Plane 0 (far): `1.8..3.2pt`, slow `14.5 / speed`, crisp subtle alpha;
/// - Plane 1 (mid): `3.6..5.8pt`, `9.5 / speed`, inside horizontal wind-flutter container;
/// - Plane 2 (near): `7.0..11.2pt`, fast `6.3 / speed`, soft bokeh foreground glow.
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
    colors: &[rune::Color],
) -> El {
    let count_far = count.div_ceil(2).max(1);
    let count_mid = (count / 2).max(1);
    let count_near = (count / 3).clamp(2, 8);
    let (disp, vertical_primary) = seamless_displacement(w, h, raw_dir);
    let slide_to = [disp[0] / w, disp[1] / h];

    struct PlaneCfg {
        count: usize,
        salt: u32,
        period: f32,
        size_range: [f32; 2],
        alpha_range: [f32; 2],
        extra_margin: f32,
        bokeh: bool,
        flutter: bool,
    }

    let planes = [
        PlaneCfg {
            count: count_far,
            salt: 0x5E10,
            period: 14.5 / speed,
            size_range: [1.8 * size_scale, 3.2 * size_scale],
            alpha_range: [0.18 * intensity, 0.36 * intensity],
            extra_margin: 8.0,
            bokeh: false,
            flutter: false,
        },
        PlaneCfg {
            count: count_mid,
            salt: 0x5E20,
            period: 9.5 / speed,
            size_range: [3.6 * size_scale, 5.8 * size_scale],
            alpha_range: [0.26 * intensity, 0.54 * intensity],
            extra_margin: 0.02 * w + 10.0,
            bokeh: false,
            flutter: true,
        },
        PlaneCfg {
            count: count_near,
            salt: 0x5E30,
            period: 6.3 / speed,
            size_range: [7.0 * size_scale, 11.2 * size_scale],
            alpha_range: [0.20 * intensity, 0.44 * intensity],
            extra_margin: 18.0,
            bokeh: true,
            flutter: false,
        },
    ];

    let mut flake_idx = 0usize;
    for (plane_idx, cfg) in planes.into_iter().enumerate() {
        let mut children = Vec::with_capacity(cfg.count * 2);
        for local_i in 0..cfg.count {
            let [fx, fy] = quasi_pos(local_i, cfg.salt, 0.02, 0.02);
            let x0 = fx * w;
            let y0 = fy * h;
            let t_size = det01(local_i, cfg.salt.wrapping_add(1));
            let d = (cfg.size_range[0] + (cfg.size_range[1] - cfg.size_range[0]) * t_size)
                .clamp(1.2, 22.0);
            let t_alpha = det01(local_i, cfg.salt.wrapping_add(2));
            let alpha = (cfg.alpha_range[0] + (cfg.alpha_range[1] - cfg.alpha_range[0]) * t_alpha)
                .clamp(0.02, 0.92);
            let color = colors[flake_idx % colors.len()];
            let copies = lattice_copies(
                [x0, y0],
                [w, h],
                disp,
                vertical_primary,
                d * 2.2 + cfg.extra_margin,
                animate,
            );
            for (copy_idx, (cx, cy, primary)) in copies.into_iter().enumerate() {
                let key = if primary {
                    format!("ambient-snow-{flake_idx}")
                } else {
                    format!("ambient-snow-{flake_idx}-wrap-{copy_idx}")
                };
                let mut flake = el()
                    .key(key)
                    .absolute(cx - d * 0.5, cy - d * 0.5)
                    .size(d, d)
                    .radius(d * 0.5)
                    .fill(color.alpha(alpha))
                    .a11y_hidden();
                if cfg.bokeh {
                    flake = flake.box_shadow(Shadow {
                        x: 0.0,
                        y: 0.0,
                        blur: d * 1.9,
                        spread: 0.4,
                        color: color.alpha((alpha * 0.55).clamp(0.0, 0.65)),
                        inset: false,
                    });
                } else if plane_idx == 1 && local_i % 2 == 0 {
                    flake = flake.box_shadow(Shadow {
                        x: 0.0,
                        y: 0.0,
                        blur: d * 1.5,
                        spread: 0.25,
                        color: color.alpha((alpha * 0.38).clamp(0.0, 0.45)),
                        inset: false,
                    });
                }
                if !animate {
                    flake = flake.instant_changes();
                }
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
                        f64::from((4.2 / speed).max(0.5)),
                        [-0.014, 0.0],
                        [0.014, 0.0],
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

/// Layered bottom snowbank (`"ambient-snowbank"`) with upward frost-mist glow,
/// 9 sculpted back-to-front elliptical snowdrift mounds, and 10 settled ice-glint
/// sparkles perched along the drift crests.
#[allow(clippy::too_many_arguments)]
fn build_snowbank(
    k: &Kit,
    w: f32,
    size_scale: f32,
    intensity: f32,
    speed: f32,
    snow_progress: f32,
    parallax_x: f32,
    animate: bool,
    snow_color: rune::Color,
) -> El {
    let mut mounds: Vec<(usize, bool, f32, f32, f32)> = Vec::with_capacity(9);
    let mut max_mound_h = 4.0_f32;

    // 4 back ridge mounds (`0..4`) followed by 5 front ridge mounds (`4..9`),
    // spanning `-36.0 .. w + 36.0` with generous overlap.
    for i in 0..9 {
        let is_front = i >= 4;
        let width_frac = 0.17 + 0.11 * det01(i, 0x5B01);
        let mound_w = (w * width_frac).max(64.0);
        let mound_h = (5.0 + (15.0 + 13.0 * det01(i, 0x5B02)) * snow_progress) * size_scale;
        max_mound_h = max_mound_h.max(mound_h);

        let min_x = -36.0;
        let max_x = (w + 36.0 - mound_w).max(min_x);
        let t = if !is_front {
            (i as f32 + 0.5) / 4.0
        } else {
            (i - 4) as f32 / 4.0
        };
        let jitter = (det01(i, 0x5B03) - 0.5) * (w * 0.025);
        let x = (min_x + (max_x - min_x) * t + jitter).clamp(min_x, max_x);
        mounds.push((i, is_front, x, mound_w, mound_h));
    }

    let bank_box_h = max_mound_h + (10.0 + 14.0 * snow_progress) * size_scale;
    let mist_alpha = (0.16 * intensity * snow_progress).clamp(0.0, 0.45);

    let mut bank = el()
        .key("ambient-snowbank")
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(bank_box_h)
        .offset(parallax_x, 0.0)
        .offset_motion(Spring::new(0.34, 0.0))
        .inert()
        .a11y_hidden()
        .child(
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

    for &(i, is_front, x, mound_w, mound_h) in &mounds {
        let dome_r = mound_h * 0.85;
        let fill = if is_front {
            snow_color
                .mix(k.c.white, 0.45)
                .alpha(((0.32 + 0.24 * snow_progress) * intensity).clamp(0.05, 0.82))
        } else {
            snow_color
                .mix(k.c.bg_accent, 0.14)
                .alpha(((0.20 + 0.16 * snow_progress) * intensity).clamp(0.04, 0.65))
        };
        let mut mound = el()
            .key(format!("ambient-snow-mound-{i}"))
            .absolute(x, bank_box_h - mound_h)
            .size(mound_w, mound_h)
            .corners([dome_r, dome_r, 0.0, 0.0])
            .fill(fill)
            .a11y_hidden();
        if is_front {
            mound = mound.box_shadow(Shadow {
                x: 0.0,
                y: -2.0,
                blur: (8.0 + 10.0 * snow_progress) * size_scale,
                spread: 0.5,
                color: snow_color
                    .mix(k.c.white, 0.55)
                    .alpha(((0.18 + 0.16 * snow_progress) * intensity).clamp(0.0, 0.52)),
                inset: false,
            });
        }
        bank = bank.child(mound);
    }

    if snow_progress > 0.22 {
        for i in 0..10 {
            let &(_, _, mx, mw, mh) = &mounds[i % mounds.len()];
            let d = (2.2 + 1.2 * det01(i, 0x5B10)) * size_scale;
            let gx = (mx + mw * (0.28 + 0.44 * det01(i, 0x5B11))).clamp(6.0, (w - 6.0).max(6.0));
            let gy = bank_box_h - mh * (0.80 + 0.16 * det01(i, 0x5B12));
            let glint_color = snow_color.mix(k.c.white, 0.72);
            let glint_alpha = (0.72 * intensity * snow_progress).clamp(0.08, 0.95);
            let mut glint = el()
                .key(format!("ambient-snow-glint-{i}"))
                .absolute(gx - d * 0.5, gy - d * 0.5)
                .size(d, d)
                .radius(d * 0.5)
                .fill(glint_color.alpha(glint_alpha))
                .box_shadow(Shadow {
                    x: 0.0,
                    y: 0.0,
                    blur: d * 2.1,
                    spread: 0.3,
                    color: glint_color.alpha((glint_alpha * 0.55).clamp(0.0, 0.6)),
                    inset: false,
                })
                .a11y_hidden();
            if animate {
                glint = glint.cycle(Cycle {
                    period: (2.8 + 1.8 * det01(i, 0x5B13)) / speed,
                    phase: det01(i, 0x5B14),
                    stops: STAR_CYCLE_STOPS,
                    still: 0.68,
                    fps: 12.0,
                });
            } else {
                glint = glint.opacity(0.68).instant_changes();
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

/// Wet-glass bottom mist (`"ambient-rain-mist"`) + 6 pulsing puddle splash ovals
/// (`"ambient-rain-splash-{i}"`) along the bottom of the window.
fn build_rain_floor(
    w: f32,
    size_scale: f32,
    intensity: f32,
    speed: f32,
    animate: bool,
    colors: &[rune::Color],
) -> El {
    let mist_h = (28.0 * size_scale).clamp(18.0, 48.0);
    let base_color = colors[0];
    let mist_alpha = (0.14 * intensity).clamp(0.0, 0.36);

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
        let splash_w = (20.0 + 16.0 * det01(i, 0x2A31)) * size_scale;
        let splash_h = (4.0 + 2.0 * det01(i, 0x2A32)) * size_scale;
        let jitter = (det01(i, 0x2A36) - 0.5) * 0.08;
        let fx = (0.08 + ((i as f32 + 0.5) / 6.0) * 0.84 + jitter).clamp(0.05, 0.95);
        let x = fx * w - splash_w * 0.5;
        let bottom_offset = (5.0 + 9.0 * det01(i, 0x2A33)) * size_scale;
        let y = (mist_h - bottom_offset - splash_h * 0.5).max(0.0);
        let color = colors[i % colors.len()];
        let ring_alpha = (0.28 * intensity).clamp(0.04, 0.58);
        let fill_alpha = (0.06 * intensity).clamp(0.01, 0.20);

        let mut splash = el()
            .key(format!("ambient-rain-splash-{i}"))
            .absolute(x, y)
            .size(splash_w, splash_h)
            .radius(splash_h * 0.5)
            .border(1.0, color.alpha(ring_alpha))
            .fill(color.alpha(fill_alpha))
            .a11y_hidden();
        if animate {
            splash = splash.cycle(Cycle {
                period: (1.35 + 0.85 * det01(i, 0x2A34)) / speed,
                phase: det01(i, 0x2A35),
                stops: RAIN_SPLASH_STOPS,
                still: 0.35,
                fps: 15.0,
            });
        } else {
            splash = splash.opacity(0.35).instant_changes();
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
    cycle_stops: Option<&'static [(f32, f32)]>,
    animate: bool,
}

fn build_drifting_motes(mut root: El, spec: DriftingSpec<'_>, colors: &[rune::Color]) -> El {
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
            .clamp(1.0, 14.0);
        let t_alpha = (0.2 * depth + 0.8 * det01(i, spec.salt.wrapping_add(2))).clamp(0.0, 1.0);
        let alpha = (spec.alpha_range[0] + (spec.alpha_range[1] - spec.alpha_range[0]) * t_alpha)
            .clamp(0.0, 0.92);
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
            let mut mote = el()
                .key(key)
                .absolute(cx - d * 0.5, cy - d * 0.5)
                .size(d, d)
                .radius(d * 0.5)
                .fill(color.alpha(alpha))
                .a11y_hidden();
            if spec.glow && i % 2 == 0 {
                mote = mote.box_shadow(Shadow {
                    x: 0.0,
                    y: 0.0,
                    blur: d * 2.2,
                    spread: 0.3,
                    color: color.alpha((alpha * 0.45).clamp(0.0, 0.45)),
                    inset: false,
                });
            }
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
    colors: &[rune::Color],
) -> El {
    let (disp, vertical_primary) = seamless_displacement(w, h, raw_dir);
    let len_norm = disp[0].hypot(disp[1]).max(1e-3);
    let ux = disp[0] / len_norm;
    let uy = disp[1] / len_norm;

    let mut plane_children: [Vec<El>; 2] = [Vec::new(), Vec::new()];

    let stroke_w = (1.25 * size_scale).clamp(0.9, 2.6);
    for i in 0..count {
        let plane_idx = i % 2;
        let [fx, fy] = quasi_pos(i, 0x2A1E, 0.02, 0.02);
        let x0 = fx * w;
        let y0 = fy * h;
        let streak_len = ((13.0 + 11.0 * det01(i, 0x2A1F) + 4.0 * plane_idx as f32) * size_scale)
            .clamp(8.0, 44.0);
        let alpha = (intensity * (0.14 + 0.18 * det01(i, 0x2A20) + 0.06 * plane_idx as f32))
            .clamp(0.03, 0.55);
        let color = colors[i % colors.len()];
        let dx_seg = ux * streak_len;
        let dy_seg = uy * streak_len;
        let pad = stroke_w + 1.0;
        let box_w = dx_seg.abs() + pad * 2.0;
        let box_h = dy_seg.abs() + pad * 2.0;
        let ax = if dx_seg >= 0.0 { pad } else { pad - dx_seg };
        let ay = if dy_seg >= 0.0 { pad } else { pad - dy_seg };
        let seg_shape = Shape::new().segment(
            [ax, ay],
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
            streak_len + 8.0,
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
            (AmbientKind::Scanlines, "ambient-scanline-", 10),
            (AmbientKind::Bloom, "ambient-bloom-", 1),
            (AmbientKind::Stars, "ambient-star-", 20),
            (AmbientKind::Snow, "ambient-snow-", 16),
            (AmbientKind::Embers, "ambient-ember-", 16),
            (AmbientKind::Dust, "ambient-dust-", 16),
            (AmbientKind::Particles, "ambient-particle-", 16),
            (AmbientKind::Rain, "ambient-rain-", 28),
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
    fn snow_renders_three_planes_and_snowbank_grows_monotonically_with_progress() {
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

        // Verify upgraded physical weather floor/diffraction elements across Rain, Embers, Stars.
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

        // Verify 70s ease-out curve monotonicity from 14% fresh dusting to 100% full drift.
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

            // Activate a theme with Rain ambient effects.
            let base_pack = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID).unwrap();
            let mut manifest = base_pack.manifest.clone();
            manifest.effects = Some(sample_effects(AmbientKind::Rain));
            crate::theme::apply::activate(crate::theme::apply::AppliedTheme {
                manifest: std::sync::Arc::new(manifest),
                scheme: crate::config::Scheme::Dark,
                images: Default::default(),
                sizes: Default::default(),
                glyphs: Default::default(),
                requested: Instant::now(),
            })
            .unwrap();

            // `None` follows active theme (`Rain`).
            s.cfg.appearance.ambient_fx = None;
            assert_eq!(
                effective_ambient(&s).map(|e| e.ambient),
                Some(AmbientKind::Rain)
            );

            // `Some("snow")` overrides theme to `Snow` and enables Home composer snowcap.
            s.cfg.appearance.ambient_fx = Some("snow".into());
            assert_eq!(
                effective_ambient(&s).map(|e| e.ambient),
                Some(AmbientKind::Snow)
            );
            s.mode = crate::ui::Mode::Home;
            assert!(composer_snowcap(&s, &kit, 960.0).is_some());

            // `window_view` renders `"window-ambient"` across Home, Session, and Settings modes.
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

            // `Some("none")` explicitly turns ambient weather off even when theme declares Rain.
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
            // At t = 1.0, exactly one upstream twin lands on `(x0, y0)` inside `[0, w) × [0, h)`.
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

            // Activate a synthetic theme manifest declaring rain ambient effects.
            let base_pack = crate::theme::store::builtin(crate::theme::DEFAULT_THEME_ID).unwrap();
            let mut manifest = base_pack.manifest.clone();
            manifest.effects = Some(sample_effects(AmbientKind::Rain));
            crate::theme::apply::activate(crate::theme::apply::AppliedTheme {
                manifest: std::sync::Arc::new(manifest),
                scheme: crate::config::Scheme::Dark,
                images: Default::default(),
                sizes: Default::default(),
                glyphs: Default::default(),
                requested: std::time::Instant::now(),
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

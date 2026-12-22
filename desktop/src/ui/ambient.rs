//! Ambient Home atmosphere (`effects.ambient` / `variants.<mode>.effects.ambient`).
//!
//! Renders the eight visible theme atmosphere modes (`Scanlines`, `Bloom`,
//! `Stars`, `Snow`, `Embers`, `Dust`, `Particles`, `Rain`) inside a single
//! clipped, parallax-reactive background layer on Home.
//!
//! Power discipline:
//! * `Scanlines` is purely static (0 wakeups).
//! * Animated modes attach paced `Cycle` / `LoopSpec::slide` tracks (`15–20 Hz`)
//!   only while `look.effects` is enabled, `eff.speed > 0.0`, and the window
//!   holds focus (`window_focused()`), so idle, unfocused, reduced-motion, or
//!   effect-disabled windows stay at strictly 0 FPS.

use rune::{el, Cycle, Easing, El, LineCap, LoopSpec, Shadow, Shape, Spring};
use rune_kit::Kit;

use super::UiState;
use crate::theme::pack::{AmbientEffects, AmbientKind, EffectPaletteRole};

const BLOOM_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.65), (0.5, 1.0), (1.0, 0.65)];
const STAR_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.25), (0.5, 1.0), (1.0, 0.25)];
const EMBER_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.45), (0.5, 1.0), (1.0, 0.45)];
const PARTICLE_CYCLE_STOPS: &[(f32, f32)] = &[(0.0, 0.55), (0.5, 1.0), (1.0, 0.55)];

/// Build the Home ambient atmosphere layer for the active theme and color scheme.
pub fn view(s: &UiState, k: &Kit, stage_size: [f32; 2], parallax_offset: [f32; 2]) -> Option<El> {
    if !s.cfg.appearance.theme_effects
        || s.cfg.appearance.reduced_transparency
        || !stage_size[0].is_finite()
        || !stage_size[1].is_finite()
        || stage_size[0] <= 1.0
        || stage_size[1] <= 1.0
    {
        return None;
    }
    let eff = crate::theme::apply::ambient(s.scheme())?;
    if !eff.is_visible() {
        return None;
    }
    let animate = s.look().effects
        && eff.speed > 0.0
        && !eff.ambient.is_static()
        && crate::platform::notify::window_focused();
    build(&eff, k, stage_size, parallax_offset, animate)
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
pub(crate) fn build(
    eff: &AmbientEffects,
    k: &Kit,
    stage_size: [f32; 2],
    parallax_offset: [f32; 2],
    animate: bool,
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
    let animate = animate && !eff.ambient.is_static() && eff.speed > 0.0;

    let mut root = el()
        .key("home-ambient")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .clip_soft(0.0)
        .offset(parallax_offset[0], parallax_offset[1])
        .offset_motion(Spring::new(0.34, 0.0))
        .a11y_hidden();
    if !animate {
        root = root.instant_changes();
    }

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
                let alpha = (0.09 * intensity * (0.78 + 0.22 * det01(i, 0x5CA1))).clamp(0.0, 1.0);
                root = root.child(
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
            let peak_base = (0.22 * intensity / (orb_count as f32).sqrt()).clamp(0.0, 0.48);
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
                root = root.child(orb);
            }
        }
        AmbientKind::Stars => {
            let count = ((28.0 * density).ceil() as usize).clamp(1, 28);
            for i in 0..count {
                let fx =
                    (0.05 + ((i as f32 + 1.0) * 0.618_033_95).fract() * 0.90).clamp(0.03, 0.97);
                let fy = (0.04 + ((i as f32 + 1.0) * 0.754_877_7).fract() * 0.84).clamp(0.03, 0.93);
                let hero = i % 3 == 0;
                let d = ((if hero { 2.4 } else { 1.6 } + 2.4 * det01(i, 0x57A2)) * size_scale)
                    .clamp(1.2, 8.0);
                let x = fx * w - d * 0.5;
                let y = fy * h - d * 0.5;
                let color = colors[i % colors.len()];
                let alpha = (intensity * (0.42 + 0.48 * det01(i, 0x57A3))).clamp(0.05, 0.96);
                let mut star = el()
                    .key(format!("ambient-star-{i}"))
                    .absolute(x, y)
                    .size(d, d)
                    .radius(d * 0.5)
                    .fill(color.alpha(alpha))
                    .a11y_hidden();
                if hero {
                    star = star.box_shadow(Shadow {
                        x: 0.0,
                        y: 0.0,
                        blur: d * 3.2,
                        spread: 0.75,
                        color: color.alpha((alpha * 0.58).clamp(0.0, 0.65)),
                        inset: false,
                    });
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
                root = root.child(star);
            }
        }
        AmbientKind::Snow => {
            let count = ((20.0 * density).ceil() as usize).clamp(1, 20);
            let raw_dir = eff.direction.map_or([0.14, 1.0], |d| d.vector());
            root = build_drifting_motes(
                root,
                DriftingSpec {
                    tag: "snow",
                    salt: 0x5E01,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [11.5 / speed, 7.8 / speed],
                    size_range: [2.4 * size_scale, 6.2 * size_scale],
                    alpha_range: [0.22 * intensity, 0.54 * intensity],
                    glow: true,
                    cycle_stops: None,
                    animate,
                },
                &colors,
            );
        }
        AmbientKind::Embers => {
            let count = ((16.0 * density).ceil() as usize).clamp(1, 16);
            let raw_dir = eff.direction.map_or([0.12, -1.0], |d| d.vector());
            root = build_drifting_motes(
                root,
                DriftingSpec {
                    tag: "ember",
                    salt: 0xE3B1,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [9.5 / speed, 6.8 / speed],
                    size_range: [2.0 * size_scale, 4.6 * size_scale],
                    alpha_range: [0.26 * intensity, 0.62 * intensity],
                    glow: true,
                    cycle_stops: Some(EMBER_CYCLE_STOPS),
                    animate,
                },
                &colors,
            );
        }
        AmbientKind::Dust => {
            let count = ((16.0 * density).ceil() as usize).clamp(1, 16);
            let raw_dir = eff.direction.map_or([0.42, -0.22], |d| d.vector());
            root = build_drifting_motes(
                root,
                DriftingSpec {
                    tag: "dust",
                    salt: 0xD057,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [16.0 / speed, 12.0 / speed],
                    size_range: [1.5 * size_scale, 3.4 * size_scale],
                    alpha_range: [0.12 * intensity, 0.34 * intensity],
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
            root = build_drifting_motes(
                root,
                DriftingSpec {
                    tag: "particle",
                    salt: 0x9A27,
                    count,
                    w,
                    h,
                    raw_dir,
                    periods: [12.5 / speed, 9.0 / speed],
                    size_range: [2.2 * size_scale, 5.2 * size_scale],
                    alpha_range: [0.22 * intensity, 0.54 * intensity],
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
            root = build_rain(
                root,
                count,
                w,
                h,
                raw_dir,
                [2.4 / speed, 1.65 / speed],
                size_scale,
                intensity,
                animate,
                &colors,
            );
        }
    }

    Some(root)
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
    }
}

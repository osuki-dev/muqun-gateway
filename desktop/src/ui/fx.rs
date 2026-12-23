//! GPU effect layers through Rune's compositor hook: every `El::effect(mark)`
//! slot in the tree becomes one or more `rune-fx` layers drawn at its rect.
//!
//! The slot's mark selects the effect; the slot's `effect_data` carries the
//! colour (linear RGB) and one parameter, so the compositor needs no extra
//! per-widget state. Views emit slots only through [`UiState::fx_on`] or
//! `Look::effects`: nothing under reduce motion, reduce transparency, or when
//! `"Theme visual effects"` is disabled. [`Fx::animating`] is true only while
//! a drawn layer moves on its own, so an idle or unfocused window stays at
//! strictly 0 FPS.

#[path = "ambient.rs"]
pub mod ambient;

use rune::wgpu;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use rune::compose::{Compositor, Frame};
use rune::render::{EffectPhase, EffectSite, KIND_EFFECT};
use rune::El;
use rune_fx::{
    DitherParams, DitherPattern, ElectricParams, FillAnchor, FillInput, FireParams, FireStyle,
    FxFrame, FxLayer, FxOptions, FxRenderer, FxSlot, GlowParams, GlowStyle, HalftoneParams,
    LiquidMetalParams, MeshGradientParams, OneShots, PulseParams, PulseStyle, Rgb, Shape,
    ShimmerParams, SparkleParams, Stops, VoronoiParams,
};

use super::UiState;
use crate::theme::pack::{DesktopBorderFx, DesktopBurstFx, DesktopBusyFx};

/// A soft bloom under the slot in `data[0..3]`, intensity `data[3]`.
pub const GLOW: u32 = 1;
/// Liquid metal filling the slot, tinted toward `data[0..3]`; `data[3]` is
/// the flow (0 holds a polished, still surface that costs no frames).
pub const METAL: u32 = 3;
/// A highlight circulating around a busy composer's rounded outline.
pub const COMPOSER_RIM: u32 = 4;
/// A theme-configured border/aura shader hugging a focused composer.
pub const FOCUS_AURA: u32 = 5;
/// A calmer theme-configured border/aura shader hugging a focused split pane.
pub const TILE_AURA: u32 = 6;
/// Interactive one-shot burst around the send button on submit.
pub const SEND_BURST: u32 = 7;
/// One-shot shimmer reveal across the workspace when switching themes.
pub const THEME_REVEAL: u32 = 8;
/// Full-card interactive GPU launch sweep across the active composer on submit.
pub const COMPOSER_LAUNCH: u32 = 9;

const SEND_BURST_LIFE: f32 = 0.85;
const THEME_REVEAL_LIFE: f32 = 1.10;
const TYPING_ENERGY_LIFE: f32 = 0.38;
/// Live shader motion window after any user interaction (typing, paste, send,
/// pane focus, or settings preview); decelerates smoothly over the final 0.60s
/// and freezes in place at strictly 0 FPS (`0.0%` idle CPU/GPU).
const KINETIC_ACTIVE_LIFE: f32 = 2.40;
const KINETIC_DECEL_START: f32 = 1.80;
const MAX_CONCURRENT_SHOTS: usize = 3;

static SEND_BURST_SEQ: AtomicU32 = AtomicU32::new(0);
static THEME_REVEAL_SEQ: AtomicU32 = AtomicU32::new(0);
static TYPING_PULSE_SEQ: AtomicU32 = AtomicU32::new(0);
static KINETIC_WAKE_SEQ: AtomicU32 = AtomicU32::new(0);

/// Trigger a one-shot prompt-send burst on the next composited frame.
pub fn trigger_send_burst() {
    SEND_BURST_SEQ.fetch_add(1, Ordering::Relaxed);
    KINETIC_WAKE_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Trigger a one-shot theme-switch shimmer sweep on the next composited frame.
pub fn trigger_theme_reveal() {
    THEME_REVEAL_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Wake the focused composer shader's `2.4s` phase-continuous motion window
/// (on pane focus or VFX preset selection), settling back to 0 FPS when idle.
pub fn trigger_kinetic_wake() {
    KINETIC_WAKE_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Trigger a short (`0.38s`), zero-lock energy surge on the focused composer
/// rim in response to typing or pasting, and refresh the `2.4s` kinetic window.
pub fn trigger_typing_pulse() {
    TYPING_PULSE_SEQ.fetch_add(1, Ordering::Relaxed);
    KINETIC_WAKE_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Pinned effect overlay slot for [`SEND_BURST`].
pub fn send_burst_slot(key: &str, radius: f32, color: rune::Color) -> El {
    rune::el()
        .key(key.to_string())
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .radius(radius)
        .effect(SEND_BURST)
        .effect_bleed(42.0)
        .effect_data(data(color, 1.0))
        .a11y_hidden()
}

/// Pinned full-card effect overlay slot for [`COMPOSER_LAUNCH`].
/// Emits zero GPU layers while idle so mounting it costs 0 FPS and 0 passes.
pub fn composer_launch_slot(key: &str, radius: f32, color: rune::Color) -> El {
    rune::el()
        .key(key.to_string())
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .radius(radius)
        .effect(COMPOSER_LAUNCH)
        .effect_bleed(28.0)
        .effect_data(data(color, 1.0))
        .inert()
        .a11y_hidden()
}

/// Pinned effect overlay slot for [`THEME_REVEAL`].
pub fn theme_reveal_slot(color: rune::Color) -> El {
    rune::el()
        .key("theme-reveal")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .effect(THEME_REVEAL)
        .effect_data(data(color, 1.0))
        .a11y_hidden()
}

impl UiState {
    /// Whether views may emit GPU effect slots this frame.
    pub fn fx_on(&self) -> bool {
        self.cfg.appearance.theme_effects
            && !self.cfg.appearance.reduced_motion
            && !self.cfg.appearance.reduced_transparency
            && fx_enabled()
    }
}

/// GPU effects stay on unless `MUQUN_FX=0` (a diagnostic switch) or the
/// GPU refused an allocation ([`gpu_lost`]).
pub fn fx_enabled() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| std::env::var("MUQUN_FX").map_or(true, |v| v != "0")) && !gpu_lost()
}

/// Set once the GPU reported an error (out of memory, most likely): effects
/// and glass go dark and stay dark for the process, so the window keeps
/// drawing with less instead of panicking.
static GPU_LOST: AtomicBool = AtomicBool::new(false);
static GPU_ERRORS: AtomicU32 = AtomicU32::new(0);

pub fn gpu_lost() -> bool {
    GPU_LOST.load(Ordering::Relaxed)
}

/// The window's target size in device pixels, as the last frame saw it
/// (0 before the first frame). The materials size their budget by it.
static VIEWPORT: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

pub fn viewport_pixels() -> f32 {
    VIEWPORT[0].load(Ordering::Relaxed) as f32 * VIEWPORT[1].load(Ordering::Relaxed) as f32
}

/// wgpu's default uncaptured-error handler panics ("Handling wgpu errors as
/// fatal by default"). Installed once per device: an error is logged (the
/// first few in full, then one line per hundred) and downgrades the look.
fn install_error_handler(device: &wgpu::Device) {
    device.on_uncaptured_error(Arc::new(|error: wgpu::Error| {
        let n = GPU_ERRORS.fetch_add(1, Ordering::Relaxed);
        let first = !GPU_LOST.swap(true, Ordering::Relaxed);
        let kind = match &error {
            wgpu::Error::OutOfMemory { .. } => "out of memory",
            wgpu::Error::Validation { .. } => "validation",
            wgpu::Error::Internal { .. } => "internal",
        };
        if first {
            tracing::error!(
                %error,
                "GPU {kind} error; effects and glass are off for this run"
            );
        } else if n < 5 || n.is_multiple_of(100) {
            tracing::warn!(n, "GPU {kind} error (continuing): {error}");
        }
    }));
}

/// Pack a kit colour and a parameter into a slot's payload.
pub fn data(color: rune::Color, param: f32) -> [f32; 4] {
    [color.r, color.g, color.b, param]
}

/// A liquid-metal slab of `size`, tinted toward `color`, flowing at `flow`.
pub fn metal(key: &str, size: f32, radius: f32, color: rune::Color, flow: f32) -> El {
    rune::el()
        .key(key.to_string())
        .size(size, size)
        .radius(radius)
        .effect(METAL)
        .effect_data(data(color, flow))
        .a11y_hidden()
}

fn to_rgb(d: [f32; 4]) -> Rgb {
    Rgb([
        d[0].clamp(0.0, 1.0),
        d[1].clamp(0.0, 1.0),
        d[2].clamp(0.0, 1.0),
    ])
}

fn color_to_rgb(c: rune::Color) -> Rgb {
    Rgb([
        c.r.clamp(0.0, 1.0),
        c.g.clamp(0.0, 1.0),
        c.b.clamp(0.0, 1.0),
    ])
}

fn aura_triad(d: [f32; 4], dark: bool) -> [Rgb; 3] {
    let base = rune::Color {
        r: d[0].clamp(0.0, 1.0),
        g: d[1].clamp(0.0, 1.0),
        b: d[2].clamp(0.0, 1.0),
        a: 1.0,
    };
    let [c0, c1, c2] = crate::theme::look::companion_highlight_colors(base, dark);
    [color_to_rgb(c0), color_to_rgb(c1), color_to_rgb(c2)]
}

/// Derives high-dynamic-range material stops from `d[0..3]` so structured border
/// shaders (`Metal`, `Neon`, `Mesh`, `Halftone`, `Dither`, `Aura`) each have true
/// dark-to-incandescent contrast and distinct analogous spectrum stops while
/// preserving monochrome neutrality when the theme accent is achromatic.
fn border_material_palette(d: [f32; 4], dark: bool) -> (Rgb, Rgb, Rgb, Rgb, Rgb) {
    let [c0, _, _] = aura_triad(d, dark);
    let base_col = rune::Color {
        r: c0.0[0],
        g: c0.0[1],
        b: c0.0[2],
        a: 1.0,
    };
    let [l, a, b, _] = base_col.to_oklab();
    let rotate = |dl: f32, rad: f32, chroma_boost: f32| -> Rgb {
        let (s, c) = rad.sin_cos();
        let ra = (a * c - b * s) * chroma_boost;
        let rb = (a * s + b * c) * chroma_boost;
        color_to_rgb(rune::Color::from_oklab([
            (l + dl).clamp(0.24, 0.90),
            ra,
            rb,
            1.0,
        ]))
    };
    let chroma = (a * a + b * b).sqrt();
    let hot_core = if chroma < 0.015 {
        let h = (0.86 + 0.14 * c0.0[0]).clamp(0.0, 1.0);
        Rgb([h, h, h])
    } else {
        Rgb([
            (0.86 + 0.14 * c0.0[0]).clamp(0.0, 1.0),
            (0.87 + 0.13 * c0.0[1]).clamp(0.0, 1.0),
            (0.89 + 0.11 * c0.0[2]).clamp(0.0, 1.0),
        ])
    };
    let deep_void = if dark {
        Rgb([
            0.012 + 0.045 * c0.0[0],
            0.015 + 0.045 * c0.0[1],
            0.022 + 0.045 * c0.0[2],
        ])
    } else {
        Rgb([
            0.10 + 0.16 * c0.0[0],
            0.11 + 0.16 * c0.0[1],
            0.14 + 0.16 * c0.0[2],
        ])
    };
    // Anime light-cyberpunk spectrum companions: neon sakura-magenta & electric cyber-cyan
    // (rotations of zero chroma keep R == G == B on neutral themes).
    let warm_analog = rotate(0.08, 0.95, 1.28);
    let cool_analog = rotate(0.05, -1.12, 1.30);
    (c0, hot_core, deep_void, warm_analog, cool_analog)
}

#[cfg(test)]
pub(crate) fn border_layers(
    kind: u32,
    style: DesktopBorderFx,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
) -> Vec<FxLayer> {
    let mut out = Vec::new();
    emit_border_layers(
        kind,
        style,
        d,
        shape,
        t,
        active_motion,
        dark,
        false,
        0.0,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_border_layers(
    kind: u32,
    style: DesktopBorderFx,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
    busy: bool,
    typing_boost: f32,
    out: &mut Vec<FxLayer>,
) {
    let (c0, hot_core, deep_void, sakura_pink, cyber_cyan) = border_material_palette(d, dark);
    let is_tile = kind == TILE_AURA;
    let boost = if !is_tile && active_motion && typing_boost.is_finite() {
        typing_boost.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let strength = d[3].clamp(0.0, if is_tile { 1.0 } else { 1.2 });
    let border_w = if is_tile { 1.45 } else { 2.1 };
    let busy_motion = busy && active_motion;
    let busy_boost = (if busy { 1.15 } else { 1.0 }) * (1.0 + 0.25 * boost);
    let alpha = (strength
        * busy_boost
        * if is_tile {
            if dark {
                0.76
            } else {
                0.62
            }
        } else if dark {
            0.95
        } else {
            0.88
        })
    .clamp(0.0, 1.0);

    let finish = |fx: rune_fx::Fx, force_over: bool| -> FxLayer {
        let layer = fx.on(shape).at(t).reduced(!active_motion);
        if force_over {
            layer.over()
        } else {
            layer
        }
    };

    match style {
        DesktopBorderFx::Aura => {
            // Light-cyberpunk 3-hue flowing prism (`c0` + `sakura_pink` + `cyber_cyan`).
            out.push(finish(
                rune_fx::Fx::glow(GlowParams {
                    style: GlowStyle::Aura,
                    color: c0,
                    core: sakura_pink,
                    third: cyber_cyan,
                    radius: if is_tile {
                        3.6
                    } else {
                        (if busy { 6.2 } else { 5.4 }) + 1.3 * boost
                    },
                    rim_width: if is_tile {
                        0.56
                    } else {
                        (if busy { 0.88 } else { 0.76 }) + 0.16 * boost
                    },
                    intensity: strength
                        * busy_boost
                        * if is_tile {
                            if dark {
                                0.64
                            } else {
                                0.48
                            }
                        } else if dark {
                            0.88
                        } else {
                            0.70
                        },
                    inner: if is_tile { 0.88 } else { 0.34 + 0.14 * boost },
                    occlusion: 0.14,
                    breathe: if !is_tile && busy_motion { 0.22 } else { 0.0 },
                    breathe_period: 2.2,
                    aura_speed: if !is_tile && (busy_motion || boost > 0.0) {
                        0.40 + 0.42 * boost
                    } else {
                        0.0
                    },
                    hot: ((if busy { 0.92 } else { 0.84 }) + 0.12 * boost).min(1.0),
                    reach: 2.05,
                    ..Default::default()
                }),
                true,
            ));
        }
        DesktopBorderFx::Neon => {
            // Razor-sharp white-hot laser filament with concentrated dual-sided neon bloom.
            out.push(finish(
                rune_fx::Fx::glow(GlowParams {
                    style: GlowStyle::Neon,
                    color: c0,
                    core: hot_core,
                    third: sakura_pink,
                    radius: if is_tile {
                        3.3
                    } else {
                        (if busy { 4.6 } else { 3.8 }) + 1.3 * boost
                    },
                    rim_width: if is_tile {
                        0.52
                    } else {
                        (if busy { 0.64 } else { 0.56 }) + 0.18 * boost
                    },
                    intensity: strength
                        * busy_boost
                        * if is_tile {
                            if dark {
                                0.68
                            } else {
                                0.54
                            }
                        } else if dark {
                            0.98
                        } else {
                            0.80
                        },
                    inner: if is_tile { 0.88 } else { 0.36 + 0.14 * boost },
                    occlusion: 0.12,
                    hot: 0.97,
                    reach: 2.05,
                    breathe: if busy_motion { 0.20 } else { 0.0 },
                    breathe_period: 2.0,
                    aura_speed: if busy_motion { 0.28 } else { 0.0 },
                    ..Default::default()
                }),
                true,
            ));
        }
        DesktopBorderFx::Electric => {
            let base_charged = ElectricParams::charged();
            // On `is_tile`, `gap = -0.85` tucks the entire bolt filament and inner halo
            // cleanly inside `body.clip_corners(tile_radii)` with no outer outline needed.
            let (amplitude, core_width, glow, forks, fork_len, gap, tile_scale) = if is_tile {
                (0.62, 0.42, 2.7, 0.16, 10.0, -0.85, 0.78)
            } else {
                (
                    base_charged.amplitude * (1.0 + 0.42 * boost),
                    base_charged.core_width + 0.12 * boost,
                    base_charged.glow + 1.4 * boost,
                    (base_charged.forks + 0.30 * boost).min(0.85),
                    base_charged.fork_len + 4.0 * boost,
                    base_charged.gap,
                    1.0,
                )
            };
            out.push(finish(
                rune_fx::Fx::electric(ElectricParams {
                    color: c0,
                    core: hot_core,
                    cool: cyber_cyan,
                    amplitude,
                    core_width,
                    glow,
                    forks,
                    fork_len,
                    gap,
                    speed: if busy_motion {
                        2.5 + 1.5 * boost
                    } else if active_motion {
                        1.8 + 1.6 * boost
                    } else {
                        0.0
                    },
                    occlusion: 0.14,
                    intensity: strength * busy_boost * tile_scale * if dark { 0.80 } else { 0.62 },
                    ..base_charged
                }),
                true,
            ));
        }
        DesktopBorderFx::Plasma => {
            // Ridged swirling plasma filaments (`embers: 0` avoids particle-loop quad bloat).
            let (height, scale, sides, base_glow, tile_scale) = if is_tile {
                (10.5, 14.0, 0.52, 0.76, 0.74)
            } else {
                (14.5 + 4.5 * boost, 12.5, 0.58, 0.56 + 0.20 * boost, 1.0)
            };
            out.push(finish(
                rune_fx::Fx::fire(FireParams {
                    style: FireStyle::Border,
                    low: cyber_cyan,
                    mid: c0,
                    hot: hot_core,
                    height,
                    scale,
                    speed: if busy_motion {
                        1.65 + 0.85 * boost
                    } else if active_motion {
                        1.15 + 1.05 * boost
                    } else {
                        0.0
                    },
                    embers: 0,
                    warp: 1.05 + 0.35 * boost,
                    sides,
                    base_glow,
                    swirl: 1.05 + 0.45 * boost,
                    occlusion: 0.14,
                    intensity: strength * busy_boost * tile_scale * if dark { 0.94 } else { 0.76 },
                    ..FireParams::plasma()
                }),
                true,
            ));
        }
        DesktopBorderFx::Holo | DesktopBorderFx::LiquidMetal => {
            // SSR Anime Holographic Prism Foil:
            // 1) Pastel-neon cyan/sakura/accent prism aura sheath,
            // 2) 96%-iridescence specular holographic foil tube,
            // 3) Diagonal holographic laser sheen across the composer.
            out.push(finish(
                rune_fx::Fx::glow(GlowParams {
                    style: GlowStyle::Aura,
                    color: cyber_cyan,
                    core: sakura_pink,
                    third: c0,
                    radius: if is_tile { 3.5 } else { 5.6 + 1.3 * boost },
                    rim_width: if is_tile { 0.50 } else { 0.68 + 0.14 * boost },
                    intensity: strength
                        * busy_boost
                        * if is_tile {
                            if dark {
                                0.52
                            } else {
                                0.40
                            }
                        } else if dark {
                            0.84
                        } else {
                            0.66
                        },
                    inner: if is_tile { 0.88 } else { 0.38 },
                    occlusion: 0.12,
                    aura_speed: if !is_tile && active_motion {
                        0.52 + 0.42 * boost
                    } else {
                        0.0
                    },
                    hot: 0.94,
                    reach: 2.05,
                    ..Default::default()
                }),
                true,
            ));
            let tint = Rgb([
                0.62 + 0.30 * cyber_cyan.0[0],
                0.64 + 0.28 * sakura_pink.0[1],
                0.70 + 0.24 * c0.0[2],
            ]);
            out.push(finish(
                rune_fx::Fx::fill(
                    LiquidMetalParams {
                        tint,
                        light: hot_core,
                        flow: if active_motion {
                            0.84 + 0.36 * boost
                        } else {
                            0.0
                        },
                        speed: if active_motion {
                            0.48 + 0.44 * boost
                        } else {
                            0.0
                        },
                        scale: 30.0,
                        bevel: border_w,
                        dome: 0.92,
                        iridescence: 0.96,
                        contrast: 1.82,
                        ..LiquidMetalParams::chrome()
                    }
                    .anchor(FillAnchor::Element)
                    .border(border_w)
                    .intensity((alpha * 0.92).clamp(0.0, 1.0)),
                ),
                true,
            ));
            if !is_tile && active_motion {
                out.push(finish(
                    rune_fx::Fx::shimmer(ShimmerParams {
                        color: hot_core,
                        base: sakura_pink,
                        base_alpha: 0.0,
                        period: 2.2,
                        band: 44.0,
                        angle: 0.46,
                        intensity: strength
                            * (if dark { 0.13 } else { 0.09 })
                            * (1.0 + 0.65 * boost),
                        pause: 0.28,
                        feather: 14.0,
                        ..Default::default()
                    }),
                    true,
                ));
            }
        }
        DesktopBorderFx::Starlight => {
            // Anime Magical-Tech Starfield Barrier:
            // 1) Crisp dual-hue sakura/cyan luminous barrier filament,
            // 2) 12 razor-sharp concave 4-point anime needle stars twinkling along the composer rim.
            out.push(finish(
                rune_fx::Fx::glow(GlowParams {
                    style: GlowStyle::Aura,
                    color: sakura_pink,
                    core: hot_core,
                    third: cyber_cyan,
                    radius: if is_tile { 3.4 } else { 5.2 + 1.2 * boost },
                    rim_width: if is_tile { 0.50 } else { 0.62 + 0.14 * boost },
                    intensity: strength
                        * busy_boost
                        * if is_tile {
                            if dark {
                                0.64
                            } else {
                                0.50
                            }
                        } else if dark {
                            0.90
                        } else {
                            0.72
                        },
                    inner: if is_tile { 0.88 } else { 0.36 },
                    occlusion: 0.12,
                    aura_speed: if !is_tile && active_motion {
                        0.38 + 0.40 * boost
                    } else {
                        0.0
                    },
                    hot: 0.96,
                    reach: 2.05,
                    ..Default::default()
                }),
                true,
            ));
            if !is_tile && active_motion {
                out.push(finish(
                    rune_fx::Fx::sparkles(SparkleParams {
                        color: hot_core,
                        count: 12,
                        life: 1.15,
                        size: 6.4 + 1.6 * boost,
                        margin: 5.0,
                        intensity: strength * busy_boost * if dark { 1.08 } else { 0.86 },
                        burst: None,
                    }),
                    true,
                ));
            }
        }
        DesktopBorderFx::Pulse => {
            // Arknights / Light-Cyberpunk Tactical HUD Sonar Lock-On:
            // 1) Cyber-cyan white-hot tactical lock-on laser rim,
            // 2) Dual zero-sample analytic HUD sonar scan rings radiating from the composer.
            out.push(finish(
                rune_fx::Fx::glow(GlowParams {
                    style: GlowStyle::Neon,
                    color: cyber_cyan,
                    core: hot_core,
                    third: c0,
                    radius: if is_tile { 3.2 } else { 3.8 + 1.1 * boost },
                    rim_width: if is_tile { 0.50 } else { 0.54 + 0.12 * boost },
                    intensity: strength
                        * busy_boost
                        * if is_tile {
                            if dark {
                                0.68
                            } else {
                                0.54
                            }
                        } else if dark {
                            0.96
                        } else {
                            0.78
                        },
                    inner: if is_tile { 0.88 } else { 0.42 },
                    occlusion: 0.12,
                    hot: 0.98,
                    reach: 2.05,
                    ..Default::default()
                }),
                true,
            ));
            if !is_tile && active_motion {
                out.push(finish(
                    rune_fx::Fx::pulse(PulseParams {
                        style: PulseStyle::Radar,
                        color: c0,
                        core: cyber_cyan,
                        count: 2,
                        period: 1.65,
                        reach: 15.0 + 5.5 * boost,
                        width: 1.35,
                        intensity: strength * busy_boost * if dark { 0.78 } else { 0.60 },
                        occlusion: 0.10,
                        ..Default::default()
                    }),
                    false,
                ));
            }
        }
        DesktopBorderFx::Crystal => {
            // Evangelion AT-Field / Cyber Energy Crystal Lattice:
            // 1) Luminous outer cyber-neon energy shield bloom,
            // 2) White-hot neon-seamed Voronoi polygon energy cells.
            out.push(finish(
                rune_fx::Fx::glow(GlowParams {
                    style: GlowStyle::Neon,
                    color: c0,
                    core: cyber_cyan,
                    third: sakura_pink,
                    radius: if is_tile { 3.0 } else { 4.8 + 1.2 * boost },
                    rim_width: 0.46,
                    intensity: strength
                        * busy_boost
                        * if is_tile {
                            if dark {
                                0.48
                            } else {
                                0.36
                            }
                        } else if dark {
                            0.74
                        } else {
                            0.58
                        },
                    inner: if is_tile { 0.84 } else { 0.30 },
                    occlusion: 0.12,
                    hot: 0.92,
                    reach: 2.05,
                    ..Default::default()
                }),
                true,
            ));
            out.push(finish(
                rune_fx::Fx::fill(
                    VoronoiParams {
                        colors: Stops::new(&[deep_void, cyber_cyan, c0, sakura_pink]),
                        edge_color: hot_core,
                        scale: if is_tile { 12.0 } else { 14.0 },
                        speed: if !is_tile && active_motion {
                            0.38 + 0.46 * boost
                        } else {
                            0.0
                        },
                        edge: if is_tile { 0.95 } else { 1.15 },
                        depth: 0.82,
                    }
                    .border(if is_tile { 1.85 } else { 2.8 })
                    .intensity(alpha),
                ),
                true,
            ));
        }
        DesktopBorderFx::Dither => {
            let mid_dark = Rgb([
                deep_void.0[0] * 0.55 + cyber_cyan.0[0] * 0.45,
                deep_void.0[1] * 0.55 + cyber_cyan.0[1] * 0.45,
                deep_void.0[2] * 0.55 + cyber_cyan.0[2] * 0.45,
            ]);
            out.push(finish(
                rune_fx::Fx::fill(
                    DitherParams {
                        pattern: DitherPattern::Bayer4,
                        input: if busy_motion {
                            FillInput::Noise
                        } else {
                            FillInput::Linear
                        },
                        pixel: if is_tile { 1.25 } else { 1.5 },
                        angle: -0.55 + 0.42 * boost,
                        scale: 44.0,
                        bias: 0.16 * boost,
                        contrast: 1.60,
                        colors: Stops::new(&[deep_void, mid_dark, c0, hot_core]),
                        speed: if busy_motion { 0.38 } else { 0.0 },
                    }
                    .border(if is_tile { 1.65 } else { border_w + 0.6 })
                    .intensity(alpha),
                ),
                true,
            ));
        }
        DesktopBorderFx::Halftone => {
            let dot_ink = Rgb([
                c0.0[0] * 0.58 + hot_core.0[0] * 0.42,
                c0.0[1] * 0.58 + hot_core.0[1] * 0.42,
                c0.0[2] * 0.58 + hot_core.0[2] * 0.42,
            ]);
            out.push(finish(
                rune_fx::Fx::fill(
                    HalftoneParams {
                        input: if busy_motion {
                            FillInput::Noise
                        } else {
                            FillInput::Linear
                        },
                        ink: dot_ink,
                        base: deep_void,
                        cell: if is_tile { 2.0 } else { 2.5 },
                        angle: 0.785,
                        ramp_angle: 0.45 + 0.45 * boost,
                        scale: 48.0,
                        contrast: 1.75,
                        bias: 0.08 + 0.15 * boost,
                        speed: if busy_motion { 0.38 } else { 0.0 },
                    }
                    .border(if is_tile { 1.75 } else { border_w + 0.8 })
                    .intensity(alpha),
                ),
                true,
            ));
        }
        DesktopBorderFx::MeshGradient => {
            out.push(finish(
                rune_fx::Fx::fill(
                    MeshGradientParams {
                        colors: Stops::new(&[deep_void, c0, hot_core, cyber_cyan, sakura_pink]),
                        drift: 0.24,
                        sharpness: 2.6,
                        warp: (0.65 + 0.20 * boost).min(1.0),
                        speed: if busy_motion {
                            0.56 + 0.40 * boost
                        } else if active_motion {
                            0.34 + 0.46 * boost
                        } else {
                            0.0
                        },
                        ..Default::default()
                    }
                    .border(border_w + 0.2)
                    .intensity(alpha),
                ),
                true,
            ));
        }
    }
}

pub(crate) fn busy_layer(
    style: DesktopBusyFx,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
) -> FxLayer {
    let [c0, c1, c2] = aura_triad(d, dark);
    let strength = d[3].clamp(0.0, 1.2);

    // Every busy composer shader must light ONLY the perimeter rim and outer
    // halo (`inner <= 0.04` or `.border(2.2)`), never smearing across the
    // interior text field (`Message...`).
    let (fx, force_over) = match style {
        DesktopBusyFx::Aura => (
            rune_fx::Fx::glow(GlowParams {
                style: GlowStyle::Aura,
                color: c0,
                core: c1,
                third: c2,
                radius: 12.0,
                rim_width: 0.95,
                intensity: strength * if dark { 0.68 } else { 0.52 },
                inner: 0.04,
                occlusion: 0.14,
                breathe: 0.0,
                aura_speed: 0.0,
                hot: 0.60,
                reach: 2.2,
                ..Default::default()
            }),
            false,
        ),
        DesktopBusyFx::Aurora => (
            rune_fx::Fx::glow(GlowParams {
                style: GlowStyle::Aura,
                color: c0,
                core: c1,
                third: c2,
                radius: 13.5,
                rim_width: 1.15,
                intensity: strength * if dark { 0.86 } else { 0.64 },
                inner: 0.04,
                occlusion: 0.14,
                breathe: if active_motion { 0.26 } else { 0.0 },
                breathe_period: 2.3,
                aura_speed: if active_motion { 0.34 } else { 0.0 },
                hot: 0.78,
                reach: 2.35,
                ..Default::default()
            }),
            false,
        ),
        DesktopBusyFx::Plasma => (
            rune_fx::Fx::fire(FireParams {
                style: FireStyle::Border,
                low: c2,
                mid: c0,
                hot: c1,
                height: 14.0,
                scale: 15.0,
                speed: if active_motion { 0.95 } else { 0.0 },
                intensity: strength * if dark { 0.82 } else { 0.60 },
                sides: 0.48,
                base_glow: 0.42,
                occlusion: 0.15,
                swirl: 0.85,
                ..FireParams::plasma()
            }),
            false,
        ),
        DesktopBusyFx::Pulse => (
            rune_fx::Fx::pulse(PulseParams {
                style: PulseStyle::Breathe,
                color: c0,
                core: c1,
                period: 2.1,
                reach: 13.0,
                intensity: strength * if dark { 0.70 } else { 0.52 },
                occlusion: 0.14,
                ..Default::default()
            }),
            false,
        ),
        DesktopBusyFx::Shimmer => {
            let tint = Rgb([
                0.42 + 0.58 * c0.0[0],
                0.42 + 0.58 * c0.0[1],
                0.42 + 0.58 * c0.0[2],
            ]);
            let light = Rgb([
                0.55 + 0.45 * c1.0[0],
                0.55 + 0.45 * c1.0[1],
                0.55 + 0.45 * c1.0[2],
            ]);
            (
                rune_fx::Fx::fill(
                    LiquidMetalParams {
                        tint,
                        light,
                        flow: if active_motion { 0.68 } else { 0.0 },
                        speed: if active_motion { 0.44 } else { 0.0 },
                        scale: 48.0,
                        bevel: 6.5,
                        dome: 0.58,
                        iridescence: 0.40,
                        contrast: 1.25,
                        ..LiquidMetalParams::chrome()
                    }
                    .anchor(FillAnchor::Element)
                    .border(2.2)
                    .intensity(if dark { 0.88 } else { 0.74 }),
                ),
                true,
            )
        }
    };

    let layer = fx.on(shape).at(t).reduced(!active_motion);
    if force_over {
        layer.over()
    } else {
        layer
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_static_layers(
    kind: u32,
    border_override: Option<DesktopBorderFx>,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
    typing_boost: f32,
    out: &mut Vec<FxLayer>,
) {
    match kind {
        GLOW => out.push(
            rune_fx::Fx::glow(GlowParams {
                style: GlowStyle::Soft,
                color: to_rgb(d),
                core: to_rgb(d),
                intensity: d[3].clamp(0.0, 2.0),
                radius: 26.0,
                reach: 3.0,
                occlusion: 0.1,
                ..Default::default()
            })
            .on(shape)
            .at(t)
            .reduced(!active_motion),
        ),
        COMPOSER_RIM => {
            if let Some(style) = border_override {
                emit_border_layers(
                    FOCUS_AURA,
                    style,
                    d,
                    shape,
                    t,
                    active_motion,
                    dark,
                    true,
                    typing_boost,
                    out,
                );
                return;
            }
            let theme_block = crate::theme::apply::desktop();
            if let Some(busy_style) = theme_block.as_ref().and_then(|b| b.busy_fx) {
                out.push(busy_layer(busy_style, d, shape, t, active_motion, dark));
                return;
            }
            if let Some(border_style) = theme_block.as_ref().and_then(|b| b.border_fx) {
                emit_border_layers(
                    FOCUS_AURA,
                    border_style,
                    d,
                    shape,
                    t,
                    active_motion,
                    dark,
                    true,
                    typing_boost,
                    out,
                );
                return;
            }
            let style = if active_motion {
                DesktopBusyFx::Aurora
            } else {
                DesktopBusyFx::Aura
            };
            out.push(busy_layer(style, d, shape, t, active_motion, dark));
        }
        FOCUS_AURA | TILE_AURA => {
            let style = border_override
                .or_else(|| crate::theme::apply::desktop().and_then(|b| b.border_fx))
                .unwrap_or(DesktopBorderFx::Aura);
            emit_border_layers(
                kind,
                style,
                d,
                shape,
                t,
                active_motion,
                dark,
                false,
                typing_boost,
                out,
            );
        }
        METAL => {
            let tint = to_rgb(d);
            let light = Rgb([
                0.55 + 0.45 * tint.0[0],
                0.55 + 0.45 * tint.0[1],
                0.55 + 0.45 * tint.0[2],
            ]);
            let flow = if active_motion { d[3].max(0.0) } else { 0.0 };
            out.push(
                rune_fx::Fx::fill(
                    LiquidMetalParams {
                        tint: Rgb([
                            0.45 + 0.55 * tint.0[0],
                            0.45 + 0.55 * tint.0[1],
                            0.45 + 0.55 * tint.0[2],
                        ]),
                        light,
                        flow,
                        speed: if flow > 0.0 { 0.3 } else { 0.0 },
                        scale: 60.0,
                        bevel: 8.0,
                        dome: 0.6,
                        iridescence: 0.2,
                        contrast: 1.1,
                        ..LiquidMetalParams::chrome()
                    }
                    .anchor(FillAnchor::Element),
                )
                .on(shape)
                .at(t)
                .reduced(!active_motion),
            );
        }
        _ => {}
    }
}

/// Bounded one-shot effect pools and phase-continuous kinetic clock for
/// interactive prompt-send bursts, keystroke-reactive composer energy, and
/// zero-CPU idle sleep (`0 FPS` after 2.4s of inactivity).
#[derive(Debug)]
pub(crate) struct OneShotState {
    send_bursts: OneShots<()>,
    theme_reveals: OneShots<()>,
    seen_send_burst: u32,
    seen_theme_reveal: u32,
    seen_typing_pulse: u32,
    seen_kinetic_wake: u32,
    last_typing_t: Option<f32>,
    last_kinetic_t: Option<f32>,
    last_frame_t: Option<f32>,
    phase_t: f32,
}

impl Default for OneShotState {
    fn default() -> Self {
        Self::new()
    }
}

impl OneShotState {
    pub(crate) fn new() -> Self {
        Self {
            send_bursts: OneShots::new(MAX_CONCURRENT_SHOTS),
            theme_reveals: OneShots::new(MAX_CONCURRENT_SHOTS),
            seen_send_burst: SEND_BURST_SEQ.load(Ordering::Relaxed),
            seen_theme_reveal: THEME_REVEAL_SEQ.load(Ordering::Relaxed),
            seen_typing_pulse: TYPING_PULSE_SEQ.load(Ordering::Relaxed),
            seen_kinetic_wake: KINETIC_WAKE_SEQ.load(Ordering::Relaxed),
            last_typing_t: None,
            last_kinetic_t: None,
            last_frame_t: None,
            phase_t: 2.37,
        }
    }

    /// Latch pending atomic trigger sequence numbers at clock `t`, advance the
    /// phase-continuous shader clock during the `2.4s` kinetic window, and prune
    /// expired shots.
    pub(crate) fn sync(&mut self, t: f32, can_spawn: bool) {
        let dt = match self.last_frame_t {
            Some(prev) if t.is_finite() && prev.is_finite() && t > prev => (t - prev).min(0.05),
            _ => 0.0,
        };
        if t.is_finite() {
            self.last_frame_t = Some(t);
        }
        let cur_send = SEND_BURST_SEQ.load(Ordering::Relaxed);
        let cur_reveal = THEME_REVEAL_SEQ.load(Ordering::Relaxed);
        let cur_typing = TYPING_PULSE_SEQ.load(Ordering::Relaxed);
        let cur_kinetic = KINETIC_WAKE_SEQ.load(Ordering::Relaxed);
        if !can_spawn {
            self.seen_send_burst = cur_send;
            self.seen_theme_reveal = cur_reveal;
            self.seen_typing_pulse = cur_typing;
            self.seen_kinetic_wake = cur_kinetic;
            self.send_bursts.clear();
            self.theme_reveals.clear();
            self.last_typing_t = None;
            self.last_kinetic_t = None;
            return;
        }
        if cur_send != self.seen_send_burst {
            self.seen_send_burst = cur_send;
            self.send_bursts.trigger(t, ());
        }
        if cur_reveal != self.seen_theme_reveal {
            self.seen_theme_reveal = cur_reveal;
            self.theme_reveals.trigger(t, ());
        }
        if cur_typing != self.seen_typing_pulse {
            self.seen_typing_pulse = cur_typing;
            self.last_typing_t = Some(t);
            self.last_kinetic_t = Some(t);
        }
        if cur_kinetic != self.seen_kinetic_wake {
            self.seen_kinetic_wake = cur_kinetic;
            self.last_kinetic_t = Some(t);
        }
        let rate = self.kinetic_rate(t);
        if rate > 0.0 {
            self.phase_t += dt * rate;
        }
        self.prune(t);
    }

    pub(crate) fn prune(&mut self, t: f32) {
        self.send_bursts.prune(t, SEND_BURST_LIFE);
        self.theme_reveals.prune(t, THEME_REVEAL_LIFE);
        if self
            .last_typing_t
            .is_some_and(|t0| !t.is_finite() || t < t0 || t - t0 >= TYPING_ENERGY_LIFE)
        {
            self.last_typing_t = None;
        }
        if self
            .last_kinetic_t
            .is_some_and(|t0| !t.is_finite() || t < t0 || t - t0 >= KINETIC_ACTIVE_LIFE)
        {
            self.last_kinetic_t = None;
        }
    }

    /// Quadratic ease-out typing surge (`1.0 -> 0.0` over `0.38s`), or `0.0` at rest.
    pub(crate) fn typing_boost(&self, t: f32) -> f32 {
        let Some(t0) = self.last_typing_t else {
            return 0.0;
        };
        if !t.is_finite() || t < t0 {
            return 0.0;
        }
        let age = t - t0;
        if age >= TYPING_ENERGY_LIFE {
            return 0.0;
        }
        let u = 1.0 - age / TYPING_ENERGY_LIFE;
        u * u
    }

    #[cfg(test)]
    pub(crate) fn typing_active(&self, t: f32) -> bool {
        self.typing_boost(t) > 0.0
    }

    /// Smooth phase velocity (`1.0` for `0..1.8s`, half-cosine deceleration to `0.0`
    /// over `1.8..2.4s`, then strictly `0.0` at rest so the shader freezes without pop).
    pub(crate) fn kinetic_rate(&self, t: f32) -> f32 {
        let Some(t0) = self.last_kinetic_t else {
            return 0.0;
        };
        if !t.is_finite() || t < t0 {
            return 0.0;
        }
        let age = t - t0;
        if age >= KINETIC_ACTIVE_LIFE {
            return 0.0;
        }
        if age <= KINETIC_DECEL_START {
            return 1.0;
        }
        let u = ((age - KINETIC_DECEL_START) / (KINETIC_ACTIVE_LIFE - KINETIC_DECEL_START))
            .clamp(0.0, 1.0);
        0.5 + 0.5 * (std::f32::consts::PI * u).cos()
    }

    pub(crate) fn kinetic_active(&self, t: f32) -> bool {
        self.kinetic_rate(t) > 0.0
    }

    pub(crate) fn phase_clock(&self) -> f32 {
        self.phase_t
    }

    pub(crate) fn emit_send_burst(
        &self,
        style: DesktopBurstFx,
        d: [f32; 4],
        shape: Shape,
        t: f32,
        dark: bool,
        out: &mut Vec<FxLayer>,
    ) {
        if style == DesktopBurstFx::None {
            return;
        }
        let [c0, c1, c2] = aura_triad(d, dark);
        let strength = d[3].clamp(0.0, 1.5);
        for (shot, fade) in self.send_bursts.live(t, SEND_BURST_LIFE) {
            if t < shot.t0 {
                continue;
            }
            let age = t - shot.t0;
            match style {
                DesktopBurstFx::None => continue,
                DesktopBurstFx::Sparkles => {
                    let params = SparkleParams {
                        color: c1,
                        count: 20,
                        life: 0.80,
                        size: 9.0,
                        margin: 30.0,
                        intensity: 1.35 * strength,
                        burst: Some(shot.t0),
                    };
                    if age < params.burst_life() {
                        let stars = rune_fx::Fx::sparkles(params)
                            .on(shape)
                            .at(t)
                            .seed(shot.seed)
                            .opacity(fade);
                        if stars.is_animating() {
                            out.push(stars);
                        }
                    }
                    // Paired expanding luminous halo ring for crisp tactile punch.
                    let ring_life = 0.62;
                    if age < ring_life {
                        let env = (1.0 - (age / ring_life).clamp(0.0, 1.0)).sqrt();
                        let ring = rune_fx::Fx::pulse(PulseParams {
                            style: PulseStyle::Radar,
                            color: c0,
                            core: c1,
                            count: 1,
                            period: ring_life,
                            reach: 34.0,
                            width: 2.0,
                            intensity: 0.95 * strength,
                            t0: shot.t0,
                            duration: ring_life,
                            ..Default::default()
                        })
                        .on(shape)
                        .at(age)
                        .seed(shot.seed ^ 0x9E37)
                        .opacity(fade * env);
                        if ring.is_animating() {
                            out.push(ring);
                        }
                    }
                }
                DesktopBurstFx::Ripple => {
                    let center = [
                        shape.rect.x + shape.rect.w * 0.5,
                        shape.rect.y + shape.rect.h * 0.5,
                    ];
                    let reach = (shape.rect.w.hypot(shape.rect.h) * 0.78).max(30.0);
                    let layer = rune_fx::Fx::pulse(PulseParams {
                        style: PulseStyle::Ripple { at: center },
                        color: c0,
                        core: c1,
                        reach,
                        width: 2.4,
                        intensity: 1.3 * strength,
                        t0: shot.t0,
                        duration: SEND_BURST_LIFE,
                        ..Default::default()
                    })
                    .on(shape)
                    .over()
                    .at(t)
                    .seed(shot.seed)
                    .opacity(fade);
                    if layer.is_animating() {
                        out.push(layer);
                    }
                }
                DesktopBurstFx::Zap => {
                    if age < ElectricParams::ZAP_LIFE {
                        let zap = rune_fx::Fx::electric(ElectricParams {
                            color: c0,
                            core: c1,
                            cool: c2,
                            amplitude: 3.4,
                            glow: 8.5,
                            forks: 0.72,
                            fork_len: 26.0,
                            strands: 2,
                            intensity: strength * if dark { 1.25 } else { 0.95 },
                            zap: Some(shot.t0),
                            ..ElectricParams::charged()
                        })
                        .on(shape)
                        .at(t)
                        .seed(shot.seed)
                        .opacity(fade);
                        if zap.is_animating() {
                            out.push(zap);
                        }
                    }
                }
                DesktopBurstFx::Shockwave => {
                    let u = (age / SEND_BURST_LIFE).clamp(0.0, 1.0);
                    let env = (1.0 - u).sqrt();
                    for (idx, (reach, width, col)) in
                        [(40.0, 2.2, c0), (22.0, 1.5, c2)].into_iter().enumerate()
                    {
                        let wave = rune_fx::Fx::pulse(PulseParams {
                            style: PulseStyle::Radar,
                            color: col,
                            core: c1,
                            count: 1,
                            period: SEND_BURST_LIFE,
                            reach,
                            width,
                            intensity: (1.2 - 0.25 * idx as f32) * strength,
                            t0: shot.t0,
                            duration: SEND_BURST_LIFE,
                            ..Default::default()
                        })
                        .on(shape)
                        .at(age)
                        .seed(shot.seed.wrapping_add(idx as u32 * 97))
                        .opacity(fade * env);
                        if wave.is_animating() {
                            out.push(wave);
                        }
                    }
                }
            }
        }
    }

    /// Emits ultra-lightweight (`samples: 0, alu: 0` analytic shaders or perimeter-only
    /// zap) full-composer launch layers across the active `Message…` card on submit.
    pub(crate) fn emit_composer_launch(
        &self,
        style: DesktopBurstFx,
        d: [f32; 4],
        shape: Shape,
        t: f32,
        dark: bool,
        out: &mut Vec<FxLayer>,
    ) {
        if style == DesktopBurstFx::None {
            return;
        }
        let (c0, hot_core, _, warm_analog, cool_analog) = border_material_palette(d, dark);
        let strength = d[3].clamp(0.0, 1.5);
        let band = (shape.rect.w * 0.16).clamp(36.0, 128.0);
        for (shot, fade) in self.send_bursts.live(t, SEND_BURST_LIFE) {
            if t < shot.t0 {
                continue;
            }
            let age = t - shot.t0;
            match style {
                DesktopBurstFx::None => continue,
                DesktopBurstFx::Sparkles => {
                    // 1) Incandescent energy comet shooting across the composer into the Send button.
                    let from_x = shape.rect.x + 24.0_f32.min(shape.rect.w * 0.25);
                    let to_x = (shape.rect.x + shape.rect.w - 22.0).max(from_x + 12.0);
                    let cy = shape.rect.y + shape.rect.h * 0.5;
                    let comet = rune_fx::Fx::pulse(PulseParams {
                        style: PulseStyle::Ping {
                            from: [from_x, cy],
                            dir: [1.0, 0.0],
                            travel: to_x - from_x,
                        },
                        color: c0,
                        core: hot_core,
                        intensity: strength * if dark { 0.85 } else { 0.68 },
                        t0: shot.t0,
                        duration: 0.32,
                        lag: 0.18,
                        head_radius: 3.2,
                        occlusion: 0.10,
                        ..Default::default()
                    })
                    .on(shape)
                    .over()
                    .at(t)
                    .seed(shot.seed)
                    .opacity(fade);
                    if comet.is_animating() {
                        out.push(comet);
                    }

                    // 2) Diagonal specular light-blade sweep across the composer glass.
                    let sweep_life = 0.54;
                    if age < sweep_life {
                        let env = (std::f32::consts::PI * (age / sweep_life)).sin().max(0.0);
                        if env > 1e-3 {
                            let sweep = rune_fx::Fx::shimmer(ShimmerParams {
                                color: hot_core,
                                base: warm_analog,
                                base_alpha: 0.0,
                                period: sweep_life,
                                band,
                                angle: 0.42,
                                intensity: strength * if dark { 0.28 } else { 0.20 },
                                pause: 0.0,
                                feather: 18.0,
                                ..Default::default()
                            })
                            .on(shape)
                            .over()
                            .at(age)
                            .seed(shot.seed ^ 0x517C)
                            .opacity(fade * env);
                            if sweep.is_animating() {
                                out.push(sweep);
                            }
                        }
                    }
                }
                DesktopBurstFx::Ripple => {
                    // Hydro-energy wave originating at the Send button and sweeping across the card.
                    let origin = [
                        shape.rect.x + (shape.rect.w - 22.0).max(shape.rect.w * 0.5),
                        shape.rect.y + shape.rect.h * 0.5,
                    ];
                    let reach = (shape.rect.w + 16.0).max(60.0);
                    let wave = rune_fx::Fx::pulse(PulseParams {
                        style: PulseStyle::Ripple { at: origin },
                        color: c0,
                        core: hot_core,
                        reach,
                        width: 2.8,
                        intensity: strength * if dark { 1.15 } else { 0.92 },
                        t0: shot.t0,
                        duration: SEND_BURST_LIFE,
                        occlusion: 0.12,
                        ..Default::default()
                    })
                    .on(shape)
                    .over()
                    .at(t)
                    .seed(shot.seed)
                    .opacity(fade);
                    if wave.is_animating() {
                        out.push(wave);
                    }
                }
                DesktopBurstFx::Zap => {
                    // Full-composer perimeter dual-strand high-voltage lightning discharge.
                    if age < ElectricParams::ZAP_LIFE {
                        let zap = rune_fx::Fx::electric(ElectricParams {
                            color: c0,
                            core: hot_core,
                            cool: cool_analog,
                            amplitude: 2.4,
                            glow: 6.5,
                            forks: 0.65,
                            fork_len: 18.0,
                            strands: 2,
                            intensity: strength * if dark { 1.10 } else { 0.85 },
                            zap: Some(shot.t0),
                            ..ElectricParams::charged()
                        })
                        .on(shape)
                        .at(t)
                        .seed(shot.seed)
                        .opacity(fade);
                        if zap.is_animating() {
                            out.push(zap);
                        }
                    }
                }
                DesktopBurstFx::Shockwave => {
                    // Full-composer dual expanding rounded-rect radar rings + crisp glass flash.
                    let u = (age / SEND_BURST_LIFE).clamp(0.0, 1.0);
                    let env = (1.0 - u).sqrt();
                    for (idx, (reach, width, col)) in [(24.0, 2.0, c0), (13.0, 1.3, cool_analog)]
                        .into_iter()
                        .enumerate()
                    {
                        let ring = rune_fx::Fx::pulse(PulseParams {
                            style: PulseStyle::Radar,
                            color: col,
                            core: hot_core,
                            count: 1,
                            period: SEND_BURST_LIFE,
                            reach,
                            width,
                            intensity: (0.95 - 0.22 * idx as f32) * strength,
                            t0: shot.t0,
                            duration: SEND_BURST_LIFE,
                            ..Default::default()
                        })
                        .on(shape)
                        .at(age)
                        .seed(shot.seed.wrapping_add(idx as u32 * 97))
                        .opacity(fade * env);
                        if ring.is_animating() {
                            out.push(ring);
                        }
                    }
                    let flash_life = 0.44;
                    if age < flash_life {
                        let flash_env = (std::f32::consts::PI * (age / flash_life)).sin().max(0.0);
                        if flash_env > 1e-3 {
                            let flash = rune_fx::Fx::shimmer(ShimmerParams {
                                color: hot_core,
                                base: c0,
                                base_alpha: 0.0,
                                period: flash_life,
                                band: band * 1.15,
                                angle: 0.36,
                                intensity: strength * if dark { 0.24 } else { 0.17 },
                                pause: 0.0,
                                feather: 22.0,
                                ..Default::default()
                            })
                            .on(shape)
                            .over()
                            .at(age)
                            .seed(shot.seed ^ 0x3C6E)
                            .opacity(fade * flash_env);
                            if flash.is_animating() {
                                out.push(flash);
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn emit_theme_reveal(
        &self,
        d: [f32; 4],
        shape: Shape,
        t: f32,
        dark: bool,
        out: &mut Vec<FxLayer>,
    ) {
        let [c0, c1, c2] = aura_triad(d, dark);
        let strength = d[3].clamp(0.0, 1.5);
        let band = (shape.rect.w * 0.20).clamp(80.0, 260.0);
        for (shot, fade) in self.theme_reveals.live(t, THEME_REVEAL_LIFE) {
            if t < shot.t0 {
                continue;
            }
            let age = t - shot.t0;
            let u = (age / THEME_REVEAL_LIFE).clamp(0.0, 1.0);
            let env = (std::f32::consts::PI * u).sin().clamp(0.0, 1.0);
            if env <= 1e-3 {
                continue;
            }
            let shimmer = rune_fx::Fx::shimmer(ShimmerParams {
                color: c1,
                base: c0,
                base_alpha: 0.0,
                period: THEME_REVEAL_LIFE,
                band,
                angle: 0.40,
                intensity: strength * if dark { 0.34 } else { 0.24 },
                pause: 0.0,
                feather: 24.0,
                ..Default::default()
            })
            .on(shape)
            .at(age)
            .seed(shot.seed)
            .opacity(fade * env);
            if shimmer.is_animating() {
                out.push(shimmer);
            }
            let secondary = rune_fx::Fx::shimmer(ShimmerParams {
                color: c2,
                base: c0,
                base_alpha: 0.0,
                period: THEME_REVEAL_LIFE,
                band: band * 0.62,
                angle: 0.40,
                intensity: strength * if dark { 0.22 } else { 0.16 },
                pause: 0.0,
                feather: 32.0,
                ..Default::default()
            })
            .on(shape)
            .over()
            .at((age * 0.88).max(0.0))
            .seed(shot.seed ^ 0xA02A)
            .opacity(fade * env * env);
            if secondary.is_animating() {
                out.push(secondary);
            }
        }
    }
}

type CornerShapeSlice = (Shape, [f32; 4], [u32; 4]);

/// Preserves rounded container corner clip masks (`fade[3]`) on any axis-aligned
/// sub-clip cut from `parent_clip`: corners of `sub_clip` that coincide with
/// `parent_clip` keep their exact signed corner radius (`[tl, tr, br, bl]`),
/// while interior cut edges use `0.0`.
fn sub_clip_fade(parent_clip: [f32; 4], parent_fade: [u32; 4], sub_clip: [f32; 4]) -> [u32; 4] {
    if parent_fade[3] == 0 {
        return [parent_fade[0], parent_fade[1], parent_fade[2], 0];
    }
    let [tl, tr, br, bl] = rune::render::unpack_clip_radii(parent_fade[3]);
    let at_l = (sub_clip[0] - parent_clip[0]).abs() < 0.5;
    let at_t = (sub_clip[1] - parent_clip[1]).abs() < 0.5;
    let at_r = (sub_clip[2] - parent_clip[2]).abs() < 0.5;
    let at_b = (sub_clip[3] - parent_clip[3]).abs() < 0.5;
    let sub_radii = [
        if at_l && at_t { tl } else { 0.0 },
        if at_r && at_t { tr } else { 0.0 },
        if at_r && at_b { br } else { 0.0 },
        if at_l && at_b { bl } else { 0.0 },
    ];
    [
        parent_fade[0],
        parent_fade[1],
        parent_fade[2],
        rune::render::pack_clip_radii(sub_clip, sub_radii),
    ]
}

/// Decomposes a potentially non-uniform four-corner element (`[tl, tr, br, bl]`
/// in device pixels) into 1..=4 `(Shape, clip, fade)` slices sharing the exact
/// same full `(x, y, w, h)` element coordinate frame so fill/border UVs meet
/// with zero seam while each corner uses its own exact radius and keeps the
/// parent container's rounded clip mask.
fn corner_shape_slices(
    rect_px: [f32; 4],
    radii_px: [f32; 4],
    clip: [f32; 4],
    fade: [u32; 4],
    scale: f32,
) -> ([CornerShapeSlice; 4], usize) {
    let [x, y, w, h] = rect_px.map(|v| v / scale);
    let [tl, tr, br, bl] = radii_px.map(|v| v.abs() / scale);
    let base = (Shape::rounded(x, y, w, h, tl), clip, fade);
    let mut out = [base; 4];
    if (tl - tr).abs() < 0.01 && (tl - br).abs() < 0.01 && (tl - bl).abs() < 0.01 {
        return (out, 1);
    }

    let mut len = 0usize;
    let mut push = |r_pt: f32, sub: [f32; 4]| {
        if sub[2] > sub[0] && sub[3] > sub[1] {
            let sub_fade = sub_clip_fade(clip, fade, sub);
            out[len] = (Shape::rounded(x, y, w, h, r_pt), sub, sub_fade);
            len += 1;
        }
    };

    let mx = rect_px[0] + rect_px[2] * 0.5;
    let my = rect_px[1] + rect_px[3] * 0.5;
    if (tl - bl).abs() < 0.01 && (tr - br).abs() < 0.01 {
        push(tl, [clip[0], clip[1], clip[2].min(mx), clip[3]]);
        push(tr, [clip[0].max(mx), clip[1], clip[2], clip[3]]);
    } else if (tl - tr).abs() < 0.01 && (bl - br).abs() < 0.01 {
        push(tl, [clip[0], clip[1], clip[2], clip[3].min(my)]);
        push(bl, [clip[0], clip[1].max(my), clip[2], clip[3]]);
    } else {
        push(tl, [clip[0], clip[1], clip[2].min(mx), clip[3].min(my)]);
        push(tr, [clip[0].max(mx), clip[1], clip[2], clip[3].min(my)]);
        push(br, [clip[0].max(mx), clip[1].max(my), clip[2], clip[3]]);
        push(bl, [clip[0], clip[1].max(my), clip[2].min(mx), clip[3]]);
    }
    (out, len)
}

type HollowClipBand = ([f32; 4], [u32; 4]);

/// Splits a large perimeter-only clip (such as a `1000×1200pt` split pane's
/// [`TILE_AURA`], even inside `body.clip_corners`) into up to 4 non-overlapping
/// integer-aligned edge-band scissor rects (`top`, `bottom`, `left`, `right`),
/// skipping 85–94% of transparent interior pixels on 4K/HiDPI displays while
/// keeping compact composer rects as a single slot.
fn hollow_perimeter_clips(
    rect_px: [f32; 4],
    radius_pt: f32,
    clip: [f32; 4],
    fade: [u32; 4],
    scale: f32,
) -> ([HollowClipBand; 4], usize) {
    let mut out = [(clip, fade); 4];
    if fade[0] != 0 || fade[1] != 0 || fade[2] != 0 {
        return (out, 1);
    }
    let in_x = (22.0 * scale).ceil();
    let in_y = ((radius_pt.max(0.0) + 22.0) * scale).ceil();
    let hollow_w = rect_px[2] - 2.0 * in_x;
    let hollow_h = rect_px[3] - 2.0 * in_y;
    if hollow_w <= 120.0 || hollow_h <= 120.0 || hollow_w * hollow_h <= 80_000.0 {
        return (out, 1);
    }
    let x_left = (rect_px[0] + in_x).floor();
    let x_right = (rect_px[0] + rect_px[2] - in_x).ceil();
    let y_top = (rect_px[1] + in_y).floor();
    let y_bot = (rect_px[1] + rect_px[3] - in_y).ceil();
    let raw_bands = [
        [clip[0], clip[1], clip[2], clip[3].min(y_top)],
        [clip[0], clip[1].max(y_bot), clip[2], clip[3]],
        [
            clip[0],
            clip[1].max(y_top),
            clip[2].min(x_left),
            clip[3].min(y_bot),
        ],
        [
            clip[0].max(x_right),
            clip[1].max(y_top),
            clip[2],
            clip[3].min(y_bot),
        ],
    ];
    let mut len = 0usize;
    for b in raw_bands {
        if b[2] > b[0] && b[3] > b[1] {
            out[len] = (b, sub_clip_fade(clip, fade, b));
            len += 1;
        }
    }
    if len == 0 {
        (out, 1)
    } else {
        (out, len)
    }
}

/// The compositor: resources per GPU device, rebuilt when the device changes.
#[derive(Default)]
pub struct Fx {
    renderer: Option<(rune::compose::DeviceKey, FxRenderer)>,
    /// The device whose errors are routed through [`install_error_handler`].
    guarded: Option<rune::compose::DeviceKey>,
    shots: OneShotState,
    animating: bool,
    frames: u64,
}

impl Compositor<UiState> for Fx {
    fn animating(&self) -> bool {
        self.animating
    }

    fn render(&mut self, f: &mut Frame<'_, UiState>) {
        let key = f.device_key();
        if self.guarded != Some(key) {
            install_error_handler(f.device);
            self.guarded = Some(key);
        }
        VIEWPORT[0].store(f.size.0, Ordering::Relaxed);
        VIEWPORT[1].store(f.size.1, Ordering::Relaxed);
        let t = f.rt.t as f32;
        let reduced = f.rt.reduced_motion();
        let look = f.rt.state.look();
        let theme_effects_on = f.rt.state.cfg.appearance.theme_effects;
        let rim_active = crate::platform::notify::window_focused();
        let dark = look.dark;

        // GPU memory telemetry for `RUST_LOG=muqun_desktop=debug`: Rune's
        // isolated-layer targets and image atlas pages, every ~5 s.
        self.frames += 1;
        if self.frames % 300 == 1 && tracing::enabled!(tracing::Level::DEBUG) {
            let stats = f.ui.layer_stats();
            let pages: Vec<(u32, u32)> =
                f.rt.images
                    .pages
                    .iter()
                    .map(|p| (p.width, p.height))
                    .collect();
            tracing::debug!(
                viewport = ?f.size,
                blur = look.blur,
                glass = look.glass,
                layer_targets = stats.targets,
                layer_mib = stats.bytes / (1024 * 1024),
                layer_allocations = stats.allocations,
                ?pages,
                "gpu memory"
            );
        }

        let can_animate_fx = !reduced && rim_active && look.effects;
        self.shots.sync(t, can_animate_fx);
        let typing_boost = self.shots.typing_boost(t);
        let phase_t = self.shots.phase_clock();

        let border_override =
            f.rt.state
                .cfg
                .appearance
                .border_fx
                .as_deref()
                .and_then(DesktopBorderFx::from_word);
        let burst_style =
            f.rt.state
                .cfg
                .appearance
                .send_burst
                .as_deref()
                .and_then(DesktopBurstFx::from_word)
                .or_else(|| crate::theme::apply::desktop().and_then(|d| d.send_burst))
                .unwrap_or(DesktopBurstFx::Sparkles);

        let mut at: Vec<u32> = Vec::new();
        let mut layers: Vec<FxLayer> = Vec::new();
        let mut slots: Vec<FxSlot> = Vec::new();
        let mut scratch: Vec<FxLayer> = Vec::new();
        let mut drew_composer_rim = false;
        let mut live_transient_or_metal = false;

        for (n, i) in f.rt.instances.iter().enumerate() {
            if i.params[1] != KIND_EFFECT {
                continue;
            }
            let kind = f.rt.marks.get(n).copied().unwrap_or(0);
            if matches!(
                kind,
                COMPOSER_RIM | FOCUS_AURA | TILE_AURA | SEND_BURST | THEME_REVEAL | COMPOSER_LAUNCH
            ) && !theme_effects_on
            {
                continue;
            }
            if kind == COMPOSER_RIM && (reduced || !rim_active) {
                continue;
            }
            let k = i.params[3].max(1e-3);
            let [x, y, w, h] = i.rect.map(|v| v / k);
            let r = i.radii.iter().fold(0.0f32, |a, v| a.max(v.abs())) / k;
            let shape = Shape::rounded(x, y, w, h, r);
            let slot = FxSlot::default().scale(k).clip(i.clip, i.fade);

            match kind {
                SEND_BURST => {
                    if !can_animate_fx {
                        continue;
                    }
                    scratch.clear();
                    self.shots
                        .emit_send_burst(burst_style, i.uv, shape, t, dark, &mut scratch);
                    for l in scratch.drain(..) {
                        live_transient_or_metal |= l.is_animating();
                        at.push(n as u32);
                        layers.push(l);
                        slots.push(slot);
                    }
                }
                COMPOSER_LAUNCH => {
                    if !can_animate_fx {
                        continue;
                    }
                    scratch.clear();
                    self.shots.emit_composer_launch(
                        burst_style,
                        i.uv,
                        shape,
                        t,
                        dark,
                        &mut scratch,
                    );
                    for l in scratch.drain(..) {
                        live_transient_or_metal |= l.is_animating();
                        at.push(n as u32);
                        layers.push(l);
                        slots.push(slot);
                    }
                }
                THEME_REVEAL => {
                    if !can_animate_fx {
                        continue;
                    }
                    scratch.clear();
                    self.shots
                        .emit_theme_reveal(i.uv, shape, t, dark, &mut scratch);
                    for l in scratch.drain(..) {
                        live_transient_or_metal |= l.is_animating();
                        at.push(n as u32);
                        layers.push(l);
                        slots.push(slot);
                    }
                }
                _ => {
                    let layer_reduced =
                        reduced || kind == TILE_AURA || (kind == FOCUS_AURA && !rim_active);
                    let active_motion = !layer_reduced && rim_active && theme_effects_on;
                    let layer_clock = if matches!(kind, FOCUS_AURA | COMPOSER_RIM) {
                        phase_t
                    } else {
                        t
                    };
                    let effective_rect = if kind == TILE_AURA
                        && i.clip.into_iter().all(|v| v.is_finite() && v.abs() < 1.0e8)
                        && i.clip[2] > i.clip[0]
                        && i.clip[3] > i.clip[1]
                    {
                        let x0 = i.rect[0].max(i.clip[0]);
                        let y0 = i.rect[1].max(i.clip[1]);
                        let x1 = (i.rect[0] + i.rect[2]).min(i.clip[2]);
                        let y1 = (i.rect[1] + i.rect[3]).min(i.clip[3]);
                        if x1 > x0 && y1 > y0 {
                            [x0, y0, x1 - x0, y1 - y0]
                        } else {
                            i.rect
                        }
                    } else {
                        i.rect
                    };
                    let (slices, slice_len) =
                        corner_shape_slices(effective_rect, i.radii, i.clip, i.fade, k);
                    for &(slice_shape, slice_clip, slice_fade) in &slices[..slice_len] {
                        scratch.clear();
                        emit_static_layers(
                            kind,
                            border_override,
                            i.uv,
                            slice_shape,
                            layer_clock,
                            active_motion,
                            dark,
                            typing_boost,
                            &mut scratch,
                        );
                        if scratch.is_empty() {
                            continue;
                        }
                        if matches!(kind, FOCUS_AURA | COMPOSER_RIM) {
                            drew_composer_rim = true;
                        } else {
                            live_transient_or_metal |= scratch.iter().any(FxLayer::is_animating);
                        }
                        if matches!(kind, TILE_AURA | FOCUS_AURA | COMPOSER_RIM) {
                            let (rim_clips, rim_len) = hollow_perimeter_clips(
                                effective_rect,
                                slice_shape.radius,
                                slice_clip,
                                slice_fade,
                                k,
                            );
                            for l in scratch.drain(..) {
                                for &(rim_clip, rim_fade) in &rim_clips[..rim_len] {
                                    at.push(n as u32);
                                    layers.push(l.clone());
                                    slots.push(FxSlot::default().scale(k).clip(rim_clip, rim_fade));
                                }
                            }
                        } else {
                            for l in scratch.drain(..) {
                                at.push(n as u32);
                                layers.push(l);
                                slots.push(FxSlot::default().scale(k).clip(slice_clip, slice_fade));
                            }
                        }
                    }
                }
            }
        }

        // Composer border shaders tick ONLY during the `2.4s` phase-continuous
        // kinetic window after user interaction (typing, send, focus, or preset
        // preview) and then freeze in place at strictly 0 FPS (`0.0%` CPU/GPU).
        self.animating = live_transient_or_metal
            || (drew_composer_rim && can_animate_fx && self.shots.kinetic_active(t));
        if layers.is_empty() {
            f.draw_ui();
            return;
        }
        let (device, queue, size, format) = (f.device, f.queue, f.size, f.format);
        if self.renderer.as_ref().is_none_or(|(k, _)| *k != key) {
            let mut fx = FxRenderer::new(device, format, FxOptions { dither: true });
            fx.add_format(device, wgpu::TextureFormat::Rgba16Float);
            self.renderer = Some((key, fx));
        }
        let fx = &mut self.renderer.as_mut().expect("fx renderer").1;
        fx.set_srgb_blend(f.srgb_blend());
        fx.prepare_with_slots(
            device,
            queue,
            &FxFrame {
                viewport: [size.0, size.1],
                scale: 1.0,
                layers: &layers,
                backdrop: None,
                sources: &[],
            },
            &slots,
        );
        let clear = f.rt.clear_color();
        f.ui.prepare(device, queue, &mut f.rt.text.atlas, &f.rt.instances, size);
        f.ui.draw_with_backdrop(
            f.encoder,
            f.target,
            clear,
            &mut |phase, s: &EffectSite<'_>| {
                if let EffectPhase::Draw(pass) = phase {
                    for (k, &idx) in at.iter().enumerate() {
                        if idx == s.index {
                            fx.draw_layer_in(pass, s.format, s.origin, k);
                        }
                    }
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialize tests that touch global `SEND_BURST_SEQ` / `THEME_REVEAL_SEQ` counters.
    static TRIGGER_LOCK: Mutex<()> = Mutex::new(());

    fn sample_payload() -> [f32; 4] {
        [0.25, 0.55, 0.98, 1.0]
    }

    fn sample_shape() -> Shape {
        Shape::rounded(24.0, 24.0, 420.0, 96.0, 14.0)
    }

    #[test]
    fn every_border_fx_variant_stays_zero_fps_when_reduced_or_unfocused() {
        let styles = [
            DesktopBorderFx::Aura,
            DesktopBorderFx::LiquidMetal,
            DesktopBorderFx::Neon,
            DesktopBorderFx::Dither,
            DesktopBorderFx::Halftone,
            DesktopBorderFx::Electric,
            DesktopBorderFx::Plasma,
            DesktopBorderFx::Holo,
            DesktopBorderFx::Starlight,
            DesktopBorderFx::Pulse,
            DesktopBorderFx::Crystal,
            DesktopBorderFx::MeshGradient,
        ];
        for style in styles {
            for kind in [FOCUS_AURA, TILE_AURA] {
                for dark in [false, true] {
                    let still = border_layers(
                        kind,
                        style,
                        sample_payload(),
                        sample_shape(),
                        1.25,
                        false,
                        dark,
                    );
                    assert!(
                        !still.is_empty(),
                        "border {style:?} must emit at least one shader layer"
                    );
                    assert!(
                        !still.iter().any(FxLayer::is_animating),
                        "border {style:?} (kind={kind}, dark={dark}) must not animate when active_motion=false"
                    );

                    let live = border_layers(
                        kind,
                        style,
                        sample_payload(),
                        sample_shape(),
                        1.25,
                        true,
                        dark,
                    );
                    match style {
                        DesktopBorderFx::Aura
                        | DesktopBorderFx::Neon
                        | DesktopBorderFx::Dither
                        | DesktopBorderFx::Halftone => {
                            assert!(
                                !live.iter().any(FxLayer::is_animating),
                                "static border {style:?} stays 0 FPS without typing boost"
                            );
                        }
                        DesktopBorderFx::LiquidMetal
                        | DesktopBorderFx::Electric
                        | DesktopBorderFx::Plasma
                        | DesktopBorderFx::Holo
                        | DesktopBorderFx::Starlight
                        | DesktopBorderFx::Pulse
                        | DesktopBorderFx::Crystal
                        | DesktopBorderFx::MeshGradient => {
                            if kind == FOCUS_AURA {
                                assert!(
                                    live.iter().any(FxLayer::is_animating),
                                    "composer border {style:?} should animate during active kinetic window"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn every_busy_fx_variant_stays_zero_fps_when_reduced_or_unfocused() {
        let styles = [
            DesktopBusyFx::Aura,
            DesktopBusyFx::Aurora,
            DesktopBusyFx::Plasma,
            DesktopBusyFx::Pulse,
            DesktopBusyFx::Shimmer,
        ];
        for style in styles {
            for dark in [false, true] {
                let still = busy_layer(style, sample_payload(), sample_shape(), 2.0, false, dark);
                assert!(
                    !still.is_animating(),
                    "busy {style:?} (dark={dark}) must not animate when active_motion=false"
                );

                let live = busy_layer(style, sample_payload(), sample_shape(), 2.0, true, dark);
                if style == DesktopBusyFx::Aura {
                    assert!(!live.is_animating(), "busy Aura stays static 0 FPS");
                } else {
                    assert!(
                        live.is_animating(),
                        "busy {style:?} should animate when active_motion=true"
                    );
                }
            }
        }
    }

    #[test]
    fn one_shot_bursts_and_theme_reveal_animate_during_lifetime_and_prune_to_zero_fps() {
        let _guard = TRIGGER_LOCK.lock().unwrap();
        let burst_variants = [
            DesktopBurstFx::Sparkles,
            DesktopBurstFx::Ripple,
            DesktopBurstFx::Zap,
            DesktopBurstFx::Shockwave,
        ];

        for variant in burst_variants {
            let mut pool = OneShotState::new();
            let mut out = Vec::new();

            // Idle before trigger: 0 active layers.
            pool.sync(1.0, true);
            pool.emit_send_burst(
                variant,
                sample_payload(),
                sample_shape(),
                1.0,
                true,
                &mut out,
            );
            assert!(out.is_empty(), "{variant:?} should be idle before trigger");

            // Fire send burst at t = 1.0.
            trigger_send_burst();
            pool.sync(1.0, true);

            // Mid-flight (t = 1.15): emits an animating layer (and None variant emits 0).
            out.clear();
            pool.emit_send_burst(
                DesktopBurstFx::None,
                sample_payload(),
                sample_shape(),
                1.15,
                true,
                &mut out,
            );
            assert!(out.is_empty(), "DesktopBurstFx::None must emit 0 layers");

            pool.emit_send_burst(
                variant,
                sample_payload(),
                sample_shape(),
                1.15,
                true,
                &mut out,
            );
            assert!(
                !out.is_empty(),
                "{variant:?} should emit active layer(s) mid-burst"
            );
            assert!(out.iter().all(FxLayer::is_animating));

            // Past lifetime (t = 1.0 + SEND_BURST_LIFE + 0.05): pruned back to 0 layers (0 FPS).
            let after = 1.0 + SEND_BURST_LIFE + 0.05;
            pool.sync(after, true);
            out.clear();
            pool.emit_send_burst(
                variant,
                sample_payload(),
                sample_shape(),
                after,
                true,
                &mut out,
            );
            assert!(
                out.is_empty(),
                "{variant:?} must prune back to 0 layers after lifetime"
            );

            // Full-composer launch (`COMPOSER_LAUNCH`) also animates mid-flight and prunes to 0 FPS.
            trigger_send_burst();
            pool.sync(20.0, true);
            out.clear();
            pool.emit_composer_launch(
                DesktopBurstFx::None,
                sample_payload(),
                sample_shape(),
                20.12,
                true,
                &mut out,
            );
            assert!(out.is_empty(), "composer launch None must emit 0 layers");
            pool.emit_composer_launch(
                variant,
                sample_payload(),
                sample_shape(),
                20.12,
                true,
                &mut out,
            );
            assert!(
                !out.is_empty(),
                "composer launch {variant:?} should emit active layer(s) mid-burst"
            );
            assert!(out.iter().all(FxLayer::is_animating));

            let after_launch = 20.0 + SEND_BURST_LIFE + 0.05;
            pool.sync(after_launch, true);
            out.clear();
            pool.emit_composer_launch(
                variant,
                sample_payload(),
                sample_shape(),
                after_launch,
                true,
                &mut out,
            );
            assert!(
                out.is_empty(),
                "composer launch {variant:?} must prune back to 0 layers after lifetime"
            );
        }

        // Typing reactive pulse surges immediately and phase-continuous kinetic clock
        // decelerates cleanly to 0 FPS after 2.40s without phase jumps.
        let mut typing_pool = OneShotState::new();
        typing_pool.sync(30.0, true);
        assert!(!typing_pool.typing_active(30.0));
        assert!(!typing_pool.kinetic_active(30.0));
        trigger_typing_pulse();
        typing_pool.sync(30.0, true);
        assert!(typing_pool.typing_active(30.05));
        assert!(typing_pool.kinetic_active(30.05));
        assert!(typing_pool.typing_boost(30.05) > 0.5);
        typing_pool.sync(30.0 + TYPING_ENERGY_LIFE + 0.02, true);
        assert!(!typing_pool.typing_active(30.0 + TYPING_ENERGY_LIFE + 0.02));
        assert_eq!(
            typing_pool.typing_boost(30.0 + TYPING_ENERGY_LIFE + 0.02),
            0.0
        );
        // Kinetic window stays smoothly active until 2.40s, then freezes phase_t and drops to 0 FPS.
        typing_pool.sync(32.0, true);
        assert!(typing_pool.kinetic_active(32.0));
        let phase_before_stop = typing_pool.phase_clock();
        typing_pool.sync(30.0 + KINETIC_ACTIVE_LIFE + 0.02, true);
        assert!(!typing_pool.kinetic_active(30.0 + KINETIC_ACTIVE_LIFE + 0.02));
        let phase_at_stop = typing_pool.phase_clock();
        assert!(phase_at_stop >= phase_before_stop);
        typing_pool.sync(35.0, true);
        assert_eq!(
            typing_pool.phase_clock(),
            phase_at_stop,
            "phase clock must hold bit-exact at rest so settling never pops"
        );

        // Theme reveal lifecycle: prism sweep + aurora wash, then prunes back to 0 layers.
        let mut pool = OneShotState::new();
        let mut out = Vec::new();
        trigger_theme_reveal();
        pool.sync(5.0, true);
        pool.emit_theme_reveal(sample_payload(), sample_shape(), 5.35, true, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(FxLayer::is_animating));

        let after_reveal = 5.0 + THEME_REVEAL_LIFE + 0.02;
        pool.sync(after_reveal, true);
        out.clear();
        pool.emit_theme_reveal(
            sample_payload(),
            sample_shape(),
            after_reveal,
            true,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "theme reveal must prune back to 0 layers after 0.65s"
        );

        // Disabled spawn (`can_spawn = false`): latches sequence numbers without spawning.
        trigger_send_burst();
        trigger_theme_reveal();
        pool.sync(10.0, false);
        pool.sync(10.05, true);
        out.clear();
        pool.emit_send_burst(
            DesktopBurstFx::Sparkles,
            sample_payload(),
            sample_shape(),
            10.1,
            true,
            &mut out,
        );
        pool.emit_theme_reveal(sample_payload(), sample_shape(), 10.1, true, &mut out);
        assert!(
            out.is_empty(),
            "triggers fired while unfocused or reduced must not replay later"
        );
    }

    #[test]
    fn slot_helpers_and_fx_on_respect_theme_effects_switch() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        if fx_enabled() {
            assert!(s.fx_on());
        }
        s.cfg.appearance.theme_effects = false;
        assert!(!s.fx_on());

        // Verify slot builders mount effect elements with expected keys.
        let mut rt = rune::Runtime::new(
            (),
            |_: &(), _| {
                rune::el()
                    .w_full()
                    .h_full()
                    .child(send_burst_slot(
                        "composer-send-burst",
                        12.0,
                        rune::Color::WHITE,
                    ))
                    .child(theme_reveal_slot(rune::Color::WHITE))
            },
            (400.0, 200.0),
            rune::Env::new(true, 1.0),
        );
        rt.track_marks = true;
        rt.frame(0.0);
        let keys: Vec<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
        assert!(keys.iter().any(|k| k == "composer-send-burst"));
        assert!(keys.iter().any(|k| k == "theme-reveal"));
        assert!(rt.marks.contains(&SEND_BURST));
        assert!(rt.marks.contains(&THEME_REVEAL));
    }

    #[test]
    fn corner_shape_slices_preserves_uniform_and_asymmetric_tile_radii() {
        let rect = [200.0, 40.0, 800.0, 600.0];
        let clip = [200.0, 40.0, 1000.0, 640.0];
        let fade = [0, 0, 0, 0x4140_0000];

        // Uniform 12pt at 2x scale -> 1 slice with radius = 12pt and original rounded fade.
        let (uniform, len) = corner_shape_slices(rect, [24.0; 4], clip, fade, 2.0);
        assert_eq!(len, 1);
        assert_eq!(
            uniform[0].0,
            Shape::rounded(100.0, 20.0, 400.0, 300.0, 12.0)
        );

        // Right docked split pane `[12pt, 0, 0, 12pt]` at 2x scale -> 2 left/right slices
        // sharing the full `(100, 20, 400, 300)` shape rect with 12pt inner and 0pt outer radii.
        let (lr, len) = corner_shape_slices(rect, [24.0, 0.0, 0.0, 24.0], clip, fade, 2.0);
        assert_eq!(len, 2);
        assert_eq!(lr[0].0, Shape::rounded(100.0, 20.0, 400.0, 300.0, 12.0));
        assert_eq!(lr[1].0, Shape::rounded(100.0, 20.0, 400.0, 300.0, 0.0));

        // Single asymmetric corner `[12pt, 0, 12pt, 12pt]` -> 4 quadrant slices.
        let (quads, len) = corner_shape_slices(rect, [24.0, 0.0, 24.0, 24.0], clip, fade, 2.0);
        assert_eq!(len, 4);
        assert_eq!(quads[0].0.radius, 12.0);
        assert_eq!(quads[1].0.radius, 0.0);
        assert_eq!(quads[2].0.radius, 12.0);
        assert_eq!(quads[3].0.radius, 12.0);
    }

    #[test]
    fn border_material_palette_provides_high_contrast_and_keeps_neutral_themes_neutral() {
        let lum = |c: Rgb| 0.2126 * c.0[0] + 0.7152 * c.0[1] + 0.0722 * c.0[2];
        let (c0, hot, deep, warm, cool) = border_material_palette([0.92, 0.45, 0.14, 1.0], true);
        assert!(
            lum(hot) - lum(deep) > 0.70,
            "structured border shaders need strong hot-to-deep luminance contrast: hot={}, deep={}",
            lum(hot),
            lum(deep)
        );
        // Warm and cool analogous stops must diverge noticeably from c0 so Mesh / Aura are not monochrome.
        let dist = |a: Rgb, b: Rgb| {
            ((a.0[0] - b.0[0]).powi(2) + (a.0[1] - b.0[1]).powi(2) + (a.0[2] - b.0[2]).powi(2))
                .sqrt()
        };
        assert!(dist(c0, warm) > 0.12, "warm analogous stop too close to c0");
        assert!(dist(c0, cool) > 0.12, "cool analogous stop too close to c0");

        // Achromatic gray theme must keep warm and cool stops purely neutral (R == G == B).
        let (_, _, _, n_warm, n_cool) = border_material_palette([0.5, 0.5, 0.5, 1.0], true);
        for c in [n_warm, n_cool] {
            assert!(
                (c.0[0] - c.0[1]).abs() < 1e-3 && (c.0[1] - c.0[2]).abs() < 1e-3,
                "neutral theme must not invent rainbow chroma: {c:?}"
            );
        }
    }

    #[test]
    fn hollow_perimeter_clips_culls_large_tile_interiors_even_inside_rounded_clips() {
        let (_, compact_len) = hollow_perimeter_clips(
            [40.0, 40.0, 1200.0, 108.0],
            14.0,
            [0.0, 0.0, 1400.0, 200.0],
            [0; 4],
            2.0,
        );
        assert_eq!(compact_len, 1, "compact composer keeps a single draw slot");

        let tile_rect = [100.0, 60.0, 1600.0, 2000.0];
        let tile_clip = [100.0, 60.0, 1700.0, 2060.0];
        let rounded_fade = [0, 0, 0, 24.0_f32.to_bits()];
        let (bands, band_len) =
            hollow_perimeter_clips(tile_rect, 12.0, tile_clip, rounded_fade, 2.0);
        assert_eq!(
            band_len, 4,
            "tall split pane inside rounded clip splits into 4 hollow perimeter bands"
        );
        assert_ne!(
            bands[0].1[3], 0,
            "top band preserves top rounded clip corners"
        );
        assert_ne!(
            bands[1].1[3], 0,
            "bottom band preserves bottom rounded clip corners"
        );
        assert_eq!(bands[2].1[3], 0, "middle left band has flat cut corners");
        assert_eq!(bands[3].1[3], 0, "middle right band has flat cut corners");

        // Verify the 4 bands cover < 18% of the split pane's interior pixels.
        let full_area = tile_rect[2] * tile_rect[3];
        let band_area: f32 = bands[..band_len]
            .iter()
            .map(|(c, _)| {
                let x0 = c[0].max(tile_rect[0]);
                let y0 = c[1].max(tile_rect[1]);
                let x1 = c[2].min(tile_rect[0] + tile_rect[2]);
                let y1 = c[3].min(tile_rect[1] + tile_rect[3]);
                (x1 - x0).max(0.0) * (y1 - y0).max(0.0)
            })
            .sum();
        assert!(
            band_area < full_area * 0.18,
            "hollow perimeter bands ({band_area}) should cull >82% of split-pane area ({full_area})"
        );
    }

    #[test]
    fn mixed_corner_split_panes_preserve_rounded_clip_masks() {
        // Sidebar-closed left split pane: left outer corners 0, right inner corners 24px (12pt @ 2x).
        let rect = [0.0, 0.0, 1200.0, 1800.0];
        let clip = [0.0, 0.0, 1200.0, 1800.0];
        let mixed_radii = [0.0, 24.0, 24.0, 0.0];
        let fade = [0, 0, 0, rune::render::pack_clip_radii(clip, mixed_radii)];

        let (slices, slice_len) = corner_shape_slices(rect, mixed_radii, clip, fade, 2.0);
        assert_eq!(
            slice_len, 2,
            "left=0, right=12pt splits cleanly into left/right slices"
        );
        assert_eq!(
            rune::render::unpack_clip_radii(slices[0].2[3]),
            [0.0, 0.0, 0.0, 0.0],
            "left outer slice stays flush square against the window edge"
        );
        assert_eq!(
            rune::render::unpack_clip_radii(slices[1].2[3]),
            [0.0, 24.0, 24.0, 0.0],
            "right inner slice preserves top-right and bottom-right rounded clip masks"
        );

        let (bands, band_len) =
            hollow_perimeter_clips(rect, slices[1].0.radius, slices[1].1, slices[1].2, 2.0);
        assert!(band_len >= 2);
        assert_eq!(
            rune::render::unpack_clip_radii(bands[0].1[3]),
            [0.0, 24.0, 0.0, 0.0],
            "top band of right slice keeps top-right rounded corner mask"
        );
        assert_eq!(
            rune::render::unpack_clip_radii(bands[1].1[3]),
            [0.0, 0.0, 24.0, 0.0],
            "bottom band of right slice keeps bottom-right rounded corner mask"
        );
    }
}

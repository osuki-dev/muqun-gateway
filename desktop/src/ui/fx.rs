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
    ShimmerParams, SparkleParams, Stops,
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
/// Interactive one-shot burst around the send button / composer on submit.
pub const SEND_BURST: u32 = 7;
/// One-shot shimmer reveal across the workspace when switching themes.
pub const THEME_REVEAL: u32 = 8;

const SEND_BURST_LIFE: f32 = 0.85;
const THEME_REVEAL_LIFE: f32 = 1.10;
const MAX_CONCURRENT_SHOTS: usize = 3;

static SEND_BURST_SEQ: AtomicU32 = AtomicU32::new(0);
static THEME_REVEAL_SEQ: AtomicU32 = AtomicU32::new(0);

/// Trigger a one-shot prompt-send burst on the next composited frame.
pub fn trigger_send_burst() {
    SEND_BURST_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Trigger a one-shot theme-switch shimmer sweep on the next composited frame.
pub fn trigger_theme_reveal() {
    THEME_REVEAL_SEQ.fetch_add(1, Ordering::Relaxed);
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

pub(crate) fn border_layer(
    kind: u32,
    style: DesktopBorderFx,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
) -> FxLayer {
    border_layer_with_busy(kind, style, d, shape, t, active_motion, dark, false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn border_layer_with_busy(
    kind: u32,
    style: DesktopBorderFx,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
    busy: bool,
) -> FxLayer {
    let [c0, c1, c2] = aura_triad(d, dark);
    let is_tile = kind == TILE_AURA;
    let strength = d[3].clamp(0.0, if is_tile { 1.0 } else { 1.2 });
    let border_w = if is_tile { 1.6 } else { 2.2 };
    let busy_motion = busy && active_motion;
    let busy_boost = if busy { 1.15 } else { 1.0 };
    let alpha = (strength
        * busy_boost
        * if is_tile {
            if dark {
                0.56
            } else {
                0.46
            }
        } else if dark {
            0.82
        } else {
            0.70
        })
    .clamp(0.0, 1.0);

    let (fx, force_over) = match style {
        DesktopBorderFx::Aura => {
            // Keep resting focus aura static (`breathe: 0.0`, `aura_speed: 0.0`)
            // so `Fx::animating()` stays false at rest and never spins 60/120 Hz
            // full-window redraws on 4K displays; while an agent turn is busy,
            // energize the user's chosen Aura smoothly.
            if is_tile {
                (
                    rune_fx::Fx::glow(GlowParams {
                        style: GlowStyle::Aura,
                        color: c0,
                        core: c1,
                        third: c2,
                        radius: 7.5,
                        rim_width: 0.72,
                        intensity: strength * if dark { 0.34 } else { 0.24 },
                        inner: 0.03,
                        occlusion: 0.14,
                        breathe: 0.0,
                        aura_speed: 0.0,
                        hot: 0.45,
                        reach: 1.9,
                        ..Default::default()
                    }),
                    false,
                )
            } else {
                (
                    rune_fx::Fx::glow(GlowParams {
                        style: GlowStyle::Aura,
                        color: c0,
                        core: c1,
                        third: c2,
                        radius: if busy { 13.5 } else { 12.0 },
                        rim_width: if busy { 1.12 } else { 1.0 },
                        intensity: strength * busy_boost * if dark { 0.62 } else { 0.46 },
                        inner: 0.04,
                        occlusion: 0.14,
                        breathe: if busy_motion { 0.25 } else { 0.0 },
                        breathe_period: 2.3,
                        aura_speed: if busy_motion { 0.34 } else { 0.0 },
                        hot: if busy { 0.74 } else { 0.55 },
                        reach: 2.25,
                        ..Default::default()
                    }),
                    false,
                )
            }
        }
        DesktopBorderFx::LiquidMetal => {
            let tint = Rgb([
                0.45 + 0.55 * c0.0[0],
                0.45 + 0.55 * c0.0[1],
                0.45 + 0.55 * c0.0[2],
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
                        flow: if busy_motion {
                            0.78
                        } else if active_motion {
                            0.55
                        } else {
                            0.0
                        },
                        speed: if busy_motion {
                            0.46
                        } else if active_motion {
                            0.32
                        } else {
                            0.0
                        },
                        scale: 52.0,
                        bevel: 6.5,
                        dome: 0.55,
                        iridescence: if busy { 0.44 } else { 0.36 },
                        contrast: 1.22,
                        ..LiquidMetalParams::chrome()
                    }
                    .anchor(FillAnchor::Element)
                    .border(border_w)
                    .intensity(alpha),
                ),
                true,
            )
        }
        DesktopBorderFx::Neon => (
            rune_fx::Fx::glow(GlowParams {
                style: GlowStyle::Neon,
                color: c0,
                core: c1,
                third: c2,
                radius: if is_tile {
                    8.0
                } else if busy {
                    14.5
                } else {
                    13.0
                },
                rim_width: if is_tile {
                    0.78
                } else if busy {
                    1.10
                } else {
                    0.98
                },
                intensity: strength
                    * busy_boost
                    * if is_tile {
                        if dark {
                            0.48
                        } else {
                            0.36
                        }
                    } else if dark {
                        0.82
                    } else {
                        0.64
                    },
                inner: 0.04,
                occlusion: 0.15,
                hot: if busy { 0.92 } else { 0.85 },
                breathe: if busy_motion { 0.22 } else { 0.0 },
                breathe_period: 2.1,
                aura_speed: if busy_motion { 0.30 } else { 0.0 },
                ..Default::default()
            }),
            false,
        ),
        DesktopBorderFx::Dither => (
            rune_fx::Fx::fill(
                DitherParams {
                    pattern: DitherPattern::Bayer8,
                    input: if busy_motion {
                        FillInput::Noise
                    } else {
                        FillInput::Linear
                    },
                    pixel: 2.0,
                    colors: Stops::new(&[c0, c1, c2]),
                    speed: if busy_motion { 0.35 } else { 0.0 },
                    ..Default::default()
                }
                .border(border_w + 0.8)
                .intensity(alpha),
            ),
            true,
        ),
        DesktopBorderFx::Halftone => (
            rune_fx::Fx::fill(
                HalftoneParams {
                    input: if busy_motion {
                        FillInput::Noise
                    } else {
                        FillInput::Linear
                    },
                    ink: c0,
                    base: c1,
                    cell: 4.0,
                    speed: if busy_motion { 0.35 } else { 0.0 },
                    ..Default::default()
                }
                .border(border_w + 1.2)
                .intensity(alpha),
            ),
            true,
        ),
        DesktopBorderFx::Electric => {
            let tile_scale = if is_tile { 0.55 } else { 1.0 };
            (
                rune_fx::Fx::electric(ElectricParams {
                    color: c0,
                    core: c1,
                    cool: c2,
                    speed: if busy_motion {
                        2.5
                    } else if active_motion {
                        1.8
                    } else {
                        0.0
                    },
                    occlusion: 0.14,
                    intensity: strength * busy_boost * tile_scale * if dark { 0.78 } else { 0.60 },
                    ..ElectricParams::charged()
                }),
                true,
            )
        }
        DesktopBorderFx::MeshGradient => (
            rune_fx::Fx::fill(
                MeshGradientParams {
                    colors: Stops::new(&[c0, c1, c2]),
                    speed: if busy_motion {
                        0.44
                    } else if active_motion {
                        0.26
                    } else {
                        0.0
                    },
                    ..Default::default()
                }
                .border(border_w + 0.4)
                .intensity(alpha),
            ),
            true,
        ),
    };

    let layer = fx.on(shape).at(t).reduced(!active_motion);
    if force_over {
        layer.over()
    } else {
        layer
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

fn static_layer(
    kind: u32,
    border_override: Option<DesktopBorderFx>,
    d: [f32; 4],
    shape: Shape,
    t: f32,
    active_motion: bool,
    dark: bool,
) -> Option<FxLayer> {
    match kind {
        GLOW => Some(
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
            // Honor an explicit user `Focus border` (`border_override`) during busy
            // turns as well — energized with subtle live motion while working — so
            // picking Neon / Liquid Metal / Electric never reverts to Aurora mid-turn.
            if let Some(style) = border_override {
                return Some(border_layer_with_busy(
                    FOCUS_AURA,
                    style,
                    d,
                    shape,
                    t,
                    active_motion,
                    dark,
                    true,
                ));
            }
            let theme_block = crate::theme::apply::desktop();
            if let Some(busy_style) = theme_block.as_ref().and_then(|b| b.busy_fx) {
                return Some(busy_layer(busy_style, d, shape, t, active_motion, dark));
            }
            if let Some(border_style) = theme_block.as_ref().and_then(|b| b.border_fx) {
                return Some(border_layer_with_busy(
                    FOCUS_AURA,
                    border_style,
                    d,
                    shape,
                    t,
                    active_motion,
                    dark,
                    true,
                ));
            }
            let style = if active_motion {
                DesktopBusyFx::Aurora
            } else {
                DesktopBusyFx::Aura
            };
            Some(busy_layer(style, d, shape, t, active_motion, dark))
        }
        FOCUS_AURA | TILE_AURA => {
            let style = border_override
                .or_else(|| crate::theme::apply::desktop().and_then(|b| b.border_fx))
                .unwrap_or(DesktopBorderFx::Aura);
            Some(border_layer(kind, style, d, shape, t, active_motion, dark))
        }
        METAL => {
            let tint = to_rgb(d);
            let light = Rgb([
                0.55 + 0.45 * tint.0[0],
                0.55 + 0.45 * tint.0[1],
                0.55 + 0.45 * tint.0[2],
            ]);
            let flow = if active_motion { d[3].max(0.0) } else { 0.0 };
            Some(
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
            )
        }
        _ => None,
    }
}

/// Bounded one-shot effect pools for interactive prompt-send bursts and
/// theme-switch shimmer reveals.
#[derive(Debug)]
pub(crate) struct OneShotState {
    send_bursts: OneShots<()>,
    theme_reveals: OneShots<()>,
    seen_send_burst: u32,
    seen_theme_reveal: u32,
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
        }
    }

    /// Latch pending atomic trigger sequence numbers at clock `t` and prune
    /// expired shots. When `can_spawn` is false (unfocused, reduced motion, or
    /// theme effects disabled), updates seen counters without spawning shots
    /// and clears active shots so `Fx::animating()` drops immediately to false.
    pub(crate) fn sync(&mut self, t: f32, can_spawn: bool) {
        let cur_send = SEND_BURST_SEQ.load(Ordering::Relaxed);
        let cur_reveal = THEME_REVEAL_SEQ.load(Ordering::Relaxed);
        if !can_spawn {
            self.seen_send_burst = cur_send;
            self.seen_theme_reveal = cur_reveal;
            self.send_bursts.clear();
            self.theme_reveals.clear();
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
        self.prune(t);
    }

    pub(crate) fn prune(&mut self, t: f32) {
        self.send_bursts.prune(t, SEND_BURST_LIFE);
        self.theme_reveals.prune(t, THEME_REVEAL_LIFE);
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

/// Decomposes a potentially non-uniform four-corner element (`[tl, tr, br, bl]`
/// in device pixels) into 1..=4 [`Shape`] + [`FxSlot`] slices sharing the exact
/// same full `(x, y, w, h)` element coordinate frame so fill/border UVs meet
/// with zero seam while each corner uses its own exact radius.
fn corner_shape_slices(
    rect_px: [f32; 4],
    radii_px: [f32; 4],
    clip: [f32; 4],
    fade: [u32; 4],
    scale: f32,
) -> ([(Shape, FxSlot); 4], usize) {
    let [x, y, w, h] = rect_px.map(|v| v / scale);
    let [tl, tr, br, bl] = radii_px.map(|v| v.abs() / scale);
    let base = (
        Shape::rounded(x, y, w, h, tl),
        FxSlot::default().scale(scale).clip(clip, fade),
    );
    let mut out = [base; 4];
    if (tl - tr).abs() < 0.01 && (tl - br).abs() < 0.01 && (tl - bl).abs() < 0.01 {
        return (out, 1);
    }

    let mut len = 0usize;
    let slice_fade = [fade[0], fade[1], fade[2], 0];
    let mut push = |r_pt: f32, sub: [f32; 4]| {
        if sub[2] > sub[0] && sub[3] > sub[1] {
            out[len] = (
                Shape::rounded(x, y, w, h, r_pt),
                FxSlot::default().scale(scale).clip(sub, slice_fade),
            );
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

        for (n, i) in f.rt.instances.iter().enumerate() {
            if i.params[1] != KIND_EFFECT {
                continue;
            }
            let kind = f.rt.marks.get(n).copied().unwrap_or(0);
            if matches!(
                kind,
                COMPOSER_RIM | FOCUS_AURA | TILE_AURA | SEND_BURST | THEME_REVEAL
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
                        at.push(n as u32);
                        layers.push(l);
                        slots.push(slot);
                    }
                }
                _ => {
                    let layer_reduced =
                        reduced || (matches!(kind, FOCUS_AURA | TILE_AURA) && !rim_active);
                    let active_motion = !layer_reduced && rim_active && theme_effects_on;
                    let (slices, slice_len) =
                        corner_shape_slices(i.rect, i.radii, i.clip, i.fade, k);
                    for &(slice_shape, slice_slot) in &slices[..slice_len] {
                        let Some(l) = static_layer(
                            kind,
                            border_override,
                            i.uv,
                            slice_shape,
                            t,
                            active_motion,
                            dark,
                        ) else {
                            continue;
                        };
                        at.push(n as u32);
                        layers.push(l);
                        slots.push(slice_slot);
                    }
                }
            }
        }

        self.animating = layers.iter().any(FxLayer::is_animating);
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
            DesktopBorderFx::MeshGradient,
        ];
        for style in styles {
            for kind in [FOCUS_AURA, TILE_AURA] {
                for dark in [false, true] {
                    let still = border_layer(
                        kind,
                        style,
                        sample_payload(),
                        sample_shape(),
                        1.25,
                        false,
                        dark,
                    );
                    assert!(
                        !still.is_animating(),
                        "border {style:?} (kind={kind}, dark={dark}) must not animate when active_motion=false"
                    );

                    let live = border_layer(
                        kind,
                        style,
                        sample_payload(),
                        sample_shape(),
                        1.25,
                        true,
                        dark,
                    );
                    // Static styles stay 0 FPS even when focused; flowing shaders animate only when focused.
                    match style {
                        DesktopBorderFx::Aura
                        | DesktopBorderFx::Neon
                        | DesktopBorderFx::Dither
                        | DesktopBorderFx::Halftone => {
                            assert!(
                                !live.is_animating(),
                                "static border {style:?} must stay 0 FPS even when active_motion=true"
                            );
                        }
                        DesktopBorderFx::LiquidMetal
                        | DesktopBorderFx::Electric
                        | DesktopBorderFx::MeshGradient => {
                            assert!(
                                live.is_animating(),
                                "animated border {style:?} should animate when active_motion=true"
                            );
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
        }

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
}

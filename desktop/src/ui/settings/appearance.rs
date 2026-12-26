//! Settings → Appearance: the current theme, then how the window draws it.

use rune::{col, el, row as hrow, text, El};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Slider};

use super::{choice, flag, group, row, SettingsTab};
use crate::config::{Appearance, ConfigEdit, Density, Language, Scheme, Shape, TextContrast};
use crate::ui::copy::{tr, tr_ref};
use crate::ui::UiState;

const AMBIENT_WEATHER_OPTIONS: &[(Option<&str>, &str)] = &[
    (None, "Theme"),
    (Some("snow"), "Snow"),
    (Some("rain"), "Rain"),
    (Some("stars"), "Stars"),
    (Some("embers"), "Embers"),
    (Some("particles"), "Particles"),
    (Some("dust"), "Dust"),
    (Some("bloom"), "Bloom"),
    (Some("scanlines"), "Scanlines"),
    (Some("none"), "Off"),
];

const BORDER_FX_OPTIONS: &[(Option<&str>, &str)] = &[
    (None, "Theme"),
    (Some("neon"), "Neon"),
    (Some("electric"), "Electric"),
    (Some("plasma"), "Plasma"),
    (Some("holo"), "Holo"),
    (Some("starlight"), "Starlight"),
    (Some("pulse"), "Pulse"),
    (Some("crystal"), "Crystal"),
    (Some("none"), "Off"),
];

const SEND_BURST_OPTIONS: &[(Option<&str>, &str)] = &[
    (None, "Theme"),
    (Some("sparkles"), "Sparkles"),
    (Some("shockwave"), "Shockwave"),
    (Some("ripple"), "Ripple"),
    (Some("zap"), "Zap"),
    (Some("none"), "Off"),
];

#[allow(clippy::too_many_arguments)]
fn fx_pills(
    k: &Kit,
    language: Language,
    group_key: &str,
    aria_label: &str,
    options: &'static [(Option<&'static str>, &'static str)],
    current: Option<&str>,
    master_on: bool,
    with_burst_preview: bool,
    pick: impl Fn(&mut UiState, Option<&'static str>) + Clone + 'static,
) -> El {
    let total = options.len();
    let mut wrap = hrow()
        .key(format!("pills-{group_key}"))
        .max_w(super::fx_pills_w())
        .gap(4.0)
        .flex_wrap()
        .role("radiogroup")
        .focus_group()
        .label(aria_label.to_string());
    if !super::is_stacked() {
        wrap = wrap.justify_end();
    }
    if !master_on {
        wrap = wrap.opacity(0.55);
    }

    for (idx, &(opt_val, label_key)) in options.iter().enumerate() {
        let selected = current == opt_val;
        let slug = opt_val.unwrap_or("theme");
        let label_str = tr_ref(language, label_key);
        let pick = pick.clone();

        let mut word = text(label_str)
            .font(if selected {
                k.ty.small_medium
            } else {
                k.ty.small
            })
            .color(if selected {
                k.c.text_base
            } else {
                k.c.text_muted
            })
            .a11y_hidden();
        if !selected {
            word = word.group_color(k.c.text_base);
        }

        let mut pill = hrow()
            .key(format!("pill-{group_key}-{slug}"))
            .role("radio")
            .checked(selected)
            .focusable(true)
            .focus_selected(selected)
            .label(label_str)
            .position_in_set(idx + 1, total)
            .h(28.0)
            .px(10.0)
            .center()
            .radius(k.radius.md)
            .children((with_burst_preview && selected && master_on).then(|| {
                crate::ui::fx::send_burst_slot(
                    "appearance-burst-preview",
                    k.radius.md,
                    k.c.bg_accent,
                )
                .inert()
            }))
            .child(word)
            .on_press(move |s: &mut UiState| pick(s, opt_val));

        if selected {
            pill = pill
                .fill(k.c.bg_accent.alpha(if k.dark { 0.22 } else { 0.14 }))
                .border(1.0, k.c.bg_accent.alpha(if k.dark { 0.62 } else { 0.48 }));
        } else {
            pill = k
                .interactive(pill.fill(k.c.layer_02))
                .cursor(rune::Cursor::Pointer);
        }
        wrap = wrap.child(pill);
    }
    wrap
}

/// The current theme as a picture: its Home art (else its wallpaper) across
/// a banner, its name and line over a scrim on the near side, and the way to
/// the gallery. A theme without art shows its colours. Lit, not outlined.
fn banner(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let look = s.look();
    let scheme = s.scheme();
    let (name, line) = crate::theme::apply::current_title()
        .unwrap_or_else(|| (s.cfg.appearance.theme_id.clone(), None));
    let line = line.unwrap_or_default();
    const H: f32 = 176.0;
    const ART_W: f32 = 460.0;
    let radius = k.radius.lg;
    let art = crate::theme::apply::home_artwork(scheme)
        .or_else(|| crate::theme::apply::backdrop(scheme, true));
    let mut banner = el()
        .key("theme-banner")
        .w_full()
        .h(H)
        .radius(radius)
        .clip_rounded(radius)
        .fill(look.emphasis(k.c.layer_02, k.c.bg_accent));
    if let (Some(images), Some(art)) = (s.images.as_ref(), art) {
        // A painting fills the far side, dissolving under the name; a
        // cut-out stands whole beside it.
        banner = banner.child(if art.look.cover {
            crate::ui::art::cover(images, &art, "theme-banner-art", ART_W, H)
                .clip_fade(ART_W * 0.35, 0.0, 0.0, 0.0)
                .pin(None, Some(0.0), Some(0.0), None)
        } else {
            let (pic, _) = crate::ui::art::contained(images, &art, H * 1.7, H - 8.0);
            pic.key("theme-banner-art")
                .pin(None, None, Some(16.0), Some(0.0))
        });
    }
    let theme_tag = tr(language, "Theme").to_uppercase();
    let copy = col()
        .key("theme-banner-copy")
        .h_full()
        .w_full()
        .justify_end()
        .gap(4.0)
        .px(20.0)
        .py(18.0)
        .linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, look.tint(k.c.bg_base, 0.92)),
                (0.45, look.tint(k.c.bg_base, 0.70)),
                (0.7, k.c.bg_base.alpha(0.0)),
            ],
        )
        .child(
            text(theme_tag)
                .font(rune::TextStyle {
                    tracking: 1.2,
                    ..k.ty.small_medium
                })
                .color(k.c.text_accent),
        )
        .child(
            text(name)
                .key("theme-banner-name")
                .font(rune::TextStyle {
                    size: 22.0,
                    line_height: 28.0,
                    ..k.ty.ui_medium
                })
                .color(k.c.text_base),
        )
        .children((!line.is_empty()).then(|| {
            text(line)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .max_w(380.0)
                .max_lines(2)
        }))
        .child(
            hrow()
                .pt(10.0)
                .gap(8.0)
                .children(crate::theme::omarchy::available().then(|| {
                    Button::new(tr_ref(language, "Follow Omarchy theme"))
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Regular)
                        .disabled(s.cfg.appearance.theme_id == crate::theme::omarchy::ID)
                        .on_press(|s: &mut UiState| {
                            s.send(crate::model::commands::Command::ThemeApply(
                                crate::theme::omarchy::ID.into(),
                                Scheme::System,
                            ));
                        })
                        .build(k)
                        .key("follow-omarchy-theme")
                }))
                .child(
                    Button::new(tr_ref(language, "Browse themes"))
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut UiState| super::open(s, SettingsTab::Themes))
                        .build(k)
                        .key("goto-themes"),
                ),
        );
    banner.child(copy.pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)))
}

pub(super) fn page(s: &UiState, k: &Kit) -> Vec<El> {
    let language = s.cfg.general.language;
    let ap = &s.cfg.appearance;
    let scheme = match ap.scheme {
        Scheme::Light => 0,
        Scheme::Dark => 1,
        Scheme::System => 2,
    };
    let density = usize::from(ap.density == Density::Compact);
    let (theme_effects, motion, glass) =
        (ap.theme_effects, ap.reduced_motion, ap.reduced_transparency);
    let effects_title = tr_ref(language, "Theme visual effects");
    let motion_title = tr_ref(language, "Reduce motion");
    let glass_title = tr_ref(language, "Reduce transparency");
    vec![
        banner(s, k),
        group(
            k,
            "appearance-look",
            tr_ref(language, "Look"),
            vec![
                row(
                    k,
                    "scheme",
                    tr_ref(language, "Color scheme"),
                    tr_ref(language, "Follow the system, or keep it light or dark."),
                    if ap.theme_id == crate::theme::omarchy::ID {
                        text(tr_ref(language, "Controlled by Omarchy"))
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                    } else {
                        choice(
                            k,
                            "scheme",
                            &[
                                tr_ref(language, "Light"),
                                tr_ref(language, "Dark"),
                                tr_ref(language, "System"),
                            ],
                            scheme,
                            |s, i| s.set_scheme([Scheme::Light, Scheme::Dark, Scheme::System][i]),
                        )
                    },
                ),
                row(
                    k,
                    "text-size",
                    tr_ref(language, "Text size"),
                    tr_ref(language, "Labels, messages and code scale together."),
                    choice(
                        k,
                        "text-size",
                        &["90%", "100%", "110%", "120%"],
                        Appearance::TEXT_SCALES
                            .iter()
                            .position(|v| (v - ap.text_scale()).abs() < 0.01)
                            .unwrap_or(1),
                        |s, i| s.edit(ConfigEdit::TextScale(Appearance::TEXT_SCALES[i])),
                    ),
                ),
                row(
                    k,
                    "density",
                    tr_ref(language, "Density"),
                    tr_ref(language, "Row heights and spacing."),
                    choice(
                        k,
                        "density",
                        &[tr_ref(language, "Comfortable"), tr_ref(language, "Compact")],
                        density,
                        |s, i| {
                            s.edit(ConfigEdit::Density(
                                [Density::Comfortable, Density::Compact][i],
                            ))
                        },
                    ),
                ),
                row(
                    k,
                    "shape",
                    tr_ref(language, "Corners"),
                    tr_ref(language, "How rounded panels, cards and controls are."),
                    choice(
                        k,
                        "shape",
                        &[
                            tr_ref(language, "Sharp"),
                            tr_ref(language, "Soft"),
                            tr_ref(language, "Round"),
                        ],
                        [Shape::Sharp, Shape::Soft, Shape::Round]
                            .iter()
                            .position(|v| *v == ap.shape)
                            .unwrap_or(1),
                        |s, i| {
                            s.edit(ConfigEdit::Shape(
                                [Shape::Sharp, Shape::Soft, Shape::Round][i],
                            ))
                        },
                    ),
                ),
                row(
                    k,
                    "window-opacity",
                    tr_ref(language, "Window opacity"),
                    tr_ref(language, "Adjust transparency across the entire desktop."),
                    {
                        let custom = ap.custom_opacity();
                        let pct = (custom.unwrap_or(Appearance::DEFAULT_OPACITY) * 100.0).round();
                        let label_text = if glass {
                            tr(language, "Solid (100%)")
                        } else if custom.is_some() {
                            format!("{pct:.0}%")
                        } else {
                            format!("{} · {pct:.0}%", tr_ref(language, "Auto"))
                        };
                        hrow()
                            .gap(10.0)
                            .center_y()
                            .children((custom.is_some() && !glass).then(|| {
                                Button::new(tr_ref(language, "Reset"))
                                    .variant(ButtonVariant::Ghost)
                                    .control_size(ControlSize::Small)
                                    .on_press(|s: &mut UiState| {
                                        s.edit(ConfigEdit::WindowOpacity(None));
                                    })
                                    .build(k)
                                    .key("window-opacity-reset")
                            }))
                            .child(
                                text(label_text)
                                    .font(k.ty.small_medium)
                                    .color(if glass {
                                        k.c.text_faint
                                    } else {
                                        k.c.text_muted
                                    })
                                    .w(72.0),
                            )
                            .child(
                                Slider::new("window-opacity", if glass { 100.0 } else { pct })
                                    .range((Appearance::MIN_OPACITY * 100.0)..=100.0)
                                    .step(1.0)
                                    .label(tr_ref(language, "Window opacity"))
                                    .hide_label()
                                    .value_text(format!("{pct:.0}%"))
                                    .width(156.0)
                                    .disabled(glass)
                                    .on_change(|s: &mut UiState, value, _done| {
                                        let alpha = (value.round() / 100.0)
                                            .clamp(Appearance::MIN_OPACITY, 1.0);
                                        s.edit(ConfigEdit::WindowOpacity(Some(alpha)));
                                    })
                                    .build(k),
                            )
                    },
                ),
                row(
                    k,
                    "text-contrast",
                    tr_ref(language, "Text contrast"),
                    tr_ref(
                        language,
                        "Keep text crisp over wallpapers at low window opacity.",
                    ),
                    {
                        const MODES: [TextContrast; 4] = [
                            TextContrast::Auto,
                            TextContrast::Halo,
                            TextContrast::Outline,
                            TextContrast::Off,
                        ];
                        let picker = choice(
                            k,
                            "text-contrast",
                            &[
                                tr_ref(language, "Auto"),
                                tr_ref(language, "Halo"),
                                tr_ref(language, "Outline"),
                                tr_ref(language, "Off"),
                            ],
                            MODES
                                .iter()
                                .position(|v| *v == ap.text_contrast)
                                .unwrap_or(0),
                            |s, i| s.edit(ConfigEdit::TextContrast(MODES[i])),
                        );
                        if glass {
                            picker.opacity(0.55)
                        } else {
                            picker
                        }
                    },
                ),
                row(
                    k,
                    "split-gap",
                    tr_ref(language, "Split gap"),
                    tr_ref(
                        language,
                        "Space between tiled split panes, down to a 1pt divider.",
                    ),
                    {
                        let custom = ap.custom_split_gap();
                        let gap = ap.split_gap();
                        let label_text = if custom.is_some() {
                            format!("{gap:.0}pt")
                        } else {
                            format!("{} · {gap:.0}pt", tr_ref(language, "Default"))
                        };
                        hrow()
                            .gap(10.0)
                            .center_y()
                            .children(custom.is_some().then(|| {
                                Button::new(tr_ref(language, "Reset"))
                                    .variant(ButtonVariant::Ghost)
                                    .control_size(ControlSize::Small)
                                    .on_press(|s: &mut UiState| {
                                        s.edit(ConfigEdit::SplitGap(None));
                                    })
                                    .build(k)
                                    .key("split-gap-reset")
                            }))
                            .child(
                                text(label_text)
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_muted)
                                    .w(88.0),
                            )
                            .child(
                                Slider::new("split-gap", gap)
                                    .range(Appearance::MIN_SPLIT_GAP..=Appearance::MAX_SPLIT_GAP)
                                    .step(1.0)
                                    .label(tr_ref(language, "Split gap"))
                                    .hide_label()
                                    .value_text(format!("{gap:.0}pt"))
                                    .width(156.0)
                                    .on_change(|s: &mut UiState, value, _done| {
                                        let next = value.round().clamp(
                                            Appearance::MIN_SPLIT_GAP,
                                            Appearance::MAX_SPLIT_GAP,
                                        );
                                        s.edit(ConfigEdit::SplitGap(Some(next)));
                                    })
                                    .build(k),
                            )
                    },
                ),
            ],
        ),
        group(
            k,
            "appearance-fx",
            tr_ref(language, "Visual effects"),
            vec![
                row(
                    k,
                    "theme-effects",
                    effects_title,
                    tr_ref(
                        language,
                        "Ambient weather, parallax, shader borders and interactive bursts.",
                    ),
                    flag(k, "theme-effects", theme_effects, effects_title, move |s| {
                        s.edit(ConfigEdit::ThemeEffects(!theme_effects));
                        if !theme_effects {
                            crate::ui::fx::trigger_kinetic_wake();
                        }
                    }),
                ),
                row(
                    k,
                    "ambient-weather",
                    tr_ref(language, "Ambient weather"),
                    tr_ref(
                        language,
                        "Window-wide weather and atmosphere behind every panel (snow slowly accumulates at the bottom).",
                    ),
                    fx_pills(
                        k,
                        language,
                        "ambient-weather",
                        tr_ref(language, "Ambient weather"),
                        AMBIENT_WEATHER_OPTIONS,
                        ap.ambient_fx.as_deref(),
                        theme_effects,
                        false,
                        |s, opt| s.edit(ConfigEdit::AmbientFx(opt.map(str::to_owned))),
                    ),
                ),
                row(
                    k,
                    "border-fx",
                    tr_ref(language, "Focus border"),
                    tr_ref(
                        language,
                        "GPU shader rim around focused composers and split panes.",
                    ),
                    fx_pills(
                        k,
                        language,
                        "border-fx",
                        tr_ref(language, "Focus border"),
                        BORDER_FX_OPTIONS,
                        ap.border_fx.as_deref(),
                        theme_effects,
                        false,
                        |s, opt| {
                            s.edit(ConfigEdit::BorderFx(opt.map(str::to_owned)));
                            if opt != Some("none") {
                                crate::ui::fx::trigger_kinetic_wake();
                            }
                        },
                    ),
                ),
                row(
                    k,
                    "split-focus-border",
                    tr_ref(language, "Split pane inner border"),
                    tr_ref(
                        language,
                        "Inset HUD shader rim inside the active split pane.",
                    ),
                    {
                        let split_border_on = ap.split_focus_border;
                        let active_master = theme_effects && ap.focus_border_enabled();
                        let toggle = flag(
                            k,
                            "split-focus-border",
                            split_border_on,
                            tr_ref(language, "Split pane inner border"),
                            move |s| {
                                s.edit(ConfigEdit::SplitFocusBorder(!split_border_on));
                                if !split_border_on {
                                    crate::ui::fx::trigger_kinetic_wake();
                                }
                            },
                        );
                        if active_master {
                            toggle
                        } else {
                            toggle.opacity(0.55)
                        }
                    },
                ),
                row(
                    k,
                    "send-burst",
                    tr_ref(language, "Send burst"),
                    tr_ref(
                        language,
                        "One-shot GPU particles when submitting a prompt.",
                    ),
                    fx_pills(
                        k,
                        language,
                        "send-burst",
                        tr_ref(language, "Send burst"),
                        SEND_BURST_OPTIONS,
                        ap.send_burst.as_deref(),
                        theme_effects,
                        true,
                        |s, opt| {
                            s.edit(ConfigEdit::SendBurst(opt.map(str::to_owned)));
                            if opt != Some("none") {
                                crate::ui::fx::trigger_send_burst();
                            }
                        },
                    ),
                ),
            ],
        ),
        group(
            k,
            "appearance-access",
            tr_ref(language, "Accessibility"),
            vec![
                row(
                    k,
                    "motion",
                    motion_title,
                    tr_ref(language, "Large movements become short fades."),
                    flag(k, "motion", motion, motion_title, move |s| {
                        s.edit(ConfigEdit::ReducedMotion(!motion))
                    }),
                ),
                row(
                    k,
                    "glass",
                    glass_title,
                    tr_ref(language, "Glass surfaces and cover art become solid."),
                    flag(k, "glass", glass, glass_title, move |s| {
                        s.edit(ConfigEdit::ReducedTransparency(!glass))
                    }),
                ),
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_effects_toggle_appears_above_reduce_motion_and_updates_config() {
        let (tx, _) = crate::model::commands::channel();
        let state = UiState::new(tx);
        assert!(state.cfg.appearance.theme_effects);

        let mut rt = rune::Runtime::new(
            state,
            |s: &UiState, _| {
                let k = Kit::neutral(true);
                col().w_full().children(page(s, &k))
            },
            (960.0, 1400.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let elements = rt.elements();
        let fx_row = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("set-theme-effects"))
            .expect("set-theme-effects row");
        let motion_row = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("set-motion"))
            .expect("set-motion row");
        assert!(
            fx_row.rect[1] < motion_row.rect[1],
            "Theme visual effects row ({}) must appear above Reduce motion ({})",
            fx_row.rect[1],
            motion_row.rect[1]
        );

        let sw = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("sw-theme-effects"))
            .expect("sw-theme-effects switch");
        rt.pointer_down(sw.rect[0] + sw.rect[2] * 0.5, sw.rect[1] + sw.rect[3] * 0.5);
        rt.pointer_up(sw.rect[0] + sw.rect[2] * 0.5, sw.rect[1] + sw.rect[3] * 0.5);
        rt.frame(0.02);
        assert!(!rt.state.cfg.appearance.theme_effects);
    }

    #[test]
    fn visual_effects_studio_pills_render_and_update_desktop_config() {
        let (tx, _) = crate::model::commands::channel();
        let state = UiState::new(tx);
        assert_eq!(state.cfg.appearance.ambient_fx, None);
        assert_eq!(state.cfg.appearance.border_fx, None);
        assert_eq!(state.cfg.appearance.send_burst, None);

        let mut rt = rune::Runtime::new(
            state,
            |s: &UiState, _| {
                let k = Kit::neutral(true);
                col().w_full().children(page(s, &k))
            },
            (960.0, 1400.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let keys: Vec<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
        assert!(keys.iter().any(|k| k == "appearance-fx"));
        assert!(keys.iter().any(|k| k == "set-ambient-weather"));
        assert!(keys.iter().any(|k| k == "set-border-fx"));
        assert!(keys.iter().any(|k| k == "set-send-burst"));
        assert!(keys.iter().any(|k| k == "appearance-burst-preview"));

        let click = |rt: &mut rune::Runtime<UiState>, key: &str| {
            let el = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing pill {key}"));
            let cx = el.rect[0] + el.rect[2] * 0.5;
            let cy = el.rect[1] + el.rect[3] * 0.5;
            rt.pointer_down(cx, cy);
            rt.pointer_up(cx, cy);
            rt.frame(0.02);
        };

        click(&mut rt, "pill-ambient-weather-snow");
        assert_eq!(rt.state.cfg.appearance.ambient_fx.as_deref(), Some("snow"));

        click(&mut rt, "pill-ambient-weather-theme");
        assert_eq!(rt.state.cfg.appearance.ambient_fx, None);

        click(&mut rt, "pill-border-fx-holo");
        assert_eq!(rt.state.cfg.appearance.border_fx.as_deref(), Some("holo"));

        click(&mut rt, "pill-border-fx-starlight");
        assert_eq!(
            rt.state.cfg.appearance.border_fx.as_deref(),
            Some("starlight")
        );

        click(&mut rt, "pill-border-fx-plasma");
        assert_eq!(rt.state.cfg.appearance.border_fx.as_deref(), Some("plasma"));

        click(&mut rt, "pill-border-fx-none");
        assert_eq!(rt.state.cfg.appearance.border_fx.as_deref(), Some("none"));

        click(&mut rt, "pill-send-burst-shockwave");
        assert_eq!(
            rt.state.cfg.appearance.send_burst.as_deref(),
            Some("shockwave")
        );

        click(&mut rt, "pill-send-burst-none");
        assert_eq!(rt.state.cfg.appearance.send_burst.as_deref(), Some("none"));
    }
}

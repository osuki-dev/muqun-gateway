//! Composer bar.

use super::*;

// ---- Composer Bar -------------------------------------------------------------------------

pub fn composer_bar(s: &UiState, k: &Kit, _layer: &mut Vec<El>, slot: Slot) -> El {
    let language = s.cfg.general.language;
    let enabled = is_slot_enabled(s, slot);

    let icon_color = if enabled {
        k.c.bg_accent
    } else {
        k.c.icon_muted
    };
    let text_accent = k.c.text_accent;
    let toggle = Button::new(tr_ref(language, "Shepherd"))
        .label_with(move |font, ink| {
            let tint = if enabled { text_accent } else { ink };
            row()
                .gap(5.0)
                .center_y()
                .child(icon(&glyphs::WORKFLOW, 13.0).color(icon_color))
                .child(text(tr_ref(language, "Shepherd")).font(font).color(tint))
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(tr(
            language,
            "Shepherd: a Lead plans the work and hands pieces to Bots",
        ))
        .on_press(move |s: &mut UiState| toggle_enabled(s, slot))
        .build(k)
        .key(match slot {
            Slot::Start => "mao-toggle-start",
            Slot::Session => "mao-toggle-session",
        })
        .h(28.0)
        .px(10.0)
        .py(0.0)
        .radius(k.radius.lg)
        .border(0.0, k.c.bg_accent.alpha(0.0));
    let toggle = if enabled {
        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        toggle.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        )
    } else {
        toggle.fill(k.c.layer_02.alpha(0.65))
    };

    row()
        .key(match slot {
            Slot::Start => "mao-bar-start",
            Slot::Session => "mao-bar-session",
        })
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(toggle)
}

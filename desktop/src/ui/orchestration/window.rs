//! Window, tile and dock surfaces.

use super::*;

/// Multi-surface plugin entry so MAO can run inside `Page`, split `Tile`, or right-hand `Dock` Window.
pub fn window_view(
    s: &UiState,
    k: &Kit,
    surface: crate::plugin::PluginSlot,
    layer: &mut Vec<El>,
) -> El {
    match surface {
        crate::plugin::PluginSlot::Page => page_view(s, k, layer),
        _ => window_compact_view(s, k, layer),
    }
}

/// Compact enable toggle rendered inside the unified Desktop Window header
/// (`MaoPlugin::window_actions`) so MAO windows share the same header bar as every other window.
pub fn window_header_actions(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let toggle_slot = if s.selected.is_some() {
        Slot::Session
    } else {
        Slot::Start
    };
    let enabled = is_slot_enabled(s, toggle_slot);
    let label = match (toggle_slot, enabled) {
        (Slot::Session, true) => tr_ref(language, "On for session"),
        (Slot::Session, false) => tr_ref(language, "Enable for session"),
        (Slot::Start, true) => tr_ref(language, "Shepherd enabled"),
        (Slot::Start, false) => tr_ref(language, "Enable Shepherd"),
    };
    Button::new(label)
        .variant(if enabled {
            ButtonVariant::Submit
        } else {
            ButtonVariant::Neutral
        })
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut UiState| toggle_enabled(s, toggle_slot))
        .build(k)
        .key("mao-window-toggle")
}

fn window_compact_view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let toggle_slot = if s.selected.is_some() {
        Slot::Session
    } else {
        Slot::Start
    };
    let coder_id = active_coder_agent(s, toggle_slot);
    let toggle_asid = slot_asid(s, toggle_slot);
    let reviewer = effective_reviewer_for(s, &coder_id, toggle_asid);
    let max_rounds = effective_max_rounds(s, toggle_asid);
    let active_session_run = s
        .selected
        .as_deref()
        .and_then(|asid| s.orchestration.run_for_session(asid));
    let selected_run = s
        .orchestration
        .selected_run
        .as_deref()
        .and_then(|id| s.orchestration.runs.iter().find(|r| r.id == id));
    // Follow the focused session automatically, while honoring turn navigation
    // within the same session (or an explicitly picked run when on Home).
    let run = match (active_session_run, selected_run) {
        (Some(active), Some(sel)) if sel.session_group_key() == active.session_group_key() => {
            Some(sel)
        }
        (Some(active), _) => Some(active),
        (None, Some(sel)) => Some(sel),
        (None, None) => s.orchestration.runs.last(),
    };

    let mut content = col().key("mao-window-body").w_full().gap(4.0);
    if effective_auto_review(s, toggle_asid) {
        content = content.child(row().w_full().px(12.0).pt(12.0).child(reviewer_config_menu(
            s,
            k,
            layer,
            MaoMenuAnchor::Dock(toggle_slot),
            &coder_id,
            &reviewer,
            max_rounds,
            Placement::BottomStart,
        )));
    }

    if let Some(run) = run {
        content = content.child(run_inspector(s, k, run, true));
    } else {
        content = content.child(page_empty(s, k));
    }

    col().key("mao-window").w_full().h_full().min_h(0.0).child(
        col()
            .key("mao-window-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(content)
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .scroll_bar(k),
    )
}

pub(super) fn open_run_diff(s: &mut UiState, target: &str) {
    s.open_session(target);
    s.show_diff = true;
    s.send(Command::RefreshDiff(AgentSessionId(target.to_string())));
}

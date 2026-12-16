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

fn inspected_run(s: &UiState) -> Option<&MaoRun> {
    let active_session_run = (s.mode == Mode::Session && s.active_plugin_page.is_none())
        .then_some(s.selected.as_deref())
        .flatten()
        .and_then(|asid| s.orchestration.run_for_session(asid));
    let selected_run = s
        .orchestration
        .selected_run
        .as_deref()
        .and_then(|id| s.orchestration.runs.iter().find(|r| r.id == id));
    // Follow the focused session automatically, while honoring turn navigation
    // within the same session. Overview/Home explicitly select a run; a
    // parked chat must not override the task the person just opened there.
    match (active_session_run, selected_run) {
        (Some(active), Some(sel)) if sel.session_group_key() == active.session_group_key() => {
            Some(sel)
        }
        (Some(active), _) => Some(active),
        (None, Some(sel)) => Some(sel),
        (None, None) => s.orchestration.runs.last(),
    }
}

fn window_compact_view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let mut content = col().key("mao-window-body").w_full().gap(4.0);
    if let Some(run) = inspected_run(s) {
        if s.orchestration
            .pool_editor
            .as_ref()
            .is_some_and(|editor| editor.run == run.id)
        {
            content = content.children(run_settings::panel(s, k, layer));
        } else {
            content = content
                .child(run_settings::button(s, k, run))
                .child(run_inspector(s, k, run, true));
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_selection_wins_over_parked_chat_and_chat_resumes_following_focus() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("chat-a".into());
        s.orchestration.runs = ["a", "b"]
            .into_iter()
            .map(|name| MaoRun {
                id: name.into(),
                coder_asid: format!("chat-{name}"),
                ..Default::default()
            })
            .collect();
        s.open_plugin_page("mao");
        open_run_inspector(&mut s, "b");
        assert_eq!(inspected_run(&s).unwrap().id, "b");
        assert_eq!(s.selected.as_deref(), Some("chat-a"));
        s.go(Mode::Session);
        assert_eq!(inspected_run(&s).unwrap().id, "a");
    }
}

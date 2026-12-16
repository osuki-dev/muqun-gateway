//! The existing pool editor, scoped explicitly to one orchestration.
use super::*;
use crate::hub::{CallMethod, OrchestrationError, OrchestrationRequest};

#[derive(Debug)]
pub struct Editor {
    pub run: String,
    pub computer: String,
    pub prefs: MaoPrefs,
    pub independent: bool,
    pub rev: u64,
    pub loaded: bool,
    pub ticket: Option<u64>,
    pub error: Option<String>,
}

pub(super) fn open(s: &mut UiState, run: &str) {
    let Some(run) = s.orchestration.runs.iter().find(|r| r.id == run) else {
        return;
    };
    s.orchestration.pool_editor = Some(Editor {
        run: run.id.clone(),
        computer: run.computer.clone(),
        prefs: MaoPrefs::default(),
        independent: false,
        rev: 0,
        loaded: false,
        ticket: None,
        error: None,
    });
    s.orchestration.show_global_pools = false;
    s.menu = None;
    request(s, false);
}

fn request(s: &mut UiState, write: bool) {
    let Some(editor) = s.orchestration.pool_editor.as_mut() else {
        return;
    };
    if editor.ticket.is_some() || (write && !editor.loaded) {
        return;
    }
    let body = write.then(|| {
        serde_json::json!({"base_rev":editor.rev,
        "independent": editor.independent,
        "shepherd_pool": build_role_slice_json(&editor.prefs.shepherd_pool),
        "agent_pool": build_role_slice_json(&editor.prefs.agent_pool)})
    });
    let ticket = s.next_token;
    s.next_token += 1;
    editor.ticket = Some(ticket);
    editor.error = None;
    let computer = editor.computer.clone();
    let path = format!("api/orchestrations/{}/pools", editor.run);
    s.orchestration.pool_tickets.insert(ticket, write);
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: OrchestrationRequest::Call {
            method: if write {
                CallMethod::Put
            } else {
                CallMethod::Get
            },
            path,
            body,
        },
    });
}

pub(super) fn on_answer(
    s: &mut UiState,
    ticket: u64,
    result: &Result<serde_json::Value, OrchestrationError>,
) -> bool {
    let Some(write) = s.orchestration.pool_tickets.remove(&ticket) else {
        return false;
    };
    let Some(editor) = s
        .orchestration
        .pool_editor
        .as_mut()
        .filter(|e| e.ticket == Some(ticket))
    else {
        return true;
    };
    editor.ticket = None;
    match result {
        Ok(value) => {
            let conflict = value.get("conflict");
            let value = conflict.unwrap_or(value);
            editor.rev = value.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
            editor.independent = value
                .get("independent")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            editor.prefs.shepherd_pool = parse_role_slice_json(
                value
                    .get("shepherd_pool")
                    .and_then(|v| v.as_array())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            editor.prefs.agent_pool = parse_role_slice_json(
                value
                    .get("agent_pool")
                    .and_then(|v| v.as_array())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            editor.loaded = true;
            if conflict.is_some() {
                editor.error = Some("Configuration changed on another device. Review the latest settings before saving.".into());
            } else if write {
                s.notify(
                    ToastLevel::Info,
                    tr(s.cfg.general.language, "Orchestration model pools saved"),
                    None,
                );
            }
        }
        Err(error) => editor.error = Some(error.message.clone()),
    }
    true
}

pub(super) fn button(s: &UiState, k: &Kit, run: &MaoRun) -> El {
    let id = run.id.clone();
    Button::new(tr_ref(s.cfg.general.language, "Model configuration"))
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut UiState| open(s, &id))
        .build(k)
        .key(format!("mao-pools-open-{}", run.id))
}

pub(super) fn panel(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let editor = s.orchestration.pool_editor.as_ref()?;
    let busy = editor.ticket.is_some();
    let language = s.cfg.general.language;
    let title = s
        .orchestration
        .runs
        .iter()
        .find(|r| r.id == editor.run)
        .map(|r| session_display_title(s, r))
        .unwrap_or_default();
    let mut card = col().key("mao-scoped-pools").w_full().gap(10.0).padding(12.0)
        .radius(k.radius.md).fill(k.c.layer_01).border(1.0, k.c.border_weak)
        .child(text(format!("{} · {title}", tr_ref(language, "Model configuration"))).font(k.ty.small_medium).wrap())
        .child(row().gap(8.0).flex_wrap().children([
            Button::new(tr_ref(language, "Follow global settings"))
                .variant(if !editor.independent { ButtonVariant::Submit } else { ButtonVariant::Neutral })
                .disabled(busy || !editor.loaded).on_press(|s: &mut UiState| {
                    if let Some(e) = s.orchestration.pool_editor.as_mut() { e.independent = false; }
                    s.menu = None;
                }).build(k),
            Button::new(tr_ref(language, "Configure this orchestration"))
                .variant(if editor.independent { ButtonVariant::Submit } else { ButtonVariant::Neutral })
                .disabled(busy || !editor.loaded).on_press(|s: &mut UiState| {
                    if let Some(e) = s.orchestration.pool_editor.as_mut() { e.independent = true; }
                }).build(k),
        ]))
        .child(text(tr_ref(language, "On quota exhaustion, switch in priority order within the effective pool only. If none is available, pause."))
            .font(k.ty.small).color(k.c.text_muted).wrap());
    if let Some(error) = &editor.error {
        card = card.child(
            text(error.clone())
                .font(k.ty.small)
                .color(k.c.danger.fg)
                .wrap(),
        );
    }
    if editor.loaded && !busy {
        if editor.independent {
            card = card.child(settings_view::scoped_pool_rows(s, k, layer));
        } else {
            card = card.child(text(tr_ref(language, "Uses the latest global Lead and Bot pools. Saving this choice removes the local override."))
                .font(k.ty.small).color(k.c.text_muted).wrap());
        }
    }
    card = card.child(
        row().gap(8.0).children([
            Button::new(tr_ref(language, "Save"))
                .variant(ButtonVariant::Submit)
                .disabled(busy || !editor.loaded)
                .on_press(|s: &mut UiState| request(s, true))
                .build(k),
            Button::new(tr_ref(language, "Refresh"))
                .disabled(busy)
                .on_press(|s: &mut UiState| request(s, false))
                .build(k),
            Button::new(tr_ref(language, "Close"))
                .variant(ButtonVariant::GhostMuted)
                .on_press(|s: &mut UiState| {
                    s.orchestration.pool_editor = None;
                    s.menu = None;
                })
                .build(k),
        ]),
    );
    Some(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_scoped_settings_answers_cannot_replace_another_runs_editor_or_global_pools() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.ui.mao.agent_pool = vec![MaoRoleConfig {
            agent: "codex".into(),
            model: None,
            machine: None,
        }];
        let global = s.cfg.ui.mao.clone();
        s.orchestration.runs = vec![
            MaoRun {
                id: "first".into(),
                ..Default::default()
            },
            MaoRun {
                id: "second".into(),
                ..Default::default()
            },
        ];
        open(&mut s, "first");
        let old = s
            .orchestration
            .pool_editor
            .as_ref()
            .unwrap()
            .ticket
            .unwrap();
        open(&mut s, "second");
        let current = s
            .orchestration
            .pool_editor
            .as_ref()
            .unwrap()
            .ticket
            .unwrap();
        let answer = Ok(
            serde_json::json!({"rev":7,"independent":true,"shepherd_pool":[],
            "agent_pool":[{"agent":"opencode","model":"opencode-go/flash","variant":"max"}]}),
        );
        assert!(on_answer(&mut s, old, &answer));
        assert!(!s.orchestration.pool_editor.as_ref().unwrap().loaded);
        assert!(on_answer(&mut s, current, &answer));
        let editor = s.orchestration.pool_editor.as_ref().unwrap();
        assert_eq!(editor.run, "second");
        assert_eq!(
            editor.prefs.agent_pool[0]
                .model
                .as_ref()
                .unwrap()
                .provider_id,
            "opencode-go"
        );
        assert_eq!(s.cfg.ui.mao, global);
        let write_ticket = s.next_token;
        request(&mut s, true);
        assert_eq!(
            s.orchestration.pool_editor.as_ref().unwrap().ticket,
            Some(write_ticket)
        );
        assert!(on_answer(
            &mut s,
            write_ticket,
            &Ok(serde_json::json!({"conflict": {
                "rev":8,"independent":false,"shepherd_pool":[],"agent_pool":[]
            }}))
        ));
        let editor = s.orchestration.pool_editor.as_ref().unwrap();
        assert_eq!(editor.rev, 8);
        assert!(!editor.independent);
        assert!(editor.error.is_some());
        assert_eq!(s.cfg.ui.mao, global);
    }
}

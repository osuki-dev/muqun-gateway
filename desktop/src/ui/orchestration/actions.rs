//! Run buttons turned into gateway commands.
//!
//! The gateway says what may be done with a run (`attention.actions`); each
//! offered action becomes one button, and a press sends one command to the
//! run's own computer. Nothing here changes a run: its next state arrives as
//! a view from the gateway.

use super::*;
use crate::hub::{CallMethod, OrchestrationRequest};

/// Where the buttons are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Banner,
    BannerCompact,
    Detail,
}

/// One button of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Act {
    Resume,
    RetryItem,
    Rework,
    Approve,
    Pause,
    Freeze,
    SkipItem,
    Cancel,
    /// Today's compact banner on a run whose review asked for changes:
    /// opens the inspector (a gateway without the step-2 controls).
    Review,
    /// Today's banner on a run that failed for quota: moves the session to
    /// the next healthy agent (a gateway without the step-2 controls).
    SwitchToFallback,
}

/// The gateway's action names, in the order their buttons are drawn: the
/// primary ones first.
const ORDER: [(Act, &str); 8] = [
    (Act::Resume, "resume"),
    (Act::RetryItem, "retry_item"),
    (Act::Rework, "rework"),
    (Act::Approve, "approve"),
    (Act::Pause, "pause"),
    (Act::Freeze, "freeze"),
    (Act::SkipItem, "skip_item"),
    (Act::Cancel, "cancel"),
];

/// Actions only a gateway with `agent_orchestration_control_v2` offers.
const V2_ONLY: [&str; 6] = [
    "requirement",
    "pause",
    "freeze",
    "resume",
    "retry_item",
    "skip_item",
];

/// Whether `run`'s gateway takes the step-2 controls
/// (`agent_orchestration_control_v2`). The desktop keeps no capability list
/// per computer, so the run's own view tells: such a gateway sends `hold`
/// with every run, and offers `requirement` on every unfinished one.
pub(super) fn speaks_v2(run: &MaoRun) -> bool {
    !run.v2.hold.kind.is_empty()
        || run
            .attention
            .as_ref()
            .is_some_and(|a| a.actions.iter().any(|x| V2_ONLY.contains(&x.as_str())))
}

/// The buttons `run` gets at `place`, in drawing order.
pub(super) fn offered(s: &UiState, run: &MaoRun, place: Place) -> Vec<Act> {
    if !speaks_v2(run) {
        return todays(s, run, place);
    }
    let Some(attention) = run.attention.as_ref() else {
        return Vec::new();
    };
    let item = attention
        .params
        .item
        .as_deref()
        .is_some_and(|i| !i.is_empty());
    ORDER
        .iter()
        .filter(|(_, name)| attention.actions.iter().any(|a| a == name))
        .map(|(act, _)| *act)
        // An item action names its item.
        .filter(|act| item || !matches!(act, Act::RetryItem | Act::SkipItem))
        .collect()
}

/// The buttons of a gateway without the step-2 controls, by phase.
fn todays(s: &UiState, run: &MaoRun, place: Place) -> Vec<Act> {
    match (&run.phase, place) {
        (MaoPhase::ChangesRequested { .. } | MaoPhase::Failed { .. }, Place::Detail) => {
            vec![Act::Rework, Act::Approve]
        }
        (_, Place::Detail) if run.is_active() => vec![Act::Cancel],
        (_, Place::Detail) => Vec::new(),
        (MaoPhase::Coding { .. } | MaoPhase::Reviewing { .. }, _) => vec![Act::Cancel],
        (MaoPhase::ChangesRequested { .. }, Place::BannerCompact) => vec![Act::Review],
        (MaoPhase::ChangesRequested { .. }, _) => vec![Act::Approve, Act::Rework],
        (MaoPhase::Failed { error }, _)
            if muqun_gateway::orchestration::is_quota_or_capacity_error(error)
                && next_healthy_fallback_role(s, &run.coder.agent).is_some() =>
        {
            vec![Act::SwitchToFallback]
        }
        _ => Vec::new(),
    }
}

/// One button per offered action.
pub(super) fn buttons(s: &UiState, k: &Kit, run: &MaoRun, place: Place) -> Vec<El> {
    let language = s.cfg.general.language;
    let banner = place != Place::Detail;
    let prefix = if banner { "mao-banner" } else { "mao-detail" };
    offered(s, run, place)
        .into_iter()
        .map(|act| {
            let (label, variant, key) = match act {
                Act::Resume => (tr(language, "Resume"), ButtonVariant::Submit, "resume"),
                Act::RetryItem => (tr(language, "Retry"), ButtonVariant::Submit, "retry-item"),
                Act::Rework => (rework_label(s, run, place), ButtonVariant::Submit, "rework"),
                Act::Approve if banner => (
                    tr(language, "Mark approved"),
                    ButtonVariant::GhostMuted,
                    "approve",
                ),
                Act::Approve => (
                    tr(language, "Accept & finish"),
                    ButtonVariant::Neutral,
                    "approve",
                ),
                Act::Pause => (tr(language, "Pause"), ButtonVariant::Neutral, "pause"),
                Act::Freeze => (tr(language, "Freeze"), ButtonVariant::GhostMuted, "freeze"),
                Act::SkipItem => (tr(language, "Skip"), ButtonVariant::Neutral, "skip-item"),
                Act::Cancel => (tr(language, "Stop"), ButtonVariant::GhostMuted, "stop"),
                Act::Review => (tr(language, "Review"), ButtonVariant::Submit, "review"),
                Act::SwitchToFallback => (
                    tr(language, "Switch & continue"),
                    ButtonVariant::Submit,
                    "switch-quota",
                ),
            };
            let id = run.id.clone();
            Button::new(label)
                .variant(variant)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| press(s, &id, act))
                .build(k)
                .key(format!("{prefix}-{key}"))
        })
        .collect()
}

fn rework_label(s: &UiState, run: &MaoRun, place: Place) -> String {
    let language = s.cfg.general.language;
    if place == Place::BannerCompact {
        return tr(language, "Rework");
    }
    let excluded = s.orchestration.excluded_findings.get(&run.id);
    let selected = run
        .findings
        .iter()
        .enumerate()
        .filter(|(i, _)| excluded.is_none_or(|ex| !ex.contains(i)))
        .count();
    match place {
        Place::Detail if selected > 0 => {
            format!("{} ({selected})", tr_ref(language, "Fix selected issues"))
        }
        Place::Detail if matches!(run.phase, MaoPhase::Failed { .. }) => {
            tr(language, "Retry round")
        }
        Place::Banner if !run.findings.is_empty() => {
            format!("{} ({selected})", tr_ref(language, "Fix selected"))
        }
        _ => tr(language, "Continue rework"),
    }
}

/// The inspector's other choices for a failed item: run it again on a pool
/// entry instead of the same model. Empty unless `retry_item` is offered.
pub(super) fn retry_choices(s: &UiState, k: &Kit, run: &MaoRun) -> Option<El> {
    if !speaks_v2(run) || !offered(s, run, Place::Detail).contains(&Act::RetryItem) {
        return None;
    }
    let language = s.cfg.general.language;
    let pool = build_role_slice_json(&s.cfg.ui.mao.agent_pool);
    if pool.is_empty() {
        return None;
    }
    let mut choices = row()
        .key("mao-detail-retry-with")
        .w_full()
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(
            text(tr(language, "Retry with"))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        );
    for (idx, spec) in pool.into_iter().enumerate() {
        let agent = spec
            .get("agent")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let label = match spec.get("model").and_then(|v| v.as_str()) {
            Some(model) => format!("{} · {model}", s.agent_name(agent)),
            None => s.agent_name(agent),
        };
        let id = run.id.clone();
        choices = choices.child(
            Button::new(label)
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| retry_item(s, &id, Some(spec.clone())))
                .build(k)
                .key(format!("mao-detail-retry-with-{idx}")),
        );
    }
    Some(choices)
}

/// What pressing `act` on run `run_id` does.
pub(super) fn press(s: &mut UiState, run_id: &str, act: Act) {
    match act {
        Act::Rework => continue_rework(s, run_id),
        Act::Approve => mark_approved(s, run_id),
        Act::Cancel => cancel_run(s, run_id),
        Act::Pause => pause(s, run_id, "after_turn"),
        Act::Freeze => pause(s, run_id, "freeze"),
        Act::Resume => resume(s, run_id),
        Act::RetryItem => retry_item(s, run_id, None),
        Act::SkipItem => {
            if let Some(item) = failed_item(s, run_id) {
                call(s, run_id, format!("{run_id}/items/{item}/skip"), None);
            }
        }
        Act::Review => open_run_inspector(s, run_id),
        Act::SwitchToFallback => {
            if let Some(asid) = s
                .orchestration
                .runs
                .iter()
                .find(|r| r.id == run_id)
                .map(|r| r.coder_asid.clone())
            {
                switch_session_to_fallback(s, &asid);
            }
        }
    }
}

fn pause(s: &mut UiState, run_id: &str, mode: &str) {
    let body = serde_json::json!({ "mode": mode });
    call(s, run_id, format!("{run_id}/pause"), Some(body));
}

/// Resume, with the note typed for this run, if any.
fn resume(s: &mut UiState, run_id: &str) {
    let body = take_note(s, run_id).map(|note| serde_json::json!({ "note": note }));
    call(s, run_id, format!("{run_id}/resume"), body);
}

/// Run the failed item again: with `agent` (a pool entry), or on the same
/// model when `None`.
pub(super) fn retry_item(s: &mut UiState, run_id: &str, agent: Option<serde_json::Value>) {
    let Some(item) = failed_item(s, run_id) else {
        return;
    };
    let body = agent.map(|agent| serde_json::json!({ "agent": agent }));
    call(s, run_id, format!("{run_id}/items/{item}/retry"), body);
}

/// The item the run's attention names.
fn failed_item(s: &UiState, run_id: &str) -> Option<String> {
    s.orchestration
        .runs
        .iter()
        .find(|r| r.id == run_id)?
        .attention
        .as_ref()?
        .params
        .item
        .clone()
        .filter(|item| !item.is_empty())
}

/// The note typed in the inspector for `run_id`, taken out of the field.
pub(super) fn take_note(s: &mut UiState, run_id: &str) -> Option<String> {
    let mine = s
        .orchestration
        .rework_note_run
        .as_deref()
        .is_none_or(|id| id == run_id);
    let note = s.orchestration.rework_note.text.trim().to_string();
    if !mine || note.is_empty() {
        return None;
    }
    s.orchestration.rework_note = TextEdit::new("");
    s.orchestration.rework_note_run = None;
    Some(note)
}

fn call(s: &mut UiState, run_id: &str, path: String, body: Option<serde_json::Value>) {
    send(
        s,
        run_id,
        OrchestrationRequest::Call {
            method: CallMethod::Post,
            path,
            body,
        },
    );
}

/// Send `request` about run `run_id` to the computer the run lives on, which
/// need not be the one shown.
pub(super) fn send(s: &mut UiState, run_id: &str, request: OrchestrationRequest) {
    let Some(computer) = s
        .orchestration
        .runs
        .iter()
        .find(|r| r.id == run_id)
        .map(|r| crate::config::normalize_active_computer(&r.computer))
    else {
        return;
    };
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request,
    });
}

/// The gateway's answer to a button: an error shows the error toast; a
/// refusal (`409 action_unavailable`, `{"conflict": {"run": <view>}}`) and an
/// accepted command both carry the run as it now stands, which is taken.
// Called from `on_gateway_orchestration` once it knows a button's tickets.
#[allow(dead_code)]
pub(super) fn on_control_answer(
    s: &mut UiState,
    computer: &str,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
    let language = s.cfg.general.language;
    let answer = match result {
        Ok(answer) => answer,
        Err(err) => {
            s.notify(
                ToastLevel::Error,
                tr(language, "Shepherd action failed"),
                Some(err.message),
            );
            return;
        }
    };
    let view = match answer.get("conflict") {
        Some(conflict) => {
            s.notify(
                ToastLevel::Warning,
                tr(language, "That action is no longer available"),
                None,
            );
            conflict.get("run").cloned()
        }
        None => Some(answer),
    };
    let Some(view) = view else {
        return;
    };
    let Some(run) = view.get("run") else {
        return;
    };
    let computer = crate::config::normalize_active_computer(computer);
    if merge_gateway_run(s, &computer, run, Some(&view)).is_some() {
        s.sync_watch();
        persist_runs(s);
    }
}

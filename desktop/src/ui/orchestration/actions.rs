//! Run buttons turned into gateway commands.
//!
//! The gateway says what may be done with a run (`attention.actions`); each
//! offered action becomes one button, and a press sends one command to the
//! run's own computer. Nothing here changes a run: its next state arrives as
//! a view, in the command's answer or as an event.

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Act {
    Resume,
    /// The item is the one named when the button was drawn.
    RetryItem(String),
    Rework,
    Approve,
    Pause,
    Freeze,
    SkipItem(String),
    Cancel,
    /// Today's compact banner on a run whose review asked for changes:
    /// opens the inspector (a run without `attention`).
    Review,
    /// Today's banner on a run that failed for quota: moves the session to
    /// the next healthy agent (a run without `attention`).
    SwitchToFallback,
}

/// A command sent for a button, until its answer arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlPress {
    pub run: String,
    /// The computer the command went to.
    pub computer: String,
    /// When it was sent (a monotonic clock): a press older than
    /// [`PRESS_HOLD`] no longer holds the run's buttons.
    pub sent: std::time::Instant,
    /// Which command it is: the action, its item, its mode and the agent it
    /// asks for. A new press of the same command reuses this press's
    /// `client_ref` until an answer arrives.
    pub command: String,
    /// Sent with the command, so a resend of the same press is one command
    /// to the gateway.
    pub client_ref: String,
    /// The note sent with it: the field keeps it until the command succeeds.
    pub note: Option<String>,
    /// A rework: its success is announced.
    pub rework: bool,
}

/// The gateway's action names, in the order their buttons are drawn: the
/// primary ones first.
const ORDER: [&str; 8] = [
    "resume",
    "retry_item",
    "rework",
    "approve",
    "pause",
    "freeze",
    "skip_item",
    "cancel",
];

/// The buttons `run` gets at `place`, in drawing order. A run with an
/// `attention` gets exactly the actions it lists; only a run without one
/// keeps the buttons of its phase.
pub(super) fn offered(s: &UiState, run: &MaoRun, place: Place) -> Vec<Act> {
    let Some(attention) = run.attention.as_ref() else {
        return todays(s, run, place);
    };
    let item = attention
        .params
        .item
        .as_deref()
        .filter(|item| plain_segment(item))
        .map(str::to_string);
    ORDER
        .iter()
        .filter(|name| attention.actions.iter().any(|a| a == *name))
        .filter_map(|name| {
            Some(match *name {
                "resume" => Act::Resume,
                "retry_item" => Act::RetryItem(item.clone()?),
                "rework" => Act::Rework,
                "approve" => Act::Approve,
                "pause" => Act::Pause,
                "freeze" => Act::Freeze,
                "skip_item" => Act::SkipItem(item.clone()?),
                _ => Act::Cancel,
            })
        })
        .collect()
}

/// Whether `id` can stand as one segment of a URL path.
fn plain_segment(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The buttons of a run the gateway sent no `attention` for, by phase.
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

/// How long a press holds its run's buttons at most: the request's timeout
/// (120 s) and a margin. An answer that never comes cannot hold them longer.
pub(super) const PRESS_HOLD: std::time::Duration = std::time::Duration::from_secs(130);

/// Whether `press` still holds its run's buttons: it is recent, and its
/// computer was not forgotten.
fn live(s: &UiState, press: &ControlPress, now: std::time::Instant) -> bool {
    now.saturating_duration_since(press.sent) < PRESS_HOLD
        && !s.forgotten_computers.contains(&press.computer)
}

/// Whether a command for run `run_id` is waiting for its answer.
pub(super) fn pending(s: &UiState, run_id: &str) -> bool {
    pending_at(s, run_id, std::time::Instant::now())
}

/// [`pending`] at `now`.
pub(super) fn pending_at(s: &UiState, run_id: &str, now: std::time::Instant) -> bool {
    s.orchestration
        .control_tickets
        .values()
        .any(|press| press.run == run_id && live(s, press, now))
}

/// One button per offered action; disabled while a command for the run is
/// in flight.
pub(super) fn buttons(s: &UiState, k: &Kit, run: &MaoRun, place: Place) -> Vec<El> {
    let language = s.cfg.general.language;
    let banner = place != Place::Detail;
    let prefix = if banner { "mao-banner" } else { "mao-detail" };
    let busy = pending(s, &run.id);
    offered(s, run, place)
        .into_iter()
        .filter(|act| {
            !matches!(act, Act::Freeze) || (place == Place::Detail && details_expanded(s, run))
        })
        .map(|act| {
            let (label, variant, key) = match &act {
                Act::Resume => (tr(language, "Resume"), ButtonVariant::Submit, "resume"),
                Act::RetryItem(_) => (tr(language, "Retry"), ButtonVariant::Submit, "retry-item"),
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
                Act::SkipItem(_) => (tr(language, "Skip"), ButtonVariant::Neutral, "skip-item"),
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
                .disabled(busy && sends(&act))
                .on_press(move |s: &mut UiState| press(s, &id, act.clone()))
                .build(k)
                .key(format!("{prefix}-{key}"))
        })
        .collect()
}

/// Whether `act` sends a command to the gateway.
fn sends(act: &Act) -> bool {
    !matches!(act, Act::Review | Act::SwitchToFallback)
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
    let item = offered(s, run, Place::Detail)
        .into_iter()
        .find_map(|act| match act {
            Act::RetryItem(item) => Some(item),
            _ => None,
        })?;
    let language = s.cfg.general.language;
    let pool = build_role_slice_json(&s.cfg.ui.mao.agent_pool);
    if pool.is_empty() {
        return None;
    }
    let busy = pending(s, &run.id);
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
        let item = item.clone();
        choices = choices.child(
            Button::new(label)
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .disabled(busy)
                .on_press(move |s: &mut UiState| {
                    retry_item(s, &id, &item, Some(spec.clone()), std::time::Instant::now())
                })
                .build(k)
                .key(format!("mao-detail-retry-with-{idx}")),
        );
    }
    Some(choices)
}

/// What pressing `act` on run `run_id` does. A press while a command for
/// the run is in flight sends nothing.
pub(super) fn press(s: &mut UiState, run_id: &str, act: Act) {
    press_at(s, run_id, act, std::time::Instant::now());
}

/// [`press`] at `now`.
pub(super) fn press_at(s: &mut UiState, run_id: &str, act: Act, now: std::time::Instant) {
    if sends(&act) && pending_at(s, run_id, now) {
        return;
    }
    match act {
        Act::Rework => rework(s, run_id, now),
        Act::Approve => {
            call(s, run_id, "approve", serde_json::json!({}), None, now);
        }
        Act::Cancel => {
            call(s, run_id, "cancel", serde_json::json!({}), None, now);
        }
        Act::Pause => pause(s, run_id, "after_turn", now),
        Act::Freeze => pause(s, run_id, "freeze", now),
        Act::Resume => {
            let note = typed_note(s, run_id);
            let mut body = serde_json::json!({});
            if let Some(note) = &note {
                body["note"] = serde_json::json!(note);
            }
            call(s, run_id, "resume", body, note, now);
        }
        Act::RetryItem(item) => retry_item(s, run_id, &item, None, now),
        Act::SkipItem(item) => {
            let path = format!("items/{item}/skip");
            call(s, run_id, &path, serde_json::json!({}), None, now);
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

fn pause(s: &mut UiState, run_id: &str, mode: &str, now: std::time::Instant) {
    let body = serde_json::json!({ "mode": mode });
    call(s, run_id, "pause", body, None, now);
}

/// Another round, with the findings picked and the note typed for it.
fn rework(s: &mut UiState, run_id: &str, now: std::time::Instant) {
    let note = typed_note(s, run_id);
    let Some(run) = s.orchestration.runs.iter().find(|r| r.id == run_id) else {
        return;
    };
    let mut body = serde_json::json!({});
    if let Some(note) = &note {
        let prior = run.review_summary.trim();
        body["feedback"] = serde_json::json!(if prior.is_empty() {
            note.clone()
        } else {
            format!("{prior}\n\nAdditional user guidance:\n{note}")
        });
    }
    if !run.findings.is_empty() {
        let excluded = s.orchestration.excluded_findings.get(run_id);
        let indices: Vec<usize> = (0..run.findings.len())
            .filter(|i| excluded.is_none_or(|ex| !ex.contains(i)))
            .collect();
        body["selected_findings"] = serde_json::json!(indices);
    }
    if let Some(ticket) = call(s, run_id, "rework", body, note, now) {
        if let Some(press) = s.orchestration.control_tickets.get_mut(&ticket) {
            press.rework = true;
        }
    }
}

/// Run the failed `item` again: with `agent` (a pool entry), or on the same
/// model when `None`.
pub(super) fn retry_item(
    s: &mut UiState,
    run_id: &str,
    item: &str,
    agent: Option<serde_json::Value>,
    now: std::time::Instant,
) {
    if pending_at(s, run_id, now) || !plain_segment(item) {
        return;
    }
    let mut body = serde_json::json!({});
    if let Some(agent) = agent {
        body["agent"] = agent;
    }
    call(s, run_id, &format!("items/{item}/retry"), body, None, now);
}

/// The note typed in the inspector for `run_id`. It stays in its field until
/// the command it goes with succeeds.
fn typed_note(s: &UiState, run_id: &str) -> Option<String> {
    let mine = s
        .orchestration
        .rework_note_run
        .as_deref()
        .is_none_or(|id| id == run_id);
    let note = s.orchestration.rework_note.text.trim();
    (mine && !note.is_empty()).then(|| note.to_string())
}

/// POST `{run}/{action}` with `body` and a `client_ref`, to the computer
/// the run lives on (which need not be the one shown). Returns the ticket,
/// or `None` when the run is not held.
///
/// The `client_ref` is fresh, unless an earlier press of the same command
/// for this run got no answer yet (it outlived [`PRESS_HOLD`] while its
/// request was still on its way): then it is that press's, so the gateway
/// runs the command once.
fn call(
    s: &mut UiState,
    run_id: &str,
    action: &str,
    mut body: serde_json::Value,
    note: Option<String>,
    now: std::time::Instant,
) -> Option<u64> {
    let computer = s
        .orchestration
        .runs
        .iter()
        .find(|r| r.id == run_id)
        .map(|r| crate::config::normalize_active_computer(&r.computer))?;
    let mut command = match body.get("mode").and_then(|mode| mode.as_str()) {
        Some(mode) => format!("{action}#{mode}"),
        None => action.to_string(),
    };
    // A retry with another agent is another command.
    if let Some(agent) = body.get("agent") {
        command.push_str(&format!("@{agent}"));
    }
    // The unanswered press of this command takes its place; presses for a
    // forgotten computer go.
    let earlier: Vec<u64> = s
        .orchestration
        .control_tickets
        .iter()
        .filter(|(_, press)| {
            (press.run == run_id && press.command == command)
                || s.forgotten_computers.contains(&press.computer)
        })
        .map(|(ticket, _)| *ticket)
        .collect();
    let mut reused = None;
    for ticket in earlier {
        if let Some(press) = s.orchestration.control_tickets.remove(&ticket) {
            if press.run == run_id && press.command == command {
                reused = Some(press.client_ref);
            }
        }
    }
    let client_ref = reused.unwrap_or_else(|| format!("desk-{}", uuid::Uuid::new_v4().simple()));
    body["client_ref"] = serde_json::json!(client_ref);
    let ticket = s.next_token;
    s.next_token += 1;
    s.orchestration.control_tickets.insert(
        ticket,
        ControlPress {
            run: run_id.to_string(),
            computer: computer.clone(),
            sent: now,
            command,
            client_ref,
            note,
            rework: false,
        },
    );
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: OrchestrationRequest::Call {
            method: CallMethod::Post,
            path: format!("{run_id}/{action}"),
            body: Some(body),
        },
    });
    Some(ticket)
}

/// The gateway's answer to a button.
/// - An error shows the error toast; the note stays in its field.
/// - A refusal (`409 action_unavailable`, `{"conflict": {"run": <view>}}`)
///   shows a warning and takes the run as the answer shows it.
/// - Success takes the run from the answer and clears the note sent.
pub(super) fn on_control_answer(
    s: &mut UiState,
    computer: &str,
    press: ControlPress,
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
        None => {
            if let Some(note) = &press.note {
                if s.orchestration.rework_note.text.trim() == note {
                    s.orchestration.rework_note = TextEdit::new("");
                    s.orchestration.rework_note_run = None;
                }
            }
            if press.rework {
                s.notify(
                    ToastLevel::Info,
                    tr(language, "Shepherd rework dispatched"),
                    None,
                );
            }
            Some(answer)
        }
    };
    let Some(view) = view else {
        return;
    };
    let Some(run) = view.get("run") else {
        return;
    };
    let computer = if computer.is_empty() || computer == "self" {
        "local"
    } else {
        computer
    };
    if merge_gateway_run(s, computer, run, Some(&view)).is_some() {
        s.sync_watch();
        persist_runs(s);
    }
}

//! One line on what a run is doing and whether it needs the user, decided by
//! the gateway so every client shows the same thing: version 2, which also
//! names the buttons a client may show (`actions`). Every command a client
//! sends is checked against the same list (`kernel::decide`).

use crate::orchestration::Phase;
use serde::Serialize;

use super::kernel::types::{GateStatus, Hold, ItemStatus, PauseMode, Role, VerifyRun};
use super::{Run, RunState};
use crate::tasks::domain::TaskState;
use crate::tasks::service::TaskView;

/// Review rounds a run's gate allows before the person decides.
pub(crate) const MAX_REVIEW_ROUNDS: u8 = 2;

/// The status a Bot item gets when its own question (`tasks.complete` with
/// outcome `blocked`) went to the Lead: it does not need the person.
pub(crate) const BOT_QUESTION: &str = "blocked";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Attention {
    /// `working`, `waiting_children`, `needs_you`, `paused`,
    /// `waiting_quota`, `done`, `failed` or `cancelled`.
    pub state: &'static str,
    pub line: String,
    /// What the user may do now: `pause`, `freeze`, `resume`, `approve`,
    /// `rework`, `cancel`, `retry_item`, `skip_item`, `requirement`.
    pub actions: Vec<&'static str>,
    /// Which situation `line` describes, so a client can show its own text.
    pub code: &'static str,
    /// The values `line` uses.
    pub params: AttentionParams,
}

/// The values of an attention line; a key is sent only when the line uses
/// it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct AttentionParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    /// The task id of the item the line is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// Whether `attention` looks at the task tree for this run. A run whose
/// state already decides it (rows 1-13) does not need one read.
pub(crate) fn reads_tasks(run: &Run) -> bool {
    decided_by_state(&run.state).is_none()
}

/// Whether the run has finished: its attention is `done`, `failed` or
/// `cancelled`. Those come from the state alone, so no task tree is read.
pub(crate) fn finished(run: &Run) -> bool {
    finished_state(&run.state)
}

/// [`finished`] for a bare state.
pub(crate) fn finished_state(state: &RunState) -> bool {
    matches!(
        of_state(state, false, 0).state,
        "done" | "failed" | "cancelled"
    )
}

/// The run's attention from its state and its task tree as observed. The
/// first matching row wins.
pub(crate) fn attention(run: &Run, tasks: &[TaskView]) -> Attention {
    let state = &run.state;
    if decided_by_state(state).is_some() {
        return of_state(state, false, 0);
    }
    let waiting = tasks
        .iter()
        .any(|task| task.state == TaskState::Waiting && !is_bot_question(state, &task.task_id));
    let (root, run_ref) = (run.task_id.as_deref().unwrap_or_default(), run.task_ref());
    let open = tasks
        .iter()
        .filter(|task| super::routes::is_active_subtask(task, root, &run_ref))
        .count();
    of_state(state, waiting, open)
}

/// Whether `task_id` is a Bot item waiting on its own question, which goes
/// to the Lead first (design 6.3).
fn is_bot_question(state: &RunState, task_id: &str) -> bool {
    state.items.iter().any(|item| {
        item.task_id == task_id
            && item.role == Role::Bot
            && matches!(&item.status, ItemStatus::Settled { state } if state == BOT_QUESTION)
    })
}

/// The attention of `state` when `waiting` says whether a session waits for
/// the person and `open` counts the open sub-tasks. Rows 15 and 16 come
/// before 14, so the actions never depend on those two:
/// `of_state(state, false, 0).actions` is what the run offers.
pub(crate) fn of_state(state: &RunState, waiting: bool, open: usize) -> Attention {
    if let Some(attention) = decided_by_state(state) {
        return attention;
    }
    let running = &["pause", "freeze", "cancel"];
    if state.lead_lost {
        return make(
            "needs_you",
            "This run lost its Lead in a restart: stop it and start it again".into(),
            &["cancel"],
            "lead_lost",
            AttentionParams::default(),
        );
    }
    let gates = &state.gates;
    if gates.review == GateStatus::ChangesRequested || state.mao_phase == Phase::ChangesRequested {
        let (round, max) = review_round(state);
        // The fix for a rejection could not be reviewed: no independent
        // reviewer was left.
        let line = if gates.reviewer.is_none() && gates.rejection.is_some() {
            "The requested changes were not reviewed: no independent reviewer is left".into()
        } else {
            format!("Review requested changes (round {round} of {max})")
        };
        return make(
            "needs_you",
            line,
            &["rework", "approve", "cancel"],
            "changes_requested",
            AttentionParams {
                round: Some(round),
                max_rounds: Some(max),
                ..Default::default()
            },
        );
    }
    if gates.review == GateStatus::Unconfirmed {
        return make(
            "needs_you",
            "The review passed, but the workspace's version could not be read: check the work"
                .into(),
            &["rework", "approve", "cancel"],
            "version_unknown",
            AttentionParams::default(),
        );
    }
    if gates.verification == GateStatus::Failed {
        let command = failing_command(&gates.runs).unwrap_or_default();
        return make(
            "needs_you",
            format!("Verification failed: {command}"),
            &["rework", "approve", "cancel"],
            "verify_failed",
            AttentionParams {
                command: Some(command),
                ..Default::default()
            },
        );
    }
    let asking = waiting_bot(state).or_else(|| waiting_lead_prompt(state));
    if waiting || asking.is_some() {
        let params = asking
            .map(|item| AttentionParams {
                item: Some(item.task_id.clone()),
                title: Some(item.title.clone()),
                ..Default::default()
            })
            .unwrap_or_default();
        return make(
            "needs_you",
            "A session is waiting for your answer".into(),
            running,
            "waiting_answer",
            params,
        );
    }
    // After row 14: a session waiting for the person outranks this wait.
    if let Some(attention) = waiting_lead(state) {
        return attention;
    }
    if gates.verification == GateStatus::Running {
        return make(
            "working",
            "Verifying".into(),
            running,
            "verifying",
            AttentionParams::default(),
        );
    }
    if gates.review == GateStatus::Running || state.mao_phase == Phase::Reviewing {
        let (round, max) = review_round(state);
        return make(
            "working",
            format!("Reviewing (round {round} of {max})"),
            running,
            "reviewing",
            AttentionParams {
                round: Some(round),
                max_rounds: Some(max),
                ..Default::default()
            },
        );
    }
    if let Some(item) = state
        .items
        .iter()
        .find(|item| item.status == ItemStatus::Between)
    {
        let agent = item.agent.as_ref().map(|spec| spec.agent.clone());
        let line = match &agent {
            Some(agent) => format!("{agent} is taking over {}", item.title),
            None => format!("Finding another model for {}", item.title),
        };
        return make(
            "working",
            line,
            running,
            "taking_over",
            AttentionParams {
                agent,
                title: Some(item.title.clone()),
                ..Default::default()
            },
        );
    }
    if open > 0 {
        return make(
            "waiting_children",
            format!("Waiting for {open} sub-task(s)"),
            running,
            "waiting_children",
            AttentionParams {
                count: Some(open),
                ..Default::default()
            },
        );
    }
    let round = state.round;
    make(
        "working",
        format!("Working (round {round})"),
        running,
        "working",
        AttentionParams {
            round: Some(round),
            ..Default::default()
        },
    )
}

/// Rows 1-13 of the table: the ones the state alone decides.
fn decided_by_state(state: &RunState) -> Option<Attention> {
    let none = AttentionParams::default;
    match state.mao_phase {
        Phase::Cancelled => {
            return Some(make(
                "cancelled",
                "Stopped".into(),
                &[],
                "cancelled",
                none(),
            ))
        }
        Phase::Approved => {
            let gates = &state.gates;
            let (code, line) = if state.verdict.as_deref() == Some("model_led") {
                ("completed_model_led", "Completed (model-led)")
            } else if state.accepted {
                ("approved", "Approved")
            } else if gates.verification == GateStatus::Passed && gates.review == GateStatus::Passed
            {
                ("completed", "Completed")
            } else if gates.verification == GateStatus::Unverified {
                ("completed_unverified", "Completed (not verified)")
            } else if gates.review == GateStatus::NotIndependent {
                (
                    "completed_self_reviewed",
                    "Completed (not independently reviewed)",
                )
            } else {
                ("approved", "Approved")
            };
            return Some(make("done", line.into(), &[], code, none()));
        }
        Phase::Failed => {
            // The failure paths put the reason in `review_summary`; a failed
            // step keeps the detail it was started with.
            let line = state
                .review_summary
                .as_deref()
                .and_then(one_line)
                .or_else(|| {
                    let step = state.steps.iter().rev().find(|s| s.status == "failed")?;
                    one_line(&step.detail)
                })
                .unwrap_or_else(|| "Failed".into());
            return Some(make(
                "failed",
                line,
                &["rework", "approve", "cancel"],
                "failed",
                none(),
            ));
        }
        _ => {}
    }
    let held = &["resume", "cancel"];
    match &state.hold {
        Hold::Paused {
            mode: PauseMode::AfterTurn,
            settled: false,
            ..
        } => {
            return Some(make(
                "working",
                "Pausing after the current turn".into(),
                &["freeze", "cancel"],
                "pausing",
                none(),
            ))
        }
        Hold::Paused {
            mode: PauseMode::AfterTurn,
            settled: true,
            ..
        } => return Some(make("paused", "Paused".into(), held, "paused", none())),
        Hold::Paused {
            mode: PauseMode::Freeze,
            ..
        } => return Some(make("paused", "Frozen".into(), held, "frozen", none())),
        // One item's wait never hides another that needs the person.
        Hold::WaitingQuota {
            until_ms: Some(until),
            ..
        } if !needs_person(state) => {
            return Some(make(
                "waiting_quota",
                "Waiting for quota to reset".into(),
                held,
                "waiting_quota",
                AttentionParams {
                    resets_at_ms: Some(*until),
                    ..none()
                },
            ))
        }
        Hold::WaitingQuota { until_ms: None, .. } => {
            return Some(make(
                "needs_you",
                "Out of quota: choose another model or resume later".into(),
                held,
                "quota_exhausted",
                none(),
            ))
        }
        Hold::WaitingQuota { .. } | Hold::None => {}
    }
    let failed = state
        .items
        .iter()
        .find(|item| matches!(item.status, ItemStatus::Failed { .. }))?;
    // The Lead cannot be skipped: nothing would be left to finish the run.
    let is_lead =
        failed.role == Role::Lead || state.lead_task_id.as_deref() == Some(&failed.task_id);
    let actions: &[&'static str] = if is_lead {
        &["retry_item", "cancel"]
    } else {
        &["retry_item", "skip_item", "cancel"]
    };
    Some(make(
        "needs_you",
        format!("{} failed", failed.title),
        actions,
        "item_failed",
        AttentionParams {
            item: Some(failed.task_id.clone()),
            title: Some(failed.title.clone()),
            ..none()
        },
    ))
}

/// Whether something other than a quota wait needs the person: a failed
/// item, a gate that asks for a decision, or a Bot waiting for an answer
/// (rows 13, 14, 15, 16).
fn needs_person(state: &RunState) -> bool {
    let gates = &state.gates;
    state.lead_lost
        || state
            .items
            .iter()
            .any(|item| matches!(item.status, ItemStatus::Failed { .. }))
        || gates.review == GateStatus::ChangesRequested
        || gates.review == GateStatus::Unconfirmed
        || state.mao_phase == Phase::ChangesRequested
        || gates.verification == GateStatus::Failed
        || waiting_bot(state).is_some()
        || waiting_lead_prompt(state).is_some()
}

/// The Lead waiting on a prompt in its session.
fn waiting_lead_prompt(state: &RunState) -> Option<&super::kernel::types::Item> {
    state.items.iter().find(|item| {
        (item.role == Role::Lead || state.lead_task_id.as_deref() == Some(&item.task_id))
            && matches!(&item.status, ItemStatus::Settled { state } if state == "waiting")
    })
}

/// The Lead's turn ended before it heard of every Bot result, and nothing
/// else is open: the run waits for the Lead's next turn (the task layer's
/// notice). The person may send the Lead the results now (`retry_item`).
fn waiting_lead(state: &RunState) -> Option<Attention> {
    let gates = &state.gates;
    if gates.unheard() == 0
        || gates.verification == GateStatus::Running
        || gates.review == GateStatus::Running
    {
        return None;
    }
    let is_lead = |item: &&super::kernel::types::Item| {
        item.role == Role::Lead || state.lead_task_id.as_deref() == Some(&item.task_id)
    };
    let lead = state.items.iter().find(is_lead)?;
    if !matches!(&lead.status, ItemStatus::Settled { state } if state == "done" || state == "idle_unconfirmed")
    {
        return None;
    }
    let bot_open = state.items.iter().any(|item| {
        item.role == Role::Bot
            && (matches!(
                item.status,
                ItemStatus::Held | ItemStatus::Running | ItemStatus::Between
            ) || matches!(&item.status, ItemStatus::Settled { state }
                if state == "waiting" || state == BOT_QUESTION))
    });
    if bot_open {
        return None;
    }
    let count = gates.unheard() as usize;
    let mut titles: Vec<&str> = Vec::new();
    for note in gates
        .notes
        .iter()
        .filter(|note| note.seq > gates.heard && !note.read)
    {
        let title = state
            .items
            .iter()
            .find(|item| item.task_id == note.task_id)
            .map_or(note.task_id.as_str(), |item| item.title.as_str());
        if !titles.contains(&title) {
            titles.push(title);
        }
    }
    let mut line = format!("Waiting for the Lead to read {count} Bot result(s)");
    if !titles.is_empty() {
        line.push_str(": ");
        line.push_str(&titles.join(", "));
    }
    Some(make(
        "working",
        line,
        &["pause", "freeze", "retry_item", "cancel"],
        "waiting_lead",
        AttentionParams {
            count: Some(count),
            item: Some(lead.task_id.clone()),
            ..Default::default()
        },
    ))
}

/// A Bot item waiting for the person: on a prompt in its session, or on its
/// own question after the Lead's turn ended without answering it.
fn waiting_bot(state: &RunState) -> Option<&super::kernel::types::Item> {
    let lead_over = state.items.iter().any(|item| {
        (item.role == Role::Lead || state.lead_task_id.as_deref() == Some(&item.task_id))
            && matches!(&item.status, ItemStatus::Settled { state } if state == "done" || state == "idle_unconfirmed")
    });
    state.items.iter().find(|item| {
        item.role == Role::Bot
            && matches!(&item.status, ItemStatus::Settled { state }
                if state == "waiting" || (state == BOT_QUESTION && lead_over))
    })
}

/// An attention line; `requirement` joins the actions of every run that has
/// not finished.
fn make(
    state: &'static str,
    line: String,
    actions: &[&'static str],
    code: &'static str,
    params: AttentionParams,
) -> Attention {
    let mut actions = actions.to_vec();
    // A run with no Lead has nobody to read one.
    if !matches!(state, "done" | "failed" | "cancelled") && code != "lead_lost" {
        actions.push("requirement");
    }
    Attention {
        state,
        line,
        actions,
        code,
        params,
    }
}

/// The review round shown, and its cap: the gate's own once it has
/// reviewed, else a step-1 run's.
fn review_round(state: &RunState) -> (u8, u8) {
    if state.gates.review_rounds > 0 {
        (state.gates.review_rounds, MAX_REVIEW_ROUNDS)
    } else {
        (state.round, state.max_rounds)
    }
}

/// The command of the latest final-gate run that failed.
pub(crate) fn failing_command(runs: &[VerifyRun]) -> Option<String> {
    runs.iter()
        .rev()
        .find(|run| run.item.is_none() && run.exit_code.is_some_and(|code| code != 0))
        .map(|run| run.command.clone())
}

/// Longest `failed` line, in characters.
const MAX_LINE_CHARS: usize = 160;

/// The first non-empty line of `text`, trimmed and cut to `MAX_LINE_CHARS`.
fn one_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(super::concise_excerpt(line, MAX_LINE_CHARS))
}

/// Record `run`'s attention from `tasks` in its state, so a change of it is
/// a change the run commits.
pub(crate) fn record(run: &mut Run, tasks: &[TaskView]) {
    let Attention { state, line, .. } = attention(run, tasks);
    run.state.attention = Some(super::AttentionMark {
        state: state.into(),
        line,
    });
}

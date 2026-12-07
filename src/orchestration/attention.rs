//! One line on what a run is doing and whether it needs the user, decided by
//! the gateway so every client shows the same thing.

use serde::Serialize;

use super::Run;
use crate::tasks::domain::TaskState;
use crate::tasks::service::TaskView;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Attention {
    /// `working`, `waiting_children`, `needs_you`, `done`, `failed` or
    /// `cancelled`.
    pub state: &'static str,
    pub line: String,
    /// What the user may do now: `approve`, `rework`, `cancel`.
    pub actions: Vec<&'static str>,
    /// Which situation `line` describes, so a client can show its own text:
    /// `approved`, `completed_model_led`, `cancelled`, `failed`,
    /// `changes_requested`, `waiting_answer`, `waiting_children`,
    /// `reviewing` or `working`.
    pub code: &'static str,
    /// The numbers `line` uses.
    pub params: AttentionParams,
}

/// The numbers of an attention line; a key is sent only when the line uses
/// it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct AttentionParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
}

/// Whether `attention` looks at the task tree for this run. A run whose phase
/// already decides it does not need one read.
pub(crate) fn reads_tasks(run: &Run) -> bool {
    !matches!(
        run.state.mao_phase.as_str(),
        "approved" | "cancelled" | "failed" | "changes_requested"
    )
}

/// Whether the run has finished: its attention is `done`, `failed` or
/// `cancelled`. Those come from the phase alone, so no task tree is read.
pub(crate) fn finished(run: &Run) -> bool {
    matches!(attention(run, &[]).state, "done" | "failed" | "cancelled")
}

/// The run's attention from its state and its task tree as observed. The
/// first matching rule wins.
pub(crate) fn attention(run: &Run, tasks: &[TaskView]) -> Attention {
    let state = &run.state;
    let (round, max) = (state.round, state.max_rounds);
    let make = |kind, line: String, actions: &[&'static str], code, params| Attention {
        state: kind,
        line,
        actions: actions.to_vec(),
        code,
        params,
    };
    let none = AttentionParams::default();
    let round_of = |max_rounds| AttentionParams {
        round: Some(round),
        max_rounds,
        count: None,
    };
    match state.mao_phase.as_str() {
        "approved" => {
            let (code, line) = if state.verdict.as_deref() == Some("model_led") {
                ("completed_model_led", "Completed (model-led)")
            } else {
                ("approved", "Approved")
            };
            return make("done", line.into(), &[], code, none);
        }
        "cancelled" => return make("cancelled", "Stopped".into(), &[], "cancelled", none),
        "failed" => {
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
            return make("failed", line, &["rework"], "failed", none);
        }
        "changes_requested" => {
            return make(
                "needs_you",
                format!("Review requested changes (round {round} of {max})"),
                &["rework", "approve", "cancel"],
                "changes_requested",
                round_of(Some(max)),
            )
        }
        _ => {}
    }
    if tasks.iter().any(|task| task.state == TaskState::Waiting) {
        return make(
            "needs_you",
            "A session is waiting for your answer".into(),
            &["cancel"],
            "waiting_answer",
            none,
        );
    }
    if state.mao_phase == "coding" {
        let (root, run_ref) = (run.task_id.as_deref().unwrap_or_default(), run.task_ref());
        let open = tasks
            .iter()
            .filter(|task| super::routes::is_active_subtask(task, root, &run_ref))
            .count();
        if open > 0 {
            return make(
                "waiting_children",
                format!("Waiting for {open} sub-task(s)"),
                &["cancel"],
                "waiting_children",
                AttentionParams {
                    count: Some(open),
                    ..none
                },
            );
        }
    }
    if state.mao_phase == "reviewing" {
        return make(
            "working",
            format!("Reviewing (round {round} of {max})"),
            &["cancel"],
            "reviewing",
            round_of(Some(max)),
        );
    }
    make(
        "working",
        format!("Working (round {round})"),
        &["cancel"],
        "working",
        round_of(None),
    )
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

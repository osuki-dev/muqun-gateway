//! The real effects: what each planned action does to the world, through
//! the task layer.
//!
//! Every effect may run again after a restart (the executor repeats an
//! action whose try was cut off), so each first finds what an earlier try
//! did: a creation by its reference (`store::effect_ref`), a send by its
//! record in `run_sends`, an attempt by its number. What each checks is
//! listed on its function.
use std::path::Path;

use futures::future::{BoxFuture, FutureExt};
use rusqlite::{params, OptionalExtension};
use serde_json::json;

use super::types::{Action, ActionOutcome, AttemptEnd, Choice, Role, SendMode, Tier, Told};
use super::{feed, store as kernel_store, Effects};
use crate::orchestration::handoff::{self, Pools};
use crate::orchestration::{candidates, quality, ReviewerSpec, Run};
use crate::tasks::attempts::AttemptSpec;
use crate::tasks::domain::{
    ForwardingContext, PrincipalKind, Requested, Task, TaskId, TaskKind, TaskOrigin, TaskPrincipal,
    TaskState,
};
use crate::tasks::run_command::RunRequest;
use crate::tasks::service::{DelegateRequest, Delivery, TaskError};
use crate::AppState;

/// How long a takeover waits for the attempt it replaces to end once its
/// end was asked, before it starts anyway (contract 5 of the attempts
/// ledger: above one `request_interrupt`'s worst case of about 6 min).
const REPLACE_BOUND: std::time::Duration = std::time::Duration::from_secs(7 * 60);

/// How long one command of the gate may run: over it the command is
/// stopped and reads failed ([`TIMED_OUT`]).
pub(crate) const VERIFY_LIMIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The exit code a gate command stopped at its limit reads. No command's own
/// exit status is negative.
pub(crate) const TIMED_OUT: i32 = -124;

/// `command` as the gate runs it: with no terminal input, so a command that
/// reads its input ends at once instead of waiting for a key.
pub(crate) fn gate_command(command: &str) -> String {
    format!("exec </dev/null\n{command}")
}

/// The effects of the production kernel.
pub(crate) struct RunEffects;

impl Effects for RunEffects {
    fn run<'a>(
        &'a self,
        state: &'a AppState,
        run: &'a Run,
        key: &'a str,
        action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome> {
        async move {
            match action {
                Action::Send {
                    task_id,
                    text,
                    mode,
                    told,
                } => {
                    mark_told(state, told).await;
                    send(state, run, key, task_id, text, *mode).await
                }
                Action::PickCandidate {
                    task_id,
                    tier,
                    exclude,
                } => pick(state, run, task_id, *tier, exclude).await,
                Action::StartAttempt {
                    task_id,
                    spec,
                    takeover,
                    explicit,
                    note,
                    told,
                } => {
                    mark_told(state, told).await;
                    start_attempt(
                        state,
                        run,
                        key,
                        task_id,
                        AttemptSelection {
                            spec,
                            explicit: *explicit,
                        },
                        *takeover,
                        note.as_deref(),
                    )
                    .await
                }
                Action::Interrupt { task_id, end } => interrupt(state, task_id, end.as_ref()).await,
                Action::CancelTasks { task_ids } => cancel(state, run, task_ids).await,
                Action::RunVerify { item, command } => {
                    verify_item(state, run, key, item.as_deref(), command, VERIFY_LIMIT).await
                }
                Action::StartReview { reviewer } => start_review(state, run, key, reviewer).await,
                Action::CloseRun { ended_ms } => close(state, run, *ended_ms).await,
                Action::StartHeld { .. }
                | Action::PrepareWorktree { .. }
                | Action::Merge { .. }
                | Action::RemoveWorktree { .. } => ActionOutcome::Failed {
                    reason: "this action is not available in this build".into(),
                },
            }
        }
        .boxed()
    }

    fn stop_run<'a>(
        &'a self,
        state: &'a AppState,
        run: &'a Run,
    ) -> BoxFuture<'a, Result<usize, String>> {
        async move { close_run(state, run, true, None).await }.boxed()
    }
}

/// The run's owner, as the device that acts for it: the kernel's own tasks
/// are opened as it.
pub(super) fn owner(run: &Run) -> TaskPrincipal {
    TaskPrincipal {
        kind: PrincipalKind::Device,
        id: run.owner.clone(),
    }
}

pub(crate) fn requested(run: &Run) -> Requested {
    Requested {
        forwarding: ForwardingContext::Unknown,
        by: owner(run),
        origin: TaskOrigin::Device,
        parent: None,
        name: None,
        server_id: None,
    }
}

fn failed(reason: impl Into<String>) -> ActionOutcome {
    ActionOutcome::Failed {
        reason: reason.into(),
    }
}

/// Whether the send under `reference` was made.
async fn was_sent(state: &AppState, reference: &str) -> anyhow::Result<bool> {
    let reference = reference.to_owned();
    state
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT 1 FROM run_sends WHERE ref = ?1",
                [reference],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
        })
        .await
}

async fn mark_sent(state: &AppState, reference: &str) -> anyhow::Result<()> {
    let reference = reference.to_owned();
    state
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO run_sends(ref, at_ms) VALUES(?1, ?2) ON CONFLICT(ref) DO NOTHING",
                params![reference, crate::tasks::domain::now_ms() as i64],
            )?;
            Ok(())
        })
        .await
}

/// `Send`: the message into the task's session through `send_to_task` (a
/// steer into the running turn, else a new turn, queued behind a running
/// one). Checks first whether this action's send was recorded as made; it
/// is recorded right after the agent took it, so a crash between the two
/// sends it again (at least once). Before answering, the run is told where
/// the task stands, so the turn the message began is committed before the
/// answer.
async fn send(
    state: &AppState,
    run: &Run,
    key: &str,
    task_id: &str,
    text: &str,
    mode: SendMode,
) -> ActionOutcome {
    let reference = kernel_store::effect_ref(&run.id, key);
    let id = TaskId(task_id.to_owned());
    match was_sent(state, &reference).await {
        Ok(true) => {
            feed::feed(state, &id).await;
            return ActionOutcome::Done { detail: json!({}) };
        }
        Ok(false) => {}
        Err(error) => return failed(format!("the send record could not be read: {error}")),
    }
    let delivery = match mode {
        SendMode::Steer => "steer",
        SendMode::Queue | SendMode::Turn => "queue",
    };
    let enriched = enrich_verify_failure_text(state, run, text).await;
    let framed = format_orchestration_delivery(key, &enriched);
    let sent = state
        .tasks
        .send_to_task(state, &owner(run), true, &id, &framed, Some(delivery))
        .await;
    match sent {
        Ok(_) => {
            if let Err(error) = mark_sent(state, &reference).await {
                tracing::warn!(run = %run.id, %key, %error, "a send was not recorded");
            }
            feed::feed(state, &id).await;
            ActionOutcome::Done { detail: json!({}) }
        }
        Err(TaskError::BetweenAttempts) => ActionOutcome::BetweenAttempts {},
        Err(error) => failed(error.to_string()),
    }
}

/// The Bot results a message to the Lead lists are told: one sender each,
/// so their own notices do not repeat them. Marked before the message goes:
/// a notice let go meanwhile would be a second turn on the same result. A
/// Bot that has since ended another turn in the same state is not marked:
/// that later result is still to be told.
async fn mark_told(state: &AppState, told: &[Told]) {
    for told in told {
        let Ok(task_state) = serde_json::from_value::<TaskState>(json!(told.state)) else {
            continue;
        };
        let id = TaskId(told.task_id.clone());
        if let Some(turn) = &told.turn {
            let Ok(Some(child)) = state.tasks.task(&id).await else {
                continue;
            };
            if feed::turn_of(state, &child).await.as_ref() != Some(turn) {
                continue;
            }
        }
        state.tasks.told(&id, task_state).await;
    }
}

/// `PickCandidate`: the next agent from the run's pools, by live health.
/// Reads only; nothing to find again.
///
/// By default (`spec.allow_escalation == false`), a `Tier::Fast` coding Bot
/// fails over only within `agent_pool` (`pools.fast`) and enters quota wait
/// when `agent_pool` is exhausted, rather than silently escalating to the
/// expensive `shepherd_pool` (`pools.strong`).
async fn pick(
    state: &AppState,
    run: &Run,
    task_id: &str,
    tier: Tier,
    exclude: &[String],
) -> ActionOutcome {
    // Every agent taken here works here: never on a run whose Lead works on
    // another computer.
    if feed::workspace(state, run).await.machine.is_some() {
        return ActionOutcome::Elsewhere {};
    }
    let current = match crate::orchestration::settings::for_dispatch(&state.db, run).await {
        Ok(current) => current,
        Err(error) => return failed(format!("current model pools could not be read: {error}")),
    };
    let (strong, fast) = match current {
        Some(current) => (
            candidates::probe_specs(state, current.request.shepherd_pool, true).await,
            candidates::probe_specs(state, current.request.agent_pool, false).await,
        ),
        None => (
            candidates::probe_pool(state, &run.request, true).await,
            candidates::probe_worker_pool(state, &run.request).await,
        ),
    };
    let pools = Pools {
        strong: strong.iter().map(|s| s.spec.clone()).collect(),
        fast: fast.iter().map(|s| s.spec.clone()).collect(),
    };
    let health: Vec<_> = strong.into_iter().chain(fast).collect();
    let allow_escalation = run
        .state
        .items
        .iter()
        .find(|item| item.task_id == task_id)
        .and_then(|item| item.spec.allow_escalation)
        .unwrap_or(true);
    match handoff::next_candidate(&pools, &health, tier, exclude) {
        Choice::Next(spec) => ActionOutcome::Picked {
            spec: Some(spec),
            resets_at_ms: None,
        },
        Choice::Escalate(spec) if allow_escalation => ActionOutcome::Picked {
            spec: Some(spec),
            resets_at_ms: None,
        },
        Choice::Escalate(_) => ActionOutcome::Picked {
            spec: None,
            resets_at_ms: candidates::earliest_reset(&pools.fast, &health),
        },
        Choice::WaitQuota { resets_at_ms } => ActionOutcome::Picked {
            spec: None,
            resets_at_ms,
        },
        Choice::NeedsPerson => ActionOutcome::Picked {
            spec: None,
            resets_at_ms: None,
        },
    }
}

/// Final gate reviews must remain independent even after a model-pool edit.
async fn select_independent_reviewer(
    state: &AppState,
    run: &Run,
    pool: &[ReviewerSpec],
    exclude: &[String],
    preferred: Option<&ReviewerSpec>,
) -> Result<ReviewerSpec, String> {
    let writers = run.state.items.iter().filter(|item| {
        item.role == Role::Lead
            || (item.role == Role::Bot && item.spec.purpose != super::types::WorkPurpose::Review)
    });
    let mut authors = run.state.gates.authors.clone();
    for writer in writers {
        let Some(author) = writer.agent.as_ref().filter(|agent| agent.model.is_some()) else {
            return Err(
                "An independent reviewer cannot be established; Lead acceptance is required".into(),
            );
        };
        authors.push(author.clone());
    }
    authors.extend(run.state.active_coder.clone());
    if run.state.gates.authors_unknown || authors.iter().any(|author| author.model.is_none()) {
        return Err(
            "An independent reviewer cannot be established; Lead acceptance is required".into(),
        );
    }
    let pool: Vec<_> = pool
        .iter()
        .filter(|spec| {
            !exclude.contains(&crate::orchestration::candidate_key(spec))
                && preferred.is_none_or(|preferred| preferred == *spec)
        })
        .cloned()
        .collect();
    let health = candidates::probe_specs(state, pool.clone(), true).await;
    match quality::pick_reviewer(&pool, &authors, &health) {
        super::types::ReviewerPick::Independent(spec) => Ok(spec),
        _ => Err("No independent reviewer is available in the current Lead pool; Lead acceptance is required".into()),
    }
}

async fn select_attempt(
    state: &AppState,
    run: &Run,
    task_id: &str,
    planned: &ReviewerSpec,
    explicit: bool,
) -> Result<ReviewerSpec, String> {
    for _ in 0..3 {
        let Some(current) = crate::orchestration::settings::for_dispatch(&state.db, run)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(planned.clone());
        };
        let item = run.state.items.iter().find(|item| item.task_id == task_id);
        let tier = item.map_or(Tier::Strong, |item| {
            if item.spec.purpose == super::types::WorkPurpose::Review
                || matches!(item.role, Role::Lead | Role::Review)
            {
                Tier::Strong
            } else {
                item.spec.tier.unwrap_or(Tier::Fast)
            }
        });
        let exclude = run
            .state
            .gates
            .failed_agents
            .iter()
            .filter(|failed| failed.task_id == task_id)
            .map(|failed| failed.agent.clone())
            .collect::<Vec<_>>();
        let chosen = if item.is_some_and(|item| item.role == Role::Review) {
            select_independent_reviewer(
                state,
                run,
                &current.request.shepherd_pool,
                &exclude,
                explicit.then_some(planned),
            )
            .await?
        } else if explicit {
            let pool = if tier == Tier::Strong {
                &current.request.shepherd_pool
            } else {
                &current.request.agent_pool
            };
            if !pool.contains(planned) {
                return Err(
                    "The selected model is not in the current pool; no attempt was started".into(),
                );
            }
            planned.clone()
        } else {
            match pick(state, run, task_id, tier, &exclude).await {
                ActionOutcome::Picked {
                    spec: Some(spec), ..
                } => spec,
                _ => {
                    return Err(
                        "No model is available in the current pool; no attempt was started".into(),
                    )
                }
            }
        };
        if crate::orchestration::pools::effective(&state.db, run)
            .await
            .map_err(|error| error.to_string())?
            .rev
            == current.state.pool_settings_rev
        {
            return Ok(chosen);
        }
    }
    Err("Model pools changed during selection; retry with the saved configuration".into())
}

async fn select_current_reviewer(
    state: &AppState,
    run: &Run,
    planned: &ReviewerSpec,
) -> Result<ReviewerSpec, String> {
    for _ in 0..3 {
        let Some(current) = crate::orchestration::settings::for_dispatch(&state.db, run)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(planned.clone());
        };
        let chosen =
            select_independent_reviewer(state, run, &current.request.shepherd_pool, &[], None)
                .await?;
        if crate::orchestration::pools::effective(&state.db, run)
            .await
            .map_err(|error| error.to_string())?
            .rev
            == current.state.pool_settings_rev
        {
            return Ok(chosen);
        }
    }
    Err("Model pools changed during selection; retry with the saved configuration".into())
}

/// The attempt number a start key names (`start/{task}/{n}`).
fn attempt_of_key(key: &str) -> Option<u32> {
    key.rsplit('/').next()?.parse().ok()
}

/// `StartAttempt`: attempt `n` (the number in its key, the one `decide`
/// counts and `AttemptEnded` reports) of the task with `spec`. Checks
/// first whether attempt `n` already exists: a live one that has its
/// session is this action's earlier try, done; one that ended or never
/// started cannot be started again (its number is spent), which fails.
/// A live earlier attempt is asked to end first and waited for (never
/// started over while that ask is in flight), up to `REPLACE_BOUND`.
struct AttemptSelection<'a> {
    spec: &'a ReviewerSpec,
    explicit: bool,
}

async fn start_attempt(
    state: &AppState,
    run: &Run,
    key: &str,
    task_id: &str,
    selection: AttemptSelection<'_>,
    takeover: bool,
    note: Option<&str>,
) -> ActionOutcome {
    let AttemptSelection { spec, explicit } = selection;
    let Some(n) = attempt_of_key(key) else {
        return failed("the start names no attempt");
    };
    let id = TaskId(task_id.to_owned());
    let rows = match state.tasks.attempts(&id).await {
        Ok(rows) => rows,
        Err(error) => return failed(format!("the task's attempts could not be read: {error}")),
    };
    if let Some(row) = rows.iter().find(|row| row.n == n) {
        if let (None, Some(asid)) = (row.ended_ms, row.asid.as_deref()) {
            // An earlier try cut off after the session started may not have
            // pointed the notices of the earlier sessions at it.
            let to = crate::tasks::domain::NoticeTarget::Session {
                agent_id: row.agent.clone(),
                asid: asid.to_owned(),
            };
            for old in rows.iter().filter(|old| old.n < n) {
                if let Some(old) = old.asid.as_deref() {
                    state.tasks.retarget_session_notices(old, &to).await;
                }
            }
            feed::feed(state, &id).await;
            return ActionOutcome::Done {
                detail: json!({ "attempt": n, "asid": asid, "spec": ReviewerSpec {
                    agent: row.agent.clone(), model: row.model.clone(), variant: row.variant.clone(), machine: row.machine.clone(),
                }}),
            };
        }
        return failed(format!("attempt {n} of the task was already used"));
    }
    // Refuse an unavailable pool before stopping an earlier attempt.
    if let Err(reason) = select_attempt(state, run, task_id, spec, explicit).await {
        return failed(reason);
    }
    if let Some(live) = rows.iter().find(|row| row.ended_ms.is_none()) {
        let asked = std::time::Instant::now();
        if let Err(error) = state
            .tasks
            .request_interrupt(state, &id, Some(&AttemptEnd::TakenOver))
            .await
        {
            return failed(format!("the earlier attempt could not be stopped: {error}"));
        }
        loop {
            match state.tasks.attempt_ended(&id, live.n).await {
                Ok(true) => break,
                Ok(false) if asked.elapsed() >= REPLACE_BOUND => break,
                Ok(false) => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                Err(error) => {
                    return failed(format!("the earlier attempt could not be read: {error}"))
                }
            }
        }
    }
    let mut task = match state.tasks.task(&id).await {
        Ok(Some(task)) => task,
        Ok(None) => return failed("the task no longer exists"),
        Err(error) => return failed(format!("the task could not be read: {error}")),
    };
    // A task that ended (a closed run's Lead asked for rework, an item
    // retried) is opened again for its next attempt; a cancelled one is not.
    if matches!(task.state, TaskState::Done | TaskState::Failed) {
        task = match state
            .tasks
            .reopen(&task, crate::tasks::domain::now_ms())
            .await
        {
            Ok(task) => task,
            Err(error) => return failed(format!("the task could not be opened again: {error}")),
        };
    }
    let prompt = attempt_prompt(state, run, &task, takeover, note).await;
    // Interruption and handoff collection can take time. Read settings again
    // immediately before reserving the new attempt.
    let spec = match select_attempt(state, run, task_id, spec, explicit).await {
        Ok(spec) => spec,
        Err(reason) => return failed(reason),
    };
    // The permission its first session had: the run's own sessions take the
    // start's, a Bot (or anything else) the one agents' sessions take.
    // A task the run cannot place works with a Bot's narrower tools.
    let role = feed::role_of(run, &task).unwrap_or(Role::Bot);
    let auto_approve = match role {
        Role::Lead | Role::Review => crate::orchestration::run_auto_approve(&run.request),
        Role::Bot | Role::Verify => crate::orchestration::bot_auto_approve(state),
    };
    let started = state
        .tasks
        .begin_attempt(
            state,
            &id,
            AttemptSpec {
                n,
                agent: spec.agent.clone(),
                model: spec.model.clone(),
                variant: spec.variant.clone(),
                machine: spec.machine.clone(),
                cwd: task.cwd.clone(),
                prompt,
                role: Some(role),
                auto_approve,
            },
        )
        .await;
    match started {
        Ok(row) => {
            feed::feed(state, &id).await;
            ActionOutcome::Done {
                detail: json!({ "attempt": n, "asid": row.asid, "spec": spec }),
            }
        }
        Err(error) => ActionOutcome::StartFailed {
            reason: error.to_string(),
            spec,
        },
    }
}

/// The first prompt of a new attempt: the task's goal, and for a takeover
/// what the earlier attempts left (the handoff), then the note `decide`
/// gave it (what the person asked meanwhile, results not heard yet).
async fn attempt_prompt(
    state: &AppState,
    run: &Run,
    task: &Task,
    takeover: bool,
    note: Option<&str>,
) -> String {
    let mut prompt = String::new();
    if takeover {
        let facts = handoff::gather(state, run, &task.id.0).await;
        prompt.push_str(
            "You are taking over this task from another model, which stopped before \
             finishing it. Continue the work from where it stands.\n\n",
        );
        prompt.push_str(&handoff::render(&facts, handoff::budget_for(None)));
        prompt.push_str("\n\nThe task:\n");
    }
    prompt.push_str(&task.goal);
    if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(note);
    }
    prompt
}

/// `Interrupt`: asks the task's live attempt to end as `end` (or to freeze,
/// with none). The ledger keeps the ask, so asking again repeats it; it
/// creates nothing.
async fn interrupt(state: &AppState, task_id: &str, end: Option<&AttemptEnd>) -> ActionOutcome {
    match state
        .tasks
        .request_interrupt(state, &TaskId(task_id.to_owned()), end)
        .await
    {
        Ok(live) => ActionOutcome::Done {
            detail: json!({ "live": live }),
        },
        Err(error) => failed(error.to_string()),
    }
}

/// `CancelTasks` (one id per call): cancels the task. A task already ended,
/// or gone, is done; it creates nothing.
async fn cancel(state: &AppState, run: &Run, task_ids: &[String]) -> ActionOutcome {
    for task_id in task_ids {
        let id = TaskId(task_id.clone());
        // A try again first asks again what a try before failed to stop.
        let owed = state
            .tasks
            .retry_owed_stops(state, |owed| owed == &id)
            .await;
        if let Some(error) = owed.into_iter().next() {
            return failed(error);
        }
        match state.tasks.cancel_stopping(state, &owner(run), &id).await {
            Ok((_, Ok(()))) | Err(TaskError::NotFound) => {}
            Ok((_, Err(error))) => return failed(error),
            Err(error) => return failed(error.to_string()),
        }
    }
    ActionOutcome::Done {
        detail: json!({ "cancelled": task_ids.len() }),
    }
}

/// How many cancels a close runs at once.
const CLOSE_CONCURRENCY: usize = 8;

/// The end of a run: every open task filed under it is cancelled, but (when
/// not `everything`: a finished, approved or failed run) the Lead's own task
/// and the commands the Lead's task itself started and named (its dev
/// servers, watchers: the person checks the work with them), then every attempt of its tasks is ended and every
/// credential it handed out revoked, whatever a cancel answered. Answers
/// how many tasks it cancelled, or every step that failed, so the kernel
/// tries again. Each step is idempotent.
pub(crate) async fn close_run(
    state: &AppState,
    run: &Run,
    everything: bool,
    ended_ms: Option<u64>,
) -> Result<usize, String> {
    use futures::stream::{self, StreamExt};
    let mut failures = Vec::new();
    let tasks = match state.tasks.tasks_of_run(&run.id).await {
        Ok(tasks) => tasks,
        Err(error) => {
            failures.push(format!("the run's tasks could not be read: {error}"));
            Vec::new()
        }
    };
    // What a try before failed to stop is asked again first.
    let ids: std::collections::HashSet<&str> =
        tasks.iter().map(|task| task.task_id.as_str()).collect();
    failures.extend(
        state
            .tasks
            .retry_owed_stops(state, |id| ids.contains(id.0.as_str()))
            .await,
    );
    let lead = run.task_id.as_deref();
    let open: Vec<TaskId> = tasks
        .iter()
        .filter(|task| !task.state.is_terminal() && !(!everything && kept(run, task)))
        .map(|task| TaskId(task.task_id.clone()))
        .collect();
    let by = owner(run);
    let answers: Vec<(TaskId, Result<_, TaskError>)> = stream::iter(open)
        .map(|id| {
            let by = &by;
            async move {
                let answer = state.tasks.cancel_stopping(state, by, &id).await;
                (id, answer)
            }
        })
        .buffer_unordered(CLOSE_CONCURRENCY)
        .collect()
        .await;
    let mut stopped = 0;
    for (id, answer) in answers {
        match answer {
            Ok((_, Ok(()))) => stopped += 1,
            Ok((_, Err(error))) => failures.push(format!("{} ({error})", id.0)),
            Err(TaskError::NotFound) => {}
            Err(error) => failures.push(format!("{} ({error})", id.0)),
        }
    }
    // The Lead's task stays (a rework, the person's own chat in its session
    // go on there), but a turn of it still running from before the end is
    // stopped.
    if let (false, Some(ended_ms), Some(lead)) = (everything, ended_ms, lead) {
        if let Err(error) = stop_lead_turn(state, &TaskId(lead.to_owned()), ended_ms).await {
            failures.push(format!("the Lead's turn ({error})"));
        }
    }
    if let Err(error) = end_run(state, &run.id).await {
        failures.push(format!("the run's credentials ({error})"));
    }
    if failures.is_empty() {
        Ok(stopped)
    } else {
        Err(format!("could not close the run: {}", failures.join(", ")))
    }
}

/// Whether a finished run keeps `task` open: the Lead's own task, and the
/// commands the Lead's task itself started and named. A command is the
/// Lead's own only when the Lead's task started it; one whose starter is
/// unknown is not.
fn kept(run: &Run, task: &crate::tasks::service::TaskView) -> bool {
    let Some(lead) = run.task_id.as_deref() else {
        return false;
    };
    let kernels = kernel_store::effect_ref(&run.id, "");
    lead == task.task_id
        || (task.kind == TaskKind::Command
            && task.label.is_some()
            && task.parent_task_id.as_deref() == Some(lead)
            && !task
                .client_ref
                .as_deref()
                .is_some_and(|r| r.starts_with(&kernels)))
}

/// Whether finished run `run` still has what its close stops: a task it
/// does not keep still open, or an attempt of its tasks still live.
pub(crate) async fn left_open(state: &AppState, run: &Run) -> bool {
    let Ok(tasks) = state.tasks.tasks_of_run(&run.id).await else {
        return false;
    };
    // A stopped run keeps nothing open.
    let everything = run.state.mao_phase == crate::orchestration::Phase::Cancelled;
    for task in tasks.iter().filter(|task| !task.state.is_terminal()) {
        if everything || !kept(run, task) {
            return true;
        }
        let id = TaskId(task.task_id.clone());
        let attempts = state.tasks.attempts(&id).await.unwrap_or_default();
        if attempts.iter().any(|row| row.ended_ms.is_none()) {
            return true;
        }
    }
    false
}

/// Interrupt the Lead task `lead`'s turn when it began by `ended_ms` (the
/// run's end) and still runs: a turn begun since (the person's own, in the
/// same session) is left alone. A Lead on another computer is not reached:
/// a cancel would end its task there.
async fn stop_lead_turn(state: &AppState, lead: &TaskId, ended_ms: u64) -> Result<(), String> {
    let task = match state.tasks.task(lead).await {
        Ok(Some(task)) => task,
        Ok(None) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    if !matches!(task.state, TaskState::Working | TaskState::Waiting)
        || matches!(task.binding, crate::tasks::domain::TaskBinding::Peer { .. })
    {
        return Ok(());
    }
    let events = state
        .tasks
        .events_of(lead)
        .await
        .map_err(|error| error.to_string())?;
    if events.last().is_some_and(|last| last.at_ms > ended_ms) {
        return Ok(());
    }
    state.tasks.stop_work(state, &task).await
}

/// `CloseRun`: [`close_run`] of a run still finished (one reworked since
/// is not closed); it creates nothing.
async fn close(state: &AppState, run: &Run, ended_ms: Option<u64>) -> ActionOutcome {
    let now = match crate::orchestration::store::read(&state.db, run.id.clone()).await {
        Ok(Some(now)) => now,
        Ok(None) => return ActionOutcome::Done { detail: json!({}) },
        Err(error) => return failed(format!("the run could not be read: {error}")),
    };
    if !crate::orchestration::attention::finished(&now) {
        return ActionOutcome::Done {
            detail: json!({ "reopened": true }),
        };
    }
    match close_run(state, &now, false, ended_ms).await {
        Ok(cancelled) => ActionOutcome::Done {
            detail: json!({ "cancelled": cancelled }),
        },
        Err(reason) => failed(reason),
    }
}

/// A run has ended (approved, or cancelled after its tasks were stopped):
/// end every attempt of its tasks and revoke every credential it handed
/// out. Idempotent.
pub(crate) async fn end_run(state: &AppState, run_id: &str) -> Result<(), String> {
    let ended = state
        .tasks
        .end_run_attempts(state, run_id)
        .await
        .map(|_| ())
        .map_err(|error| format!("its attempts were not ended: {error}"));
    let revoked = crate::mcp::run_tokens::revoke_run(state, run_id)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let out = ended.and(revoked);
    if out.is_ok() {
        crate::mcp::run_tokens::refresh_released_run_sessions(state, run_id).await;
    }
    out
}

enum CancelTarget {
    Id(TaskId),
    CreatedRef { run_id: String, reference: String },
}

/// Cancels a task the kernel started when the future waiting for it is
/// dropped (a deadline, an abort) before the wait reached its end; holds
/// what must stay taken until the cancel is through.
pub(super) struct CancelOnDrop {
    state: AppState,
    by: TaskPrincipal,
    target: Option<CancelTarget>,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl CancelOnDrop {
    pub(super) fn new(state: &AppState, by: TaskPrincipal, task: TaskId) -> Self {
        Self {
            state: state.clone(),
            by,
            target: Some(CancelTarget::Id(task)),
            held: None,
        }
    }

    pub(super) fn by_reference(
        state: &AppState,
        by: TaskPrincipal,
        run_id: &str,
        reference: &str,
    ) -> Self {
        Self {
            state: state.clone(),
            by,
            target: Some(CancelTarget::CreatedRef {
                run_id: run_id.to_owned(),
                reference: reference.to_owned(),
            }),
            held: None,
        }
    }

    pub(super) fn set_task(&mut self, task: TaskId) {
        self.target = Some(CancelTarget::Id(task));
    }

    pub(super) fn hold(&mut self, held: Option<tokio::sync::OwnedMutexGuard<()>>) {
        self.held = held;
    }

    /// The wait reached its end: nothing to cancel. Gives back what it held.
    pub(super) fn disarm(mut self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.target = None;
        self.held.take()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (state, by, held) = (self.state.clone(), self.by.clone(), self.held.take());
        runtime.spawn(async move {
            let task = match target {
                CancelTarget::Id(task) => Some(task),
                CancelTarget::CreatedRef { run_id, reference } => state
                    .tasks
                    .kernel_created(&reference, &run_id, TaskKind::Command, &by)
                    .await
                    .ok()
                    .flatten()
                    .map(|task| task.id),
            };
            if let Some(task) = task {
                if let Err(error) = state.tasks.cancel(&state, &by, &task).await {
                    tracing::warn!(task = %task.0, %error, "a dropped check could not be stopped");
                }
            }
            drop(held);
        });
    }
}

/// The target of an action key (`{kind}/{target}/{tag}`).
fn target_of(key: &str) -> Option<&str> {
    key.split('/').nth(1)
}

/// Stops every command an earlier check of the same target (another key)
/// left running, so two never run side by side in one workspace.
async fn stop_earlier_copies(state: &AppState, run: &Run, key: &str) -> Result<(), String> {
    let tasks = state
        .tasks
        .tasks_of_run(&run.id)
        .await
        .map_err(|error| error.to_string())?;
    let own = kernel_store::effect_ref(&run.id, "");
    for task in tasks {
        let earlier = task.kind == TaskKind::Command
            && !task.state.is_terminal()
            && task
                .client_ref
                .as_deref()
                .and_then(|r| r.strip_prefix(&own))
                .is_some_and(|other| {
                    other != key
                        && matches!(
                            other.split('/').next(),
                            Some("verify" | "reverify" | "recheck")
                        )
                        && target_of(other) == target_of(key)
                });
        // The kernel's own, not one planted under its reference.
        let id = TaskId(task.task_id.clone());
        let kernels = earlier
            && matches!(state.tasks.task(&id).await, Ok(Some(task))
                if task.origin == TaskOrigin::Device && task.created_by == owner(run));
        if kernels {
            match state.tasks.cancel(state, &owner(run), &id).await {
                Ok(_) | Err(TaskError::NotFound) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(())
}

/// `RunVerify`: the command, as a command task of the run in its Lead's
/// directory on its Lead's computer (another computer's through that
/// computer's own command tasks), waited for to its end, with the
/// workspace's version read there before and after it. Checks first for
/// the task this action created before (its reference) and waits for that
/// one instead; stops a copy an earlier check of the same target left
/// running. Dropped before the end, it stops its command. A command that
/// cannot be run where the workspace is fails: it is never run elsewhere.
/// A command still running at `limit` after its task began is stopped and
/// answers [`TIMED_OUT`].
#[cfg(test)]
pub(crate) async fn verify(
    state: &AppState,
    run: &Run,
    key: &str,
    command: &str,
    limit: std::time::Duration,
) -> ActionOutcome {
    verify_item(state, run, key, None, command, limit).await
}

pub(crate) async fn verify_item(
    state: &AppState,
    run: &Run,
    key: &str,
    item: Option<&str>,
    command: &str,
    limit: std::time::Duration,
) -> ActionOutcome {
    let command = &gate_command(command);
    let reference = kernel_store::effect_ref(&run.id, key);
    let existing = match state
        .tasks
        .kernel_created(&reference, &run.id, TaskKind::Command, &owner(run))
        .await
    {
        Ok(existing) => existing,
        Err(error) => return failed(format!("the run's commands could not be read: {error}")),
    };
    if let Err(error) = stop_earlier_copies(state, run, key).await {
        return failed(format!("an earlier check could not be stopped: {error}"));
    }
    let place = feed::item_workspace(state, run, item).await;
    // A command found already started ran on whatever the workspace was
    // before this try: its result belongs to no version.
    let reattached = existing.is_some();
    let before = match existing {
        Some(_) => None,
        None => feed::fingerprint_at(state, run, &place).await,
    };
    // Armed before dispatch so an abort after the command task row is recorded
    // in SQLite (while terminal typing or initial poll is still in flight)
    // still cancels the spawned command.
    let mut guard = CancelOnDrop::by_reference(state, owner(run), &run.id, &reference);
    let id = match existing {
        Some(task) => task.id,
        None => {
            let started = match &place.machine {
                None => state
                    .tasks
                    .run(
                        state,
                        requested(run),
                        RunRequest {
                            cwd: Path::new(&place.cwd).to_path_buf(),
                            command: command.to_owned(),
                            timeout: std::time::Duration::ZERO,
                            client_ref: Some(reference.clone()),
                            name: None,
                            ready: None,
                        },
                    )
                    .await
                    .map(|handle| handle.task.id),
                Some(machine) => state
                    .tasks
                    .run_on(
                        state,
                        requested(run),
                        machine,
                        command.to_owned(),
                        Some(place.cwd.clone()),
                        std::time::Duration::ZERO,
                        None,
                        None,
                        Some(reference.clone()),
                    )
                    .await
                    .map(|remote| TaskId(remote.task.task_id)),
            };
            match started {
                Ok(id) => id,
                Err(error) => {
                    guard.disarm();
                    return failed(format!(
                        "the verification could not be run where the work is: {error}"
                    ));
                }
            }
        }
    };
    guard.set_task(id.clone());
    let task = loop {
        let task = match state.tasks.task(&id).await {
            Ok(Some(task)) => task,
            _ => return failed("the verification's task could not be read"),
        };
        if task.state.is_terminal() {
            break task;
        }
        // The limit counts from the command's start, also for a command
        // found already running.
        let ends_ms = task.created_ms.saturating_add(limit.as_millis() as u64);
        let left = ends_ms.saturating_sub(crate::tasks::domain::now_ms());
        if left == 0 {
            match state.tasks.cancel(state, &owner(run), &id).await {
                Ok(_) | Err(TaskError::NotFound) => drop(guard.disarm()),
                // The guard asks again when it is dropped.
                Err(error) => {
                    tracing::warn!(task = %id.0, %error, "a timed-out check was not stopped")
                }
            }
            return ActionOutcome::Verified {
                exit_code: TIMED_OUT,
                fingerprint: None,
                changed: false,
                task_id: id.0,
            };
        }
        let wait = std::time::Duration::from_millis(left).clamp(
            std::time::Duration::from_secs(1),
            crate::tasks::run_command::MAX_WAIT,
        );
        match state.tasks.wait(state, &owner(run), &id, wait).await {
            Ok(waited) if waited.task.state.is_terminal() => {
                let mut task = task;
                task.state = waited.task.state;
                task.exit_code = task.exit_code.or(waited.task.exit_code);
                break match state.tasks.task(&id).await {
                    Ok(Some(now)) if now.exit_code.is_some() => now,
                    _ => task,
                };
            }
            Ok(_) => {}
            Err(error) => return failed(error.to_string()),
        }
    };
    guard.disarm();
    let Some(exit_code) = task
        .exit_code
        .filter(|_| task.state != TaskState::Cancelled)
    else {
        return failed("the verification ended without an exit code");
    };
    let after = feed::fingerprint_at(state, run, &place).await;
    let changed = reattached || before != after;
    ActionOutcome::Verified {
        exit_code,
        fingerprint: if changed { None } else { after },
        changed,
        task_id: id.0,
    }
}

/// Attach execution `cwd`, `machine`, short git commit/fingerprint, and the
/// last ~30 lines of captured output whenever a verification failure notice
/// cites `Its output is in task t_...`.
async fn enrich_verify_failure_text(state: &AppState, run: &Run, text: &str) -> String {
    const MARKER: &str = "Its output is in task ";
    let Some(pos) = text.find(MARKER) else {
        return text.to_owned();
    };
    let after = &text[pos + MARKER.len()..];
    let vid: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    if !vid.starts_with("t_") {
        return text.to_owned();
    }
    let Ok(Some(vtask)) = state.tasks.task(&TaskId(vid.clone())).await else {
        return text.to_owned();
    };
    let machine = match &vtask.binding {
        crate::tasks::domain::TaskBinding::Peer { peer_name, .. } => peer_name.clone(),
        _ => state.config.label.clone(),
    };
    let cwd = vtask.cwd.clone().unwrap_or_else(|| run.request.cwd.clone());
    let recorded_fp = run
        .state
        .gates
        .runs
        .iter()
        .rev()
        .find(|r| r.task_id.as_deref() == Some(vid.as_str()))
        .and_then(|r| r.fingerprint.clone());
    let fp = match recorded_fp {
        Some(fp) => Some(fp),
        None if matches!(
            vtask.binding,
            crate::tasks::domain::TaskBinding::Pane { .. }
        ) =>
        {
            feed::fingerprint_within(&cwd, std::time::Duration::from_secs(2)).await
        }
        None => None,
    };
    let commit = fp
        .as_deref()
        .and_then(|raw| {
            let clean = raw.rsplit('|').next().unwrap_or(raw);
            let head = clean.split(':').next().unwrap_or(clean).trim();
            (!head.is_empty()).then(|| head.chars().take(12).collect::<String>())
        })
        .unwrap_or_else(|| "unknown".into());
    let raw_output = vtask
        .summary
        .as_deref()
        .map(|s| match s.strip_prefix("exit ") {
            Some(rest) => rest.split_once('\n').map_or("", |(_, body)| body),
            None => s,
        })
        .unwrap_or("")
        .trim();
    let (redacted, _) = crate::mcp::reducer::redact_secrets(raw_output);
    let tail_lines: Vec<&str> = redacted.lines().collect();
    let start = tail_lines.len().saturating_sub(30);
    let mut snippet = tail_lines[start..].join("\n");
    if snippet.chars().count() > 2000 {
        let total = snippet.chars().count();
        snippet = snippet.chars().skip(total - 2000).collect();
        snippet = format!("…{snippet}");
    }
    let mut out = format!(
        "{text}\n\nVerification context: cwd=`{cwd}`, machine=`{machine}`, commit=`{commit}`."
    );
    if !snippet.trim().is_empty() {
        out.push_str(&format!(
            "\nLast verification output:\n```text\n{snippet}\n```"
        ));
    }
    out
}

/// Frame Shepherd orchestration system sends with [`ORCHESTRATION_NOTICE_PREFIX`]
/// while keeping forwarded human user requirements (`send/q...`) as plain user
/// text (framing only any trailing unread-Bot appendix).
fn format_orchestration_delivery(key: &str, text: &str) -> String {
    use crate::agents::ports::agent::{orchestration_notice_body, ORCHESTRATION_NOTICE_PREFIX};
    if orchestration_notice_body(text).is_some() {
        return text.to_owned();
    }
    if key.starts_with("send/q") {
        if let Some((req, unread)) = text.split_once("\n\nBot results you have not read yet:") {
            return format!(
                "{req}\n\n{ORCHESTRATION_NOTICE_PREFIX}Bot results you have not read yet:{unread}"
            );
        }
        return text.to_owned();
    }
    format!("{ORCHESTRATION_NOTICE_PREFIX}{text}")
}

/// The checks the run's Lead and Bots reported in their results, as the
/// reviewer reads them: claims the gate did not run.
async fn claimed_checks(state: &AppState, run: &Run) -> String {
    let mut lines = Vec::new();
    for item in &run.state.items {
        if !matches!(item.role, Role::Lead | Role::Bot) {
            continue;
        }
        let id = TaskId(item.task_id.clone());
        let Ok(Some(result)) = state.tasks.result_of(&id).await else {
            continue;
        };
        for claim in &result.verification {
            let said = match claim.passed {
                Some(true) => "passed",
                Some(false) => "failed",
                None => "no outcome given",
            };
            lines.push(format!(
                "- {}: `{}` {said}",
                item.title.trim(),
                claim.command.trim()
            ));
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "\n## Checks the agents reported\nWhat they said they ran; the gate did not run these.\n{}\n",
        lines.join("\n")
    )
}

/// `StartReview`: a review session of `reviewer` (with the run's permission:
/// nothing keeps it from editing), filed under the run and announced to it,
/// with the goal, the requirements and the run's facts as evidence. Checks first for the review this action started
/// before (its reference) and answers that one.
async fn start_review(
    state: &AppState,
    run: &Run,
    key: &str,
    reviewer: &ReviewerSpec,
) -> ActionOutcome {
    let reference = kernel_store::effect_ref(&run.id, key);
    let existing = match state
        .tasks
        .kernel_created(&reference, &run.id, TaskKind::Delegation, &owner(run))
        .await
    {
        Ok(existing) => existing,
        Err(error) => return failed(format!("the run's reviews could not be read: {error}")),
    };
    // The version the review reads: its pass counts for this one only.
    let fingerprint = feed::fingerprint_of(state, run).await;
    let mut reviewer = reviewer.clone();
    if let Some(task) = existing.as_ref() {
        // A replay keeps the identity recorded by the started attempt.
        match state.tasks.attempts(&task.id).await {
            Ok(rows) => {
                if let Some(row) = rows.into_iter().max_by_key(|row| row.n) {
                    reviewer = ReviewerSpec {
                        agent: row.agent,
                        model: row.model,
                        variant: row.variant,
                        machine: row.machine,
                    };
                }
            }
            Err(error) => {
                return failed(format!("the existing reviewer could not be read: {error}"))
            }
        }
    }
    let task_id = match existing {
        Some(task) => task.id,
        None => {
            let mut evidence = handoff::run_summary(state, &run.id)
                .await
                .unwrap_or_else(|_| handoff::UNREADABLE.to_owned());
            evidence.push_str(&claimed_checks(state, run).await);
            let prompt =
                quality::review_prompt(&run.request.goal, &run.state.requirements, &evidence);
            reviewer = match select_current_reviewer(state, run, &reviewer).await {
                Ok(reviewer) => reviewer,
                Err(reason) => return failed(reason),
            };
            let machine = reviewer
                .machine
                .clone()
                .or_else(|| run.request.machine.clone());
            let delegated = state
                .tasks
                .delegate_with(
                    state,
                    requested(run),
                    DelegateRequest {
                        computer_ids: run.request.computer_ids.clone(),
                        goal: prompt,
                        // A reviewer on another computer reads the evidence
                        // in its prompt, in its own directory.
                        cwd: candidates::dispatch_cwd_for_machine(
                            state,
                            &run.request.cwd,
                            machine.as_deref(),
                            true,
                        ),
                        agent_id: Some(reviewer.agent.clone()),
                        mode: None,
                        model: reviewer.model.clone(),
                        variant: reviewer.variant.clone(),
                        machine: machine.clone(),
                        label: Some("Review".into()),
                        mentions: run.request.mentions.clone(),
                        client_ref: Some(reference.clone()),
                        session_id: None,
                        attachments: Vec::new(),
                        delivery: Some(Delivery::Session),
                        spec: None,
                    },
                    None,
                    Some("Review the run's work"),
                    crate::orchestration::run_auto_approve(&run.request),
                    None,
                    Some(&crate::tasks::attempts::RunSeat {
                        run_id: run.id.clone(),
                        role: Role::Review,
                    }),
                )
                .await;
            match delegated {
                Ok(view) => TaskId(view.task_id),
                Err(error) => return failed(error.to_string()),
            }
        }
    };
    if let Err(error) = state.tasks.assign_run(&task_id, &run.id).await {
        return failed(format!(
            "the review could not be filed under its run: {error}"
        ));
    }
    super::submit_later(
        state,
        &run.id,
        super::types::Input::ItemCreated {
            task_id: task_id.0.clone(),
            role: Role::Review,
            title: "Review".into(),
            spec: Default::default(),
            agent: Some(reviewer.clone()),
        },
    );
    // The session a client opens to watch the review.
    let asid = match state.tasks.task(&task_id).await {
        Ok(Some(task)) => match task.binding {
            crate::tasks::domain::TaskBinding::AgentSession { asid, .. } => Some(asid),
            _ => None,
        },
        _ => None,
    };
    ActionOutcome::Done {
        detail: json!({ "task_id": task_id.0, "fingerprint": fingerprint, "asid": asid, "reviewer": reviewer }),
    }
}

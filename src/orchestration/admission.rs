//! Admission of a new delegation into a run: who may delegate (the run's
//! Lead, while the run is open and not frozen), which agents it may reach
//! (the run's pools), and which agent and model fill a delegation that names
//! none (the pool of the work's tier).

use super::kernel::types::{Hold, PauseMode, Role, Tier, WorkPurpose, WorkSpec};
use super::{attention, candidate_key, store, ReviewerSpec, Run};
use crate::mcp::run_tokens::RunCaller;
use crate::tasks::domain::{TaskFilter, TaskId};
use crate::tasks::service::OPEN_STATES;
use crate::AppState;

/// Refusal codes [`admit_delegation`] answers with as its whole `Err` text;
/// any other `Err` text is a sentence about the arguments (the pool rule).
pub(crate) const RUN_CLOSED: &str = "run_closed";
pub(crate) const RUN_PAUSED: &str = "run_paused";
pub(crate) const BOTS_CANNOT_DELEGATE: &str = "bots_cannot_delegate";

/// Why [`admit`] refused a delegation.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// One of [`RUN_CLOSED`], [`RUN_PAUSED`], [`BOTS_CANNOT_DELEGATE`].
    Code(&'static str),
    /// The run's pools do not allow the delegation.
    Pool(PoolRefusal),
}

impl Refusal {
    /// The refusal as [`admit_delegation`] answers it: a code, or a sentence.
    pub(crate) fn into_text(self) -> String {
        match self {
            Self::Code(code) => code.to_owned(),
            Self::Pool(pool) => pool.text,
        }
    }
}

/// A refusal by the pool rule: which part of the delegation no entry allows,
/// and the sentence that says so.
#[derive(Debug)]
pub(crate) struct PoolRefusal {
    pub(crate) reason: PoolReason,
    pub(crate) text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PoolReason {
    /// Unnamed work that no entry takes.
    Unplaced,
    /// The named agent has no entry.
    Agent,
    /// The named agent's entries are for other computers.
    Machine,
    /// No entry of the agent allows the model.
    Model,
    /// An entry allows the model, but none the variant.
    Variant,
}

impl PoolRefusal {
    fn new(reason: PoolReason, text: String) -> Self {
        Self { reason, text }
    }
}

/// Where a caller stands: the run it works in and whether it is its Lead.
pub(crate) struct Standing {
    pub(crate) run: Run,
    pub(crate) lead: bool,
}

impl Standing {
    pub(crate) fn run_id(&self) -> &str {
        &self.run.id
    }
}

/// The run the caller of a tool works in, if any:
/// - a run credential (`caller`) names its run and role;
/// - else the caller's own task (`parent_task_id`, else the task most
///   recently bound to the calling session `caller_asid`) filed under a run.
///   A finished run no longer claims a caller whose task has ended, nor its
///   Lead's session once the person prompted it after the end: the session
///   is someone's ordinary session again (or a newer run's Lead);
/// - else a run not finished whose Lead session is `caller_asid` (or whose
///   root task is `parent_task_id`).
pub(crate) async fn standing(
    state: &AppState,
    caller: Option<&RunCaller>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
) -> Option<Standing> {
    if let Some(caller) = caller {
        let run = store::read(&state.db, caller.run_id.clone())
            .await
            .ok()
            .flatten()?;
        return Some(Standing {
            run,
            lead: caller.role == Role::Lead,
        });
    }
    let caller_asid = caller_asid.map(str::trim).filter(|s| !s.is_empty());
    let parent_task_id = parent_task_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(task) = caller_task(state, caller_asid, parent_task_id).await {
        if let Ok(Some(run_id)) = state.tasks.run_of(&task.id).await {
            if let Ok(Some(run)) = store::read(&state.db, run_id).await {
                let open = OPEN_STATES.contains(&task.state);
                let lead = is_lead(&run, &task.id.0, caller_asid);
                // A finished run's Lead session is held to it until the
                // person prompts it again: a turn live at the end, or one
                // the gateway started since, never starts a Bot.
                if !attention::finished(&run)
                    || (open && !lead)
                    || (lead && !person_prompted_since(state, &run, &task))
                {
                    return Some(Standing { run, lead });
                }
            }
        }
    }
    let run = store::latest_for_caller(&state.db, caller_asid, parent_task_id)
        .await
        .ok()
        .flatten()
        .filter(|run| !attention::finished(run))?;
    Some(Standing { run, lead: true })
}

/// The Lead task of run `run_id` and its agent, when that task works in
/// session `asid`.
pub(crate) async fn lead_in_session(
    state: &AppState,
    run_id: &str,
    asid: &str,
) -> Option<(TaskId, String)> {
    let run = store::read(&state.db, run_id.to_owned()).await.ok()??;
    let lead = TaskId(run.task_id?);
    let task = state.tasks.task(&lead).await.ok()??;
    match task.binding {
        crate::tasks::domain::TaskBinding::AgentSession {
            agent_id,
            asid: bound,
        } if bound == asid => Some((lead, agent_id)),
        _ => None,
    }
}

/// Whether the person sent the session of task `task` a prompt after run
/// `run` ended (a run stored before its end was recorded: after the task's
/// last change). `false` when that cannot be told.
fn person_prompted_since(state: &AppState, run: &Run, task: &crate::tasks::domain::Task) -> bool {
    let crate::tasks::domain::TaskBinding::AgentSession { asid, .. } = &task.binding else {
        return false;
    };
    let ended = run.state.ended_ms.unwrap_or(task.updated_ms);
    state
        .tasks
        .person_prompt_ms(asid)
        .is_some_and(|at| at > ended)
}

/// The task the caller works on: `parent_task_id`, else the task most
/// recently bound to session `caller_asid`, in any state.
async fn caller_task(
    state: &AppState,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
) -> Option<crate::tasks::domain::Task> {
    if let Some(id) = parent_task_id {
        if let Ok(Some(task)) = state.tasks.task(&TaskId(id.to_owned())).await {
            return Some(task);
        }
    }
    let asid = caller_asid?;
    state
        .tasks
        .open_tasks(TaskFilter {
            asid: Some(asid.to_owned()),
            limit: 1,
            ..Default::default()
        })
        .await
        .ok()?
        .into_iter()
        .next()
}

/// Whether task `task_id` (in session `asid`) is the Lead's: the run's root
/// task, its recorded Lead task, a task the Lead took over on (a coding or
/// rework step), or a task in the Lead's session.
fn is_lead(run: &Run, task_id: &str, asid: Option<&str>) -> bool {
    let state = &run.state;
    run.task_id.as_deref() == Some(task_id)
        || state.lead_task_id.as_deref() == Some(task_id)
        || state.steps.iter().any(|step| {
            matches!(step.kind.as_str(), "coding" | "rework")
                && step.task_id.as_deref() == Some(task_id)
        })
        || asid.is_some_and(|asid| {
            state.coder_asid.as_deref() == Some(asid) || run.request.asid.as_deref() == Some(asid)
        })
}

/// Whether `run` is paused with every attempt frozen.
fn frozen(run: &Run) -> bool {
    matches!(
        run.state.hold,
        Hold::Paused {
            mode: PauseMode::Freeze,
            ..
        }
    )
}

/// Resolve a Bot continuation from today's pool before any new prompt is sent.
/// Existing Lead sessions keep their identity. A removed agent cannot silently
/// continue on its old provider; changing agent requires a new session.
pub(crate) async fn continuation(
    state: &AppState,
    task: &TaskId,
    agent: &str,
    asid: &str,
    running: Option<&crate::agents::domain::ModelRef>,
) -> Result<Option<ReviewerSpec>, crate::tasks::service::TaskError> {
    Ok(continuation_pool(state, task, agent, asid)
        .await?
        .and_then(|pool| select_continuation(&pool, running)))
}

pub(crate) async fn continuation_pool(
    state: &AppState,
    task: &TaskId,
    agent: &str,
    asid: &str,
) -> Result<Option<Vec<ReviewerSpec>>, crate::tasks::service::TaskError> {
    use crate::tasks::service::TaskError;
    let run =
        match state.tasks.run_of(task).await? {
            Some(run_id) => Some(store::read(&state.db, run_id).await?.ok_or_else(|| {
                TaskError::InvalidRequest("The Bot's run could not be read".into())
            })?),
            None => None,
        };
    let current = match &run {
        Some(run) => super::pools::effective(&state.db, run).await?,
        None => super::pools::for_caller(&state.db, Some(asid), None).await?,
    };
    if current.rev == 0 {
        return Ok(None);
    }
    if run
        .as_ref()
        .is_some_and(|run| is_lead(run, &task.0, Some(asid)))
    {
        return Ok(None);
    }
    let spec = state.tasks.spec_of(task).await?.unwrap_or_default();
    let review = spec.purpose == WorkPurpose::Review
        || run.as_ref().is_some_and(|run| {
            run.state
                .items
                .iter()
                .any(|item| item.task_id == task.0 && item.role == Role::Review)
        });
    let pool = if review {
        &current.shepherd_pool
    } else {
        &current.agent_pool
    };
    let here = Here::of(state);
    let mut available: Vec<ReviewerSpec> = pool
        .iter()
        .filter(|entry| {
            entry.agent.eq_ignore_ascii_case(agent) && here.bound(entry).allows(false, None)
        })
        .cloned()
        .collect();
    if available.is_empty() && !review {
        available.extend(
            current
                .shepherd_pool
                .iter()
                .filter(|entry| {
                    entry.agent.eq_ignore_ascii_case(agent) && here.bound(entry).allows(false, None)
                })
                .cloned(),
        );
    }
    if available.is_empty() && state.agent_runtime.manager_for_agent(agent).await.is_some() {
        if let Some(prev_attempt) = state.tasks.attempts(task).await.ok().and_then(|rows| {
            rows.into_iter()
                .rev()
                .find(|row| row.agent.eq_ignore_ascii_case(agent))
        }) {
            available.push(ReviewerSpec {
                agent: prev_attempt.agent,
                model: prev_attempt.model,
                variant: prev_attempt.variant,
                machine: prev_attempt.machine,
            });
        } else if run.is_some() {
            available.push(ReviewerSpec {
                agent: agent.to_owned(),
                model: None,
                variant: None,
                machine: None,
            });
        }
    }
    if available.is_empty() {
        return Err(TaskError::InvalidRequest(
            "This Bot's agent is not in the current pool; delegate a new Bot using the current configuration. No message was sent".into(),
        ));
    }
    Ok(Some(available))
}

pub(crate) fn select_continuation(
    available: &[ReviewerSpec],
    running: Option<&crate::agents::domain::ModelRef>,
) -> Option<ReviewerSpec> {
    let selected = available
        .iter()
        .find(|entry| {
            running.is_some_and(|model| {
                entry.model.as_deref().is_none_or(|id| {
                    id.eq_ignore_ascii_case(&format!("{}/{}", model.provider_id, model.model_id))
                }) && entry
                    .variant
                    .as_deref()
                    .is_none_or(|variant| Some(variant) == model.variant.as_deref())
            })
        })
        .or_else(|| available.first());
    selected.cloned()
}

/// Admit a delegation: the run it belongs to (`None` when it belongs to
/// none), or why it is refused -- one of [`RUN_CLOSED`], [`RUN_PAUSED`],
/// [`BOTS_CANNOT_DELEGATE`], or a sentence naming the agents the run's pools
/// allow. An admitted delegation that names no agent gets one from the pool
/// of `spec.tier`. A caller in no run is admitted unchanged.
pub(crate) async fn admit_delegation(
    state: &AppState,
    caller: Option<&RunCaller>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    request: &mut crate::tasks::service::DelegateRequest,
    spec: &WorkSpec,
    remote: bool,
) -> Result<Option<String>, String> {
    admit(
        state,
        caller,
        caller_asid,
        parent_task_id,
        request,
        spec,
        remote,
    )
    .await
    .map_err(Refusal::into_text)
}

/// [`admit_delegation`] with the refusal typed.
pub(crate) async fn admit(
    state: &AppState,
    caller: Option<&RunCaller>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    request: &mut crate::tasks::service::DelegateRequest,
    spec: &WorkSpec,
    remote: bool,
) -> Result<Option<String>, Refusal> {
    let Some(standing) = standing(state, caller, caller_asid, parent_task_id).await else {
        if spec.purpose == WorkPurpose::Review {
            return Err(Refusal::Pool(PoolRefusal::new(
                PoolReason::Unplaced,
                "Review delegation requires an active Shepherd run and its configured strong pool"
                    .into(),
            )));
        }
        // A person can continue the Lead's conversation after a run ends.
        // Its next delegation is ordinary work, but the saved Bot selection
        // still applies; stale model arguments in its context are not settings.
        let current = super::pools::for_caller(&state.db, caller_asid, parent_task_id)
            .await
            .map_err(|_| {
                Refusal::Pool(PoolRefusal::new(
                    PoolReason::Unplaced,
                    "Current Bot settings could not be read; no Bot was started".into(),
                ))
            })?;
        if current.rev > 0 {
            let here = Here::of(state);
            let health =
                super::candidates::probe_specs(state, current.agent_pool.clone(), false).await;
            let pool = &current.agent_pool;
            let req_agent = normalized_opt(request.agent_id.as_deref());
            let matches_request = |entry: &&ReviewerSpec| -> bool {
                req_agent.is_none_or(|agent| agent.eq_ignore_ascii_case(&entry.agent))
                    && here.bound(entry).allows(remote, request.machine.as_deref())
            };
            let usable: Vec<&ReviewerSpec> = super::candidates::usable_in_order(pool, &health, &[])
                .into_iter()
                .filter(matches_request)
                .collect();
            let selected = usable
                .into_iter()
                .next()
                .or_else(|| pool.iter().find(matches_request));
            if let Some(selected) = selected {
                request.agent_id = Some(selected.agent.clone());
                request.model = selected.model.clone();
                request.variant = selected.variant.clone();
            } else if current.rev & (1 << 63) != 0 {
                return Err(Refusal::Pool(PoolRefusal::new(
                    PoolReason::Unplaced,
                    "No matching model is configured for this orchestration; no Bot was started"
                        .into(),
                )));
            }
        }
        return Ok(None);
    };
    let run = &standing.run;
    // `standing` keeps a finished run only for a caller whose own task in it
    // is still open; once that task has ended the session delegates as an
    // ordinary one. The rest of the window at Stop is closed where the run's
    // credentials are revoked, and a session recorded as a Bot attempt of a
    // run stays unable to delegate.
    if attention::finished(run) {
        return Err(Refusal::Code(RUN_CLOSED));
    }
    if frozen(run) {
        return Err(Refusal::Code(RUN_PAUSED));
    }
    if !standing.lead {
        return Err(Refusal::Code(BOTS_CANNOT_DELEGATE));
    }
    let mut current = super::settings::for_dispatch(&state.db, run)
        .await
        .map_err(|_| {
            Refusal::Pool(PoolRefusal::new(
                PoolReason::Unplaced,
                "Current model pools could not be read; no Bot was started".into(),
            ))
        })?;
    if let Some(ref mut effective) = current {
        if !effective.request.agent_pool.is_empty() {
            effective.state.worker_statuses =
                super::candidates::probe_specs(state, effective.request.agent_pool.clone(), false)
                    .await;
        }
    }
    let run = current.as_ref().unwrap_or(run);
    if current.is_some()
        && run.request.agent_pool.is_empty()
        && run.request.shepherd_pool.is_empty()
    {
        return Err(Refusal::Pool(PoolRefusal::new(
            PoolReason::Unplaced,
            "No models are configured; add a model before starting another Bot".into(),
        )));
    }
    let here = Here::of(state);
    // A review is governed by the strong pool even when the model names a
    // coding agent explicitly. Never silently downgrade a review to a Bot.
    let review_run;
    let run = if spec.purpose == WorkPurpose::Review {
        review_run = {
            let mut review_run = run.clone();
            review_run.request.agent_pool.clear();
            review_run.state.worker_statuses.clear();
            if review_run.request.shepherd_pool.is_empty() {
                return Err(Refusal::Pool(PoolRefusal::new(
                    PoolReason::Unplaced,
                    "Review requires a configured Shepherd pool; no coding Bot was started".into(),
                )));
            }
            review_run.request.shepherd_pool.retain(|spec| {
                !run.state
                    .exhausted_candidates
                    .contains(&candidate_key(spec))
                    && run
                        .state
                        .route_decision
                        .as_ref()
                        .and_then(|decision| {
                            decision
                                .candidates
                                .iter()
                                .find(|status| candidate_key(&status.spec) == candidate_key(spec))
                        })
                        .is_none_or(|status| status.is_usable())
            });
            if review_run.request.shepherd_pool.is_empty() {
                return Err(Refusal::Pool(PoolRefusal::new(
                    PoolReason::Unplaced,
                    "No Shepherd pool model is available for review; no coding Bot was started"
                        .into(),
                )));
            }
            review_run.request.reviewer = None;
            review_run
        };
        &review_run
    } else {
        run
    };
    let tier = if spec.purpose == WorkPurpose::Review {
        Tier::Strong
    } else {
        Tier::Fast
    };
    apply_pool_defaults_for_tier(run, &here, request, remote, tier);
    pool_rule(run, &here, request, remote).map_err(Refusal::Pool)?;
    Ok(Some(run.id.clone()))
}

/// Admit a delegation to a named Bot: enforces run standing (`RUN_CLOSED`,
/// `RUN_PAUSED`, `BOTS_CANNOT_DELEGATE`), while keeping the named Bot's own
/// configured `ReviewerSpec` even when it sits outside the anonymous pools.
pub(crate) async fn admit_named_bot(
    state: &AppState,
    caller: Option<&RunCaller>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(standing) = standing(state, caller, caller_asid, parent_task_id).await else {
        return Ok(None);
    };
    let run = &standing.run;
    if attention::finished(run) {
        return Err(RUN_CLOSED.to_owned());
    }
    if frozen(run) {
        return Err(RUN_PAUSED.to_owned());
    }
    if !standing.lead {
        return Err(BOTS_CANNOT_DELEGATE.to_owned());
    }
    Ok(Some(run.id.clone()))
}

/// Read the effective `(shepherd_pool, agent_pool)` currently governing `run_id`.
pub(crate) async fn current_pools_of_run(
    state: &AppState,
    run_id: &str,
) -> Option<(Vec<ReviewerSpec>, Vec<ReviewerSpec>)> {
    let run = store::read(&state.db, run_id.to_owned()).await.ok()??;
    match super::pools::effective(&state.db, &run).await {
        Ok(eff) if eff.rev > 0 => Some((eff.shepherd_pool, eff.agent_pool)),
        _ => Some((run.request.shepherd_pool, run.request.agent_pool)),
    }
}

/// Ordered candidate specs from the active run or saved caller pool that match
/// `(requested_agent, machine, remote)` when the caller omitted `model`, used
/// to fall back past a pool entry whose model is missing from that agent's
/// live catalog.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fallback_pool_entries(
    state: &AppState,
    run_id: Option<&str>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    requested_agent: Option<&str>,
    machine: Option<&str>,
    spec: &WorkSpec,
    remote: bool,
) -> Vec<ReviewerSpec> {
    let here = Here::of(state);
    let req_machine = normalized_machine(machine);
    let req_agent = normalized_opt(requested_agent);
    let pool: Vec<ReviewerSpec> = if let Some(rid) = run_id {
        let (shepherd, agent) = current_pools_of_run(state, rid).await.unwrap_or_default();
        if spec.purpose == WorkPurpose::Review {
            shepherd
        } else if !agent.is_empty() {
            let mut combined = agent;
            if req_agent.is_some() {
                combined.extend(shepherd);
            }
            combined
        } else {
            shepherd
        }
    } else {
        super::pools::for_caller(&state.db, caller_asid, parent_task_id)
            .await
            .map(|p| p.agent_pool)
            .unwrap_or_default()
    };
    if pool.is_empty() {
        return Vec::new();
    }
    let health =
        super::candidates::probe_specs(state, pool.clone(), spec.purpose == WorkPurpose::Review)
            .await;
    let allows_machine = |entry: &ReviewerSpec| -> bool {
        match here.bound(entry) {
            Bound::Anywhere => !remote || req_agent.is_some(),
            bound => bound.allows(remote, req_machine),
        }
    };
    let mut ordered: Vec<ReviewerSpec> = super::candidates::usable_in_order(&pool, &health, &[])
        .into_iter()
        .filter(|entry| {
            req_agent.is_none_or(|a| entry.agent.eq_ignore_ascii_case(a)) && allows_machine(entry)
        })
        .cloned()
        .collect();
    for entry in pool {
        if req_agent.is_none_or(|a| entry.agent.eq_ignore_ascii_case(a))
            && allows_machine(&entry)
            && !ordered
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(&entry))
        {
            ordered.push(entry);
        }
    }
    ordered
}

fn compact_overview_preview(raw: &str, max_lines: usize, max_chars: usize) -> String {
    let non_empty: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let total_chars = raw.chars().count();
    let total_lines = non_empty.len();
    let joined = non_empty
        .iter()
        .take(max_lines)
        .copied()
        .collect::<Vec<_>>()
        .join(" / ");
    let joined_chars = joined.chars().count();
    if joined_chars > max_chars {
        let head: String = joined.chars().take(max_chars).collect();
        format!("{}… [{total_chars} chars]", head.trim_end())
    } else if total_lines > max_lines {
        format!("{joined}… [+{more} lines]", more = total_lines - max_lines)
    } else {
        joined
    }
}

/// Standalone model pool & Named Bot snapshot for `tasks.read(what: "pools")`.
pub(crate) async fn pools_overview_json(
    state: &AppState,
    run_id: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    use serde_json::json;
    let (pool_independent, shepherd_specs, agent_specs) = if let Some(run_id) = run_id {
        let run = store::read(&state.db, run_id.to_owned())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no run {run_id}"))?;
        let local_pools = super::pools::read(&state.db, &run).await.ok();
        let independent = local_pools.as_ref().is_some_and(|p| p.independent);
        let (s, a) = current_pools_of_run(state, run_id)
            .await
            .unwrap_or_default();
        (independent, s, a)
    } else {
        let settings = super::settings::read(&state.db).await.unwrap_or_default();
        (false, settings.shepherd_pool, settings.agent_pool)
    };
    let shepherd_health = super::candidates::probe_specs(state, shepherd_specs, true).await;
    let agent_health = super::candidates::probe_specs(state, agent_specs, false).await;
    let named_bots: Vec<_> = super::bots::store::list(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|b| {
            json!({
                "name": b.name,
                "agent": b.spec.agent,
                "model": b.spec.model,
                "variant": b.spec.variant,
                "machine": b.spec.machine,
            })
        })
        .collect();
    Ok(json!({
        "run_id": run_id,
        "current_pools": {
            "source": if pool_independent {
                "session_override"
            } else {
                "global_settings"
            },
            "shepherd_pool": shepherd_health,
            "agent_pool": agent_health,
        },
        "named_bots": named_bots,
    }))
}

/// Compact structured overview of `run_id` for `tasks.read(what: "run")`:
/// sub-task table (with session-supersede tracking, elapsed time, and token
/// usage), live pool quota health, Named Bots, and run totals — without dumping
/// thousands of lines of `git diff --stat` or `exec.run` command stdout.
pub(crate) async fn run_overview_json(
    state: &AppState,
    run_id: &str,
) -> anyhow::Result<serde_json::Value> {
    use serde_json::json;
    let run = store::read(&state.db, run_id.to_owned())
        .await?
        .ok_or_else(|| anyhow::anyhow!("no run {run_id}"))?;
    let lead_id = run
        .state
        .lead_task_id
        .clone()
        .or_else(|| run.task_id.clone());
    let all_tasks = state.tasks.tasks_of_run(run_id).await.unwrap_or_default();
    let (mut cmd_running, mut cmd_done, mut cmd_failed) = (0usize, 0usize, 0usize);
    let mut stopped_named_commands = Vec::new();
    let mut subtasks_raw = Vec::new();
    for t in all_tasks {
        if Some(t.task_id.as_str()) == lead_id.as_deref() {
            continue;
        }
        if t.kind == crate::tasks::domain::TaskKind::Command {
            match t.state {
                crate::tasks::domain::TaskState::Queued
                | crate::tasks::domain::TaskState::Dispatching
                | crate::tasks::domain::TaskState::Working => cmd_running += 1,
                crate::tasks::domain::TaskState::Done => cmd_done += 1,
                crate::tasks::domain::TaskState::Failed => {
                    cmd_failed += 1;
                    if let Some(ref name) = t.label {
                        let machine = match &t.binding {
                            crate::tasks::domain::TaskBinding::Peer { peer_name, .. } => {
                                peer_name.as_str()
                            }
                            _ => state.config.label.as_str(),
                        };
                        stopped_named_commands.push(json!({
                            "name": name,
                            "task_id": t.task_id,
                            "machine": machine,
                            "exit_code": t.exit_code,
                            "reason": t.summary.as_deref().map(|s| compact_overview_preview(s, 1, 120)),
                        }));
                    }
                }
                _ => {}
            }
            continue;
        }
        subtasks_raw.push(t);
    }

    // Newest task_id bound to each session `asid` in chronological order,
    // including sessions used by earlier attempts before a failover.
    let mut newest_for_asid: std::collections::HashMap<String, (u64, String)> =
        state.tasks.attempt_session_owners().await;
    for view in &subtasks_raw {
        if let crate::tasks::domain::TaskBinding::AgentSession { ref asid, .. } = view.binding {
            let cand = (view.created_ms, view.task_id.clone());
            newest_for_asid
                .entry(asid.clone())
                .and_modify(|best| {
                    if cand > *best {
                        *best = cand.clone();
                    }
                })
                .or_insert(cand);
        }
    }

    let now = crate::tasks::domain::now_ms();
    let mut subtasks = Vec::with_capacity(subtasks_raw.len());
    let (mut active_c, mut done_c, mut failed_c, mut waiting_c, mut idle_c) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut counted_asids = std::collections::HashSet::new();
    let (mut total_in, mut total_out) = (0u64, 0u64);
    let mut total_cost = 0.0f64;

    for view in &subtasks_raw {
        let superseded_by = match &view.binding {
            crate::tasks::domain::TaskBinding::AgentSession { asid, .. } => newest_for_asid
                .get(asid)
                .map(|(_, id)| id)
                .filter(|newest| newest.as_str() != view.task_id.as_str())
                .cloned(),
            _ => None,
        };
        let superseded = superseded_by.is_some();
        let closed_as_superseded = state
            .tasks
            .events_of(&TaskId(view.task_id.clone()))
            .await
            .ok()
            .and_then(|evs| evs.last().map(|e| e.source == "superseded"))
            .unwrap_or(false);
        if !closed_as_superseded {
            match view.state {
                crate::tasks::domain::TaskState::Queued
                | crate::tasks::domain::TaskState::Dispatching
                | crate::tasks::domain::TaskState::Working => active_c += 1,
                crate::tasks::domain::TaskState::Done => done_c += 1,
                crate::tasks::domain::TaskState::Failed => failed_c += 1,
                crate::tasks::domain::TaskState::Waiting => waiting_c += 1,
                crate::tasks::domain::TaskState::IdleUnconfirmed => idle_c += 1,
                crate::tasks::domain::TaskState::Cancelled => {}
            }
        }
        let start_ms = view.reopened_ms.unwrap_or(view.created_ms);
        let end_ms = if crate::tasks::service::OPEN_STATES.contains(&view.state) {
            now
        } else {
            view.updated_ms
        };
        let elapsed_ms = end_ms.saturating_sub(start_ms);
        let (agent_id, asid, machine) = match &view.binding {
            crate::tasks::domain::TaskBinding::AgentSession { agent_id, asid } => {
                (Some(agent_id.as_str()), Some(asid.as_str()), None)
            }
            crate::tasks::domain::TaskBinding::Peer {
                agent_id,
                peer_name,
                ..
            } => (agent_id.as_deref(), None, Some(peer_name.as_str())),
            _ => (None, None, None),
        };
        let usage = crate::tasks::service::session_usage_json(state, &view.binding).await;
        if let (Some(asid_key), Some(ref u)) = (asid, &usage) {
            if counted_asids.insert(asid_key.to_owned()) {
                total_in = total_in.saturating_add(u["input_tokens"].as_u64().unwrap_or(0));
                total_out = total_out.saturating_add(u["output_tokens"].as_u64().unwrap_or(0));
                total_cost += u["cost_usd"].as_f64().unwrap_or(0.0);
            }
        }
        let has_report = state.tasks.has_report(&TaskId(view.task_id.clone())).await;
        let purpose = state
            .tasks
            .spec_of(&TaskId(view.task_id.clone()))
            .await
            .ok()
            .flatten()
            .map(|s| s.purpose);
        let mut entry = json!({
            "task_id": view.task_id,
            "title": view.title,
            "state": view.state,
            "current_for_session": !superseded,
            "superseded": superseded,
            "has_report": has_report,
            "elapsed_ms": elapsed_ms,
        });
        if let Some(p) = purpose {
            entry["purpose"] = json!(p);
        }
        if let Some(by) = superseded_by {
            entry["superseded_by"] = json!(by);
        }
        if let Some(a) = agent_id {
            entry["agent_id"] = json!(a);
        }
        if let Some(ref m) = view.model {
            entry["model"] = json!(m);
        }
        if let Some(s) = asid {
            entry["asid"] = json!(s);
        }
        if let Some(peer_name) = machine {
            entry["machine"] = json!(peer_name);
            if let Some(reachable) = view.peer_reachable {
                entry["peer_reachable"] = json!(reachable);
            }
        }
        if let Some(ref summary) = view.summary {
            entry["summary"] = json!(compact_overview_preview(summary, 2, 220));
        }
        if let Some(ref progress) = view.progress {
            entry["progress"] = json!(compact_overview_preview(progress, 1, 160));
            entry["progress_updated_ms"] = json!(view.progress_updated_ms);
        }
        let queued = state
            .tasks
            .pending_queued_sends(&TaskId(view.task_id.clone()));
        if queued > 0 {
            entry["pending_queued_messages"] = json!(queued);
        }
        if let Some(waiting_on) = state
            .tasks
            .waiting_state_json(
                state,
                &TaskId(view.task_id.clone()),
                view.state,
                &view.binding,
            )
            .await
        {
            entry["waiting_on"] = waiting_on;
        }
        if let Some(u) = usage {
            entry["usage"] = u;
        }
        if let Some(act) =
            crate::tasks::service::session_activity_json(state, &view.binding, view.state, start_ms)
                .await
        {
            if let Some(tool_ms) = act.get("last_tool_call_ms").filter(|v| !v.is_null()) {
                entry["last_tool_call_ms"] = tool_ms.clone();
            }
            if act.get("stalled") == Some(&json!(true)) {
                entry["stalled"] = json!(true);
                entry["inactive_ms"] = act["inactive_ms"].clone();
            }
        }
        if let Some(failover) = state
            .tasks
            .task_failover_json(&TaskId(view.task_id.clone()))
            .await
        {
            entry["failover"] = failover;
        }
        subtasks.push(entry);
    }

    let local_pools = super::pools::read(&state.db, &run).await.ok();
    let pool_independent = local_pools.as_ref().is_some_and(|p| p.independent);
    let (shepherd_specs, agent_specs) = current_pools_of_run(state, run_id)
        .await
        .unwrap_or_default();
    let shepherd_health = super::candidates::probe_specs(state, shepherd_specs.clone(), true).await;
    let agent_health = super::candidates::probe_specs(state, agent_specs, false).await;
    let mut authors = run.state.gates.authors.clone();
    authors.extend(run.state.active_coder.clone());
    for item in &run.state.items {
        if item.role == super::kernel::types::Role::Lead
            || (item.role == super::kernel::types::Role::Bot
                && item.spec.purpose != super::kernel::types::WorkPurpose::Review)
        {
            if let Some(ref spec) = item.agent {
                authors.push(spec.clone());
            }
        }
    }
    let independent_reviewer_available = !run.state.gates.authors_unknown
        && authors.iter().all(|a| a.model.is_some())
        && matches!(
            super::quality::pick_reviewer(&shepherd_specs, &authors, &shepherd_health),
            super::kernel::types::ReviewerPick::Independent(_)
        );
    let named_bots: Vec<_> = super::bots::store::list(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|b| {
            json!({
                "name": b.name,
                "agent": b.spec.agent,
                "model": b.spec.model,
                "variant": b.spec.variant,
                "machine": b.spec.machine,
            })
        })
        .collect();

    let goal_total = run.request.goal.chars().count();
    let goal_preview = if goal_total > 240 {
        let head: String = run.request.goal.chars().take(240).collect();
        format!("{}… [{goal_total} chars total]", head.trim_end())
    } else {
        run.request.goal.clone()
    };

    Ok(json!({
        "run_id": run_id,
        "phase": run.state.mao_phase,
        "lead_task_id": lead_id,
        "goal": goal_preview,
        "goal_chars": goal_total,
        "totals": {
            "active_subtasks": active_c,
            "done_subtasks": done_c,
            "failed_subtasks": failed_c,
            "waiting_subtasks": waiting_c,
            "idle_unconfirmed_subtasks": idle_c,
            "all_rows": subtasks.len(),
            "input_tokens": total_in,
            "output_tokens": total_out,
            "cost_usd": total_cost,
        },
        "subtasks": subtasks,
        "command_tasks": {
            "running": cmd_running,
            "done": cmd_done,
            "failed": cmd_failed,
            "stopped_named_commands": stopped_named_commands,
        },
        "current_pools": {
            "source": if pool_independent {
                "session_override"
            } else {
                "global_settings"
            },
            "session_override_note": if pool_independent {
                Some("This conversation uses an independent per-session pool override; global Shepherd pool additions do not apply here unless this session's pool override is reset to follow global settings.")
            } else {
                None
            },
            "shepherd_pool": shepherd_health,
            "agent_pool": agent_health,
        },
        "auto_review": {
            "enabled": run.request.auto_review.unwrap_or(true) && !run.state.skip_review,
            "independent_reviewer_available": independent_reviewer_available,
            "trigger": "Runs once automatically after the Lead finishes its turn with all sub-tasks settled (when a Shepherd model distinct from the coding authors is available). A pass completes the run directly; changes_requested returns findings to the Lead.",
            "verification_gate": run.state.gates.verification,
            "review_gate": run.state.gates.review,
            "review_rounds": run.state.gates.review_rounds,
            "max_review_rounds": run.state.max_rounds,
            "reviewer": run.state.gates.reviewer,
            "verdict": run.state.gates.verdict,
        },
        "named_bots": named_bots,
        "note": "Workspace git diff is omitted here to keep context compact; pass what: \"run_changes\" if you need the full workspace handover summary.",
    }))
}

/// Allow `reuse_task_id` to continue an already-admitted warm Bot session of
/// the caller's active run even when its agent left the anonymous pools mid-run
/// or ran via Shepherd failover, preserving rework context.
pub(crate) async fn admit_same_run_warm_reuse(
    state: &AppState,
    caller: Option<&RunCaller>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    prev_task: &TaskId,
    prev_agent: &str,
) -> Option<String> {
    state.agent_runtime.manager_for_agent(prev_agent).await?;
    let standing = standing(state, caller, caller_asid, parent_task_id).await?;
    if attention::finished(&standing.run) || frozen(&standing.run) || !standing.lead {
        return None;
    }
    let prev_run = state.tasks.run_of(prev_task).await.ok().flatten()?;
    (prev_run == standing.run.id).then_some(standing.run.id)
}

fn model_id_matches(configured: &str, requested: &str) -> bool {
    let cfg = configured.trim().to_ascii_lowercase();
    let req = requested.trim().to_ascii_lowercase();
    if cfg.is_empty() || req.is_empty() {
        return false;
    }
    if cfg == req {
        return true;
    }
    let cfg_bare = cfg.rsplit_once('/').map_or(cfg.as_str(), |(_, b)| b);
    let req_bare = req.rsplit_once('/').map_or(req.as_str(), |(_, b)| b);
    cfg_bare == req_bare
}

fn normalized_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

fn normalized_machine(val: Option<&str>) -> Option<&str> {
    normalized_opt(val).filter(|m| !m.eq_ignore_ascii_case("self"))
}

fn find_matching_spec<'a>(
    specs: &[&'a ReviewerSpec],
    agent: Option<&str>,
    req_model: &str,
) -> Option<&'a ReviewerSpec> {
    let agent_ok = |s: &&ReviewerSpec| match agent {
        Some(a) => s.agent.eq_ignore_ascii_case(a),
        None => true,
    };
    // Exact match wins so an explicit qualified provider in the pool stays pinned.
    specs
        .iter()
        .copied()
        .find(|s| {
            agent_ok(s)
                && normalized_opt(s.model.as_deref())
                    .is_some_and(|m| m.eq_ignore_ascii_case(req_model))
        })
        .or_else(|| {
            // Bare or differently-prefixed model matching a configured pool entry
            // (e.g. `deepseek-v4.1-flash` or `deepseek/deepseek-v4.1-flash` ->
            // `opencode-go/deepseek-v4.1-flash`) canonicalizes to the pool's provider.
            specs.iter().copied().find(|s| {
                agent_ok(s)
                    && normalized_opt(s.model.as_deref())
                        .is_some_and(|m| model_id_matches(m, req_model))
            })
        })
}

#[cfg(test)]
fn apply_worker_pool_defaults_from_run(
    run: &Run,
    request: &mut crate::tasks::service::DelegateRequest,
    remote: bool,
) {
    apply_pool_defaults_for_tier(run, &Here::default(), request, remote, Tier::Fast);
}

/// Fill a delegation's agent, model and variant from `run`'s pools: a
/// delegation that names no agent gets the first Bot of the `tier` pool
/// (`Strong`: the shepherd pool, when it has one on that machine; `Fast`:
/// the agent pool, healthy ones first); one that names an agent gets that
/// agent's configured model and variant.
fn apply_pool_defaults_for_tier(
    run: &Run,
    here: &Here,
    request: &mut crate::tasks::service::DelegateRequest,
    remote: bool,
    tier: Tier,
) {
    let req_machine = normalized_machine(request.machine.as_deref());
    let named = normalized_opt(request.agent_id.as_deref()).is_some();
    // An unbound entry is picked on another computer only for a named agent.
    let machine_matches = |spec: &ReviewerSpec| -> bool {
        match here.bound(spec) {
            Bound::Anywhere => !remote || named,
            bound => bound.allows(remote, req_machine),
        }
    };

    let is_exhausted = |spec: &ReviewerSpec| {
        run.state
            .exhausted_candidates
            .contains(&candidate_key(spec))
            || run
                .state
                .worker_statuses
                .iter()
                .find(|s| candidate_key(&s.spec) == candidate_key(spec))
                .is_some_and(|s| !s.is_usable())
    };
    let mut worker_specs: Vec<&ReviewerSpec> = Vec::new();
    for status in &run.state.worker_statuses {
        if status.is_usable()
            && !run
                .state
                .exhausted_candidates
                .contains(&candidate_key(&status.spec))
            && machine_matches(&status.spec)
        {
            worker_specs.push(&status.spec);
        }
    }
    for spec in &run.request.agent_pool {
        if !is_exhausted(spec)
            && machine_matches(spec)
            && !worker_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(spec))
        {
            worker_specs.push(spec);
        }
    }
    for spec in &run.request.agent_pool {
        if machine_matches(spec)
            && !worker_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(spec))
        {
            worker_specs.push(spec);
        }
    }

    let mut fallback_specs: Vec<&ReviewerSpec> = worker_specs.clone();
    for spec in &run.request.shepherd_pool {
        if machine_matches(spec)
            && !fallback_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(spec))
        {
            fallback_specs.push(spec);
        }
    }
    if let Some(ref rev) = run.request.reviewer {
        if machine_matches(rev)
            && !fallback_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(rev))
        {
            fallback_specs.push(rev);
        }
    }

    if normalized_opt(request.model.as_deref()).is_none() {
        request.model = None;
    }
    if normalized_opt(request.variant.as_deref()).is_none() {
        request.variant = None;
    }

    // The tier's pool first; the other one when the tier's has no Bot here.
    // The reviewer entry is never picked for unnamed work.
    let shepherd_specs: Vec<&ReviewerSpec> = run
        .request
        .shepherd_pool
        .iter()
        .filter(|spec| machine_matches(spec))
        .collect();
    if !shepherd_specs.is_empty() && (tier == Tier::Strong || worker_specs.is_empty()) {
        worker_specs = shepherd_specs;
    }

    match normalized_opt(request.agent_id.as_deref()).map(str::to_owned) {
        // On another computer only the entries for that machine qualify
        // (`machine_matches`), so none leaves the agent unnamed and the
        // pool rule refuses it.
        None => {
            if let Some(req_model) = request.model.as_deref().map(str::trim).map(str::to_owned) {
                if let Some(spec) = find_matching_spec(&worker_specs, None, &req_model) {
                    request.agent_id = Some(spec.agent.clone());
                    if normalized_opt(spec.model.as_deref()).is_some() {
                        request.model = spec.model.clone();
                    }
                    if request.variant.is_none() {
                        request.variant = spec.variant.clone();
                    }
                    return;
                }
            }
            // A model no entry names goes only to an entry that names none.
            let open = if request.model.is_some() {
                worker_specs
                    .iter()
                    .find(|spec| normalized_opt(spec.model.as_deref()).is_none())
            } else {
                worker_specs.first()
            };
            if let Some(spec) = open {
                request.agent_id = Some(spec.agent.clone());
                if request.model.is_none() {
                    request.model = spec.model.clone();
                }
                if request.variant.is_none() {
                    request.variant = spec.variant.clone();
                }
            }
        }
        Some(agent_owned) => {
            if let Some(req_model) = request.model.as_deref().map(str::trim).map(str::to_owned) {
                if let Some(spec) =
                    find_matching_spec(&fallback_specs, Some(&agent_owned), &req_model)
                {
                    if normalized_opt(spec.model.as_deref()).is_some() {
                        request.model = spec.model.clone();
                    }
                    if request.variant.is_none() {
                        request.variant = spec.variant.clone();
                    }
                }
            } else if let Some(spec) = fallback_specs
                .iter()
                .find(|s| s.agent.eq_ignore_ascii_case(&agent_owned))
            {
                request.model = spec.model.clone();
                if request.variant.is_none() {
                    request.variant = spec.variant.clone();
                }
            }
        }
    }
}

/// This computer, as candidate probing names it: `self`, its server id, or
/// its label (unless a linked computer is called that). An empty server id
/// or label names nothing.
#[derive(Default)]
struct Here {
    server_id: String,
    label: String,
    peers: Vec<String>,
}

/// Where a pool entry lets its agent run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound<'a> {
    /// The entry names no machine.
    Anywhere,
    /// The entry names this computer.
    Here,
    /// The entry names another computer.
    Peer(&'a str),
    /// The entry's machine is no name a computer can have (it carries a
    /// control character): it allows its agent nowhere.
    Nowhere,
}

impl Here {
    fn of(state: &AppState) -> Self {
        Self {
            server_id: state.config.server_id.clone(),
            label: state.config.label.clone(),
            peers: state.peers.selectors(),
        }
    }

    fn is(&self, machine: &str) -> bool {
        let machine = machine.trim();
        // No real name is blank or carries a control character (such as the
        // NUL the placeholders below are made of).
        if machine.is_empty() || machine.chars().any(char::is_control) {
            return false;
        }
        if crate::fleet::peers::reserved_name(machine) {
            return true;
        }
        let id = (!self.server_id.trim().is_empty()).then_some(self.server_id.as_str());
        let label = (!self.label.trim().is_empty()).then_some(self.label.as_str());
        // A placeholder that `is_self` never takes for a name.
        let (id, label) = (id.unwrap_or("\u{0}"), label.unwrap_or("\u{0}"));
        crate::fleet::manifest::is_self(Some(machine), id, label, &self.peers)
    }

    fn bound<'a>(&self, spec: &'a ReviewerSpec) -> Bound<'a> {
        match spec.machine.as_deref().map(str::trim) {
            None | Some("") => Bound::Anywhere,
            Some(machine) if machine.chars().any(char::is_control) => Bound::Nowhere,
            Some(machine) if self.is(machine) => Bound::Here,
            Some(machine) => Bound::Peer(machine),
        }
    }
}

impl Bound<'_> {
    /// Whether the entry lets its agent run where the delegation goes:
    /// this computer (`remote` false), or the computer `machine`.
    fn allows(self, remote: bool, machine: Option<&str>) -> bool {
        match self {
            Bound::Anywhere => true,
            Bound::Here => !remote,
            Bound::Peer(only) => remote && machine.is_some_and(|m| m.eq_ignore_ascii_case(only)),
            Bound::Nowhere => false,
        }
    }

    /// The machine as a refusal names it.
    fn name(self) -> Option<&'static str> {
        match self {
            Bound::Here => Some("self"),
            _ => None,
        }
    }
}

/// At most 64 characters of `text`, for echoing a caller's value in a
/// refusal.
fn shown(text: &str) -> String {
    const MAX: usize = 64;
    if text.chars().count() <= MAX {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(MAX - 1).collect();
    cut.push('…');
    cut
}

/// An agent id as the comparison sees it: the registry keys agents by their
/// lowercase kind (`claude`, `opencode`), so case and surrounding space do
/// not make another agent.
fn canonical_agent(agent: &str) -> String {
    agent.trim().to_ascii_lowercase()
}

/// Why a delegation that names no agent found no Bot: the entries that
/// would take it where it goes (and its model, when it names one), so that
/// naming one of them is admitted.
fn unplaced(
    entries: &[&ReviewerSpec],
    here: &Here,
    remote: bool,
    machine: Option<&str>,
    model: Option<&str>,
) -> String {
    let place = machine.map_or_else(|| "this computer".to_owned(), shown);
    let model = normalized_opt(model);
    let mut offers: Vec<String> = Vec::new();
    for spec in entries {
        if !here.bound(spec).allows(remote, machine) {
            continue;
        }
        let offer = match (normalized_opt(spec.model.as_deref()), model) {
            (Some(only), Some(asked)) if !model_id_matches(only, asked) => continue,
            (Some(only), None) => format!("{} ({only})", canonical_agent(&spec.agent)),
            _ => canonical_agent(&spec.agent),
        };
        if !offers.contains(&offer) {
            offers.push(offer);
        }
    }
    let what = match model {
        Some(model) => format!("for model `{}` on {place}", shown(model)),
        None => format!("on {place}"),
    };
    if offers.is_empty() {
        return format!(
            "this run's pools have no Bot {what}; delegate elsewhere or change the model"
        );
    }
    format!(
        "no Bot was picked {what}; name an agent_id from: {}",
        offers.join(", ")
    )
}

/// The pool rule for a delegation of the running `run`, after the pools
/// filled it in. When any pool (`agent_pool`, `shepherd_pool`, `reviewer`)
/// is configured, the delegation must name an agent (case does not matter)
/// with an entry that allows the machine it goes to and, when the entry
/// names a model or variant, that model and variant. The request then
/// carries the canonical agent id and, when it named no model,
/// the entry's. Why not, otherwise. A finished run, or one with no pools,
/// binds nothing.
fn pool_rule(
    run: &Run,
    here: &Here,
    request: &mut crate::tasks::service::DelegateRequest,
    remote: bool,
) -> Result<(), PoolRefusal> {
    let entries: Vec<&ReviewerSpec> = run
        .request
        .agent_pool
        .iter()
        .chain(&run.request.shepherd_pool)
        .chain(run.request.reviewer.as_ref())
        .filter(|spec| !spec.agent.trim().is_empty())
        .collect();
    if entries.is_empty() || attention::finished(run) {
        return Ok(());
    }
    let mut allowed: Vec<String> = Vec::new();
    for spec in &entries {
        let agent = canonical_agent(&spec.agent);
        if !allowed.contains(&agent) {
            allowed.push(agent);
        }
    }
    let allowed = allowed.join(", ");
    let machine = normalized_machine(request.machine.as_deref()).filter(|_| remote);
    let Some(named) = normalized_opt(request.agent_id.as_deref()).map(canonical_agent) else {
        // Unnamed work is picked from the Bot pools only; with none there,
        // the default agent takes it as in a run without pools.
        if run.request.agent_pool.is_empty() && run.request.shepherd_pool.is_empty() {
            return Ok(());
        }
        return Err(PoolRefusal::new(
            PoolReason::Unplaced,
            unplaced(&entries, here, remote, machine, request.model.as_deref()),
        ));
    };
    let of_agent: Vec<&ReviewerSpec> = entries
        .iter()
        .copied()
        .filter(|spec| canonical_agent(&spec.agent) == named)
        .collect();
    if of_agent.is_empty() {
        return Err(PoolRefusal::new(
            PoolReason::Agent,
            format!(
                "agent `{named}` is not in this run's pools (omit agent_id and model to follow current pool priority); delegate to one of: {allowed}"
            ),
        ));
    }
    let placed: Vec<&ReviewerSpec> = of_agent
        .iter()
        .copied()
        .filter(|spec| here.bound(spec).allows(remote, machine))
        .collect();
    if placed.is_empty() {
        let places: Vec<&str> = of_agent
            .iter()
            .filter_map(|spec| match here.bound(spec) {
                Bound::Peer(machine) => Some(machine),
                bound => bound.name(),
            })
            .collect();
        return Err(PoolRefusal::new(
            PoolReason::Machine,
            format!(
                "agent `{named}` runs for this run only on: {}",
                places.join(", ")
            ),
        ));
    }
    let model = normalized_opt(request.model.as_deref());
    let variant = normalized_opt(request.variant.as_deref());
    let model_ok = |spec: &ReviewerSpec| match (normalized_opt(spec.model.as_deref()), model) {
        (Some(only), Some(asked)) => model_id_matches(only, asked),
        _ => true,
    };
    let variant_ok = |spec: &ReviewerSpec| match (normalized_opt(spec.variant.as_deref()), variant)
    {
        (Some(only), Some(asked)) => only.eq_ignore_ascii_case(asked),
        _ => true,
    };
    let fits = placed
        .iter()
        .copied()
        .find(|spec| model_ok(spec) && variant_ok(spec));
    let Some(fits) = fits else {
        if placed.iter().any(|spec| model_ok(spec)) {
            let mut offered: Vec<&str> = Vec::new();
            for spec in placed.iter().filter(|spec| model_ok(spec)) {
                if let Some(variant) = normalized_opt(spec.variant.as_deref()) {
                    if !offered.contains(&variant) {
                        offered.push(variant);
                    }
                }
            }
            return Err(PoolRefusal::new(
                PoolReason::Variant,
                format!(
                    "agent `{named}` takes only these variants in this run's pools: {} (omit model and variant on new delegations to use the current pool default)",
                    offered.join(", ")
                ),
            ));
        }
        let offered: Vec<String> = placed
            .iter()
            .filter_map(|spec| {
                let model = normalized_opt(spec.model.as_deref())?;
                Some(match normalized_opt(spec.variant.as_deref()) {
                    Some(variant) => format!("{model} ({variant})"),
                    None => model.to_owned(),
                })
            })
            .collect();
        return Err(PoolRefusal::new(
            PoolReason::Model,
            format!(
                "agent `{named}` takes only these models in this run's pools: {} (omit model and variant on new delegations to use the current pool default)",
                offered.join(", ")
            ),
        ));
    };
    request.agent_id = Some(named);
    if model.is_none() {
        request.model = normalized_opt(fits.model.as_deref()).map(str::to_owned);
    }
    if variant.is_none() {
        request.variant = normalized_opt(fits.variant.as_deref()).map(str::to_owned);
    }
    Ok(())
}

/// The caller's run fills in a new delegation's Bot from its pools, or
/// refuses it under the pool rule (`pool_rule`).
#[cfg(test)]
pub(crate) async fn apply_worker_pool_defaults(
    db: &crate::platform::store::sqlite::SqliteStore,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    request: &mut crate::tasks::service::DelegateRequest,
    remote: bool,
) -> Result<(), String> {
    if let Ok(Some(run)) = store::latest_for_caller(db, caller_asid, parent_task_id).await {
        apply_worker_pool_defaults_from_run(&run, request, remote);
        pool_rule(&run, &Here::default(), request, remote).map_err(|refusal| refusal.text)?;
    }
    Ok(())
}

/// Runs stored for other modules' tests.
#[cfg(test)]
pub(crate) mod test_runs {
    use super::super::{RunState, Start};
    use super::*;

    /// How a test run stands.
    pub(crate) struct Setup<'a> {
        /// The run's root (Lead) task.
        pub lead_task: Option<&'a str>,
        /// The Lead's session.
        pub lead_asid: Option<&'a str>,
        pub agent_pool: Vec<ReviewerSpec>,
        pub shepherd_pool: Vec<ReviewerSpec>,
        pub reviewer: Option<ReviewerSpec>,
        /// `mao_phase`, e.g. "coding" or "cancelled".
        pub phase: &'a str,
        pub frozen: bool,
    }

    /// Store a run as `setup` says; its id.
    pub(crate) async fn store_run(state: &AppState, setup: Setup<'_>) -> String {
        let request = Start {
            client_ref: format!("test-{}", uuid::Uuid::new_v4()),
            goal: "Ship the feature".into(),
            cwd: "/work".into(),
            coordinator: "opencode".into(),
            preferred_coordinator: None,
            model: None,
            variant: None,
            asid: None,
            attachments: Vec::new(),
            mode: None,
            reviewer: setup.reviewer,
            max_review_rounds: None,
            computer_ids: Vec::new(),
            mentions: Vec::new(),
            machine: None,
            auto_approve: Some(true),
            shepherd_pool: setup.shepherd_pool,
            agent_pool: setup.agent_pool,
            auto_failover: None,
            auto_review: Some(false),
        };
        let (run, _) = store::reserve(&state.db, "owner".into(), request)
            .await
            .unwrap();
        let mut run_state: RunState = run.state.clone();
        run_state.mao_phase =
            crate::orchestration::Phase::named(setup.phase).expect("a known phase");
        run_state.coder_asid = setup.lead_asid.map(str::to_owned);
        if setup.frozen {
            run_state.hold = Hold::Paused {
                mode: PauseMode::Freeze,
                at_ms: 1,
                fingerprint: None,
                settled: false,
            };
        }
        store::commit(&state.db, run.id.clone(), run_state, "test")
            .await
            .unwrap();
        if let Some(task) = setup.lead_task {
            store::set_task_id(&state.db, run.id.clone(), task.into())
                .await
                .unwrap();
        }
        run.id
    }
}

#[cfg(test)]
mod worker_pool_defaults_tests {
    use super::*;
    use crate::orchestration::{RunState, Start};

    fn test_run_with_opencode_pool() -> Run {
        let req = Start {
            client_ref: "ref-1".into(),
            goal: "Implement feature".into(),
            cwd: "/work".into(),
            coordinator: "codex".into(),
            preferred_coordinator: None,
            model: Some("openai/gpt-6.2-sol".into()),
            variant: Some("xhigh".into()),
            asid: None,
            attachments: Vec::new(),
            mode: None,
            reviewer: None,
            max_review_rounds: None,
            computer_ids: Vec::new(),
            mentions: Vec::new(),
            machine: None,
            auto_approve: Some(true),
            shepherd_pool: Vec::new(),
            agent_pool: vec![
                ReviewerSpec {
                    agent: "codex".into(),
                    model: Some("openai/gpt-6.2-sol".into()),
                    variant: Some("xhigh".into()),
                    machine: Some("self".into()),
                },
                ReviewerSpec {
                    agent: "opencode".into(),
                    model: Some("opencode-go/deepseek-v4.1-flash".into()),
                    variant: Some("max".into()),
                    machine: None,
                },
            ],
            auto_failover: None,
            auto_review: Some(false),
        };
        let state = RunState::for_request(&req, Default::default());
        Run {
            id: "run-1".into(),
            owner: "owner".into(),
            request: req,
            created_ms: 1,
            task_id: None,
            state,
            rev: 0,
        }
    }

    #[test]
    fn canonicalizes_bare_and_vendor_prefixed_opencode_models_to_worker_pool_provider() {
        let run = test_run_with_opencode_pool();

        // Bare model with explicit variant still pins configured `opencode-go` provider.
        let mut bare_with_variant = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            agent_id: Some("opencode".into()),
            model: Some("deepseek-v4.1-flash".into()),
            variant: Some("high".into()),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut bare_with_variant, false);
        assert_eq!(
            bare_with_variant.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(bare_with_variant.variant.as_deref(), Some("high"));

        // Vendor-prefixed OpenRouter-style id canonicalizes to configured `opencode-go` + variant.
        let mut vendor_prefixed = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            agent_id: Some("opencode".into()),
            model: Some("deepseek/deepseek-v4.1-flash".into()),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut vendor_prefixed, false);
        assert_eq!(
            vendor_prefixed.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(vendor_prefixed.variant.as_deref(), Some("max"));

        // Blank model string behaves like None and inherits the Bot pool's model & variant.
        let mut blank_model = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            agent_id: Some("opencode".into()),
            model: Some("   ".into()),
            variant: Some("".into()),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut blank_model, false);
        assert_eq!(
            blank_model.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(blank_model.variant.as_deref(), Some("max"));

        // Local spec with machine="self" still matches local delegation.
        let mut local_default = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut local_default, false);
        assert_eq!(local_default.agent_id.as_deref(), Some("codex"));
        assert_eq!(local_default.model.as_deref(), Some("openai/gpt-6.2-sol"));
        assert_eq!(local_default.variant.as_deref(), Some("xhigh"));
    }

    #[test]
    fn pool_defaults_automatically_skip_exhausted_first_bot_to_next_configured_bot() {
        let mut run = test_run_with_opencode_pool();
        let first_opencode = ReviewerSpec {
            agent: "opencode".into(),
            model: Some("nexus-fireworks/auto".into()),
            variant: Some("high".into()),
            machine: None,
        };
        let second_claude = ReviewerSpec {
            agent: "claude".into(),
            model: Some("claude/default".into()),
            variant: None,
            machine: None,
        };
        run.request.agent_pool = vec![first_opencode.clone(), second_claude];
        run.state.worker_statuses.clear();
        run.state
            .exhausted_candidates
            .push(candidate_key(&first_opencode));

        let mut req = crate::tasks::service::DelegateRequest {
            goal: "implement shipping rework".into(),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut req, false);
        assert_eq!(req.agent_id.as_deref(), Some("claude"));
        assert_eq!(req.model.as_deref(), Some("claude/default"));
    }
}

#[cfg(test)]
mod admission_tests {
    use super::test_runs::{store_run, Setup};
    use super::*;
    use crate::tasks::service::DelegateRequest;

    fn opencode() -> ReviewerSpec {
        ReviewerSpec {
            agent: "opencode".into(),
            model: Some("opencode-go/deepseek-v4.1-flash".into()),
            variant: None,
            machine: None,
        }
    }

    #[tokio::test]
    async fn ordinary_delegation_uses_saved_bot_selection_instead_of_stale_context() {
        let state = crate::test_state("admin", vec![]);
        let selected = ReviewerSpec {
            variant: Some("max".into()),
            ..opencode()
        };
        super::super::settings::write(
            &state.db,
            super::super::settings::Patch {
                enabled: Some(true),
                agent_pool: Some(vec![selected.clone()]),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap();
        let mut request = DelegateRequest {
            goal: "navigation regression".into(),
            agent_id: Some("opencode".into()),
            model: Some("opencode/deepseek-v4.1-flash-fast".into()),
            variant: Some("high".into()),
            ..Default::default()
        };
        assert_eq!(
            super::admit(
                &state,
                None,
                None,
                None,
                &mut request,
                &WorkSpec::default(),
                false
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(request.model, selected.model);
        assert_eq!(request.variant, selected.variant);
    }

    /// An empty server id or label never names this computer, and a label
    /// a linked computer also carries names that computer.
    #[test]
    fn only_a_real_name_binds_an_entry_to_this_computer() {
        let on = |machine: &str| ReviewerSpec {
            machine: Some(machine.into()),
            ..opencode()
        };
        let blank = Here::default();
        assert_eq!(blank.bound(&on(" ")), Bound::Anywhere);
        // A control character makes no name: not this computer (whose empty
        // id and label must not match it either), not a peer a remote call
        // naming the same string could reach.
        for odd in ["\u{0}", "mini\u{7}"] {
            assert_eq!(blank.bound(&on(odd)), Bound::Nowhere);
            assert!(!blank.bound(&on(odd)).allows(false, None));
            assert!(!blank.bound(&on(odd)).allows(true, Some(odd)));
        }
        assert_eq!(blank.bound(&on("self")), Bound::Here);
        assert_eq!(blank.bound(&on("mini")), Bound::Peer("mini"));
        let here = Here {
            server_id: "srv-1".into(),
            label: "Studio".into(),
            peers: vec!["mini".into()],
        };
        assert_eq!(here.bound(&on("srv-1")), Bound::Here);
        assert_eq!(here.bound(&on(" studio ")), Bound::Here);
        assert!(Bound::Here.allows(false, None));
        assert!(!Bound::Here.allows(true, Some("mini")));
        let shadowed = Here {
            peers: vec!["studio".into()],
            ..here
        };
        assert_eq!(shadowed.bound(&on("studio")), Bound::Peer("studio"));
    }

    fn caller(run_id: &str, role: Role) -> RunCaller {
        RunCaller {
            run_id: run_id.into(),
            task_id: "t_caller".into(),
            role,
            asid: "caller-asid".into(),
        }
    }

    async fn admit(state: &AppState, caller: &RunCaller) -> Result<Option<String>, String> {
        let mut request = DelegateRequest {
            goal: "a piece".into(),
            ..Default::default()
        };
        admit_delegation(
            state,
            Some(caller),
            None,
            None,
            &mut request,
            &WorkSpec::default(),
            false,
        )
        .await
    }

    /// A run credential says who calls: its Bot may not delegate, its Lead
    /// may while the run is not frozen, and gets a Bot from the pool.
    #[tokio::test]
    async fn a_run_credential_admits_its_lead_and_refuses_its_bots_and_a_frozen_run() {
        let state = crate::test_state("admin", Vec::new());
        let setup = |frozen| Setup {
            lead_task: None,
            lead_asid: None,
            agent_pool: vec![opencode()],
            shepherd_pool: Vec::new(),
            reviewer: None,
            phase: "coding",
            frozen,
        };
        let open = store_run(&state, setup(false)).await;
        let frozen = store_run(&state, setup(true)).await;

        assert_eq!(
            admit(&state, &caller(&open, Role::Bot)).await,
            Err(BOTS_CANNOT_DELEGATE.into())
        );
        assert_eq!(
            admit(&state, &caller(&open, Role::Lead)).await,
            Ok(Some(open.clone()))
        );
        assert_eq!(
            admit(&state, &caller(&frozen, Role::Lead)).await,
            Err(RUN_PAUSED.into())
        );
    }
}

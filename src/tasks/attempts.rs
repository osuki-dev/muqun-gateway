//! A task's run, its work spec and result (the `tasks` columns `run_id`,
//! `spec_json`, `result_json`), and the attempts made at it: each agent
//! session that worked on it, in order.
//!
//! A task that belongs to a run outlives its sessions. When an attempt's
//! session runs out of quota, or the gateway interrupts it, the attempt ends
//! and the task stays `Working`, with no attempt live, until the next one
//! ([`TaskService::begin_attempt`]) rebinds it to a new session. A freeze
//! suspends the attempt instead: its session and credential stay, and the
//! next turn sent to the task goes on in the same session. A task outside
//! any run fails or is cancelled with its session, as it always was.
#![allow(dead_code)]

use std::sync::Arc;

use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::domain::{
    now_ms, ForwardingAncestry, NoticeTarget, Task, TaskBinding, TaskChange, TaskId, TaskKind,
    TaskState,
};
use super::service::{
    fleet_line, resolve_model, untitled_placeholder, TaskError, TaskService, TaskView,
};
use crate::agents::domain::{
    AgentErrorInfo, AgentSessionId, AgentSessionInfo, AgentSessionStatus, ModelRef,
};
use crate::agents::manager::AgentManager;
use crate::agents::ports::agent::AgentError;
use crate::orchestration::kernel::types::{AttemptEnd, Input, Role, WorkResult, WorkSpec};
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::AppState;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "task_attempts",
    steps: &["
CREATE TABLE task_attempts(task_id TEXT NOT NULL, n INTEGER NOT NULL, agent TEXT NOT NULL, model TEXT,
  variant TEXT, machine TEXT, asid TEXT, cwd TEXT, started_ms INTEGER NOT NULL, ended_ms INTEGER,
  end_reason TEXT, end_requested TEXT, PRIMARY KEY(task_id, n));
", "
CREATE INDEX task_attempts_by_asid ON task_attempts(asid);
CREATE INDEX task_attempts_by_request ON task_attempts(end_requested);
", "
ALTER TABLE task_attempts ADD COLUMN end_asked_ms INTEGER;
"],
};

/// One attempt at a task: a `task_attempts` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttemptRow {
    pub task_id: String,
    pub n: u32,
    pub agent: String,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub machine: Option<String>,
    pub asid: Option<String>,
    pub cwd: Option<String>,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    pub end_reason: Option<String>,
    pub end_requested: Option<String>,
}

/// What a new attempt runs. Its `Debug` leaves out the prompt's text.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct AttemptSpec {
    /// The attempt's number ([`TaskService::next_attempt_number`]).
    pub n: u32,
    pub agent: String,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub machine: Option<String>,
    pub cwd: Option<String>,
    pub prompt: String,
    /// The attempt works for its task's run as `role`: it gets a run
    /// credential of its own, minted once the number is claimed and
    /// recorded for its session before its first prompt. `None`: not a run
    /// session.
    pub role: Option<Role>,
    /// Whether the attempt's session stops asking for permission: what the
    /// task's first session was opened with.
    pub auto_approve: bool,
}

impl std::fmt::Debug for AttemptSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttemptSpec")
            .field("n", &self.n)
            .field("agent", &self.agent)
            .field("model", &self.model)
            .field("variant", &self.variant)
            .field("machine", &self.machine)
            .field("cwd", &self.cwd)
            .field("auto_approve", &self.auto_approve)
            .field("prompt_chars", &self.prompt.chars().count())
            .field("role", &self.role)
            .finish()
    }
}

tokio::task_local! {
    /// How long one agent call of a starting attempt may take (a test
    /// shortens it).
    pub(crate) static ATTEMPT_CALL_LIMIT: std::time::Duration;
    /// How long an asked end waits for a running turn's stop (a test
    /// shortens it).
    pub(crate) static STOP_WAIT_LIMIT: std::time::Duration;
}

/// Which column of a task holds a JSON value.
#[derive(Clone, Copy)]
enum JsonColumn {
    Spec,
    Result,
}

impl JsonColumn {
    fn name(self) -> &'static str {
        match self {
            Self::Spec => "spec_json",
            Self::Result => "result_json",
        }
    }
}

impl TaskService {
    pub(super) fn sql(&self) -> Result<Arc<SqliteStore>, TaskError> {
        self.store
            .sqlite()
            .ok_or_else(|| TaskError::Store(anyhow::anyhow!("the task store keeps no runs")))
    }

    /// File `task` under run `run_id`.
    pub(crate) async fn assign_run(&self, task: &TaskId, run_id: &str) -> Result<(), TaskError> {
        let (task, run_id) = (task.0.clone(), run_id.to_owned());
        let changed = self
            .sql()?
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE tasks SET run_id = ?2 WHERE id = ?1",
                    params![task, run_id],
                )?)
            })
            .await?;
        if changed == 0 {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }

    /// The run `task` is filed under, if any.
    pub(crate) async fn run_of(&self, task: &TaskId) -> Result<Option<String>, TaskError> {
        let task = task.0.clone();
        let row: Option<Option<String>> = self
            .sql()?
            .call(move |c| {
                Ok(
                    c.query_row("SELECT run_id FROM tasks WHERE id = ?1", [task], |row| {
                        row.get(0)
                    })
                    .optional()?,
                )
            })
            .await?;
        row.ok_or(TaskError::NotFound)
    }

    /// Whether task `task` is filed under a run that is over, or whose state
    /// cannot be told: nothing of such a run may start any more.
    pub(crate) async fn in_closed_run(&self, task: &TaskId) -> Result<bool, TaskError> {
        let task = task.0.clone();
        self.sql()?
            .call(move |c| {
                let run: Option<String> = c
                    .query_row("SELECT run_id FROM tasks WHERE id = ?1", [task], |row| {
                        row.get(0)
                    })
                    .optional()?
                    .flatten();
                Ok(run.is_some_and(|run| {
                    crate::mcp::run_tokens::run_liveness(c, &run)
                        != crate::mcp::run_tokens::Liveness::Live
                }))
            })
            .await
            .map_err(Into::into)
    }

    /// Every task of run `run_id`, in all states, oldest first.
    /// The Lead task of run `run_id`; `None` when the run has none or
    /// cannot be read.
    pub(crate) async fn lead_task_of_run(&self, run_id: &str) -> Option<TaskId> {
        let run_id = run_id.to_owned();
        self.sql()
            .ok()?
            .call(move |c| super::store_sqlite::lead_task_of_run(c, &run_id))
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn tasks_of_run(&self, run_id: &str) -> Result<Vec<TaskView>, TaskError> {
        let run_id = run_id.to_owned();
        let ids: Vec<String> = self
            .sql()?
            .call(move |c| {
                let mut query = c.prepare(
                    "SELECT id FROM tasks WHERE run_id = ?1 ORDER BY created_ms ASC, rowid ASC",
                )?;
                let ids = query
                    .query_map([run_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await?;
        let mut tasks = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(task) = self.store.get(&TaskId(id)).await? {
                tasks.push(task);
            }
        }
        Ok(self.present_all(&tasks).await?)
    }

    pub(crate) async fn spec_of(&self, task: &TaskId) -> Result<Option<WorkSpec>, TaskError> {
        self.json_of(task, JsonColumn::Spec).await
    }

    pub(crate) async fn set_result(
        &self,
        task: &TaskId,
        result: &WorkResult,
    ) -> Result<(), TaskError> {
        self.set_json(task, JsonColumn::Result, serde_json::to_string(result))
            .await
    }

    pub(crate) async fn result_of(&self, task: &TaskId) -> Result<Option<WorkResult>, TaskError> {
        self.json_of(task, JsonColumn::Result).await
    }

    async fn set_json(
        &self,
        task: &TaskId,
        column: JsonColumn,
        json: serde_json::Result<String>,
    ) -> Result<(), TaskError> {
        let json = json.map_err(|error| TaskError::Store(error.into()))?;
        let task = task.0.clone();
        let changed = self
            .sql()?
            .call(move |c| {
                Ok(c.execute(
                    &format!("UPDATE tasks SET {} = ?2 WHERE id = ?1", column.name()),
                    params![task, json],
                )?)
            })
            .await?;
        if changed == 0 {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }

    async fn json_of<T: serde::de::DeserializeOwned>(
        &self,
        task: &TaskId,
        column: JsonColumn,
    ) -> Result<Option<T>, TaskError> {
        let task = task.0.clone();
        let row: Option<Option<String>> = self
            .sql()?
            .call(move |c| {
                Ok(c.query_row(
                    &format!("SELECT {} FROM tasks WHERE id = ?1", column.name()),
                    [task],
                    |row| row.get(0),
                )
                .optional()?)
            })
            .await?;
        match row.ok_or(TaskError::NotFound)? {
            None => Ok(None),
            Some(json) => serde_json::from_str(&json)
                .map(Some)
                .map_err(|error| TaskError::Store(error.into())),
        }
    }

    /// Start attempt `spec.n` at open task `task`: a new session of
    /// `spec.agent`, the task rebound to it, and `spec.prompt` sent.
    ///
    /// `spec.n` is the number [`Self::next_attempt_number`] gave. A number
    /// not past every number the task has used is refused and touches
    /// nothing. Otherwise the number is claimed in one transaction that also
    /// checks the task is open and no other attempt is starting; from then
    /// on any refusal spends the number (a failed start, not shown as an
    /// attempt) and revokes its credential, and so does dropping this
    /// future. With `spec.role`, the claimed attempt's run credential is
    /// minted for the task's run, handed to the new session and recorded for
    /// it before the first prompt.
    ///
    /// The live attempt is ended as taken over, the new session opened and
    /// bound (the attempt is `starting` until its first prompt was
    /// accepted), and the task checked again before and after the prompt:
    /// a task that ended meanwhile gets nothing, and the new session is
    /// stopped. Every agent call is bounded ([`ATTEMPT_CALL_LIMIT`]). The
    /// task stays open whatever happens here: a session that cannot be
    /// opened is the caller's error, not the task's end. Notices told to the
    /// task's earlier sessions go to the new one once it started.
    pub(crate) async fn begin_attempt(
        &self,
        state: &AppState,
        task: &TaskId,
        spec: AttemptSpec,
    ) -> Result<AttemptRow, TaskError> {
        let n = spec.n;
        let Some(stored) = self.store.get(task).await? else {
            return Err(TaskError::NotFound);
        };
        if stored.kind != TaskKind::Delegation {
            let error = TaskError::InvalidRequest("an attempt needs an open delegation".into());
            return Err(error);
        }
        if !stored.state.is_terminal() {
            self.ensure_first_attempt(&stored).await;
        }
        let variant = trimmed(spec.variant.as_deref());
        let claim = AttemptRow {
            task_id: task.0.clone(),
            n,
            agent: spec.agent.clone(),
            model: trimmed(spec.model.as_deref()),
            variant: variant.clone(),
            machine: trimmed(spec.machine.as_deref()),
            asid: None,
            cwd: spec.cwd.clone().or_else(|| stored.cwd.clone()),
            started_ms: now_ms(),
            ended_ms: None,
            end_reason: None,
            end_requested: None,
        };
        let mut start = match self.claim(state, &claim, spec.role.is_some()).await? {
            Claim::Taken(start) => start,
            // Another caller's number, or an old one: not this caller's to
            // revoke.
            Claim::Used => {
                return Err(TaskError::InvalidRequest(format!(
                    "attempt {n} of this task was already used: start the attempt the task's \
                     next number names"
                )))
            }
            Claim::Ended => {
                let error = TaskError::InvalidRequest("the task has ended".into());
                return Err(error);
            }
            Claim::Busy => {
                let error =
                    TaskError::InvalidRequest("another attempt at this task is starting".into());
                return Err(error);
            }
        };
        // The claim already owns its cleanup guard, including while the
        // database reply is in flight and this caller can be cancelled.
        let limit = call_limit();
        if !crate::fleet::manifest::is_self(
            spec.machine.as_deref(),
            &state.config.server_id,
            &state.config.label,
            &state.peers.selectors(),
        ) {
            let error = TaskError::InvalidRequest("an attempt runs on this computer".into());
            return start.fail(error).await;
        }
        let Some(manager) = state.agent_runtime.manager_for_agent(&spec.agent).await else {
            return start
                .fail(TaskError::AgentUnavailable(spec.agent.clone()))
                .await;
        };
        let agent_id = manager.agent().kind();
        let cwd = claim.cwd.as_deref();
        // An agent that cannot give one session its own credential keeps
        // its shared one for a run session, as before run credentials.
        let run_credential = match spec.role {
            Some(_) if !manager.agent().scoped_session_credentials() => None,
            Some(role) => match mint_run_credential(state, task, n, role, agent_id).await {
                Ok(minted) => Some(minted),
                Err(error) => return start.fail(error).await,
            },
            None => None,
        };
        let credential = match &run_credential {
            Some(minted) => SessionCredential::Run(&minted.servers),
            None if self.forwarded(&stored).await => {
                if !manager.agent().scoped_session_credentials() {
                    return start.fail(TaskError::DelegationScopeUnsupported).await;
                }
                SessionCredential::Task
            }
            None => SessionCredential::Shared,
        };
        let model = match claim.model.as_deref() {
            Some(id) => {
                let resolved: Result<ModelRef, TaskError> = async {
                    let mut catalog = bounded(limit, manager.sessions().get_catalog(cwd)).await?;
                    crate::agents::session_defaults::with_cached_models(
                        &state.db,
                        agent_id,
                        manager.version(),
                        &mut catalog,
                    )
                    .await;
                    if catalog.models.is_empty() {
                        return Ok(crate::agents::session_defaults::unlisted_model(
                            agent_id,
                            id,
                            variant.as_deref(),
                        ));
                    }
                    resolve_model(&catalog.models, id, variant.as_deref())
                        .ok_or_else(|| TaskError::UnknownModel(id.to_owned()))?
                        .map_err(|(wanted, offered)| TaskError::UnknownVariant { wanted, offered })
                }
                .await;
                match resolved {
                    Ok(model) => Some(model),
                    Err(error) => return start.fail(error).await,
                }
            }
            None => None,
        };
        if matches!(credential, SessionCredential::Shared)
            && manager.agent().adds_mcp_servers()
            && crate::mcp::inject::enabled(&state.config)
        {
            let prepared = tokio::time::timeout(
                limit,
                crate::mcp::inject::prepare_session_agent(
                    &state.config,
                    state.mcp_tokens.as_ref(),
                    manager.agent().as_ref(),
                    cwd,
                ),
            )
            .await;
            match prepared {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return start.fail(TaskError::from(error)).await,
                Err(_) => {
                    return start
                        .fail(TaskError::from(AgentError::NotAvailable(
                            "Muqun MCP tools did not become ready before task dispatch".into(),
                        )))
                        .await
                }
            }
        }
        // The attempts it replaces end now, whether or not their interrupt
        // has been seen: a late event from their session finds them ended.
        // An ended attempt's session that ran again is stopped too.
        let earlier = match self.all_attempts(task).await {
            Ok(rows) => rows,
            Err(error) => return start.fail(error).await,
        };
        // Each is marked to be stopped with its end, before its interrupt:
        // a session that does not answer, or a caller that gives up, does
        // not stop the takeover, and the stop is seen through by the
        // follower or the sweep.
        for old in earlier.iter().filter(|row| row.n < n && row.asid.is_some()) {
            let ran_again = old.end_requested.as_deref() == Some(RAN_AGAIN);
            let ended = old.ended_ms.is_none()
                && self
                    .end_attempt_as(
                        state,
                        None,
                        old,
                        &AttemptEnd::TakenOver,
                        Some(UNSTOPPED),
                        false,
                    )
                    .await;
            if ran_again {
                self.write_quietly(
                    "UPDATE task_attempts SET end_requested = ?3 \
                     WHERE task_id = ?1 AND n = ?2 AND end_requested = ?4",
                    vec![
                        old.task_id.clone(),
                        old.n.to_string(),
                        UNSTOPPED.to_owned(),
                        RAN_AGAIN.to_owned(),
                    ],
                )
                .await;
            }
            if ended || ran_again {
                interrupt_quietly(state, old).await;
            }
        }
        let opening = Opening {
            existing: None,
            cwd,
            model: model.as_ref(),
            mode: None,
            auto_approve: spec.auto_approve,
            credential,
            extra_instruction: None,
        };
        let opened =
            match bounded(limit, self.open_session(state, &stored, &manager, opening)).await {
                Ok(opened) => opened,
                Err(error) => return start.fail(error).await,
            };
        start.session = Some(opened.asid.clone());
        if let Some(why) = &opened.unannounced {
            tracing::debug!(task = %task.0, why, "attempt session");
        }
        if let Some(minted) = &run_credential {
            if let Err(error) = minted.record(state, &opened.asid.0).await {
                return start.fail(error).await;
            }
        }
        let row = AttemptRow {
            agent: agent_id.to_owned(),
            asid: Some(opened.asid.0.clone()),
            ..claim
        };
        start.row = row.clone();
        if let Err(error) = self.rebind(&row, &opened.binding).await {
            return start.fail(error).await;
        }
        self.bind_session(&opened.asid.0, task);
        if let Some(title) = opened.session_title.as_deref() {
            self.session_named(&opened.asid.0, title).await;
        }
        let working = TaskChange {
            to: TaskState::Working,
            source: SOURCE.into(),
            note: Some(format!("attempt {n}: {agent_id}")),
            ..TaskChange::default()
        };
        if stored.state == TaskState::Working {
            self.republish(&stored).await;
        } else if let Err(error) = self.move_to(task, working).await {
            tracing::debug!(task = %task.0, %error, "a new attempt's task did not move to working");
        }
        let gone =
            || TaskError::InvalidRequest("the task ended while its new attempt opened".into());
        if !self.still_starting(&row).await {
            return start.fail(gone()).await;
        }
        let goal = match &opened.prompt_sentence {
            Some(sentence) => crate::mcp::inject::with_task_sentence(&spec.prompt, sentence),
            None => spec.prompt.clone(),
        };
        let sent = bounded(
            limit,
            manager.prompts().send_prompt_with_display(
                &opened.asid,
                &goal,
                &spec.prompt,
                &[],
                None,
            ),
        )
        .await;
        if let Err(error) = sent {
            return start.fail(error).await;
        }
        if !self.started(&row).await {
            return start.fail(gone()).await;
        }
        start.armed = false;
        let to = NoticeTarget::Session {
            agent_id: agent_id.to_owned(),
            asid: opened.asid.0.clone(),
        };
        for old in earlier.iter().filter_map(|row| row.asid.as_deref()) {
            self.retarget_session_notices(old, &to).await;
        }
        Ok(row)
    }

    /// Ask the live attempt at `task` to end as `end`, and interrupt its
    /// session; `None` suspends it (a freeze): the attempt stays live, with
    /// its session and credential. Whether an attempt was live.
    ///
    /// The interrupt is always sent, a retry of a request already asked
    /// included. An agent's answer means it took the interrupt, not that
    /// the turn stopped, so:
    /// - a session that is gone, or has nothing to interrupt (an interrupt
    ///   that says gone of a session that still reads included), is ended
    ///   (or suspended) at once;
    /// - an answered end of a session not seen running is made at once,
    ///   the row marked to be stopped ([`UNSTOPPED`]) so the sweep stops a
    ///   turn that went on after all;
    /// - an answered end of a running turn waits for its stop
    ///   ([`Self::on_session_end`]) until [`STOP_WAIT`] after the end was
    ///   first asked, then is made anyway, marked to be stopped (dropping
    ///   the wait leaves the request asked; a retry waits only what is
    ///   left);
    /// - an answered freeze of a running turn waits for its stop.
    ///
    /// An end already asked stands: nothing asked later replaces it, and a
    /// call that loses to a concurrent one carries on as its retry. An
    /// attempt still starting cannot be asked yet. Only an agent's refusal
    /// of a first ask withdraws the request, and is the error; a refused
    /// retry, an agent that does not answer, fails on the way or is not
    /// attached is the error too, but the request stands: the stop may
    /// still come. Either way, a request seen through meanwhile is success.
    /// An end is made only under the mark it was asked with.
    pub(crate) async fn request_interrupt(
        &self,
        state: &AppState,
        task: &TaskId,
        end: Option<&AttemptEnd>,
    ) -> Result<bool, TaskError> {
        if let Some(stored) = self.store.get(task).await? {
            self.ensure_first_attempt(&stored).await;
        }
        let Some(live) = self.live_attempt(task).await? else {
            return Ok(false);
        };
        self.interrupt_attempt(state, task, live, end).await
    }

    /// [`Self::request_interrupt`] of `live`, the live attempt as read.
    pub(super) async fn interrupt_attempt(
        &self,
        state: &AppState,
        task: &TaskId,
        mut live: AttemptRow,
        end: Option<&AttemptEnd>,
    ) -> Result<bool, TaskError> {
        // The mark a refusal withdraws the request to; none for a retry,
        // whose request stands whatever the agent answers.
        let mut lost = 0;
        let (marked, withdrawn_to, end) = loop {
            match Mark::of(&live) {
                Mark::Starting => {
                    return Err(TaskError::InvalidRequest(
                        "the task's attempt is still starting".into(),
                    ))
                }
                // Asked before: asked again, as it was.
                Mark::End(asked) => break (live, None, Some(asked)),
                _ => {
                    let mark = match end {
                        None => SUSPEND.to_owned(),
                        Some(end) => mark_text(end)?,
                    };
                    let asked_ms = end.is_some().then(now_ms);
                    if self.set_mark_asked(&live, Some(&mark), asked_ms).await? {
                        let withdrawn_to = live.end_requested.clone();
                        let marked = AttemptRow {
                            end_requested: Some(mark),
                            ..live
                        };
                        break (marked, Some(withdrawn_to), end.cloned());
                    }
                    // Lost to a concurrent request: carry on as its retry,
                    // a few times; past that, asked but not confirmed.
                    lost += 1;
                    if lost >= MAX_LOST_MARKS {
                        return Err(TaskError::Backend(
                            "the stop request kept changing under it; try again".into(),
                        ));
                    }
                    match self.read_row(&live.task_id, live.n).await? {
                        Some(now) if now.ended_ms.is_none() => live = now,
                        _ => return Ok(true),
                    }
                }
            }
        };
        let asid = marked.asid.clone().unwrap_or_default();
        let Some(manager) = state.agent_runtime.manager_for_agent(&marked.agent).await else {
            // Nobody to stop it: the request stands, as for a timeout.
            return Err(TaskError::Backend("the agent is not attached".into()));
        };
        let limit = call_limit();
        let running = self.is_busy(&asid)
            || bounded(limit, manager.sessions().get_session(&asid))
                .await
                .is_ok_and(|session| super::service::is_running(session.status));
        let answer = stop(&manager, &asid, limit).await;
        let gone = matches!(answer, Stop::Gone);
        let at_rest = gone || matches!(answer, Stop::Idle) || !running;
        let (error, withdraw) = match answer {
            Stop::Taken | Stop::Idle | Stop::Gone => (None, None),
            Stop::Refused(error) => (Some(error), withdrawn_to),
            Stop::Unsure(error) => (Some(error), None),
            Stop::Slow => (
                Some(TaskError::Backend(
                    "the agent did not answer in time".into(),
                )),
                None,
            ),
        };
        if let Some(error) = error {
            if self.seen_through(&marked).await {
                return Ok(true);
            }
            if let Some(to) = withdraw {
                if !self.set_mark(&marked, to.as_deref()).await? {
                    return Ok(true);
                }
            }
            return Err(error);
        }
        let Some(end) = end else {
            // A freeze of a running turn waits for its stop, so a resume
            // never takes that stop for a person's.
            if at_rest {
                self.set_mark(&marked, Some(SUSPENDED)).await?;
            }
            return Ok(true);
        };
        if !at_rest {
            // Counted from the first ask, so a caller that keeps cutting
            // the call short still gets the end made at the bound.
            // A first ask in the future (a clock set back, a wrong stored
            // time) counts as asked now: the wait is never longer than
            // the stop wait.
            let now = now_ms();
            let asked = self
                .end_asked_ms(&marked)
                .await
                .filter(|&at| at <= now)
                .unwrap_or(now);
            let wait = stop_wait();
            let left = asked
                .saturating_add(wait.as_millis() as u64)
                .saturating_sub(now_ms());
            let step = (wait / 4).min(std::time::Duration::from_millis(250));
            let until = tokio::time::Instant::now() + std::time::Duration::from_millis(left);
            while tokio::time::Instant::now() < until {
                tokio::time::sleep(step).await;
                if self.seen_through(&marked).await {
                    return Ok(true);
                }
            }
        }
        // A turn that went on after all is stopped again by the sweep. Made
        // only under the mark it was asked with: not once seen through, nor
        // once Done dropped the request.
        let run = self.run_of(task).await.ok().flatten();
        let mark = (!gone).then_some(UNSTOPPED);
        self.end_attempt_as(state, run.as_deref(), &marked, &end, mark, true)
            .await;
        Ok(true)
    }

    /// Whether the request on `marked` is no longer pending: its attempt
    /// ended or is gone, or its mark moved on. A failed read is not.
    async fn seen_through(&self, marked: &AttemptRow) -> bool {
        match self.read_row(&marked.task_id, marked.n).await {
            Ok(Some(now)) => now.ended_ms.is_some() || now.end_requested != marked.end_requested,
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// When the end pending on `row` was first asked, if recorded.
    async fn end_asked_ms(&self, row: &AttemptRow) -> Option<u64> {
        let (task, n) = (row.task_id.clone(), row.n);
        self.sql()
            .ok()?
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT end_asked_ms FROM task_attempts WHERE task_id = ?1 AND n = ?2",
                    params![task, n],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?)
            })
            .await
            .ok()
            .flatten()
            .flatten()
            .map(|ms| ms as u64)
    }

    /// The attempts at `task`, in order. A start that failed keeps its
    /// number but is no attempt and is not shown.
    pub(crate) async fn attempts(&self, task: &TaskId) -> Result<Vec<AttemptRow>, TaskError> {
        Ok(self
            .all_attempts(task)
            .await?
            .into_iter()
            .filter(|row| !failed_start(row))
            .collect())
    }

    /// The attempts at `task` as a person reads them: an attempt still
    /// open on a task that is done reads as completed (it stays open for
    /// rework until its run ends).
    pub(crate) async fn attempts_shown(&self, task: &TaskId) -> Result<Vec<AttemptRow>, TaskError> {
        let done = self
            .store
            .get(task)
            .await?
            .is_some_and(|task| task.state == TaskState::Done);
        let mut rows = self.attempts(task).await?;
        if done {
            for row in rows.iter_mut().filter(|row| row.ended_ms.is_none()) {
                row.end_reason = Some(end_reason(&AttemptEnd::Completed).to_owned());
            }
        }
        Ok(rows)
    }

    /// Whether attempt `n` of `task` has ended, by that attempt's own row:
    /// the one answer to "may attempt `n` still act". An attempt never
    /// started (no row) has ended; a failed start has; an attempt of a task
    /// that is done has not, until its run ends.
    pub(crate) async fn attempt_ended(&self, task: &TaskId, n: u32) -> Result<bool, TaskError> {
        let task = task.0.clone();
        Ok(self
            .sql()?
            .call(move |c| Ok(attempt_ended_in(c, &task, n)?))
            .await?)
    }

    /// End every attempt still open in run `run` (the run finished or was
    /// stopped), and revoke their credentials. How many ended.
    pub(crate) async fn end_run_attempts(
        &self,
        state: &AppState,
        run: &str,
    ) -> anyhow::Result<usize> {
        let Ok(db) = self.sql() else {
            return Ok(0);
        };
        let run = run.to_owned();
        let ended = db
            .call(move |c| {
                let tx = c.transaction()?;
                let of_run = "task_id IN (SELECT id FROM tasks WHERE run_id = ?1)";
                tx.execute(
                    &format!(
                        "UPDATE task_attempts SET end_requested = ?2 \
                         WHERE {of_run} AND ended_ms IS NOT NULL AND end_requested IS NULL"
                    ),
                    params![run, SETTLED],
                )?;
                let ended = tx.execute(
                    &format!(
                        "UPDATE task_attempts SET ended_ms = ?2, end_requested = ?3, \
                         end_reason = CASE \
                           WHEN asid IS NULL OR end_requested = ?4 THEN ?5 \
                           WHEN (SELECT state FROM tasks WHERE id = task_id) = 'done' THEN ?6 \
                           ELSE ?7 END \
                         WHERE {of_run} AND ended_ms IS NULL"
                    ),
                    params![
                        run,
                        now_ms() as i64,
                        REVOKE,
                        STARTING,
                        START_FAILED,
                        end_reason(&AttemptEnd::Completed),
                        end_reason(&AttemptEnd::Interrupted),
                    ],
                )?;
                tx.commit()?;
                Ok(ended)
            })
            .await;
        let ended = ended?;
        self.pay_revocations(state).await;
        Ok(ended)
    }

    /// Whether a notice told to session `asid` waits: the session of a run
    /// task's attempt that ended, is ending, is frozen or has not started,
    /// while the task is open. The next attempt's start points it
    /// at the new session.
    pub(crate) async fn holds_notices(&self, asid: &str) -> bool {
        // A ledger that cannot be read holds: that costs only a retry.
        let Ok(db) = self.sql() else {
            return true;
        };
        let asid = asid.to_owned();
        let newest = db
            .call(move |c| {
                Ok(c.query_row(
                    &format!(
                        "SELECT {ATTEMPT_COLUMNS} FROM task_attempts WHERE asid = ?1 \
                         ORDER BY started_ms DESC, n DESC LIMIT 1"
                    ),
                    [asid],
                    attempt_row,
                )
                .optional()?)
            })
            .await;
        let row = match newest {
            Ok(Some(row)) => row,
            Ok(None) => return false,
            Err(_) => return true,
        };
        let task = TaskId(row.task_id.clone());
        match self.run_of(&task).await {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(_) => return true,
        }
        match self.store.get(&task).await {
            Ok(Some(task)) if !task.state.is_terminal() => {}
            Ok(_) => return false,
            Err(_) => return true,
        }
        // A notice never lifts a freeze either.
        row.ended_ms.is_some()
            || matches!(
                Mark::of(&row),
                Mark::End(_)
                    | Mark::Starting
                    | Mark::Suspend
                    | Mark::Suspended
                    | Mark::ResumedPending
            )
    }

    /// Point the notices told to `from` at `to` (a Lead taken over: its
    /// children's ends reach the new session); how many moved.
    pub(crate) async fn retarget_notices(
        &self,
        from: &NoticeTarget,
        to: &NoticeTarget,
    ) -> Result<usize, TaskError> {
        let text = |target: &NoticeTarget| {
            serde_json::to_string(target).map_err(|error| TaskError::Store(error.into()))
        };
        let (from, to) = (text(from)?, text(to)?);
        Ok(self
            .sql()?
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE task_notices SET target = ?2 WHERE target = ?1",
                    params![from, to],
                )?)
            })
            .await?)
    }

    /// Attempt 1 at `task`: the session `binding` names, as delegation
    /// opened it. Recorded for every session delegation, since a task often
    /// joins its run later (a run's root is bound after it was delegated).
    /// Best effort: a delegation never fails for it.
    pub(crate) async fn record_first_attempt(
        &self,
        task: &TaskId,
        binding: &TaskBinding,
        spec: &AttemptSpec,
    ) {
        let TaskBinding::AgentSession { agent_id, asid } = binding else {
            return;
        };
        let row = AttemptRow {
            task_id: task.0.clone(),
            n: 1,
            agent: agent_id.clone(),
            model: trimmed(spec.model.as_deref()),
            variant: trimmed(spec.variant.as_deref()),
            machine: trimmed(spec.machine.as_deref()),
            asid: Some(asid.clone()),
            cwd: spec.cwd.clone(),
            started_ms: now_ms(),
            ended_ms: None,
            end_reason: None,
            end_requested: None,
        };
        let Ok(db) = self.sql() else {
            return;
        };
        let recorded = db
            .call(move |c| {
                c.execute(
                    &format!(
                        "INSERT INTO task_attempts({ATTEMPT_COLUMNS}) \
                         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, NULL \
                         WHERE NOT EXISTS (SELECT 1 FROM task_attempts WHERE task_id = ?1)"
                    ),
                    params![
                        row.task_id,
                        row.n,
                        row.agent,
                        row.model,
                        row.variant,
                        row.machine,
                        row.asid,
                        row.cwd,
                        row.started_ms as i64,
                    ],
                )?;
                Ok(())
            })
            .await;
        if let Err(error) = recorded {
            tracing::warn!(task = %task.0, %error, "the task's first attempt was not recorded");
        }
    }

    /// A turn was sent to `task`. A freeze is over once the agent is seen
    /// running that turn ([`Self::on_session_status`]); until then the
    /// freeze's own stop, replayed or late, is no stop of the task. An end
    /// asked of the attempt stands: a turn never withdraws it.
    pub(crate) async fn on_turn_sent(&self, task: &TaskId) {
        self.write_quietly(
            "UPDATE task_attempts SET end_requested = \
               CASE end_requested WHEN ?2 THEN ?4 ELSE ?5 END \
             WHERE task_id = ?1 AND ended_ms IS NULL AND end_requested IN (?2, ?3)",
            vec![
                task.0.clone(),
                SUSPEND.to_owned(),
                SUSPENDED.to_owned(),
                RESUMED_PENDING.to_owned(),
                RESUMED.to_owned(),
            ],
        )
        .await;
    }

    /// Session `asid` reported `status` (the follower, for every status
    /// event). A turn it runs ends a freeze whose stop was seen, and a
    /// resume; a freeze whose stop is still to come waits for that stop. A
    /// turn in an ended attempt's session makes that attempt no longer the
    /// task's word: what the session does from here counts as it would
    /// outside a run. Then the credentials owed a revocation are revoked.
    pub(crate) async fn on_session_status(
        &self,
        state: &AppState,
        asid: &str,
        status: AgentSessionStatus,
    ) {
        if matches!(
            status,
            AgentSessionStatus::Idle | AgentSessionStatus::Interrupted | AgentSessionStatus::Failed
        ) {
            // A session marked to be stopped was seen stopped (its task may
            // be bound elsewhere by now).
            self.write_quietly(
                "UPDATE task_attempts SET end_requested = NULL \
                 WHERE asid = ?1 AND ended_ms IS NOT NULL AND end_requested = ?2",
                vec![asid.to_owned(), UNSTOPPED.to_owned()],
            )
            .await;
        }
        if matches!(status, AgentSessionStatus::Busy | AgentSessionStatus::Retry) {
            self.write_quietly(
                "UPDATE task_attempts SET end_requested = NULL \
                 WHERE asid = ?1 AND ended_ms IS NULL AND end_requested IN (?2, ?3)",
                vec![asid.to_owned(), SUSPENDED.to_owned(), RESUMED.to_owned()],
            )
            .await;
            self.write_quietly(
                "UPDATE task_attempts SET end_requested = ?2 \
                 WHERE asid = ?1 AND ended_ms IS NOT NULL AND end_requested IS NULL",
                vec![asid.to_owned(), RAN_AGAIN.to_owned()],
            )
            .await;
        }
        self.pay_revocations(state).await;
    }

    /// What session `asid` failing or being interrupted makes of `task`,
    /// asked before the usual answer (failed, cancelled). `None`: the usual
    /// answer stands -- always for a task outside any run, for a failure
    /// that is not quota or capacity by the agent's own error, and for a
    /// stop nobody in the gateway asked for. `Some`: the attempt ended (or
    /// was suspended) and the task stays open; the change keeps it
    /// `Working`.
    ///
    /// The same event may be seen twice (the follower, and a waiter reading
    /// the session's status, perhaps replayed from before a resume), so an
    /// attempt already ended or suspended answers `Some` again and does
    /// nothing more -- until a turn runs in that session again
    /// ([`Self::on_session_status`]). Only the follower takes a stop for a
    /// person's: a waiter's may be a replay. Events of a session a later
    /// attempt replaced, or of a start that failed, never touch the task.
    pub(crate) async fn on_session_end(
        &self,
        state: &AppState,
        task: &Task,
        asid: &str,
        cause: SessionEnd<'_>,
    ) -> Option<TaskChange> {
        let (run, row, replaced) = self.attempt_of(task, asid).await?;
        self.seen_stopped(&row).await;
        if replaced {
            return Some(between(&row, "replaced"));
        }
        if row.ended_ms.is_some() {
            return match (row.end_requested.as_deref(), cause) {
                (None | Some(UNSTOPPED), _) => Some(between(&row, "ended")),
                // A turn ran in the ended attempt's session and ran out of
                // quota again: the attempt is long over.
                // It waits for the next attempt again.
                (Some(RAN_AGAIN), SessionEnd::Failed(Some(error))) => {
                    quota(error)?;
                    self.write_quietly(
                        "UPDATE task_attempts SET end_requested = NULL \
                         WHERE task_id = ?1 AND n = ?2 AND end_requested = ?3",
                        vec![row.task_id.clone(), row.n.to_string(), RAN_AGAIN.to_owned()],
                    )
                    .await;
                    Some(between(&row, "ended"))
                }
                _ => None,
            };
        }
        let by_follower = matches!(cause, SessionEnd::Interrupted { by_follower: true });
        match (cause, Mark::of(&row)) {
            (_, Mark::Starting) => Some(between(&row, "starting")),
            (_, Mark::Suspend) => {
                self.set_mark_quietly(&row, Some(SUSPENDED)).await;
                Some(between(&row, "suspended"))
            }
            (_, Mark::Suspended) => Some(between(&row, "suspended")),
            (_, Mark::End(end)) => {
                self.end_attempt(state, Some(&run), &row, &end).await;
                Some(between(&row, "ended"))
            }
            // The freeze's own stop, seen after the resume was sent.
            (SessionEnd::Interrupted { .. }, Mark::ResumedPending) => {
                self.set_mark_quietly(&row, Some(RESUMED)).await;
                Some(between(&row, "resumed"))
            }
            // The freeze's abort of the turn: that attempt's end.
            (SessionEnd::Failed(_), Mark::ResumedPending) => {
                self.end_attempt(state, Some(&run), &row, &AttemptEnd::Interrupted)
                    .await;
                Some(between(&row, "ended"))
            }
            // A person stopped the resumed turn before it was seen running:
            // the attempt ends, so the task never waits on nobody.
            (SessionEnd::Interrupted { .. }, Mark::Resumed) if by_follower => {
                self.end_attempt(state, Some(&run), &row, &AttemptEnd::Interrupted)
                    .await;
                Some(between(&row, "stopped"))
            }
            (SessionEnd::Interrupted { .. }, Mark::Resumed) => Some(between(&row, "resumed")),
            // A waiter's stop may be one replayed from before the last turn;
            // the follower sees it as it happens and answers it.
            (SessionEnd::Interrupted { .. }, Mark::None) if !by_follower => {
                Some(between(&row, "running"))
            }
            (SessionEnd::Interrupted { .. }, Mark::None) => None,
            (SessionEnd::Failed(error), Mark::Resumed | Mark::None) => {
                let end = quota(error?)?;
                self.end_attempt(state, Some(&run), &row, &end).await;
                Some(between(&row, "ended: quota"))
            }
        }
    }

    /// Whether session `asid` going idle leaves `task` as it is: the
    /// session of an attempt that ended, was replaced or is starting, or one
    /// a freeze suspended, finished nothing of the task's. An idle session
    /// with a takeover asked of it stopped: its attempt ends. A resumed turn
    /// that ended before it was seen running settles as any turn does.
    pub(crate) async fn on_session_idle(&self, state: &AppState, task: &Task, asid: &str) -> bool {
        let Some((run, row, replaced)) = self.attempt_of(task, asid).await else {
            return false;
        };
        self.seen_stopped(&row).await;
        if replaced {
            return true;
        }
        if row.ended_ms.is_some() {
            return keeps_open(&row);
        }
        match Mark::of(&row) {
            Mark::Starting | Mark::Suspended => true,
            Mark::Suspend => {
                self.set_mark_quietly(&row, Some(SUSPENDED)).await;
                true
            }
            // The frozen turn stopped; the resumed one is still to run.
            Mark::ResumedPending => {
                self.set_mark_quietly(&row, Some(RESUMED)).await;
                true
            }
            Mark::End(end) => {
                self.end_attempt(state, Some(&run), &row, &end).await;
                true
            }
            Mark::Resumed => {
                self.set_mark_quietly(&row, None).await;
                false
            }
            Mark::None => false,
        }
    }

    /// `task` has just ended (every terminal move passes here, after its
    /// commit). Its attempts ended before no longer keep anything open (a
    /// reopen starts afresh), and a start in flight fails. A failed or
    /// cancelled non-Lead run task's live attempt ends with it and its
    /// credential is owed a revocation ([`Self::pay_revocations`]); a done
    /// task—or a live run's Lead conversation whose single turn was
    /// interrupted or errored—keeps its live attempt, so subsequent turns or
    /// rework continue in the same session until the run itself ends
    /// ([`Self::end_run_attempts`]) or a failover attempt replaces it.
    pub(super) async fn on_task_settled(&self, task: &Task) {
        let reason = match task.state {
            TaskState::Done => None,
            TaskState::Failed => Some(end_reason(&AttemptEnd::Failed {
                reason: String::new(),
            })),
            _ => Some(end_reason(&AttemptEnd::Interrupted)),
        };
        let Ok(db) = self.sql() else {
            return;
        };
        let id = task.id.0.clone();
        let settled = db
            .call(move |c| {
                let tx = c.transaction()?;
                let run_id: Option<String> = tx
                    .query_row("SELECT run_id FROM tasks WHERE id = ?1", [&id], |row| {
                        row.get(0)
                    })
                    .optional()?
                    .flatten();
                if let Some(run_id) = run_id {
                    let is_live_run_lead = crate::mcp::run_tokens::run_liveness(&tx, &run_id)
                        == crate::mcp::run_tokens::Liveness::Live
                        && (super::store_sqlite::lead_task_of_run(&tx, &run_id)?
                            .is_some_and(|lead| lead.0 == id)
                            || tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM run_session_credentials \
                                   WHERE run_id = ?1 AND task_id = ?2 AND role = 'lead' \
                                   AND agent_id != '')",
                                params![run_id, id],
                                |row| row.get::<_, bool>(0),
                            )?);
                    tx.execute(
                        "UPDATE task_attempts SET end_requested = ?2 \
                         WHERE task_id = ?1 AND ended_ms IS NOT NULL AND end_requested IS NULL",
                        params![id, SETTLED],
                    )?;
                    tx.execute(
                        "UPDATE task_attempts SET ended_ms = ?2, end_reason = ?3, end_requested = ?4 \
                         WHERE task_id = ?1 AND ended_ms IS NULL \
                           AND (asid IS NULL OR end_requested = ?5)",
                        params![id, now_ms() as i64, START_FAILED, REVOKE, STARTING],
                    )?;
                    match reason.filter(|_| !is_live_run_lead) {
                        Some(reason) => {
                            tx.execute(
                                "UPDATE task_attempts SET ended_ms = ?2, end_reason = ?3, \
                                 end_requested = ?4 WHERE task_id = ?1 AND ended_ms IS NULL",
                                params![id, now_ms() as i64, reason, REVOKE],
                            )?;
                        }
                        // Done (or a live run's Lead between turns): an end
                        // asked of its attempt is moot; follow-up turns or
                        // rework go on in it.
                        None => {
                            tx.execute(
                                "UPDATE task_attempts SET end_requested = NULL \
                                 WHERE task_id = ?1 AND ended_ms IS NULL \
                                 AND end_requested NOT IN (?2, ?3, ?4, ?5, ?6)",
                                params![id, SUSPEND, SUSPENDED, RESUMED_PENDING, RESUMED, STARTING],
                            )?;
                        }
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await;
        if let Err(error) = settled {
            tracing::warn!(task = %task.id.0, %error, "the ended task's attempts were not closed");
        }
    }

    /// Revoke the credentials of attempts that ended with their task.
    pub(crate) async fn pay_revocations(&self, state: &AppState) {
        let Ok(db) = self.sql() else {
            return;
        };
        let owed = db
            .call(|c| {
                let mut query = c.prepare(
                    "UPDATE task_attempts SET end_requested = ?2 WHERE end_requested = ?1 \
                     RETURNING task_id, n",
                )?;
                let rows = query
                    .query_map(params![REVOKE, SETTLED], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await;
        match owed {
            Ok(owed) => {
                for (task, n) in owed {
                    revoke(state, &task, n).await;
                }
            }
            Err(error) => tracing::warn!(%error, "owed attempt revocations not read"),
        }
    }

    /// Attempts of tasks that were purged go with them (once their
    /// credential is revoked).
    pub(super) async fn forget_purged_attempts(&self) {
        self.write_quietly(
            "DELETE FROM task_attempts WHERE task_id NOT IN (SELECT id FROM tasks) \
             AND (end_requested IS NULL OR end_requested != ?1)",
            vec![REVOKE.to_owned()],
        )
        .await;
    }

    /// End the live attempt at `task` as `end`, revoking its credential.
    /// The kernel is not told: the caller is the one that knows. The
    /// attempt, if one was live.
    pub(crate) async fn end_live_attempt(
        &self,
        state: &AppState,
        task: &TaskId,
        end: &AttemptEnd,
    ) -> Result<Option<AttemptRow>, TaskError> {
        let Some(live) = self.live_attempt(task).await? else {
            return Ok(None);
        };
        Ok(self
            .end_attempt(state, None, &live, end)
            .await
            .then_some(live))
    }

    /// Whether `task` waits for its next attempt, or for what the gateway
    /// asked of its session: an open task of a run whose last attempt
    /// ended (and nothing ran in its session since), is starting, or
    /// carries a freeze or an end not yet seen through. Its session's own
    /// state (failed, interrupted, idle) says nothing about the task then.
    pub(crate) async fn between_attempts(&self, task: &TaskId) -> bool {
        match self.last_open_run_attempt(task).await {
            Some(last) if last.asid.is_none() => true,
            Some(last) if last.ended_ms.is_some() => keeps_open(&last),
            Some(last) => matches!(
                Mark::of(&last),
                Mark::Starting
                    | Mark::Suspend
                    | Mark::Suspended
                    | Mark::ResumedPending
                    | Mark::End(_)
            ),
            None => false,
        }
    }

    /// Whether no session takes work for `task` now: a run task whose last
    /// attempt ended or is ending, or whose next one is still starting. A
    /// message for it has nowhere to go ([`TaskError::BetweenAttempts`]).
    pub(crate) async fn awaits_next_attempt(&self, task: &TaskId) -> bool {
        match self.last_open_run_attempt(task).await {
            Some(last) if last.asid.is_none() => true,
            Some(last) if last.ended_ms.is_some() => keeps_open(&last),
            Some(last) => matches!(Mark::of(&last), Mark::Starting | Mark::End(_)),
            None => false,
        }
    }

    /// Repair what a restart interrupted, once at start, after the agents
    /// were attached; then report, for every open task of a run that waits
    /// for its next attempt, the end of its last attempt -- whether or not
    /// the kernel heard of it before (it ignores repeats). The repairs run
    /// on the first call in a process only: a later call repairs nothing
    /// and reports the same.
    /// - A task that ended without its attempts being closed has them
    ///   closed (a done task keeps its open attempt); credentials owed a
    ///   revocation are revoked.
    /// - For every open run task: a start in flight (claimed, or bound and
    ///   never prompted) failed; a bound session with no attempt gets one; a
    ///   freeze asked is suspended; an end asked is made (each end keeps the
    ///   task open); notices told to earlier sessions go to the live one. A
    ///   resume is left to its turn, its stop, or the sweep.
    /// - What needs an agent ([`Self::finish_restart_repairs`]) is done now
    ///   for the agents attached, and for the others when they attach,
    ///   tried for a bounded time.
    pub(crate) async fn reconcile_after_restart(&self, state: &AppState) -> Vec<EndedAttempt> {
        let Ok(db) = self.sql() else {
            return Vec::new();
        };
        let repaired = db
            .call(|c| {
                let tx = c.transaction()?;
                let now = now_ms() as i64;
                let terminal = "SELECT id FROM tasks WHERE run_id IS NOT NULL \
                                AND state IN ('done', 'failed', 'cancelled')";
                let open = "SELECT id FROM tasks WHERE run_id IS NOT NULL \
                            AND state NOT IN ('done', 'failed', 'cancelled')";
                // The repairs, on the first call in this process only: later
                // ones would meet its live starts, freezes and ends.
                let first: bool = tx.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM sqlite_temp_master \
                     WHERE type = 'table' AND name = 'attempts_reconciled')",
                    [],
                    |row| row.get(0),
                )?;
                let mut query = tx.prepare(&format!(
                    "SELECT id, run_id FROM tasks WHERE id IN ({open}) ORDER BY id"
                ))?;
                let open_tasks = query
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(query);
                if !first {
                    return Ok((false, open_tasks));
                }
                tx.execute("CREATE TEMP TABLE attempts_reconciled(done INTEGER)", [])?;
                tx.execute(
                    &format!(
                        "UPDATE task_attempts SET end_requested = ?1 WHERE ended_ms IS NOT NULL \
                         AND end_requested IS NULL AND task_id IN ({terminal})"
                    ),
                    params![SETTLED],
                )?;
                // Starts in flight at the restart failed, whatever task they
                // were for.
                tx.execute(
                    "UPDATE task_attempts SET ended_ms = ?1, end_reason = ?2, \
                     end_requested = ?3 WHERE ended_ms IS NULL \
                     AND (asid IS NULL OR end_requested = ?4)",
                    params![now, START_FAILED, REVOKE, STARTING],
                )?;
                tx.execute(
                    &format!(
                        "UPDATE task_attempts SET ended_ms = ?1, end_requested = ?2, \
                         end_reason = CASE (SELECT state FROM tasks WHERE id = task_id) \
                           WHEN 'failed' THEN ?3 ELSE ?4 END \
                         WHERE ended_ms IS NULL AND task_id IN ({terminal}) \
                         AND (SELECT state FROM tasks WHERE id = task_id) != 'done'"
                    ),
                    params![
                        now,
                        REVOKE,
                        end_reason(&AttemptEnd::Failed {
                            reason: String::new()
                        }),
                        end_reason(&AttemptEnd::Interrupted),
                    ],
                )?;
                tx.execute(
                    &format!(
                        "UPDATE task_attempts SET end_requested = ?2 \
                         WHERE ended_ms IS NULL AND end_requested = ?1 \
                         AND task_id IN ({open})"
                    ),
                    params![SUSPEND, SUSPENDED],
                )?;
                tx.commit()?;
                Ok((true, open_tasks))
            })
            .await;
        let (first, open) = match repaired {
            Ok(repaired) => repaired,
            Err(error) => {
                tracing::warn!(%error, "attempts not reconciled after the restart");
                return Vec::new();
            }
        };
        if first {
            self.repair_after_restart(state, &open).await;
        }
        let mut waiting = Vec::new();
        for (id, run) in open {
            let Some(last) = self
                .attempts(&TaskId(id))
                .await
                .ok()
                .and_then(|mut rows| rows.pop())
            else {
                continue;
            };
            if last.ended_ms.is_some() && keeps_open(&last) {
                waiting.push(EndedAttempt {
                    run_id: run,
                    task_id: last.task_id.clone(),
                    n: last.n,
                    end: end_of(&last),
                });
            }
        }
        waiting
    }

    /// The repairs of [`Self::reconcile_after_restart`] beyond its SQL, for
    /// the open run tasks `open`.
    async fn repair_after_restart(&self, state: &AppState, open: &[(String, String)]) {
        for (id, _) in open {
            let id = TaskId(id.clone());
            let Ok(Some(task)) = self.store.get(&id).await else {
                continue;
            };
            let Ok(rows) = self.all_attempts(&id).await else {
                continue;
            };
            // Notices told to earlier sessions go to the live one.
            if let Some(live) = rows
                .iter()
                .rev()
                .find(|row| !failed_start(row))
                .filter(|row| row.ended_ms.is_none())
            {
                if let Some(asid) = &live.asid {
                    let to = NoticeTarget::Session {
                        agent_id: live.agent.clone(),
                        asid: asid.clone(),
                    };
                    for earlier in rows.iter().filter(|row| row.n < live.n) {
                        if let Some(from) = earlier.asid.as_deref().filter(|from| from != asid) {
                            self.retarget_session_notices(from, &to).await;
                        }
                    }
                }
            }
            // An end asked and not seen through is made now; its session
            // is stopped with the agent work below.
            for row in rows.iter().filter(|row| row.ended_ms.is_none()) {
                if let Mark::End(asked) = Mark::of(row) {
                    self.end_attempt_as(state, None, row, &asked, Some(UNSTOPPED), false)
                        .await;
                }
            }
            if let TaskBinding::AgentSession { agent_id, asid } = &task.binding {
                if rows.is_empty() {
                    self.ensure_first_attempt(&task).await;
                } else if !rows.iter().any(|row| row.asid.as_deref() == Some(asid)) {
                    let row = AttemptRow {
                        task_id: id.0.clone(),
                        n: rows.iter().map(|row| row.n).max().unwrap_or(0) + 1,
                        agent: agent_id.clone(),
                        model: None,
                        variant: None,
                        machine: None,
                        asid: Some(asid.clone()),
                        cwd: task.cwd.clone(),
                        started_ms: now_ms(),
                        ended_ms: None,
                        end_reason: None,
                        end_requested: None,
                    };
                    if let Err(error) = self.insert_attempt(&row).await {
                        tracing::warn!(task = %id.0, %error, "a bound session's attempt was not recorded");
                    }
                }
            }
        }
        self.pay_revocations(state).await;
        if !self.restart_agent_work(state, false).await {
            let state = state.clone();
            tokio::spawn(async move {
                for _ in 0..RESTART_RETRIES {
                    tokio::time::sleep(RESTART_RETRY_EVERY).await;
                    if state.tasks.restart_agent_work(&state, true).await {
                        return;
                    }
                }
                tracing::warn!("attempt repairs that need an agent were given up");
            });
        }
    }

    /// See through what no event saw through, on evidence that no turn is
    /// in flight -- never on a session read that does not say running, nor
    /// on the follower's memory of who is busy (a read of OpenCode never
    /// says running, and the follower may have missed the turn). Run after
    /// the driver's pass and by the restart repairs; one at a time.
    /// - A session marked to be stopped (whatever its task's state) is
    ///   stopped again. The mark goes once the session is gone, or
    ///   [`MARK_LIMIT_MS`] after the attempt ended whatever the agent
    ///   answers (unless it is slow); the session's own stop drops it too.
    /// - A freeze or end asked of an open run task's session is asked
    ///   again; one whose session is gone, or has nothing to interrupt, for
    ///   [`MARK_LIMIT_MS`] is taken as seen. A resume asked of a session gone
    ///   that long is too. Today no agent's timeline says that a turn closed
    ///   (or how), so a session that still runs, or says nothing, is left as
    ///   it is, and a stop nobody saw leaves its task working until someone
    ///   acts.
    pub(crate) async fn sweep_attempts(&self, state: &AppState) {
        self.sweep_attempts_at(state, now_ms()).await;
    }

    /// [`Self::sweep_attempts`] as at `now`.
    pub(crate) async fn sweep_attempts_at(&self, state: &AppState, now: u64) {
        let Some(_turn) = self.sweep_turn() else {
            return;
        };
        let Ok(db) = self.sql() else {
            return;
        };
        let rows = db
            .call(|c| {
                let mut query = c.prepare(&format!(
                    "SELECT {ATTEMPT_COLUMNS} FROM task_attempts WHERE asid IS NOT NULL \
                     AND (end_requested = ?1 OR (ended_ms IS NULL \
                       AND end_requested IS NOT NULL \
                       AND task_id IN (SELECT id FROM tasks WHERE run_id IS NOT NULL \
                         AND state NOT IN ('done', 'failed', 'cancelled')))) \
                     ORDER BY task_id, n"
                ))?;
                let rows = query
                    .query_map(params![UNSTOPPED], attempt_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await;
        let Ok(rows) = rows else {
            return;
        };
        let limit = call_limit().min(SWEEP_CALL_LIMIT);
        // An agent that did not answer in time is not asked again this pass.
        let mut slow = std::collections::HashSet::new();
        for row in rows {
            if slow.contains(&row.agent) {
                continue;
            }
            let Some(manager) = state.agent_runtime.manager_for_agent(&row.agent).await else {
                continue;
            };
            let asid = row.asid.clone().unwrap_or_default();
            // Every stop goes only to a row read again right before it: what
            // changed since the pass began (a resume) is left to the next.
            if row.ended_ms.is_some() {
                if !self.unchanged(&row).await {
                    continue;
                }
                // Gone, or the limit passed whatever the answer -- unless the
                // answer is merely slow.
                let done = match stop(&manager, &asid, limit).await {
                    Stop::Gone => true,
                    Stop::Slow => {
                        slow.insert(row.agent.clone());
                        false
                    }
                    _ => row
                        .ended_ms
                        .is_some_and(|ended| now.saturating_sub(ended) > MARK_LIMIT_MS),
                };
                if done {
                    self.write_quietly(
                        "UPDATE task_attempts SET end_requested = NULL \
                         WHERE task_id = ?1 AND n = ?2 AND end_requested = ?3",
                        vec![row.task_id.clone(), row.n.to_string(), UNSTOPPED.to_owned()],
                    )
                    .await;
                }
                continue;
            }
            let mark = Mark::of(&row);
            let key = (row.task_id.clone(), row.n, "at_rest".to_owned());
            // A freeze or an end asked is asked again; a resume is never
            // interrupted (it would stop the resumed turn), only read.
            let rest = match mark {
                Mark::Suspend | Mark::End(_) => {
                    if !self.unchanged(&row).await {
                        sweep_seen().remove(&key);
                        continue;
                    }
                    match stop(&manager, &asid, limit).await {
                        Stop::Gone | Stop::Idle => Some(true),
                        Stop::Slow => None,
                        _ => Some(false),
                    }
                }
                Mark::ResumedPending | Mark::Resumed => {
                    match probe(limit, manager.sessions().get_session(&asid)).await {
                        Probe::Gone => Some(true),
                        Probe::Slow => None,
                        _ => Some(false),
                    }
                }
                _ => continue,
            };
            match rest {
                Some(true) => {}
                Some(false) => {
                    sweep_seen().remove(&key);
                    continue;
                }
                None => {
                    slow.insert(row.agent.clone());
                    continue;
                }
            }
            let since = *sweep_seen().entry(key.clone()).or_insert(now);
            if now.saturating_sub(since) <= MARK_LIMIT_MS {
                continue;
            }
            sweep_seen().remove(&key);
            if let Mark::End(asked) = mark {
                // Made as by a stop, the row marked to be stopped; only if
                // still asked (Done drops the request).
                let run = self
                    .run_of(&TaskId(row.task_id.clone()))
                    .await
                    .ok()
                    .flatten();
                self.end_attempt_as(state, run.as_deref(), &row, &asked, Some(UNSTOPPED), true)
                    .await;
                continue;
            }
            let Ok(Some(task)) = self.store.get(&TaskId(row.task_id.clone())).await else {
                continue;
            };
            let to = self
                .on_session_end(
                    state,
                    &task,
                    &asid,
                    SessionEnd::Interrupted { by_follower: true },
                )
                .await;
            if let Some(to) = to.filter(|to| to.to != task.state) {
                if let Err(error) = self
                    .settle(&task, super::service::sourced(to, SOURCE))
                    .await
                {
                    tracing::debug!(task = %task.id.0, %error, "the sweep's move was refused");
                }
            }
        }
        // A condition not met again within the hour belongs to a task that
        // has gone.
        sweep_seen().retain(|_, since| now.saturating_sub(*since) < 3_600_000);
    }

    /// The restart repairs that need an agent, for every open run task:
    /// stop the sessions of its attempts that ended, are suspended, or
    /// failed to start (and delete those); end a live attempt whose session
    /// is gone, telling the kernel. Safe to repeat. Whether every agent
    /// those sessions belong to was attached.
    pub(crate) async fn finish_restart_repairs(&self, state: &AppState) -> bool {
        self.restart_agent_work(state, true).await
    }

    async fn restart_agent_work(&self, state: &AppState, tell: bool) -> bool {
        let Ok(db) = self.sql() else {
            return false;
        };
        let rows = db
            .call(|c| {
                let mut query = c.prepare(&format!(
                    "SELECT {ATTEMPT_COLUMNS} FROM task_attempts WHERE asid IS NOT NULL \
                     AND task_id IN (SELECT id FROM tasks WHERE run_id IS NOT NULL \
                       AND state NOT IN ('done', 'failed', 'cancelled')) ORDER BY task_id, n"
                ))?;
                let rows = query
                    .query_map([], attempt_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await;
        let Ok(rows) = rows else {
            return false;
        };
        let limit = call_limit();
        let mut attached = true;
        for row in rows {
            let Some(manager) = state.agent_runtime.manager_for_agent(&row.agent).await else {
                attached = false;
                continue;
            };
            let asid = AgentSessionId(row.asid.clone().unwrap_or_default());
            if failed_start(&row) {
                let _ = tokio::time::timeout(limit, manager.prompts().interrupt(&asid)).await;
                let _ = tokio::time::timeout(limit, manager.agent().delete_session(&asid.0)).await;
                continue;
            }
            let stop = |row: &AttemptRow| {
                (row.ended_ms.is_some() && keeps_open(row))
                    || (row.ended_ms.is_none() && matches!(Mark::of(row), Mark::Suspended))
            };
            // Read again right before: a turn may have run since, and a
            // background retry must not stop it.
            if stop(&row)
                && self
                    .row_at(&row.task_id, row.n)
                    .await
                    .is_some_and(|now| stop(&now))
            {
                let _ = tokio::time::timeout(limit, manager.prompts().interrupt(&asid)).await;
            }
            if row.ended_ms.is_none() && matches!(Mark::of(&row), Mark::None | Mark::Suspended) {
                let gone = match tokio::time::timeout(
                    limit,
                    manager.sessions().get_session(&asid.0),
                )
                .await
                {
                    Ok(Err(error)) => super::driver::session_gone(&error),
                    _ => false,
                };
                if gone {
                    let end = AttemptEnd::Failed {
                        reason: "its session is gone after a restart".into(),
                    };
                    let run = if tell {
                        self.run_of(&TaskId(row.task_id.clone()))
                            .await
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                    self.end_attempt(state, run.as_deref(), &row, &end).await;
                }
            }
        }
        self.sweep_attempts(state).await;
        attached
    }

    /// Open the session an attempt (or a delegation, its first) works in:
    /// the session itself, with the credential asked for, and the task's
    /// instruction. Nothing is recorded on the task: a failure here is the
    /// caller's to record (a delegation fails its task, a later attempt
    /// leaves it open). A per-task credential minted here is revoked again
    /// when the session cannot be made.
    pub(super) async fn open_session(
        &self,
        state: &AppState,
        task: &Task,
        manager: &Arc<AgentManager>,
        opening: Opening<'_>,
    ) -> Result<Opened, TaskError> {
        let Opening {
            existing: existing_session,
            cwd,
            model,
            mode,
            auto_approve,
            credential,
            extra_instruction,
        } = opening;
        let agent_id = manager.agent().kind();
        let existing = existing_session.is_some();
        let scoped = matches!(credential, SessionCredential::Task);
        let existing_model = existing_session.as_ref().and_then(|s| s.model.clone());
        let effective_mode = mode.filter(|_| {
            !matches!(
                agent_id,
                "codex" | "pi" | "deepseek" | "antigravity" | "grok" | "cursor" | "fx" | "qoder"
            )
        });
        let created = if let Some(session) = existing_session {
            Ok(session)
        } else {
            match credential {
                SessionCredential::Task => {
                    match crate::mcp::session_tokens::mint(state, &task.id, agent_id).await {
                        Ok((_, servers)) => {
                            manager
                                .sessions()
                                .create_scoped_session(
                                    cwd,
                                    model,
                                    effective_mode,
                                    auto_approve,
                                    &servers,
                                )
                                .await
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not mint a task session's MCP token");
                            Err(AgentError::Protocol(
                                "Could not prepare the task's tool credential".into(),
                            ))
                        }
                    }
                }
                SessionCredential::Run(servers) => {
                    manager
                        .sessions()
                        .create_scoped_session(cwd, model, effective_mode, auto_approve, servers)
                        .await
                }
                SessionCredential::Shared => {
                    manager
                        .sessions()
                        .create_session_with_auto_approve(cwd, model, effective_mode, auto_approve)
                        .await
                }
            }
        };
        let (asid, initial_title) = match created {
            Ok(session) => (session.asid, session.title),
            Err(error) => {
                if scoped {
                    crate::mcp::session_tokens::revoke_for_task(
                        state.mcp_tokens.as_ref(),
                        &task.id.0,
                    )
                    .await;
                }
                return Err(TaskError::from(error));
            }
        };
        // Recorded before the goal is sent: after a restart the session is
        // known to be isolated even if its task is gone.
        if scoped {
            if let Err(error) =
                crate::mcp::session_tokens::record(state, agent_id, &asid.0, &task.id).await
            {
                tracing::warn!(%error, "could not record a task session");
                let _ = manager.agent().delete_session(&asid.0).await;
                crate::mcp::session_tokens::revoke_for_task(state.mcp_tokens.as_ref(), &task.id.0)
                    .await;
                return Err(TaskError::from(AgentError::Protocol(
                    "Could not record the task's session".into(),
                )));
            }
        }
        let initial_session_title = (!existing)
            .then(|| {
                let trimmed = initial_title.trim();
                (!trimmed.is_empty() && !untitled_placeholder(&asid.0, trimmed))
                    .then(|| trimmed.to_owned())
            })
            .flatten();
        state
            .agent_runtime
            .record_session_route(&asid.0, agent_id)
            .await;
        if !existing {
            crate::agents::session_defaults::after_create(
                &state.db,
                manager,
                &asid.0,
                cwd,
                model,
                effective_mode,
            )
            .await;
        }
        if existing {
            if let Some(target_model) = model {
                if existing_model.as_ref() != Some(target_model) {
                    manager.sessions().switch_model(&asid, target_model).await?;
                    crate::agents::session_defaults::record(
                        &state.db,
                        agent_id,
                        cwd,
                        Some(target_model),
                        effective_mode,
                    )
                    .await;
                }
            }
        }
        let binding = TaskBinding::AgentSession {
            agent_id: agent_id.to_owned(),
            asid: asid.0.clone(),
        };
        let extra_clean = extra_instruction.map(str::trim).filter(|s| !s.is_empty());
        let hub_hint = if scoped {
            None
        } else {
            let caller = if task.origin == super::domain::TaskOrigin::Peer
                || task.requester_server_id.is_some()
            {
                crate::mcp::hub::CallerScope::RemoteOrRestricted
            } else {
                crate::mcp::hub::CallerScope::LocalTask
            };
            state.mcp_hub.discovery_hint(caller)
        };
        // The task's sentence for this session only, outside its
        // conversation, where the agent takes one; removed when the task
        // ends (`driver::spawn_instruction_cleanup`).
        let unannounced = None;
        // An agent without that channel reads it at the end of the goal.
        let mut prompt_sentence = None;
        let reuse_briefed_session = existing && self.is_task_session(&asid.0).await;
        if crate::mcp::inject::enabled(&state.config) && manager.agent().task_sentence_in_prompt() {
            self.mark_task_session(&asid.0);
            if reuse_briefed_session {
                // Warm session already carries the Muqun task & fleet briefing
                // from turn 1; avoid repeating the boilerplate on follow-up replies.
                if let Some(extra) = extra_clean {
                    prompt_sentence = Some(extra.to_string());
                }
            } else {
                let fleet = fleet_line(state, task).await;
                let mut sentence = crate::mcp::inject::task_sentence(fleet.as_deref());
                if let Some(hint) = &hub_hint {
                    sentence.push_str("\n\n");
                    sentence.push_str(hint);
                }
                if let Some(extra) = extra_clean {
                    sentence.push_str("\n\n");
                    sentence.push_str(extra);
                }
                prompt_sentence = Some(sentence);
            }
        } else if crate::mcp::inject::enabled(&state.config)
            && manager.agent().takes_session_instructions()
        {
            // Served as a task's session from here, so the notice the
            // instruction may leave at once is stripped like the rest.
            self.mark_task_session(&asid.0);
            let fleet = fleet_line(state, task).await;
            let mut instruction = crate::mcp::inject::task_sentence(fleet.as_deref());
            if let Some(hint) = &hub_hint {
                instruction.push_str("\n\n");
                instruction.push_str(hint);
            }
            if let Some(extra) = extra_clean {
                instruction.push_str("\n\n");
                instruction.push_str(extra);
            }
            match manager
                .agent()
                .set_session_instruction(
                    &asid.0,
                    crate::mcp::inject::SESSION_INSTRUCTION_KEY,
                    &instruction,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    prompt_sentence = Some(instruction);
                }
                Err(error) => {
                    tracing::warn!(%error, "task instruction channel unavailable; using first-prompt briefing");
                    prompt_sentence = Some(instruction);
                }
            }
        } else if crate::mcp::inject::enabled(&state.config) {
            self.mark_task_session(&asid.0);
            let fleet = fleet_line(state, task).await;
            let mut instruction = crate::mcp::inject::task_sentence(fleet.as_deref());
            if let Some(hint) = &hub_hint {
                instruction.push_str("\n\n");
                instruction.push_str(hint);
            }
            if let Some(extra) = extra_clean {
                instruction.push_str("\n\n");
                instruction.push_str(extra);
            }
            prompt_sentence = Some(instruction);
        } else if let Some(extra) = extra_clean {
            prompt_sentence = Some(extra.to_string());
        }
        Ok(Opened {
            asid,
            binding,
            session_title: initial_session_title,
            unannounced,
            prompt_sentence,
        })
    }

    /// Whether `task` is work another computer handed here, directly or
    /// through its ancestors: its sessions get a credential of their own.
    async fn forwarded(&self, task: &Task) -> bool {
        let mut next = task.clone();
        for _ in 0..64 {
            match next.forwarding_ancestry() {
                ForwardingAncestry::Remote => return true,
                ForwardingAncestry::Parent(parent) => match self.store.get(parent).await {
                    Ok(Some(parent)) => next = parent,
                    _ => return false,
                },
                ForwardingAncestry::LeadOf(run) => {
                    let Some(lead) = self.lead_task_of_run(run).await else {
                        return false;
                    };
                    match self.store.get(&lead).await {
                        Ok(Some(lead)) => next = lead,
                        _ => return false,
                    }
                }
                ForwardingAncestry::Local | ForwardingAncestry::Unknown => return false,
            }
        }
        false
    }

    /// Attempt 1 from `task`'s binding, when nothing recorded one (a task
    /// delegated before attempts were kept).
    async fn ensure_first_attempt(&self, task: &Task) {
        let spec = AttemptSpec {
            cwd: task.cwd.clone(),
            ..AttemptSpec::default()
        };
        self.record_first_attempt(&task.id, &task.binding, &spec)
            .await;
    }

    /// Whether a message for `task`, whose attempt running a session was
    /// read first as `attempt`, is refused ([`TaskError::BetweenAttempts`]):
    /// a run task with no such attempt (a failed one included: the run's
    /// Lead starts the next), or one that waits for its next attempt
    /// ([`Self::awaits_next_attempt`]).
    pub(crate) async fn refuses_sends(&self, task: &Task, attempt: Option<&AttemptRow>) -> bool {
        if !matches!(task.binding, TaskBinding::Peer { .. })
            && attempt.is_none()
            && matches!(self.run_of(&task.id).await, Ok(Some(_)))
        {
            return true;
        }
        self.awaits_next_attempt(&task.id).await
    }

    /// The attempt at `task` running a session now, as a message is sent.
    pub(crate) async fn sending_attempt(&self, task: &Task) -> Option<AttemptRow> {
        self.ensure_first_attempt(task).await;
        self.live_attempt(&task.id).await.ok().flatten()
    }

    /// After a message went to attempt `seen`'s session: if that attempt
    /// ended meanwhile, the turn the message began is stopped and the
    /// message refused ([`TaskError::BetweenAttempts`]).
    pub(crate) async fn refuse_if_ended(
        &self,
        state: &AppState,
        seen: Option<&AttemptRow>,
    ) -> Result<(), TaskError> {
        let Some(seen) = seen else {
            return Ok(());
        };
        match self.row_at(&seen.task_id, seen.n).await {
            Some(now) if now.ended_ms.is_some() => {
                // Marked first, so the turn's own events (busy, then the
                // stop) read as the gateway's and keep the task waiting;
                // the sweep clears the mark.
                self.write_quietly(
                    "UPDATE task_attempts SET end_requested = ?3 WHERE task_id = ?1 \
                     AND n = ?2 AND ended_ms IS NOT NULL \
                     AND (end_requested IS NULL OR end_requested = ?4)",
                    vec![
                        now.task_id.clone(),
                        now.n.to_string(),
                        UNSTOPPED.to_owned(),
                        RAN_AGAIN.to_owned(),
                    ],
                )
                .await;
                interrupt_quietly(state, &now).await;
                Err(TaskError::BetweenAttempts)
            }
            _ => Ok(()),
        }
    }

    /// The session of ended attempt `row`, marked to be stopped, was seen
    /// stopped (or idle): the mark is done with. Events of one session come
    /// in order, so no busy of the turn it stopped follows.
    async fn seen_stopped(&self, row: &AttemptRow) {
        if row.ended_ms.is_some() && row.end_requested.as_deref() == Some(UNSTOPPED) {
            self.write_quietly(
                "UPDATE task_attempts SET end_requested = NULL \
                 WHERE task_id = ?1 AND n = ?2 AND end_requested = ?3",
                vec![row.task_id.clone(), row.n.to_string(), UNSTOPPED.to_owned()],
            )
            .await;
        }
    }

    /// Whether `row` reads now as it was read.
    async fn unchanged(&self, row: &AttemptRow) -> bool {
        self.row_at(&row.task_id, row.n).await.as_ref() == Some(row)
    }

    /// Row `n` of `task`'s ledger.
    async fn row_at(&self, task: &str, n: u32) -> Option<AttemptRow> {
        self.read_row(task, n).await.ok().flatten()
    }

    /// [`Self::row_at`], telling a failed read from a missing row.
    async fn read_row(&self, task: &str, n: u32) -> Result<Option<AttemptRow>, TaskError> {
        let task = task.to_owned();
        Ok(self
            .sql()?
            .call(move |c| {
                Ok(c.query_row(
                    &format!(
                        "SELECT {ATTEMPT_COLUMNS} FROM task_attempts WHERE task_id = ?1 AND n = ?2"
                    ),
                    params![task, n],
                    attempt_row,
                )
                .optional()?)
            })
            .await?)
    }

    /// The newest attempt at `task` running a session.
    async fn live_attempt(&self, task: &TaskId) -> Result<Option<AttemptRow>, TaskError> {
        Ok(self
            .attempts(task)
            .await?
            .into_iter()
            .rev()
            .find(|row| row.ended_ms.is_none() && row.asid.is_some()))
    }

    /// For an open run task: its run, the newest attempt that ran in
    /// session `asid` (a failed start included), and whether that session
    /// no longer works on the task: a later attempt replaced it, or its
    /// start failed.
    async fn attempt_of(&self, task: &Task, asid: &str) -> Option<(String, AttemptRow, bool)> {
        let run = self.run_of(&task.id).await.ok().flatten()?;
        let now = self.store.get(&task.id).await.ok().flatten()?;
        if now.state.is_terminal() {
            return None;
        }
        self.ensure_first_attempt(&now).await;
        let rows = self.all_attempts(&task.id).await.ok()?;
        let at = rows
            .iter()
            .rposition(|row| row.asid.as_deref() == Some(asid))?;
        let replaced = failed_start(&rows[at])
            || rows[at + 1..]
                .iter()
                .any(|row| row.asid.is_some() && !failed_start(row));
        Some((run, rows[at].clone(), replaced))
    }

    /// The last attempt at `task`, if it is an open task of a run.
    async fn last_open_run_attempt(&self, task: &TaskId) -> Option<AttemptRow> {
        self.run_of(task).await.ok().flatten()?;
        let now = self.store.get(task).await.ok().flatten()?;
        if now.state.is_terminal() {
            return None;
        }
        self.attempts(task).await.ok()?.pop()
    }

    /// Every row of `task`'s ledger, failed starts included, in order.
    async fn all_attempts(&self, task: &TaskId) -> Result<Vec<AttemptRow>, TaskError> {
        let task = task.0.clone();
        Ok(self
            .sql()?
            .call(move |c| {
                let mut query = c.prepare(&format!(
                    "SELECT {ATTEMPT_COLUMNS} FROM task_attempts WHERE task_id = ?1 ORDER BY n"
                ))?;
                let rows = query
                    .query_map([task], attempt_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?)
    }

    /// Claim attempt `row.n` (no session yet) for an open task. A number
    /// not past every number used is refused untouched; one refused
    /// because the task ended or another attempt is starting is spent.
    async fn claim(
        &self,
        state: &AppState,
        row: &AttemptRow,
        minted: bool,
    ) -> Result<Claim, TaskError> {
        let row = row.clone();
        let app_state = state.clone();
        let runtime = tokio::runtime::Handle::current();
        Ok(self
            .sql()?
            .call(move |c| {
                let tx = c.transaction()?;
                let state: Option<String> = tx
                    .query_row(
                        "SELECT state FROM tasks WHERE id = ?1",
                        [&row.task_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let (starting, used): (bool, u32) = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM task_attempts WHERE task_id = ?1 \
                       AND ended_ms IS NULL AND (asid IS NULL OR end_requested = ?2)), \
                     (SELECT COALESCE(MAX(n), 0) FROM task_attempts WHERE task_id = ?1)",
                    params![row.task_id, STARTING],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if row.n <= used {
                    return Ok(Claim::Used);
                }
                let Some(state) = state else {
                    return Ok(Claim::Ended);
                };
                let refused = if TERMINAL.contains(&state.as_str()) {
                    Claim::Ended
                } else if starting {
                    Claim::Busy
                } else {
                    insert(&tx, &row)?;
                    tx.commit()?;
                    // Dropping the database reply must undo this claim too.
                    // The store worker is outside Tokio, so retain the
                    // caller's runtime for cleanup there.
                    return Ok(Claim::Taken(Box::new(StartGuard {
                        state: app_state,
                        runtime,
                        row,
                        minted,
                        session: None,
                        armed: true,
                    })));
                };
                insert(&tx, &row)?;
                tx.execute(
                    "UPDATE task_attempts SET ended_ms = ?3, end_reason = ?4, end_requested = ?5 \
                     WHERE task_id = ?1 AND n = ?2",
                    params![row.task_id, row.n, now_ms() as i64, START_FAILED, SETTLED],
                )?;
                tx.commit()?;
                Ok(refused)
            })
            .await?)
    }

    /// Whether starting attempt `row` still stands: not ended, still
    /// starting, its task open.
    async fn still_starting(&self, row: &AttemptRow) -> bool {
        let Ok(db) = self.sql() else {
            return false;
        };
        let (task, n) = (row.task_id.clone(), row.n);
        db.call(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_attempts a JOIN tasks t ON t.id = a.task_id \
                 WHERE a.task_id = ?1 AND a.n = ?2 AND a.ended_ms IS NULL \
                 AND a.end_requested = ?3 AND t.state NOT IN ('done', 'failed', 'cancelled'))",
                params![task, n, STARTING],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap_or(false)
    }

    /// Starting attempt `row` got its first prompt: it is an attempt now,
    /// if it still stands. Whether it does.
    async fn started(&self, row: &AttemptRow) -> bool {
        let Ok(db) = self.sql() else {
            return false;
        };
        let (task, n) = (row.task_id.clone(), row.n);
        db.call(move |c| {
            Ok(c.execute(
                "UPDATE task_attempts SET end_requested = NULL \
                 WHERE task_id = ?1 AND n = ?2 AND ended_ms IS NULL AND end_requested = ?3 \
                 AND EXISTS(SELECT 1 FROM tasks WHERE id = ?1 \
                   AND state NOT IN ('done', 'failed', 'cancelled'))",
                params![task, n, STARTING],
            )? == 1)
        })
        .await
        .unwrap_or(false)
    }

    /// Fail starting attempt `row`: the attempt ended as a failed start
    /// (its number spent, not shown) and its credential revoked when the
    /// caller minted one -- first, so a caller that gives up during the
    /// rest still frees the task -- then its session, if it got one,
    /// stopped and deleted. Safe to repeat.
    async fn undo_start(
        &self,
        state: &AppState,
        row: &AttemptRow,
        session: Option<&AgentSessionId>,
        minted: bool,
    ) {
        self.write_quietly(
            "UPDATE task_attempts SET ended_ms = COALESCE(ended_ms, ?3), end_reason = ?4, \
             end_requested = ?5 WHERE task_id = ?1 AND n = ?2",
            vec![
                row.task_id.clone(),
                row.n.to_string(),
                now_ms().to_string(),
                START_FAILED.to_owned(),
                SETTLED.to_owned(),
            ],
        )
        .await;
        if minted {
            revoke(state, &row.task_id, row.n).await;
        }
        if let Some(asid) = session {
            if let Some(manager) = state.agent_runtime.manager_for_agent(&row.agent).await {
                let limit = call_limit();
                let _ = tokio::time::timeout(limit, manager.prompts().interrupt(asid)).await;
                let _ = tokio::time::timeout(limit, manager.agent().delete_session(&asid.0)).await;
            }
        }
    }

    /// Point the notices told to session `from` (any agent's) at `to`.
    pub(crate) async fn retarget_session_notices(&self, from: &str, to: &NoticeTarget) {
        let Ok(to) = serde_json::to_string(to) else {
            return;
        };
        self.write_quietly(
            "UPDATE task_notices SET target = ?2 \
             WHERE json_extract(target, '$.kind') = 'session' \
             AND json_extract(target, '$.asid') = ?1",
            vec![from.to_owned(), to],
        )
        .await;
    }

    /// The number the next attempt at `task` takes, for its credential to
    /// be minted for: one past every number used, a failed start's
    /// included. The session already working on a task with no attempt
    /// recorded is recorded first, as attempt 1, so the number stands.
    pub(crate) async fn next_attempt_number(&self, task: &TaskId) -> Result<u32, TaskError> {
        if let Some(stored) = self.store.get(task).await? {
            if !stored.state.is_terminal() {
                self.ensure_first_attempt(&stored).await;
            }
        }
        let task = task.0.clone();
        Ok(self
            .sql()?
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT COALESCE(MAX(n), 0) + 1 FROM task_attempts WHERE task_id = ?1",
                    [task],
                    |r| r.get(0),
                )?)
            })
            .await?)
    }

    async fn insert_attempt(&self, row: &AttemptRow) -> Result<(), TaskError> {
        let row = row.clone();
        self.sql()?
            .call(move |c| {
                insert(c, &row)?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Set live attempt `row`'s mark to `mark`, if it still holds the mark
    /// `row` was read with (nothing written since replaces). Whether it did.
    async fn set_mark(&self, row: &AttemptRow, mark: Option<&str>) -> Result<bool, TaskError> {
        self.set_mark_asked(row, mark, None).await
    }

    /// [`Self::set_mark`], recording an end's first ask at `asked_ms`.
    async fn set_mark_asked(
        &self,
        row: &AttemptRow,
        mark: Option<&str>,
        asked_ms: Option<u64>,
    ) -> Result<bool, TaskError> {
        let (task, n, was, mark) = (
            row.task_id.clone(),
            row.n,
            row.end_requested.clone(),
            mark.map(str::to_owned),
        );
        let asked_ms = asked_ms.map(|ms| ms as i64);
        Ok(self
            .sql()?
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE task_attempts SET end_requested = ?3, \
                       end_asked_ms = COALESCE(?5, end_asked_ms) \
                     WHERE task_id = ?1 AND n = ?2 AND ended_ms IS NULL AND end_requested IS ?4",
                    params![task, n, mark, was, asked_ms],
                )? == 1)
            })
            .await?)
    }

    async fn set_mark_quietly(&self, row: &AttemptRow, mark: Option<&str>) {
        if let Err(error) = self.set_mark(row, mark).await {
            tracing::warn!(task = %row.task_id, %error, "an attempt's mark was not written");
        }
    }

    /// Run one statement; a failure is logged.
    async fn write_quietly(&self, statement: &'static str, args: Vec<String>) {
        let Ok(db) = self.sql() else {
            return;
        };
        let written = db
            .call(move |c| {
                c.execute(statement, rusqlite::params_from_iter(args))?;
                Ok(())
            })
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "attempt bookkeeping was not written");
        }
    }

    /// End attempt `row` as `end`, once: the first to end it revokes its
    /// credential and, given the run, tells the kernel. Whether this ended it.
    async fn end_attempt(
        &self,
        state: &AppState,
        run: Option<&str>,
        row: &AttemptRow,
        end: &AttemptEnd,
    ) -> bool {
        self.end_attempt_as(state, run, row, end, None, false).await
    }

    /// [`Self::end_attempt`], leaving `mark` on the ended row; with
    /// `as_asked`, only while the row still has the mark it was read with.
    async fn end_attempt_as(
        &self,
        state: &AppState,
        run: Option<&str>,
        row: &AttemptRow,
        end: &AttemptEnd,
        mark: Option<&str>,
        as_asked: bool,
    ) -> bool {
        let Ok(db) = self.sql() else {
            return false;
        };
        let (task, n, reason) = (row.task_id.clone(), row.n, end_reason(end));
        let mark = mark.map(str::to_owned);
        let asked = row.end_requested.clone();
        let ended = db
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE task_attempts SET ended_ms = ?3, end_reason = ?4, end_requested = ?5 \
                     WHERE task_id = ?1 AND n = ?2 AND ended_ms IS NULL \
                       AND (NOT ?6 OR end_requested IS ?7)",
                    params![task, n, now_ms() as i64, reason, mark, as_asked, asked],
                )?)
            })
            .await;
        match ended {
            Ok(1) => {}
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(task = %row.task_id, %error, "an attempt's end was not recorded");
                return false;
            }
        }
        revoke(state, &row.task_id, row.n).await;
        if let Some(run) = run {
            crate::orchestration::kernel::submit_later(
                state,
                run,
                Input::AttemptEnded {
                    task_id: row.task_id.clone(),
                    n: row.n,
                    end: end.clone(),
                },
            );
        }
        true
    }

    /// Give claimed attempt `row` its session and bind the task to it, in
    /// one transaction, if the task is still open and the claim still
    /// stands. The attempt is starting until its first prompt was taken.
    /// The task keeps its state: a rebind is no move.
    async fn rebind(&self, row: &AttemptRow, binding: &TaskBinding) -> Result<(), TaskError> {
        let binding =
            serde_json::to_string(binding).map_err(|error| TaskError::Store(error.into()))?;
        let row = row.clone();
        let bound = self
            .sql()?
            .call(move |c| {
                let tx = c.transaction()?;
                let claimed = tx.execute(
                    "UPDATE task_attempts SET agent = ?3, asid = ?4, end_requested = ?5 \
                     WHERE task_id = ?1 AND n = ?2 AND asid IS NULL AND ended_ms IS NULL",
                    params![row.task_id, row.n, row.agent, row.asid, STARTING],
                )?;
                if claimed != 1 {
                    return Ok(false);
                }
                let seq: i64 = tx.query_row(
                    "UPDATE tasks_seq SET value = value + 1 RETURNING value",
                    [],
                    |r| r.get(0),
                )?;
                let open = tx.execute(
                    "UPDATE tasks SET binding = ?2, updated_ms = ?3, seq = ?4 \
                     WHERE id = ?1 AND state NOT IN ('done', 'failed', 'cancelled')",
                    params![row.task_id, binding, now_ms() as i64, seq],
                )?;
                if open != 1 {
                    return Ok(false);
                }
                tx.commit()?;
                Ok(true)
            })
            .await?;
        if !bound {
            return Err(TaskError::InvalidRequest(
                "the task ended while its new attempt opened".into(),
            ));
        }
        Ok(())
    }
}

/// The end of a task's last attempt, for the kernel to be told.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EndedAttempt {
    pub run_id: String,
    pub task_id: String,
    pub n: u32,
    pub end: AttemptEnd,
}

/// How claiming an attempt's number went.
enum Claim {
    Taken(Box<StartGuard>),
    /// The number is not past every number used: another caller's, or old.
    Used,
    /// The task has ended (or is gone); the number is spent.
    Ended,
    /// Another attempt is starting; the number is spent.
    Busy,
}

/// How an attempt's session stopped, as [`TaskService::on_session_end`] is asked.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SessionEnd<'a> {
    Failed(Option<&'a AgentErrorInfo>),
    /// `by_follower`: seen by the follower as it happened, rather than by a
    /// waiter, which may be handed one replayed from before the last turn.
    Interrupted {
        by_follower: bool,
    },
}

/// A start in flight: dropped before it is disarmed (its caller gave up on
/// it), it fails the start in the background.
struct StartGuard {
    state: AppState,
    runtime: tokio::runtime::Handle,
    row: AttemptRow,
    minted: bool,
    session: Option<AgentSessionId>,
    armed: bool,
}

impl StartGuard {
    /// Fail the start now, with `error`.
    /// Dropped before the clean-up is done, the guard does it again in the
    /// background.
    async fn fail(mut self, error: TaskError) -> Result<AttemptRow, TaskError> {
        self.state
            .tasks
            .undo_start(&self.state, &self.row, self.session.as_ref(), self.minted)
            .await;
        self.armed = false;
        Err(error)
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (state, row, session, minted) = (
            self.state.clone(),
            self.row.clone(),
            self.session.take(),
            self.minted,
        );
        self.runtime.spawn(async move {
            state
                .tasks
                .undo_start(&state, &row, session.as_ref(), minted)
                .await;
        });
    }
}

/// Where a run's delegation sits: the run, and the role its session plays.
#[derive(Clone, Debug)]
pub(crate) struct RunSeat {
    pub run_id: String,
    pub role: Role,
}

impl TaskService {
    /// Seat new task `task` in run `seat`: file it under the run, and, for a
    /// new session of an agent that can give one session its own
    /// credential (`scoped`), claim its attempt 1 (no session yet) and mint
    /// that attempt's run credential. `existing`: a person's session the run
    /// takes over, which gets no credential now (its next load gives it one).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn seat_first_attempt(
        &self,
        state: &AppState,
        task: &Task,
        seat: &RunSeat,
        agent: &str,
        scoped: bool,
        spec: &AttemptSpec,
        existing: Option<&str>,
    ) -> Result<Option<RunCredential>, TaskError> {
        if self.run_of(&task.id).await?.as_deref() != Some(seat.run_id.as_str()) {
            self.assign_run(&task.id, &seat.run_id).await?;
        }
        // Read after the filing: a Stop that read the run's tasks before
        // this one was filed had already ended the run, so the run's end is
        // seen here. A run whose state cannot be told takes nothing either.
        let run_id = seat.run_id.clone();
        let live = self
            .sql()?
            .call(move |c| {
                Ok(crate::mcp::run_tokens::run_liveness(c, &run_id)
                    == crate::mcp::run_tokens::Liveness::Live)
            })
            .await?;
        if !live {
            return Err(TaskError::RunClosed);
        }
        if existing.is_some() || !scoped {
            return Ok(None);
        }
        let row = AttemptRow {
            task_id: task.id.0.clone(),
            n: 1,
            agent: agent.to_owned(),
            model: trimmed(spec.model.as_deref()),
            variant: trimmed(spec.variant.as_deref()),
            machine: None,
            asid: None,
            cwd: spec.cwd.clone(),
            started_ms: now_ms(),
            ended_ms: None,
            end_reason: None,
            end_requested: None,
        };
        let db = self.sql()?;
        db.call(move |c| {
            c.execute(
                &format!(
                    "INSERT INTO task_attempts({ATTEMPT_COLUMNS}) \
                     VALUES(?1, 1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, NULL, NULL, NULL)"
                ),
                params![
                    row.task_id,
                    row.agent,
                    row.model,
                    row.variant,
                    row.cwd,
                    row.started_ms as i64
                ],
            )?;
            Ok(())
        })
        .await?;
        mint_run_credential(state, &task.id, 1, seat.role, agent)
            .await
            .map(Some)
    }

    /// Session `asid` of `agent` opened for seated task `task`: its attempt 1
    /// names it, and the run records it before its first prompt, with
    /// `minted`, or, for a person's session of an agent that can be given a
    /// credential of its own (`scoped`), without a token.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn seat_session(
        &self,
        state: &AppState,
        task: &TaskId,
        seat: &RunSeat,
        agent: &str,
        scoped: bool,
        asid: &str,
        minted: Option<&RunCredential>,
    ) -> Result<(), TaskError> {
        let (task_key, session) = (task.0.clone(), asid.to_owned());
        self.sql()?
            .call(move |c| {
                c.execute(
                    "UPDATE task_attempts SET asid = ?2 WHERE task_id = ?1 AND n = 1 \
                     AND asid IS NULL",
                    params![task_key, session],
                )?;
                Ok(())
            })
            .await?;
        let refused =
            || TaskError::InvalidRequest("the run session's credential was refused".into());
        match minted {
            Some(minted) => minted.record(state, asid).await,
            None if !scoped => Ok(()),
            None => {
                let binding = crate::mcp::tokens::TokenBinding::Run {
                    run_id: seat.run_id.clone(),
                    task_id: task.0.clone(),
                    attempt: 1,
                    role: crate::mcp::run_tokens::role_text(seat.role),
                    agent_id: agent.to_owned(),
                };
                crate::mcp::run_tokens::record(state, asid, &binding, None)
                    .await
                    .map_err(|_| refused())
            }
        }
    }

    /// A seated delegation failed: its attempt 1 ends as a failed start and
    /// its credential is revoked.
    pub(crate) async fn unseat(&self, state: &AppState, task: &TaskId) {
        self.write_quietly(
            "UPDATE task_attempts SET ended_ms = COALESCE(ended_ms, ?3), \
             end_reason = COALESCE(end_reason, ?4), end_requested = ?5 \
             WHERE task_id = ?1 AND n = ?2",
            vec![
                task.0.clone(),
                "1".to_owned(),
                now_ms().to_string(),
                START_FAILED.to_owned(),
                SETTLED.to_owned(),
            ],
        )
        .await;
        revoke(state, &task.0, 1).await;
    }
}

/// [`TaskService::attempt_ended`], read inside `c`: the credential layer
/// asks the same question in its own transactions.
pub(crate) fn attempt_ended_in(
    c: &rusqlite::Connection,
    task: &str,
    n: u32,
) -> rusqlite::Result<bool> {
    let live: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_attempts WHERE task_id = ?1 AND n = ?2 \
         AND ended_ms IS NULL)",
        params![task, n],
        |row| row.get(0),
    )?;
    Ok(!live)
}

/// A run credential minted for one attempt: the MCP server entry its
/// session is opened with, and what [`Self::record`] needs. No `Debug`: the
/// entry carries the token.
pub(crate) struct RunCredential {
    pub servers: Value,
    binding: crate::mcp::tokens::TokenBinding,
    token_id: String,
}

impl RunCredential {
    /// Record that session `asid` holds this credential: before its first
    /// prompt.
    pub(crate) async fn record(&self, state: &AppState, asid: &str) -> Result<(), TaskError> {
        crate::mcp::run_tokens::record(state, asid, &self.binding, Some(&self.token_id))
            .await
            .map_err(|_| {
                TaskError::InvalidRequest("the run session's credential was refused".into())
            })
    }
}

/// Mint attempt `n` of `task` its run credential as `role`, for the run the
/// task is filed under (refused when it is filed under none). `agent` is
/// the provider kind the session runs.
pub(crate) async fn mint_run_credential(
    state: &AppState,
    task: &TaskId,
    n: u32,
    role: Role,
    agent: &str,
) -> Result<RunCredential, TaskError> {
    let run = state
        .tasks
        .run_of(task)
        .await?
        .ok_or_else(|| TaskError::InvalidRequest("the task is filed under no run".into()))?;
    let (issued, servers) = crate::mcp::run_tokens::mint(state, &run, &task.0, n, role, agent)
        .await
        .map_err(|_| {
            TaskError::InvalidRequest("the run is not live or the attempt has ended".into())
        })?;
    Ok(RunCredential {
        servers,
        binding: issued.session.binding,
        token_id: issued.session.token_id,
    })
}

/// The credential a new session gets.
#[derive(Clone, Copy)]
pub(crate) enum SessionCredential<'a> {
    /// The shared agent credential.
    Shared,
    /// A token of the task's own (work another computer handed here).
    Task,
    /// The MCP servers of an attempt's own credential.
    Run(&'a Value),
}

impl std::fmt::Debug for SessionCredential<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Shared => "Shared",
            Self::Task => "Task",
            Self::Run(_) => "Run(<redacted>)",
        })
    }
}

/// What [`TaskService::open_session`] opens.
pub(crate) struct Opening<'a> {
    /// A person's session that takes the task over, instead of a new one.
    pub existing: Option<AgentSessionInfo>,
    pub cwd: Option<&'a str>,
    pub model: Option<&'a ModelRef>,
    pub mode: Option<&'a str>,
    pub auto_approve: bool,
    pub credential: SessionCredential<'a>,
    pub extra_instruction: Option<&'a str>,
}

/// The session [`TaskService::open_session`] opened.
pub(crate) struct Opened {
    pub asid: AgentSessionId,
    pub binding: TaskBinding,
    /// The session's own title, unless it is a placeholder.
    pub session_title: Option<String>,
    /// Why the task's instruction did not reach the session, if it did not.
    pub unannounced: Option<String>,
    /// The sentence the first prompt ends with, if any.
    pub prompt_sentence: Option<String>,
}

const SOURCE: &str = "task_attempts";

// `end_requested` of a live attempt: what the gateway asked of its session.
/// A freeze asked to suspend it; its interrupt not seen yet.
const SUSPEND: &str = "suspend";
/// The freeze's interrupt was seen: suspended until a turn runs again.
const SUSPENDED: &str = "suspended";
/// A turn was sent while a freeze's interrupt was not seen yet: that
/// interrupt (or the abort it causes) is still to come.
const RESUMED_PENDING: &str = "resumed_pending";
/// A turn was sent after a freeze or takeover request; not seen running yet.
const RESUMED: &str = "resumed";
/// A new attempt bound to its session, its first prompt not taken yet.
const STARTING: &str = "starting";
// Otherwise it holds the `AttemptEnd` asked for, as JSON.

// `end_requested` of an ended attempt: NULL while the end keeps its task
// open (the task waits for its next attempt); else one of these.
/// A turn ran in its session after it ended: that session is no longer
/// the gateway's to answer for.
const RAN_AGAIN: &str = "ran_again";
/// Its session is still to be stopped -- taken over without the stop
/// confirmed, or a late message began a turn in it: the sweep stops it
/// again. Its task waits as for a plain end.
const UNSTOPPED: &str = "unstopped";
/// It ended with its task; its credential is still to be revoked.
const REVOKE: &str = "revoke";
/// It ended with its task; its credential was revoked.
const SETTLED: &str = "settled";

/// `end_reason` of a start that failed: the number is spent, but it is no
/// attempt, and none is shown.
const START_FAILED: &str = "start_failed";

/// How long one agent call of a starting attempt may take.
const CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
/// How long a freeze, end or resume asked of a session that is gone waits
/// before the sweep takes its stop as seen; and how long after its end a
/// session marked to be stopped, whose stop the agent confirms, keeps
/// being stopped.
const MARK_LIMIT_MS: u64 = 10 * 60_000;
/// How long an end asked of a running turn, whose interrupt the agent
/// took, waits for the turn's stop before it is made anyway.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// The sweep's limit on each agent call: it runs in the driver's pass.
const SWEEP_CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// When the sweep first saw each condition it waits out, per attempt.
static SWEEP_SEEN: std::sync::LazyLock<std::sync::Mutex<SweepSeen>> =
    std::sync::LazyLock::new(Default::default);
/// Since when (ms), per attempt (task, n) and condition.
type SweepSeen = std::collections::HashMap<(String, u32, String), u64>;

fn sweep_seen() -> std::sync::MutexGuard<'static, SweepSeen> {
    SWEEP_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How often, and how many times, restart repairs waiting for an agent to
/// attach are tried again.
const RESTART_RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
const RESTART_RETRIES: usize = 60;

/// The longest failure reason kept in a request.
const MAX_REASON_CHARS: usize = 500;

const TERMINAL: [&str; 3] = ["done", "failed", "cancelled"];

const ATTEMPT_COLUMNS: &str = "task_id, n, agent, model, variant, machine, asid, cwd, started_ms, \
                               ended_ms, end_reason, end_requested";

fn attempt_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AttemptRow> {
    Ok(AttemptRow {
        task_id: row.get(0)?,
        n: row.get(1)?,
        agent: row.get(2)?,
        model: row.get(3)?,
        variant: row.get(4)?,
        machine: row.get(5)?,
        asid: row.get(6)?,
        cwd: row.get(7)?,
        started_ms: row.get::<_, i64>(8)? as u64,
        ended_ms: row.get::<_, Option<i64>>(9)?.map(|at| at as u64),
        end_reason: row.get(10)?,
        end_requested: row.get(11)?,
    })
}

fn insert(c: &rusqlite::Connection, row: &AttemptRow) -> rusqlite::Result<usize> {
    c.execute(
        &format!(
            "INSERT INTO task_attempts({ATTEMPT_COLUMNS}) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, NULL)"
        ),
        params![
            row.task_id,
            row.n,
            row.agent,
            row.model,
            row.variant,
            row.machine,
            row.asid,
            row.cwd,
            row.started_ms as i64,
        ],
    )
}

/// What the gateway asked of a live attempt's session. A mark that cannot
/// be read is none: the session's stop is then a person's, and cancels.
enum Mark {
    None,
    Starting,
    Suspend,
    Suspended,
    ResumedPending,
    Resumed,
    End(AttemptEnd),
}

impl Mark {
    fn of(row: &AttemptRow) -> Self {
        match row.end_requested.as_deref() {
            None => Self::None,
            Some(STARTING) => Self::Starting,
            Some(SUSPEND) => Self::Suspend,
            Some(SUSPENDED) => Self::Suspended,
            Some(RESUMED_PENDING) => Self::ResumedPending,
            Some(RESUMED) => Self::Resumed,
            Some(end) => serde_json::from_str(end).map_or(Self::None, Self::End),
        }
    }
}

/// `end` as a request keeps it, its reason bounded.
fn mark_text(end: &AttemptEnd) -> Result<String, TaskError> {
    let end = match end {
        AttemptEnd::Failed { reason } => AttemptEnd::Failed {
            reason: reason.chars().take(MAX_REASON_CHARS).collect(),
        },
        other => other.clone(),
    };
    serde_json::to_string(&end).map_err(|error| TaskError::Store(error.into()))
}

/// `end`'s kind, as `end_reason` keeps it.
fn end_reason(end: &AttemptEnd) -> &'static str {
    match end {
        AttemptEnd::Completed => "completed",
        AttemptEnd::Quota { .. } => "quota",
        AttemptEnd::Failed { .. } => "failed",
        AttemptEnd::TakenOver => "taken_over",
        AttemptEnd::Interrupted => "interrupted",
    }
}

/// A session failure that is quota or capacity, by the agent's own error:
/// HTTP 429, or its name or message. Never what the agent printed.
fn quota(error: &AgentErrorInfo) -> Option<AttemptEnd> {
    let quota = error.status == Some(429)
        || crate::orchestration::is_quota_or_capacity_error(&error.name)
        || crate::orchestration::is_quota_or_capacity_error(&error.message);
    quota.then(|| AttemptEnd::Quota {
        resets_at_ms: error
            .retry_after_ms
            .map(|after| now_ms().saturating_add(after)),
    })
}

/// The end an ended attempt's row records, as the kernel is told it (a
/// reason or reset time it carried is not kept).
fn end_of(row: &AttemptRow) -> AttemptEnd {
    match row.end_reason.as_deref() {
        Some("completed") => AttemptEnd::Completed,
        Some("quota") => AttemptEnd::Quota { resets_at_ms: None },
        Some("taken_over") => AttemptEnd::TakenOver,
        Some("interrupted") => AttemptEnd::Interrupted,
        _ => AttemptEnd::Failed {
            reason: "the attempt ended before the gateway restarted".into(),
        },
    }
}

/// Whether ended attempt `row` keeps its task waiting for the next one.
fn keeps_open(row: &AttemptRow) -> bool {
    matches!(row.end_requested.as_deref(), None | Some(UNSTOPPED))
}

/// Whether `row` is a start that failed: no attempt.
fn failed_start(row: &AttemptRow) -> bool {
    row.end_reason.as_deref() == Some(START_FAILED)
}

/// How long one agent call of a starting attempt may take now.
fn call_limit() -> std::time::Duration {
    ATTEMPT_CALL_LIMIT
        .try_with(|limit| *limit)
        .unwrap_or(CALL_LIMIT)
}

/// `call`, given up after `limit`.
async fn bounded<T, E: Into<TaskError>>(
    limit: std::time::Duration,
    call: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, TaskError> {
    match tokio::time::timeout(limit, call).await {
        Ok(answer) => answer.map_err(Into::into),
        Err(_) => Err(TaskError::Backend(
            "the agent did not answer in time".into(),
        )),
    }
}

/// The task between attempts: still `Working`.
fn between(row: &AttemptRow, what: &str) -> TaskChange {
    TaskChange {
        to: TaskState::Working,
        source: SOURCE.into(),
        note: Some(format!("attempt {} {what}", row.n)),
        ..TaskChange::default()
    }
}

fn trimmed(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Whether `agent` says it has no session `asid` any more.
async fn session_gone(state: &AppState, agent: &str, asid: &str) -> bool {
    let Some(manager) = state.agent_runtime.manager_for_agent(agent).await else {
        return false;
    };
    match manager.sessions().get_session(asid).await {
        Ok(_) => false,
        Err(error) => super::driver::session_gone(&error),
    }
}

/// A new attempt that did not start: its credential, if the caller minted
/// one, goes again.
async fn revoke(state: &AppState, task: &str, n: u32) {
    if let Err(error) = crate::mcp::run_tokens::revoke_attempt(state, task, n).await {
        tracing::warn!(task, attempt = n, %error, "an attempt's credential was not revoked");
    }
}

/// What an interrupt came to.
enum Stop {
    /// The agent took it; the turn may still be unwinding.
    Taken,
    /// Nothing was running.
    Idle,
    /// The session is gone (confirmed by a read).
    Gone,
    /// The agent refused it.
    Refused(TaskError),
    /// A failure on the way, or a "gone" whose confirming read failed.
    Unsure(TaskError),
    /// No answer in time.
    Slow,
}

/// Interrupt session `asid`, each call bounded by `limit`.
async fn stop(manager: &AgentManager, asid: &str, limit: std::time::Duration) -> Stop {
    let session = AgentSessionId(asid.to_owned());
    match tokio::time::timeout(limit, manager.prompts().interrupt(&session)).await {
        Ok(Ok(())) => Stop::Taken,
        Ok(Err(AgentError::NothingToInterrupt(_))) => Stop::Idle,
        Ok(Err(error)) if super::driver::session_gone(&error) => {
            match probe(limit, manager.sessions().get_session(asid)).await {
                Probe::Gone => Stop::Gone,
                // The interrupt reached nothing running (an ACP session the
                // adapter no longer holds still reads).
                Probe::Answered(_) => Stop::Idle,
                Probe::Slow => Stop::Slow,
                Probe::Failed => Stop::Unsure(error.into()),
            }
        }
        Ok(Err(error)) if refusal(&error) => Stop::Refused(error.into()),
        Ok(Err(error)) => Stop::Unsure(error.into()),
        Err(_) => Stop::Slow,
    }
}

/// Whether `error` says the request will never work: a 400, 405 or 501.
/// Any other status (401, 403, 408, 409, 425, 429, a 5xx), one that cannot
/// be read, or none keeps the request: it may work later.
fn refusal(error: &AgentError) -> bool {
    matches!(status_of(error), Some(400 | 405 | 501))
}

/// The HTTP status `error` stands for: the one its kind is answered with,
/// or, for an adapter that gives only text, the one its text starts with
/// ("HTTP 400 ...").
fn status_of(error: &AgentError) -> Option<u16> {
    match error {
        AgentError::InvalidRequest(_) => Some(400),
        AgentError::Unsupported(_) => Some(501),
        AgentError::TerminalInteraction(_) | AgentError::OpenRequired(_) => Some(409),
        AgentError::RequestFailed(message) => {
            let rest = message.strip_prefix("HTTP ")?;
            let digits = rest.get(..3)?;
            let exact = digits.bytes().all(|b| b.is_ascii_digit())
                && !rest[3..].starts_with(|c: char| c.is_ascii_digit());
            exact.then(|| digits.parse().ok()).flatten()
        }
        _ => None,
    }
}

/// How many times `interrupt_attempt` carries on after losing its mark to
/// a concurrent request before it answers "try again".
const MAX_LOST_MARKS: u32 = 4;

/// How long an answered end waits for a running turn's stop now.
fn stop_wait() -> std::time::Duration {
    STOP_WAIT_LIMIT.try_with(|wait| *wait).unwrap_or(STOP_WAIT)
}

/// What an agent call the sweep made came to.
enum Probe<T> {
    Answered(T),
    /// The agent has no such session.
    Gone,
    /// It did not answer in time.
    Slow,
    Failed,
}

async fn probe<T>(
    limit: std::time::Duration,
    call: impl std::future::Future<Output = Result<T, AgentError>>,
) -> Probe<T> {
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(answer)) => Probe::Answered(answer),
        Ok(Err(error)) if super::driver::session_gone(&error) => Probe::Gone,
        Ok(Err(_)) => Probe::Failed,
        Err(_) => Probe::Slow,
    }
}

/// Interrupt `row`'s session, bounded. Whether the agent confirmed it.
async fn interrupt_quietly(state: &AppState, row: &AttemptRow) -> bool {
    let Some(asid) = row.asid.clone() else {
        return true;
    };
    let Some(manager) = state.agent_runtime.manager_for_agent(&row.agent).await else {
        return false;
    };
    match bounded(
        call_limit(),
        manager.prompts().interrupt(&AgentSessionId(asid)),
    )
    .await
    {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(task = %row.task_id, %error, "an attempt's session was not interrupted");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::domain::{
        PrincipalKind, Task, TaskBinding, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
    };
    use super::*;
    use crate::{test_device, test_state};

    async fn insert(state: &AppState, parent: Option<TaskId>) -> TaskId {
        let task = Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "bounded work".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            created_ms: 1,
            updated_ms: 1,
            seq: 0,
            parent,
            origin: TaskOrigin::Device,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: vec![],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        state.tasks.store.insert(&task).await.unwrap().id
    }

    #[tokio::test]
    async fn a_child_inherits_its_parents_run() {
        let state = test_state("admin", vec![test_device("owner", "token")]);
        let root = insert(&state, None).await;
        state.tasks.assign_run(&root, "run-1").await.unwrap();

        let child = insert(&state, Some(root.clone())).await;
        let grandchild = insert(&state, Some(child.clone())).await;
        let stranger = insert(&state, None).await;

        assert_eq!(
            state.tasks.run_of(&child).await.unwrap().as_deref(),
            Some("run-1")
        );
        assert_eq!(
            state.tasks.run_of(&grandchild).await.unwrap().as_deref(),
            Some("run-1")
        );
        assert_eq!(state.tasks.run_of(&stranger).await.unwrap(), None);
        let ids: Vec<String> = state
            .tasks
            .tasks_of_run("run-1")
            .await
            .unwrap()
            .into_iter()
            .map(|task| task.task_id)
            .collect();
        assert_eq!(ids, vec![root.0, child.0, grandchild.0]);
    }
}

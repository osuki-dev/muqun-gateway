//! What the task layer tells the kernel about a run's tasks: each task's
//! announcement (`ItemCreated`) and each turn's start and end
//! (`TaskSettled`), and the Lead hearing a Bot's result (`Heard`).
//!
//! One path tells a run of its tasks' changes, in their order: the listener,
//! from each change's own snapshot; the effects and the wait hook wait for
//! it (`feed`), and a change the run was told of is never followed by an
//! earlier one. Sending an input again is harmless (`decide` takes a turn
//! end once per turn identity and an item once), and a pass over a run
//! (`derive`) recovers the announcements and turns a crash or a lagging
//! listener lost. An attempt's end (`AttemptEnded`) is the ledger's to send
//! and is not derived here.
use std::collections::HashSet;
use std::time::Duration;

use super::types::{Input, ItemStatus, Role};
use crate::orchestration::{store, ReviewerSpec, Run};
use crate::tasks::domain::{
    PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
};
use crate::tasks::service::TaskView;
use crate::AppState;

/// How often every unfinished run is derived again from its tasks.
const DERIVE_EVERY: Duration = Duration::from_secs(30);

/// A task state as `TaskSettled.state` names it.
pub(crate) fn state_name(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Dispatching => "dispatching",
        TaskState::Working => "working",
        TaskState::Waiting => "waiting",
        TaskState::IdleUnconfirmed => "idle_unconfirmed",
        TaskState::Done => "done",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
    }
}

fn is_turn_end(state: TaskState) -> bool {
    !matches!(
        state,
        TaskState::Queued | TaskState::Dispatching | TaskState::Working
    )
}

/// The identity of the turn `task` is in, or last ended:
/// `{attempt}.{reopens}.{resumes}`. The same for a turn's start and its end
/// (a wait for the person inside a turn keeps it), different for the next
/// turn: a new attempt, a reopen of an ended task, or a turn after an idle
/// end. Read from the store alone, so it is the same after a restart.
///
/// Taken as of `task`'s change (`task.seq`), so a state is never named
/// with a later attempt's identity: the attempt is the one whose session
/// the task is bound to, else the latest one started by that change.
pub(crate) async fn turn_of(state: &AppState, task: &Task) -> Option<String> {
    let rows = state.tasks.attempts(&task.id).await.ok()?;
    let bound = match &task.binding {
        TaskBinding::AgentSession { asid, .. } => rows
            .iter()
            .find(|row| row.asid.as_deref() == Some(asid.as_str())),
        _ => None,
    };
    let attempt = match bound {
        Some(row) => row.n,
        None => rows
            .iter()
            .filter(|row| row.started_ms <= task.updated_ms)
            .map(|row| row.n)
            .max()
            .unwrap_or(0),
    };
    let events = state.tasks.events_of(&task.id).await.ok()?;
    let resumes = events
        .iter()
        .filter(|event| event.seq <= task.seq)
        .filter(|event| event.from == Some(TaskState::IdleUnconfirmed) && !is_turn_end(event.to))
        .count();
    Some(format!("{attempt}.{}.{resumes}", task.reopen_count))
}

/// What task `task` is to its run `run`: `None` for a task the kernel does
/// not follow (a command the Lead ran, which it reads itself). A task under
/// an action's reference is the gate's only when the kernel opened it (as
/// the run's owner device); anyone else's delegation is a Bot, an author.
pub(super) fn role_of(run: &Run, task: &Task) -> Option<Role> {
    let kernels =
        task.origin == TaskOrigin::Device && task.created_by == super::effects::owner(run);
    if run.task_id.as_deref() == Some(task.id.0.as_str()) {
        return Some(Role::Lead);
    }
    // The start files a Lead under the run before the run names it, and
    // one it replaced at dispatch stays filed: only the Lead the run names
    // is followed.
    if kernels
        && task
            .client_ref
            .as_deref()
            .is_some_and(|r| r.starts_with(&run.task_ref()))
    {
        return None;
    }
    if let Some(key) = task
        .client_ref
        .as_deref()
        .and_then(|r| r.strip_prefix(&super::store::effect_ref(&run.id, "")))
        .filter(|_| kernels)
    {
        return match key.split('/').next() {
            Some("review") => Some(Role::Review),
            Some("verify" | "reverify" | "recheck") => Some(Role::Verify),
            _ => None,
        };
    }
    (task.kind == TaskKind::Delegation).then_some(Role::Bot)
}

/// The agent of `task`'s latest attempt (of a delegation to another
/// computer: the one it asked for there), with the model it really runs:
/// the one the gateway started it with, else the one its session reports.
/// Unknown stays unknown: it is never guessed.
async fn agent_of(state: &AppState, task: &Task, read: &mut ModelRead) -> Option<ReviewerSpec> {
    let rows = state.tasks.attempts(&task.id).await.ok()?;
    let spec = match rows.iter().max_by_key(|row| row.n) {
        Some(row) => {
            let mut spec = ReviewerSpec {
                agent: row.agent.clone(),
                model: row.model.clone(),
                variant: row.variant.clone(),
                machine: row.machine.clone(),
            };
            if spec.model.is_none() {
                spec.model = session_model(state, &row.agent, row.asid.as_deref(), read).await;
            }
            spec
        }
        // A delegation to another computer: what it asked for there.
        None => match &task.binding {
            TaskBinding::Peer {
                agent_id: Some(agent),
                model,
                peer_name,
                ..
            } => ReviewerSpec {
                agent: agent.clone(),
                model: model.clone(),
                variant: None,
                machine: Some(peer_name.clone()),
            },
            _ => return None,
        },
    };
    Some(spec)
}

/// How long the feed asks a session which model it runs.
const SESSION_MODEL_BOUND: Duration = Duration::from_secs(2);

/// How a session's model is read.
enum ModelRead {
    /// What the feed keeps may answer: it only bounds the listener.
    Kept,
    /// Asked again whatever is kept, as the run's gate may start: each
    /// agent once silent in this read is not asked again in it.
    Fresh(HashSet<String>),
}

/// The model session `asid` of `agent` says it runs. No answer within
/// [`SESSION_MODEL_BOUND`] is unknown. For the listener ([`ModelRead::Kept`])
/// an answer is kept for one re-check period, and an agent's silence for one
/// wait for the listener: while it does not answer, its other sessions are
/// not asked either, so the listener waits one bound at most. A fresh read
/// asks past both, so neither ever decides who authored a run's work.
async fn session_model(
    state: &AppState,
    agent: &str,
    asid: Option<&str>,
    read: &mut ModelRead,
) -> Option<String> {
    let asid = asid?;
    let models = &state.orchestration_kernel.inner.session_models;
    let key = format!("{agent}|{asid}");
    match read {
        ModelRead::Fresh(silent) if silent.contains(agent) => return None,
        ModelRead::Fresh(_) => {}
        ModelRead::Kept => {
            let mut kept = models.lock().unwrap_or_else(|e| e.into_inner());
            kept.retain(|kept, (_, at)| {
                at.elapsed()
                    < match kept.contains('|') {
                        true => DERIVE_EVERY,
                        false => CAUGHT_UP_WAIT,
                    }
            });
            if kept.contains_key(agent) {
                return None;
            }
            if let Some((model, _)) = kept.get(&key) {
                return model.clone();
            }
        }
    }
    let manager = state.agent_runtime.manager_for_agent(agent).await?;
    let asked = manager.sessions().get_session(asid);
    let answer = tokio::time::timeout(SESSION_MODEL_BOUND, asked).await;
    let mut kept = models.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() >= MAX_SESSION_MODELS {
        kept.clear();
    }
    match answer {
        Ok(answered) => {
            let model = answered.ok()?.model.map(|model| model.model_id);
            kept.insert(key, (model.clone(), std::time::Instant::now()));
            model
        }
        Err(_) => {
            kept.insert(agent.to_owned(), (None, std::time::Instant::now()));
            if let ModelRead::Fresh(silent) = read {
                silent.insert(agent.to_owned());
            }
            None
        }
    }
}

/// The Lead and Bot items of `run` but `task` whose agent reports a model
/// the run does not have for them yet, read fresh: their announcements
/// again, with the model each session reports now.
async fn authors_read_again(
    state: &AppState,
    run: &Run,
    task: &Task,
    read: &mut ModelRead,
) -> Vec<Input> {
    let mut inputs = Vec::new();
    for item in &run.state.items {
        if !matches!(item.role, Role::Lead | Role::Bot) || item.task_id == task.id.0 {
            continue;
        }
        let Ok(Some(other)) = state.tasks.task(&TaskId(item.task_id.clone())).await else {
            continue;
        };
        let Some(agent) = agent_of(state, &other, read).await else {
            continue;
        };
        let known = item.agent.as_ref().and_then(|had| had.model.as_ref());
        if agent.model.is_none() || agent.model.as_ref() == known {
            continue;
        }
        inputs.push(Input::ItemCreated {
            task_id: item.task_id.clone(),
            role: item.role,
            title: item.title.clone(),
            spec: item.spec.clone(),
            agent: Some(agent),
        });
    }
    inputs
}

/// How many sessions' models the feed keeps.
const MAX_SESSION_MODELS: usize = 1024;

/// Whether the inputs of `task` read the workspace: a review's turn end.
fn reads_workspace(run: &Run, task: &Task) -> bool {
    role_of(run, task) == Some(Role::Review) && is_turn_end(task.state)
}

/// The inputs that tell run `run` where task `task` stands: its
/// announcement, then its current turn. Empty for a task the kernel does
/// not follow, and for a task of another run.
pub(crate) async fn inputs_for(state: &AppState, run: &Run, task: &Task) -> Vec<Input> {
    inputs_read(state, run, task, true).await
}

/// [`inputs_for`]; with `news` unset the change was told to the run
/// already, and who authored the work is not read fresh again: a re-telling
/// uses what is kept.
async fn inputs_read(state: &AppState, run: &Run, task: &Task, news: bool) -> Vec<Input> {
    let Some(role) = role_of(run, task) else {
        return Vec::new();
    };
    // A command of the gate answers through its action, not its settle.
    if role == Role::Verify {
        return Vec::new();
    }
    // Announced with its agent: an author announced without one makes
    // every reviewer of the run not independent, for good. A delegation
    // still being dispatched has its first attempt recorded shortly.
    // A Lead or Bot turn end with no other such turn running may start the
    // gate: who authored the work is read fresh there. An item whose own
    // check is out is not working: the gate may start from that answer.
    let gate_may_start = news
        && matches!(role, Role::Lead | Role::Bot)
        && is_turn_end(task.state)
        && !run.state.items.iter().any(|item| {
            matches!(item.role, Role::Lead | Role::Bot)
                && item.task_id != task.id.0
                && item.status == ItemStatus::Running
                && !run
                    .state
                    .gates
                    .pending
                    .iter()
                    .any(|check| check.item.as_deref() == Some(item.task_id.as_str()))
        });
    let mut read = match gate_may_start {
        true => ModelRead::Fresh(HashSet::new()),
        false => ModelRead::Kept,
    };
    let agent = agent_of(state, task, &mut read).await;
    if agent.is_none() && matches!(task.state, TaskState::Queued | TaskState::Dispatching) {
        return Vec::new();
    }
    let mut inputs = match gate_may_start {
        true => authors_read_again(state, run, task, &mut read).await,
        false => Vec::new(),
    };
    let title = match role {
        Role::Lead => "Lead".to_owned(),
        _ => state.tasks.present(task).await.title,
    };
    // What checks a Bot's work is the run's Lead's to say: a spec on any
    // other task filed under the run is not the run's.
    let delegated_by_lead =
        role == Role::Bot && task.parent.as_ref().map(|p| p.0.as_str()) == run.task_id.as_deref();
    let spec = match delegated_by_lead {
        true => state.tasks.spec_of(&task.id).await.ok().flatten(),
        false => None,
    }
    .unwrap_or_default();
    inputs.push(Input::ItemCreated {
        task_id: task.id.0.clone(),
        role,
        title,
        spec,
        agent,
    });
    let result = if is_turn_end(task.state) {
        state.tasks.result_of(&task.id).await.ok().flatten()
    } else {
        None
    };
    let turn = turn_of(state, task).await;
    // A review's verdict counts for the version it read: the workspace as
    // its turn ended, read once for that end.
    let fingerprint = match role {
        Role::Review if is_turn_end(task.state) => {
            review_read(state, run, task, turn.as_deref()).await
        }
        _ => None,
    };
    inputs.push(Input::TaskSettled {
        task_id: task.id.0.clone(),
        state: state_name(task.state).into(),
        summary: task.summary.clone(),
        result,
        turn,
        fingerprint,
    });
    inputs
}

/// The workspace version review task `task`'s settle (its change
/// `task.seq` in turn `turn`) read: read once, a republish of that same
/// change keeps it. With the turn unknown nothing is kept: read.
pub(crate) async fn review_read(
    state: &AppState,
    run: &Run,
    task: &Task,
    turn: Option<&str>,
) -> Option<String> {
    let Some(turn) = turn else {
        return fingerprint_of(state, run).await;
    };
    let end = format!("{}/{}/{turn}", task.seq, state_name(task.state));
    let reads = &state.orchestration_kernel.inner.review_reads;
    let kept = reads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&task.id.0)
        .filter(|(read, _)| *read == end)
        .map(|(_, fingerprint)| fingerprint.clone());
    if let Some(fingerprint) = kept {
        return fingerprint;
    }
    let fingerprint = fingerprint_of(state, run).await;
    // An unknown version is asked again when the end is told again.
    if fingerprint.is_some() {
        let mut reads = reads.lock().unwrap_or_else(|e| e.into_inner());
        if reads.len() >= MAX_REVIEW_READS {
            reads.clear();
        }
        reads.insert(task.id.0.clone(), (end, fingerprint.clone()));
    }
    fingerprint
}

/// How many review ends the feed keeps the version of.
const MAX_REVIEW_READS: usize = 1024;

/// Where run `run`'s Lead works: the computer (`None` for this one) and
/// the directory there.
pub(crate) struct Workspace {
    pub machine: Option<String>,
    pub cwd: String,
}

/// The workspace of run `run`: where its Lead works now. A Lead with an
/// attempt works on this computer (attempts are only started here); one
/// without is where its task is bound (a task on another computer there);
/// before the run has a Lead, where it was asked to start.
pub(crate) async fn workspace(state: &AppState, run: &Run) -> Workspace {
    let lead = match run.task_id.as_deref() {
        Some(id) => state
            .tasks
            .task(&TaskId(id.to_owned()))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let machine = match &lead {
        None => run.request.machine.clone(),
        Some(lead) => {
            let attempts = state.tasks.attempts(&lead.id).await.unwrap_or_default();
            match &lead.binding {
                TaskBinding::Peer { peer_name, .. } if attempts.is_empty() => {
                    Some(peer_name.clone())
                }
                _ => None,
            }
        }
    }
    .filter(|machine| !crate::orchestration::candidates::is_self_machine(state, Some(machine)));
    let cwd = lead
        .and_then(|lead| lead.cwd)
        .unwrap_or_else(|| run.request.cwd.clone());
    Workspace { machine, cwd }
}

/// The workspace where `item` (`None` = the final Lead gate, `Some(task_id)` =
/// a specific Bot item's own `verify` / `reverify` / `recheck`) executes.
pub(crate) async fn item_workspace(state: &AppState, run: &Run, item: Option<&str>) -> Workspace {
    let lead_place = workspace(state, run).await;
    let Some(item_id) = item.map(str::trim).filter(|s| !s.is_empty()) else {
        return lead_place;
    };
    let Some(task) = state
        .tasks
        .task(&TaskId(item_id.to_owned()))
        .await
        .ok()
        .flatten()
    else {
        return lead_place;
    };
    let attempts = state.tasks.attempts(&task.id).await.unwrap_or_default();
    let latest_attempt = attempts.iter().max_by_key(|row| row.n);
    let machine = latest_attempt
        .and_then(|row| row.machine.clone())
        .or_else(|| match &task.binding {
            TaskBinding::Peer { peer_name, .. } => Some(peer_name.clone()),
            _ => None,
        })
        .filter(|m| !crate::orchestration::candidates::is_self_machine(state, Some(m)));
    let mut cwd = task
        .cwd
        .clone()
        .filter(|c| !c.trim().is_empty())
        .or_else(|| {
            latest_attempt
                .and_then(|row| row.cwd.clone())
                .filter(|c| !c.trim().is_empty())
        });
    if cwd.is_none() {
        if let TaskBinding::AgentSession { agent_id, asid } = &task.binding {
            if let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await {
                cwd = manager
                    .sessions()
                    .get_session(asid)
                    .await
                    .ok()
                    .and_then(|info| info.directory)
                    .filter(|c| !c.trim().is_empty());
            }
        }
    }
    Workspace {
        machine,
        cwd: cwd.unwrap_or(lead_place.cwd),
    }
}

/// The version of run `run`'s workspace now, read where it is; `None`
/// when it cannot be read within
/// [`FINGERPRINT_BOUND`](crate::orchestration::FINGERPRINT_BOUND). A
/// version read on another computer never equals one read here.
pub(crate) async fn fingerprint_of(state: &AppState, run: &Run) -> Option<String> {
    let place = workspace(state, run).await;
    fingerprint_at(state, run, &place).await
}

/// The version of `place` (`(machine, cwd)`) right now.
pub(crate) async fn fingerprint_at(
    state: &AppState,
    run: &Run,
    place: &Workspace,
) -> Option<String> {
    let bound = crate::orchestration::FINGERPRINT_BOUND;
    let Some(ref machine) = place.machine else {
        return fingerprint_within(&place.cwd, bound).await;
    };
    let turn = workspace_turn(&format!("{machine}|{}", place.cwd), bound).await?;
    let host = PeerShell {
        state,
        run,
        machine,
        turn: std::sync::Mutex::new(Some(turn)),
    };
    let read = tokio::time::timeout(
        bound,
        crate::orchestration::scheduling::remote_git::fingerprint(&host, &place.cwd),
    )
    .await
    .ok()
    .flatten()?;
    Some(format!("{machine}|{read}"))
}

/// Runs a check's script on the computer a run's workspace is on, as a
/// command task there filed under the run. A script cut off (its future
/// dropped) is cancelled there, and the workspace is free again only then.
struct PeerShell<'a> {
    state: &'a AppState,
    run: &'a Run,
    machine: &'a str,
    turn: std::sync::Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>,
}

impl crate::orchestration::scheduling::remote_git::ShellHost for PeerShell<'_> {
    fn sh<'a>(
        &'a self,
        cwd: &'a str,
        script: &'a str,
    ) -> futures::future::BoxFuture<
        'a,
        anyhow::Result<crate::orchestration::scheduling::remote_git::ShellOut>,
    > {
        use base64::Engine as _;
        Box::pin(async move {
            // Any login shell there runs it as `sh` text, unquoted.
            let encoded = base64::engine::general_purpose::STANDARD.encode(script);
            let command = format!("printf %s {encoded} | base64 -d | sh");
            let key = format!("fingerprint/{}", uuid::Uuid::new_v4().simple());
            let reference = super::store::effect_ref(&self.run.id, &key);
            let by = super::effects::requested(self.run);
            let owner = by.by.clone();
            let started = self
                .state
                .tasks
                .run_on(
                    self.state,
                    by,
                    self.machine,
                    command,
                    Some(cwd.to_owned()),
                    Duration::ZERO,
                    None,
                    None,
                    Some(reference),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let id = TaskId(started.task.task_id.clone());
            let turn = self.turn.lock().unwrap_or_else(|e| e.into_inner()).take();
            let mut guard =
                super::effects::CancelOnDrop::new(self.state, owner.clone(), id.clone());
            guard.hold(turn);
            let waited = self
                .state
                .tasks
                .wait(
                    self.state,
                    &owner,
                    &id,
                    crate::orchestration::FINGERPRINT_BOUND,
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            if waited.task.state.is_terminal() {
                // Hand the workspace back without a cancel: nothing runs.
                let turn = guard.disarm();
                *self.turn.lock().unwrap_or_else(|e| e.into_inner()) = turn;
            }
            Ok(crate::orchestration::scheduling::remote_git::ShellOut {
                exit_code: waited.task.exit_code,
                stdout_tail: waited.stdout_tail.unwrap_or_default(),
            })
        })
    }
}

/// The turn to read workspace `key`, waited for up to `bound`: one reading
/// per workspace at a time.
pub(crate) async fn workspace_turn(
    key: &str,
    bound: Duration,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    static READING: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::LazyLock::new(Default::default);
    let lock = READING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.to_owned())
        .or_default()
        .clone();
    // The one before ends by its own deadline, at most `bound` after it began.
    tokio::time::timeout(bound, lock.lock_owned()).await.ok()
}

/// The version of workspace `cwd`, read off the async threads by work that
/// stops itself at `bound` (unknown then), one reading per workspace at a
/// time: a second waits for the first to end, then reads afresh (a reading
/// started earlier is not the version now).
pub(crate) async fn fingerprint_within(cwd: &str, bound: Duration) -> Option<String> {
    let turn = workspace_turn(cwd, bound).await?;
    let cwd = cwd.to_owned();
    let deadline = std::time::Instant::now() + bound;
    // Held by the work itself: dropping this future does not free the
    // workspace while the reading still runs.
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        crate::orchestration::repo_worktree_fingerprint(std::path::Path::new(&cwd), deadline)
    })
    .await
    .ok()
    .flatten()
}

/// The run `task_id` is filed under, with the task, if any.
async fn run_and_task(state: &AppState, task_id: &TaskId) -> Option<(Run, Task)> {
    let run_id = state.tasks.run_of(task_id).await.ok().flatten()?;
    let run = store::read(&state.db, run_id).await.ok().flatten()?;
    let task = state.tasks.task(task_id).await.ok().flatten()?;
    Some((run, task))
}

/// Submit `inputs`, read from task `task_id` as its change `seq` left it,
/// unless its run was told of a later change already: a task's inputs
/// reach its run in the order of its changes.
fn publish(state: &AppState, run_id: &str, task_id: &str, seq: u64, inputs: Vec<Input>) {
    let inner = &state.orchestration_kernel.inner;
    {
        let mut fed = inner.fed.lock().unwrap_or_else(|e| e.into_inner());
        if fed.get(task_id).is_some_and(|told| *told > seq) {
            return;
        }
        fed.insert(task_id.to_owned(), seq);
        // Under the lock: a later change's inputs are queued after these.
        for input in inputs {
            super::submit_later(state, run_id, input);
        }
    }
    inner.fed_moved.notify_waiters();
}

/// The latest change of task `task_id` its run was told of.
fn told_of(state: &AppState, task_id: &str) -> Option<u64> {
    let fed = state.orchestration_kernel.inner.fed.lock();
    fed.unwrap_or_else(|e| e.into_inner()).get(task_id).copied()
}

/// Whether task `task_id`'s run was not told of its change `seq` yet.
fn untold(state: &AppState, task_id: &str, seq: u64) -> bool {
    !told_of(state, task_id).is_some_and(|told| told >= seq)
}

/// How long `feed` waits for the listener to tell a run of a change.
const CAUGHT_UP_WAIT: Duration = Duration::from_secs(5);

/// Wait until the listener told task `task_id`'s run of change `seq` or a
/// later one; at most `CAUGHT_UP_WAIT`, and not at all when it does not
/// follow the changes.
async fn caught_up(state: &AppState, task_id: &str, seq: u64) {
    let inner = &state.orchestration_kernel.inner;
    if !inner
        .feed_listening
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return;
    }
    let wait = async {
        loop {
            let moved = inner.fed_moved.notified();
            tokio::pin!(moved);
            moved.as_mut().enable();
            if told_of(state, task_id).is_some_and(|told| told >= seq) {
                return;
            }
            moved.await;
        }
    };
    let _ = tokio::time::timeout(CAUGHT_UP_WAIT, wait).await;
}

/// Task `task` as change `seq` left it, `view` being the change's own
/// snapshot.
fn as_of(task: &mut Task, view: &TaskView, seq: u64) {
    task.state = view.state;
    task.summary.clone_from(&view.summary);
    task.exit_code = view.exit_code;
    task.binding.clone_from(&view.binding);
    task.reopen_count = view.reopen_count;
    task.updated_ms = view.updated_ms;
    task.seq = seq;
}

/// Tell task `task_id`'s run where the task stands now, after every change
/// before it: the listener is waited for, so the run hears the changes in
/// order, from one path. Never blocks on the run.
pub(crate) async fn feed(state: &AppState, task_id: &TaskId) {
    let Some((run, task)) = run_and_task(state, task_id).await else {
        return;
    };
    if crate::orchestration::attention::finished(&run) {
        return;
    }
    // Then once more as it stands: what the run is to it may have moved
    // since (the start names its Lead after the Lead's first change).
    caught_up(state, &task.id.0, task.seq).await;
    let news = untold(state, &task.id.0, task.seq);
    let inputs = inputs_read(state, &run, &task, news).await;
    publish(state, &run.id, &task.id.0, task.seq, inputs);
}

/// The listener's part: tell task `view`'s run of change `seq`, as the
/// change's own snapshot says.
async fn changed(state: &AppState, view: &TaskView, seq: u64) {
    let id = TaskId(view.task_id.clone());
    if told_of(state, &id.0).is_some_and(|told| told > seq) {
        return;
    }
    let Some((run, mut task)) = run_and_task(state, &id).await else {
        return;
    };
    if crate::orchestration::attention::finished(&run) {
        // Nothing more to tell it: the task is not followed any more.
        let inner = &state.orchestration_kernel.inner;
        inner
            .fed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id.0);
        return;
    }
    as_of(&mut task, view, seq);
    if off_listener(state, &run, &task, view, seq) {
        return;
    }
    let news = untold(state, &id.0, seq);
    let inputs = inputs_read(state, &run, &task, news).await;
    publish(state, &run.id, &id.0, seq, inputs);
}

/// The changes of a review task that came while its settle was read, in
/// order, at most [`MAX_BACKLOG`]. Over that they are let go and the task
/// is read from the store at the next re-check (`overflowed`).
#[derive(Default)]
pub(crate) struct Backlog {
    waiting: Vec<(TaskView, u64)>,
    overflowed: bool,
}

/// How many changes of one task wait behind its reading.
pub(crate) const MAX_BACKLOG: usize = 16;

/// A review's turn end reads the workspace: off the listener, once, and
/// that task's later changes wait behind it. Whether `task`'s change `seq`
/// (as `view` shows it) went that way.
fn off_listener(state: &AppState, run: &Run, task: &Task, view: &TaskView, seq: u64) -> bool {
    let inner = &state.orchestration_kernel.inner;
    let mut reading = inner.reading.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(backlog) = reading.get_mut(&task.id.0) {
        // Never told out of order: past the cap the store says the rest.
        if backlog.overflowed || backlog.waiting.len() >= MAX_BACKLOG {
            backlog.waiting.clear();
            backlog.overflowed = true;
        } else {
            backlog.waiting.push((view.clone(), seq));
        }
        return true;
    }
    if !reads_workspace(run, task) {
        return false;
    }
    reading.insert(task.id.0.clone(), Backlog::default());
    drop(reading);
    let held = Reading {
        state: state.clone(),
        task: task.id.0.clone(),
        told_all: false,
    };
    tokio::spawn(read_then_tell(held, run.clone(), task.clone(), seq));
    true
}

/// A task's reading under way. However it ends (done, panicked, dropped)
/// the task is let go: what it did not tell, the next re-check reads from
/// the store.
struct Reading {
    state: AppState,
    task: String,
    /// Every change it took was told.
    told_all: bool,
}

impl Drop for Reading {
    fn drop(&mut self) {
        let inner = &self.state.orchestration_kernel.inner;
        let backlog = inner
            .reading
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.task);
        // Ended before it told them all, or some were let go: read again.
        let untold = backlog.is_some_and(|left| left.overflowed || !left.waiting.is_empty());
        if untold || !self.told_all {
            inner
                .reread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(self.task.clone());
        }
    }
}

/// Tell `run` of review task `task`'s change `seq` with the workspace read,
/// then of the changes of that task that came meanwhile, in order.
async fn read_then_tell(mut held: Reading, run: Run, task: Task, seq: u64) {
    let state = held.state.clone();
    let inputs = inputs_for(&state, &run, &task).await;
    publish(&state, &run.id, &task.id.0, seq, inputs);
    loop {
        let next = {
            let inner = &state.orchestration_kernel.inner;
            let mut reading = inner.reading.lock().unwrap_or_else(|e| e.into_inner());
            match reading.get_mut(&task.id.0) {
                Some(backlog) if !backlog.waiting.is_empty() => backlog.waiting.remove(0),
                // Done: the task is let go under the same lock, so a change
                // that comes now starts a reading of its own (or, if some
                // were let go, a re-read).
                _ => {
                    let left = reading.remove(&task.id.0);
                    if left.is_some_and(|left| left.overflowed) {
                        inner
                            .reread
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(task.id.0.clone());
                    }
                    held.told_all = true;
                    return;
                }
            }
        };
        let (view, seq) = next;
        let Some((run, mut task)) = run_and_task(&state, &task.id).await else {
            continue;
        };
        as_of(&mut task, &view, seq);
        let inputs = inputs_for(&state, &run, &task).await;
        publish(&state, &run.id, &task.id.0, seq, inputs);
    }
}

/// Whether the feed let `task`'s changes go and owes it a reading from the
/// store; taken.
fn owed_reread(state: &AppState, task: &str) -> bool {
    state
        .orchestration_kernel
        .inner
        .reread
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(task)
}

/// One re-check pass now, as the feed's interval runs it.
#[cfg(test)]
pub(crate) async fn recheck(state: &AppState) {
    derive_all(state, false).await;
}

/// How many changes of `task` wait behind its reading.
#[cfg(test)]
pub(crate) fn backlog_of(state: &AppState, task: &str) -> Option<usize> {
    let inner = &state.orchestration_kernel.inner;
    let reading = inner.reading.lock().unwrap_or_else(|e| e.into_inner());
    reading.get(task).map(|backlog| backlog.waiting.len())
}

/// `by`'s wait returned `view`. When `by` is the Lead of the run the
/// waited Bot task belongs to (it delegated it, and is no device), and the
/// Bot's turn has ended, the run hears that result: its settle first, so
/// the result `Heard` names is known, then `Heard`, both before the Lead's
/// turn can end.
pub(crate) async fn waited(state: &AppState, by: &TaskPrincipal, view: &TaskView) {
    if by.kind == PrincipalKind::Device || !is_turn_end(view.state) {
        return;
    }
    let id = TaskId(view.task_id.clone());
    let Some((run, task)) = run_and_task(state, &id).await else {
        return;
    };
    let lead = run.task_id.as_deref();
    if lead.is_none() || task.parent.as_ref().map(|p| p.0.as_str()) != lead {
        return;
    }
    if role_of(&run, &task) != Some(Role::Bot) || task.created_by != *by {
        return;
    }
    // Its settle first, so the result `Heard` names is known.
    feed(state, &id).await;
    // What the Lead read is the task as the wait returned it, even if it
    // moved since.
    let seen = as_seen(state, task, view).await;
    super::submit_later(
        state,
        &run.id,
        Input::Heard {
            task_id: id.0,
            turn: turn_of(state, &seen).await,
            state: state_name(seen.state).into(),
        },
    );
}

/// Mark Bot task `view` as heard in its run when the run's Lead explicitly
/// reads its result/status/report/changes via `tasks.read` (including after
/// the Lead's run token was healed or downgraded to runtime while the Lead
/// session still leads `run`).
pub(crate) async fn heard_by_lead_read(state: &AppState, view: &TaskView) {
    if !is_turn_end(view.state) {
        return;
    }
    let id = TaskId(view.task_id.clone());
    let Some((run, task)) = run_and_task(state, &id).await else {
        return;
    };
    let lead = run.task_id.as_deref();
    if lead.is_none() || task.parent.as_ref().map(|p| p.0.as_str()) != lead {
        return;
    }
    if role_of(&run, &task) != Some(Role::Bot) {
        return;
    }
    feed(state, &id).await;
    let seen = as_seen(state, task, view).await;
    super::submit_later(
        state,
        &run.id,
        Input::Heard {
            task_id: id.0,
            turn: turn_of(state, &seen).await,
            state: state_name(seen.state).into(),
        },
    );
}

/// `task` as `view` showed it: when it moved since, its state, binding and
/// reopen count of then, and the change that brought it there.
async fn as_seen(state: &AppState, mut task: Task, view: &TaskView) -> Task {
    if task.state == view.state && task.updated_ms == view.updated_ms {
        return task;
    }
    let events = state.tasks.events_of(&task.id).await.unwrap_or_default();
    let seq = events
        .iter()
        .rev()
        .find(|event| event.to == view.state && event.at_ms <= view.updated_ms)
        .map_or(task.seq, |then| then.seq);
    as_of(&mut task, view, seq);
    task
}

/// Tell run `run` where every one of its tasks stands: what a lost input
/// left out is sent again. With `everything` unset, a task whose latest
/// change the listener has not told the run of is left to it unless that
/// change is older than `DERIVE_EVERY`, so a pass never overtakes a change
/// still on its way.
async fn derive(state: &AppState, run: &Run, everything: bool) {
    if crate::orchestration::attention::finished(run) {
        return;
    }
    let Ok(views) = state.tasks.tasks_of_run(&run.id).await else {
        return;
    };
    let settled_before =
        crate::tasks::domain::now_ms().saturating_sub(DERIVE_EVERY.as_millis() as u64);
    for view in views {
        let Ok(Some(task)) = state.tasks.task(&TaskId(view.task_id)).await else {
            continue;
        };
        let told = told_of(state, &task.id.0).is_some_and(|told| told >= task.seq);
        // Changes the feed let go are read from the store now.
        let owed = owed_reread(state, &task.id.0);
        // A review's end already told is not read again: the run has it,
        // and reading it is a git walk here, or a command on the computer
        // the Lead works on.
        if told && !owed && reads_workspace(run, &task) {
            continue;
        }
        if everything || owed || told || task.updated_ms < settled_before {
            let busy = {
                let inner = &state.orchestration_kernel.inner;
                let reading = inner.reading.lock().unwrap_or_else(|e| e.into_inner());
                reading.contains_key(&task.id.0)
            };
            if busy || reads_workspace(run, &task) {
                let view = state.tasks.present(&task).await;
                if off_listener(state, run, &task, &view, task.seq) {
                    continue;
                }
            }
            let inputs = inputs_read(state, run, &task, owed || !told).await;
            publish(state, &run.id, &task.id.0, task.seq, inputs);
        }
    }
}

async fn derive_all(state: &AppState, everything: bool) {
    let Ok(runs) = store::list(&state.db).await else {
        return;
    };
    for run in runs
        .iter()
        .filter(|run| !crate::orchestration::attention::finished(run))
    {
        derive(state, run, everything).await;
    }
}

/// Runs stored before runs filed their tasks: each unfinished one's root
/// task tree is filed under it, so it is fed like any other. One whose root
/// cannot be found has no Lead to drive it, and needs the person.
async fn adopt_stored(state: &AppState) {
    let before = crate::tasks::domain::now_ms();
    let Ok(runs) = store::list(&state.db).await else {
        return;
    };
    let (finished, open): (Vec<Run>, Vec<Run>) = runs
        .into_iter()
        .filter(|run| run.created_ms < before)
        .partition(crate::orchestration::attention::finished);
    close_left_open(state, finished);
    for run in open {
        let run = match store::recover(&state.db, run).await {
            Ok(run) => run,
            Err(error) => {
                tracing::warn!(%error, "a stored run's Lead could not be looked for");
                continue;
            }
        };
        match run.task_id.clone() {
            Some(task) => {
                if let Err(error) = store::file_root(&state.db, run.id.clone(), task.clone()).await
                {
                    tracing::warn!(run = %run.id, %error, "a stored run's tasks were not filed");
                }
                // A stored Lead task that is gone drives nothing.
                if matches!(state.tasks.task(&TaskId(task)).await, Ok(None)) {
                    super::submit_later(state, &run.id, Input::LeadLost {});
                }
            }
            None => super::submit_later(state, &run.id, Input::LeadLost {}),
        }
    }
}

/// How many finished runs, newest first, the start looks at for what their
/// close left open.
const CLOSES_AT_START: usize = 64;
/// How long the start gives each of those closes.
const CLOSE_AT_START: Duration = Duration::from_secs(60);

/// Finished runs whose close left something open (it failed for good, or
/// the gateway stopped first) are closed again, off the listener: a failed
/// one's root is filed first, so its Bots are found.
fn close_left_open(state: &AppState, mut finished: Vec<Run>) {
    finished.sort_by_key(|run| std::cmp::Reverse(run.created_ms));
    let state = state.clone();
    tokio::spawn(async move {
        // Filing is cheap: every failed run's root, not only the newest.
        for run in &finished {
            if run.state.mao_phase == crate::orchestration::Phase::Failed {
                if let Some(task) = run.task_id.clone() {
                    if let Err(error) = store::file_root(&state.db, run.id.clone(), task).await {
                        tracing::warn!(run = %run.id, %error, "a failed run's tasks were not filed");
                    }
                }
            }
        }
        finished.truncate(CLOSES_AT_START);
        for run in finished {
            if !super::effects::left_open(&state, &run).await {
                continue;
            }
            // A stopped run keeps nothing: its Lead and named commands too.
            let everything = run.state.mao_phase == crate::orchestration::Phase::Cancelled;
            let closed = tokio::time::timeout(
                CLOSE_AT_START,
                super::effects::close_run(&state, &run, everything, None),
            )
            .await;
            if !matches!(closed, Ok(Ok(_))) {
                tracing::warn!(run = %run.id, "a finished run's close still leaves work open");
            }
        }
    });
}

/// Follow every task change, in order, and derive every unfinished run at
/// start (after adopting the runs stored before runs filed their tasks) and
/// then every `DERIVE_EVERY`.
pub(crate) fn spawn(state: AppState) {
    let mut events = state.task_events.subscribe();
    let listening = &state.orchestration_kernel.inner.feed_listening;
    listening.store(true, std::sync::atomic::Ordering::Release);
    tokio::spawn(async move {
        use crate::tasks::events::TaskDomainEvent;
        use tokio::sync::broadcast::error::RecvError;
        adopt_stored(&state).await;
        derive_all(&state, true).await;
        let mut interval = tokio::time::interval(DERIVE_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => derive_all(&state, false).await,
                event = events.recv() => match event {
                    Ok(TaskDomainEvent::Updated { task, seq }) => changed(&state, &task, seq).await,
                    Ok(TaskDomainEvent::Deleted { .. }) => {}
                    // Changes were lost: the store as it is now is all there is.
                    Err(RecvError::Lagged(_)) => derive_all(&state, true).await,
                    Err(RecvError::Closed) => {
                        let listening = &state.orchestration_kernel.inner.feed_listening;
                        listening.store(false, std::sync::atomic::Ordering::Release);
                        return;
                    }
                },
            }
        }
    });
}

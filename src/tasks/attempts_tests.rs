//! Attempts: a run's task outlives the sessions that work on it.

use std::time::Duration;

use super::attempts::AttemptSpec;
use super::domain::{
    now_ms, NoticeTarget, PrincipalKind, Requested, Task, TaskBinding, TaskChange, TaskId,
    TaskKind, TaskOrigin, TaskPrincipal, TaskState,
};
use super::service::DelegateRequest;
use super::service::TaskError;
use crate::agents::domain::{AgentDomainEvent, AgentErrorInfo, AgentSessionId, AgentSessionStatus};
use crate::agents::ports::agent::AgentError;
use crate::orchestration::kernel::types::AttemptEnd;
use crate::test_support::{fake_session, test_device, test_state, CallGate, FakeAgent};
use crate::AppState;

const ASID: &str = "opencode_new";

fn assistant() -> TaskPrincipal {
    TaskPrincipal {
        kind: PrincipalKind::Assistant,
        id: "a".into(),
    }
}

fn request() -> DelegateRequest {
    DelegateRequest {
        computer_ids: Vec::new(),
        delivery: None,
        spec: None,
        goal: "fix the build".into(),
        cwd: Some("/work".into()),
        agent_id: None,
        mode: None,
        model: None,
        variant: None,
        machine: None,
        label: None,
        mentions: Vec::new(),
        client_ref: None,
        session_id: None,
        attachments: Vec::new(),
    }
}

fn status(
    asid: &str,
    status: AgentSessionStatus,
    error: Option<AgentErrorInfo>,
) -> AgentDomainEvent {
    AgentDomainEvent::StatusChanged {
        asid: AgentSessionId(asid.into()),
        status,
        error,
        seq: 0,
    }
}

fn quota() -> AgentDomainEvent {
    let error = AgentErrorInfo {
        retry_after_ms: None,
        name: "UnknownError".into(),
        message: "rate limit reached".into(),
        status: None,
    };
    status(ASID, AgentSessionStatus::Failed, Some(error))
}

/// A task delegated to an OpenCode fake (session [`ASID`]), with a parent
/// session told of its end; filed under run `run-1` when `in_run`. The
/// fake's calls, to see what reached the agent.
async fn delegated(in_run: bool) -> (AppState, TaskId, FakeCalls) {
    let state = test_state("admin", vec![test_device("d1", "token")]);
    let agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    let calls = FakeCalls {
        calls: agent.calls.clone(),
        prompts: agent.prompts.clone(),
    };
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let view = state
        .tasks
        .delegate(&state, Requested::mcp(assistant()), request())
        .await
        .unwrap();
    let id = TaskId(view.task_id);
    let parent = NoticeTarget::Session {
        agent_id: "opencode".into(),
        asid: "lead".into(),
    };
    state.tasks.notify(&id, &parent).await;
    if in_run {
        file_under_run(&state, &id).await;
    }
    (state, id, calls)
}

async fn file_under_run(state: &AppState, id: &TaskId) {
    // Attempts refer to a persisted orchestration in production. Keep that
    // record present so continuation can resolve its conversation's pools.
    state
        .db
        .call(|db| {
            let request = serde_json::json!({
                "client_ref": "attempts", "goal": "fix the build", "cwd": "/work",
                "coordinator": "opencode", "asid": "lead"
            });
            db.execute(
                "INSERT OR IGNORE INTO orchestration_runs(id,owner,client_ref,request,created_ms)
             VALUES('run-1','a','attempts',?1,0)",
                [request.to_string()],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    state.tasks.assign_run(id, "run-1").await.unwrap();
}

struct FakeCalls {
    calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    prompts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeCalls {
    fn count(&self, call: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == call)
            .count()
    }
}

async fn state_of(state: &AppState, id: &TaskId) -> TaskState {
    state.tasks.get_for_test(id).await.state
}

async fn asid_of(state: &AppState, id: &TaskId) -> String {
    match state.tasks.get_for_test(id).await.binding {
        TaskBinding::AgentSession { asid, .. } => asid,
        other => panic!("not a session binding: {other:?}"),
    }
}

/// The follower sees `asid` run a turn.
async fn busy(state: &AppState, asid: &str) {
    state
        .tasks
        .follow(state, &status(asid, AgentSessionStatus::Busy, None))
        .await;
}

/// What a `wait` that is handed `event` answers.
async fn waiting_through(state: &AppState, id: &TaskId, event: AgentDomainEvent) -> TaskState {
    let waiting = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move {
            state
                .tasks
                .wait(&state, &assistant(), &id, Duration::from_secs(1))
                .await
                .unwrap()
                .task
                .state
        })
    };
    // Handed until it answers: a waiter that subscribes late still sees it.
    while !waiting.is_finished() {
        state.agent_runtime.publish_for_test(event.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    waiting.await.unwrap()
}

async fn interrupted(state: &AppState, asid: &str) {
    state
        .tasks
        .follow(state, &status(asid, AgentSessionStatus::Interrupted, None))
        .await;
}

#[tokio::test]
async fn a_run_task_whose_session_runs_out_of_quota_stays_open() {
    let (state, id, _) = delegated(true).await;

    state.tasks.follow(&state, &quota()).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].asid.as_deref(), Some(ASID));
    assert!(attempts[0].ended_ms.is_some());
    assert_eq!(attempts[0].end_reason.as_deref(), Some("quota"));
    assert!(state.tasks.pending_notices(0, 10).await.unwrap().is_empty());
    assert!(state.tasks.between_attempts(&id).await);

    // A waiter handed the same failure does not fail the task either.
    assert_eq!(
        waiting_through(&state, &id, quota()).await,
        TaskState::Working
    );
}

#[tokio::test]
async fn a_task_outside_a_run_still_fails_on_quota() {
    let (state, id, _) = delegated(false).await;

    state.tasks.follow(&state, &quota()).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Failed);
    assert_eq!(state.tasks.pending_notices(0, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_freeze_suspends_the_attempt_without_ending_it() {
    let (state, id, calls) = delegated(true).await;
    busy(&state, ASID).await;

    assert!(state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap());
    assert_eq!(calls.count("interrupt"), 1);
    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    // A waiter handed the same interrupt does not take it for a person's stop.
    let again = status(ASID, AgentSessionStatus::Interrupted, None);
    assert_eq!(
        waiting_through(&state, &id, again).await,
        TaskState::Working
    );
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].ended_ms, None);

    // Resume: the next turn goes to the same session, on the same attempt.
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();
    assert_eq!(asid_of(&state, &id).await, ASID);
    assert!(calls
        .prompts
        .lock()
        .unwrap()
        .iter()
        .any(|p| p == "carry on"));
    busy(&state, ASID).await;
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].ended_ms, None);
    assert_eq!(attempts[0].end_requested, None);
}

#[tokio::test]
async fn a_person_stopping_the_session_still_cancels() {
    let (state, id, _) = delegated(true).await;

    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Cancelled);
}

#[tokio::test]
async fn a_person_stopping_after_a_resume_still_cancels() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    interrupted(&state, ASID).await;
    assert_eq!(state_of(&state, &id).await, TaskState::Working);

    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();
    // A wait that starts before the agent says it runs the turn replays the
    // stored status, which still reads interrupted: no stop of the task.
    let replay = status(ASID, AgentSessionStatus::Interrupted, None);
    assert_eq!(
        waiting_through(&state, &id, replay).await,
        TaskState::Working
    );

    busy(&state, ASID).await;
    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Cancelled);
}

#[tokio::test]
async fn a_new_attempt_rebinds_the_task_to_a_new_session() {
    let (state, id, _) = delegated(true).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state.tasks.follow(&state, &quota()).await;

    // A waiter reading the old session from before the new attempt.
    let waiting = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move {
            state
                .tasks
                .wait(&state, &assistant(), &id, Duration::from_secs(2))
                .await
                .unwrap()
                .task
                .state
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let spec = numbered(&state, &id, codex_attempt(None)).await;
    let row = state.tasks.begin_attempt(&state, &id, spec).await.unwrap();

    assert_eq!(row.n, 2);
    assert_eq!(asid_of(&state, &id).await, "codex_new");
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts[0].ended_ms.is_some());
    assert_eq!(attempts[1].asid.as_deref(), Some("codex_new"));
    assert_eq!(attempts[1].ended_ms, None);
    assert!(codex_prompts
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.contains("pick up where it stopped")));
    assert!(!state.tasks.between_attempts(&id).await);

    // The old session stopping late is no stop of the task, for the waiter
    // that still reads it either.
    while !waiting.is_finished() {
        state
            .agent_runtime
            .publish_for_test(status(ASID, AgentSessionStatus::Interrupted, None));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(waiting.await.unwrap(), TaskState::Working);
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn notices_follow_a_lead_that_was_taken_over() {
    let state = test_state("admin", Vec::new());
    let old = FakeAgent::new("opencode").with_sessions(&[("lead-a", 1)]);
    let new = FakeAgent::new("codex").with_sessions(&[("lead-b", 1)]);
    let (old_prompts, new_prompts) = (old.prompts.clone(), new.prompts.clone());
    state.agent_runtime.attach_for_test(old.manager()).await;
    state.agent_runtime.attach_for_test(new.manager()).await;
    let now = now_ms();
    let child = state
        .tasks
        .insert_for_test(&Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "bounded work".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: assistant(),
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Mcp,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await;
    let (from, to) = (
        NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "lead-a".into(),
        },
        NoticeTarget::Session {
            agent_id: "codex".into(),
            asid: "lead-b".into(),
        },
    );
    state.tasks.notify(&child, &from).await;

    assert_eq!(state.tasks.retarget_notices(&from, &to).await.unwrap(), 1);
    state
        .tasks
        .move_to(
            &child,
            TaskChange {
                to: TaskState::Done,
                summary: Some("built".into()),
                ..TaskChange::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(super::notices::deliver(&state).await, 1);

    assert_eq!(new_prompts.lock().unwrap().len(), 1);
    assert!(old_prompts.lock().unwrap().is_empty());
}

/// A Working task filed under run `run-1`, bound to session [`ASID`] of
/// `agent`, inserted without delegating (so a session that already reads
/// finished does not settle it on the way in).
async fn bound(agent: FakeAgent) -> (AppState, TaskId) {
    let state = test_state("admin", Vec::new());
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let id = insert_bound(&state, ASID).await;
    (state, id)
}

async fn insert_bound(state: &AppState, asid: &str) -> TaskId {
    let now = now_ms();
    let id = state
        .tasks
        .insert_for_test(&Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "fix the build".into(),
            cwd: None,
            binding: TaskBinding::AgentSession {
                agent_id: "opencode".into(),
                asid: asid.into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: assistant(),
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Mcp,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await;
    file_under_run(state, &id).await;
    id
}

/// An OpenCode fake whose session [`ASID`] went idle after any task made now.
fn finished_agent() -> FakeAgent {
    let mut session = fake_session(ASID, 1);
    session.time_idle = Some(now_ms() + 60_000);
    let mut agent = FakeAgent::new("opencode");
    agent.sessions = vec![session];
    agent
}

fn said(text: &str) -> crate::agents::domain::TimelineItem {
    serde_json::from_value(serde_json::json!({
        "id": "i1", "message_id": "m1", "role": "assistant",
        "part": {"type": "text", "text": text}, "seq": 1, "updated_ms": now_ms(),
    }))
    .unwrap()
}

async fn sql(state: &AppState, statement: &'static str, args: Vec<Option<String>>) {
    state
        .db
        .call(move |c| {
            c.execute(statement, rusqlite::params_from_iter(args))?;
            Ok(())
        })
        .await
        .unwrap();
}

/// `spec` numbered as its caller mints it: the next number of `id`.
async fn numbered(state: &AppState, id: &TaskId, spec: AttemptSpec) -> AttemptSpec {
    AttemptSpec {
        n: state.tasks.next_attempt_number(id).await.unwrap(),
        ..spec
    }
}

fn codex_attempt(model: Option<&str>) -> AttemptSpec {
    AttemptSpec {
        agent: "codex".into(),
        model: model.map(str::to_owned),
        prompt: "pick up where it stopped".into(),
        ..AttemptSpec::default()
    }
}

/// A codex fake whose catalog reads wait for `gate`, so a new attempt can
/// be held while its session opens.
fn held_codex(gate: &std::sync::Arc<tokio::sync::Notify>) -> FakeAgent {
    let mut codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    codex.catalog_gate = Some(gate.clone());
    codex
}

/// Let every held catalog read through, until `until` finishes.
async fn release<T>(
    gate: std::sync::Arc<tokio::sync::Notify>,
    until: tokio::task::JoinHandle<T>,
) -> T {
    let opener = tokio::spawn(async move {
        loop {
            gate.notify_one();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let out = tokio::time::timeout(Duration::from_secs(10), until)
        .await
        .expect("the attempt never finished")
        .unwrap();
    opener.abort();
    out
}

/// Wait until attempt `n` of `id` has been claimed.
async fn claimed(state: &AppState, id: &TaskId, n: u32) {
    for _ in 0..200 {
        let rows = state.tasks.attempts(id).await.unwrap();
        if rows.iter().any(|row| row.n == n) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("attempt {n} was never claimed");
}

#[tokio::test]
async fn a_message_to_a_task_between_attempts_is_refused() {
    let (state, id, calls) = delegated(true).await;
    state.tasks.follow(&state, &quota()).await;
    let sent = calls.prompts.lock().unwrap().len();

    let refused = state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await;

    assert!(matches!(refused, Err(TaskError::BetweenAttempts)));
    assert_eq!(calls.prompts.lock().unwrap().len(), sent);
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn a_stop_after_a_new_turn_in_an_ended_attempts_session_cancels() {
    let (state, id, _) = delegated(true).await;
    state.tasks.follow(&state, &quota()).await;

    // Someone runs a turn in the old session, then stops it.
    busy(&state, ASID).await;
    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Cancelled);
}

#[tokio::test]
async fn a_failure_while_a_freeze_or_takeover_is_asked_is_that_request() {
    for end in [None, Some(AttemptEnd::TakenOver)] {
        let (state, id, _) = delegated(true).await;
        busy(&state, ASID).await;
        match end {
            None => {
                state
                    .tasks
                    .request_interrupt(&state, &id, None)
                    .await
                    .unwrap();
            }
            Some(_) => asked_end(&state, &id).await,
        }
        // The agent reports the aborted turn as a failure.
        let aborted = status(ASID, AgentSessionStatus::Failed, None);
        state.tasks.follow(&state, &aborted).await;

        assert_eq!(state_of(&state, &id).await, TaskState::Working, "{end:?}");
        let attempts = state.tasks.attempts(&id).await.unwrap();
        match end {
            None => assert_eq!(attempts[0].ended_ms, None),
            Some(_) => assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over")),
        }
    }
}

#[tokio::test]
async fn an_idle_after_a_quota_end_or_a_freeze_does_not_settle_the_task() {
    for freeze in [false, true] {
        let (state, id) = bound(finished_agent()).await;
        if freeze {
            busy(&state, ASID).await;
            state
                .tasks
                .request_interrupt(&state, &id, None)
                .await
                .unwrap();
        } else {
            state.tasks.follow(&state, &quota()).await;
        }
        let idle = status(ASID, AgentSessionStatus::Idle, None);
        state.tasks.follow(&state, &idle).await;
        assert_eq!(
            state_of(&state, &id).await,
            TaskState::Working,
            "freeze {freeze}"
        );

        // A waiter reading the finished session does not settle it either.
        let waited = state
            .tasks
            .wait(&state, &assistant(), &id, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(waited.task.state, TaskState::Working, "freeze {freeze}");
    }
}

#[tokio::test]
async fn an_agents_own_words_never_make_a_failure_quota() {
    let agent = FakeAgent::new("opencode")
        .with_sessions(&[(ASID, 1)])
        .with_timeline(vec![said("the retry budget is exhausted, try again later")]);
    let (state, id) = bound(agent).await;

    let failed = status(ASID, AgentSessionStatus::Failed, None);
    state.tasks.follow(&state, &failed).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Failed);
}

#[tokio::test]
async fn a_start_that_fails_keeps_its_number_and_is_not_shown() {
    let (state, id, _) = delegated(true).await;
    state.tasks.follow(&state, &quota()).await;
    let nobody = AttemptSpec {
        agent: "nobody".into(),
        ..numbered(&state, &id, codex_attempt(None)).await
    };
    let failed = state.tasks.begin_attempt(&state, &id, nobody).await;
    assert!(matches!(failed, Err(TaskError::AgentUnavailable(_))));
    assert_eq!(state.tasks.attempts(&id).await.unwrap().len(), 1);

    state.tasks.reconcile_after_restart(&state).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let spec = numbered(&state, &id, codex_attempt(None)).await;
    let started = state.tasks.begin_attempt(&state, &id, spec).await.unwrap();
    assert_eq!(started.n, 3);
    let shown: Vec<u32> = state
        .tasks
        .attempts(&id)
        .await
        .unwrap()
        .iter()
        .map(|row| row.n)
        .collect();
    assert_eq!(shown, vec![1, 3]);
}

#[tokio::test]
async fn a_task_cancelled_while_its_new_attempt_opens_stays_cancelled() {
    for in_run in [true, false] {
        cancelled_while_opening(in_run).await;
    }
}

/// Outside a run nothing closes the claim on a cancel: the rebind's own
/// check of the task is all that stops it.
async fn cancelled_while_opening(in_run: bool) {
    let (state, id, _) = delegated(in_run).await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let codex = held_codex(&gate);
    let codex_calls = codex.calls.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    if in_run {
        state.tasks.follow(&state, &quota()).await;
    }

    let spec = numbered(&state, &id, codex_attempt(Some("m1"))).await;
    let opening = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move { state.tasks.begin_attempt(&state, &id, spec).await })
    };
    claimed(&state, &id, 2).await;
    state.tasks.cancel(&state, &assistant(), &id).await.unwrap();

    assert!(release(gate, opening).await.is_err());
    assert_eq!(state_of(&state, &id).await, TaskState::Cancelled);
    assert_eq!(asid_of(&state, &id).await, ASID);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert!(attempts.iter().all(|row| row.ended_ms.is_some()));
    assert!(codex_calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call != "send_prompt"));
}

#[tokio::test]
async fn of_two_attempts_started_at_once_one_is_refused_and_touches_nothing() {
    let (state, id, _) = delegated(true).await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let codex = held_codex(&gate);
    let codex_calls = codex.calls.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state.tasks.follow(&state, &quota()).await;

    let spec = numbered(&state, &id, codex_attempt(Some("m1"))).await;
    let first = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move { state.tasks.begin_attempt(&state, &id, spec).await })
    };
    claimed(&state, &id, 2).await;
    // Both callers minted for the next number; the second finds it taken.
    // Bounded: a second attempt let through would wait on the held catalog.
    let second = AttemptSpec {
        n: 2,
        ..codex_attempt(None)
    };
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        state.tasks.begin_attempt(&state, &id, second),
    )
    .await
    .expect("the second attempt was not refused at once");
    assert!(second.is_err());

    let won = release(gate, first).await.unwrap();
    assert_eq!(won.n, 2);
    assert_eq!(asid_of(&state, &id).await, "codex_new");
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[1].ended_ms, None);
    assert!(codex_calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call != "interrupt"));
}

#[tokio::test]
async fn a_run_task_cancelled_or_failed_ends_its_attempt() {
    let (state, id, _) = delegated(true).await;
    state.tasks.cancel(&state, &assistant(), &id).await.unwrap();
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert!(attempts[0].ended_ms.is_some());
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());

    let (state, id, _) = delegated(true).await;
    let failed = status(ASID, AgentSessionStatus::Failed, None);
    state.tasks.follow(&state, &failed).await;
    assert_eq!(state_of(&state, &id).await, TaskState::Failed);
    assert!(state.tasks.attempts(&id).await.unwrap()[0]
        .ended_ms
        .is_some());
}

#[tokio::test]
async fn a_done_run_task_keeps_its_attempt_for_rework() {
    let (state, id, calls) = delegated(true).await;
    state
        .tasks
        .complete(&id, "built", super::service::Outcome::Done)
        .await
        .unwrap();
    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());
    let shown = state.tasks.attempts_shown(&id).await.unwrap();
    assert_eq!(shown[0].end_reason.as_deref(), Some("completed"));

    // Rework goes on in the same session, on the same attempt.
    state
        .tasks
        .send_to_task(
            &state,
            &assistant(),
            false,
            &id,
            "fix the review notes",
            None,
        )
        .await
        .unwrap();
    assert_eq!(asid_of(&state, &id).await, ASID);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].ended_ms, None);
    assert!(calls
        .prompts
        .lock()
        .unwrap()
        .iter()
        .any(|p| p == "fix the review notes"));

    // The run's end ends it.
    assert_eq!(
        state.tasks.end_run_attempts(&state, "run-1").await.unwrap(),
        1
    );
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn between_attempts_is_true_only_while_the_task_waits_for_its_next() {
    // A freeze asked of a running session, its interrupt not seen yet.
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    assert!(state.tasks.between_attempts(&id).await);

    // Ended for quota: between; once finished: not.
    let (state, id, _) = delegated(true).await;
    state.tasks.follow(&state, &quota()).await;
    assert!(state.tasks.between_attempts(&id).await);
    state.tasks.cancel(&state, &assistant(), &id).await.unwrap();
    assert!(!state.tasks.between_attempts(&id).await);

    // An ordinary failure: not.
    let (state, id, _) = delegated(true).await;
    let failed = status(ASID, AgentSessionStatus::Failed, None);
    state.tasks.follow(&state, &failed).await;
    assert!(!state.tasks.between_attempts(&id).await);
}

#[tokio::test]
async fn a_restart_repairs_what_it_interrupted() {
    let (state, _) = bound(FakeAgent::new("opencode").with_sessions(&[(ASID, 1)])).await;
    let insert_row =
        "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, end_requested) \
                      VALUES(?1, ?2, 'opencode', ?3, 1, ?4)";
    // A live attempt whose session is gone.
    let gone = insert_bound(&state, "gone").await;
    sql(
        &state,
        insert_row,
        vec![
            Some(gone.0.clone()),
            Some("1".into()),
            Some("gone".into()),
            None,
        ],
    )
    .await;
    // A resume whose turn was never seen running.
    let resumed = insert_bound(&state, ASID).await;
    sql(
        &state,
        insert_row,
        vec![
            Some(resumed.0.clone()),
            Some("1".into()),
            Some(ASID.into()),
            Some("resumed".into()),
        ],
    )
    .await;
    // A new attempt claimed, its session never bound.
    let opening = insert_bound(&state, ASID).await;
    sql(
        &state,
        insert_row,
        vec![
            Some(opening.0.clone()),
            Some("1".into()),
            Some(ASID.into()),
            None,
        ],
    )
    .await;
    sql(
        &state,
        "INSERT INTO task_attempts(task_id, n, agent, started_ms) VALUES(?1, 2, 'codex', 1)",
        vec![Some(opening.0.clone())],
    )
    .await;
    // A session bound with no attempt recorded for it.
    let unrecorded = insert_bound(&state, ASID).await;
    sql(
        &state,
        "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
         VALUES(?1, 1, 'opencode', 'older', 1, 2, 'quota')",
        vec![Some(unrecorded.0.clone())],
    )
    .await;

    let ended = state.tasks.reconcile_after_restart(&state).await;

    let ended: Vec<(String, u32)> = ended.into_iter().map(|e| (e.task_id, e.n)).collect();
    assert!(ended.contains(&(gone.0.clone(), 1)));
    // The cut-short start is no attempt; attempt 1 still runs.
    assert!(!ended.iter().any(|(task, _)| *task == opening.0));
    for task in [&gone, &opening, &resumed, &unrecorded] {
        assert_eq!(state_of(&state, task).await, TaskState::Working);
    }
    let rows = state.tasks.attempts(&gone).await.unwrap();
    assert!(rows[0].ended_ms.is_some());
    // A resume is left to its turn, its stop or the sweep.
    let rows = state.tasks.attempts(&resumed).await.unwrap();
    assert_eq!(rows[0].end_requested.as_deref(), Some("resumed"));
    // The start the restart cut short keeps its number, unseen.
    assert_eq!(state.tasks.attempts(&opening).await.unwrap().len(), 1);
    assert_eq!(state.tasks.next_attempt_number(&opening).await.unwrap(), 3);
    let rows = state.tasks.attempts(&unrecorded).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].asid.as_deref(), Some(ASID));
    assert_eq!(rows[1].ended_ms, None);
}

/// Every ledger row, as stored.
async fn ledger(
    state: &AppState,
) -> Vec<(String, u32, Option<i64>, Option<String>, Option<String>)> {
    state
        .db
        .call(|c| {
            let mut query = c.prepare(
                "SELECT task_id, n, ended_ms, end_reason, end_requested FROM task_attempts \
                 ORDER BY task_id, n",
            )?;
            let rows = query
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_lead_between_attempts_is_told_of_its_bot_only_in_its_next_attempt() {
    let (state, lead, calls) = delegated(true).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let bot = insert_bound(&state, "bot").await;
    let lead_session = NoticeTarget::Session {
        agent_id: "opencode".into(),
        asid: ASID.into(),
    };
    state.tasks.notify(&bot, &lead_session).await;
    state.tasks.follow(&state, &quota()).await;
    let before = calls.prompts.lock().unwrap().len();

    let done = TaskChange {
        to: TaskState::Done,
        summary: Some("built the parser".into()),
        ..TaskChange::default()
    };
    state.tasks.move_to(&bot, done).await.unwrap();
    super::notices::deliver(&state).await;

    assert_eq!(
        calls.prompts.lock().unwrap().len(),
        before,
        "nothing reaches the ended attempt's session"
    );
    assert_eq!(
        state.tasks.attempts(&lead).await.unwrap()[0].end_requested,
        None
    );

    let spec = numbered(&state, &lead, codex_attempt(None)).await;
    state
        .tasks
        .begin_attempt(&state, &lead, spec)
        .await
        .unwrap();
    super::notices::deliver(&state).await;
    super::notices::deliver(&state).await;
    let told = codex_prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.contains("built the parser"))
        .count();
    assert_eq!(told, 1, "the next attempt is told once");
}

#[tokio::test]
async fn a_task_settled_while_its_new_attempts_prompt_lands_gets_no_attempt() {
    let (state, id, _) = delegated(true).await;
    let gate = CallGate::new("send_prompt");
    let mut codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    codex.call_gate = Some(gate.clone());
    codex.session_deletion = true;
    let codex_calls = codex.calls.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state.tasks.follow(&state, &quota()).await;

    let spec = numbered(&state, &id, codex_attempt(None)).await;
    let opening = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move { state.tasks.begin_attempt(&state, &id, spec).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.waiting())
        .await
        .expect("the prompt was never sent");
    state.tasks.cancel(&state, &assistant(), &id).await.unwrap();
    gate.release();

    let started = tokio::time::timeout(Duration::from_secs(5), opening)
        .await
        .expect("the start never finished")
        .unwrap();
    assert!(started.is_err());
    assert_eq!(state_of(&state, &id).await, TaskState::Cancelled);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert!(attempts
        .iter()
        .all(|row| row.asid.as_deref() != Some("codex_new")));
    assert!(codex_calls.lock().unwrap().iter().any(|c| c == "interrupt"));
    assert!(codex_calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c == "delete_session codex_new"));
}

#[tokio::test]
async fn a_message_while_a_takeover_is_pending_is_refused_and_keeps_it() {
    let (state, id, calls) = delegated(true).await;
    busy(&state, ASID).await;
    asked_end(&state, &id).await;
    let sent = calls.prompts.lock().unwrap().len();

    let refused = state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await;
    assert!(matches!(refused, Err(TaskError::BetweenAttempts)));
    assert_eq!(calls.prompts.lock().unwrap().len(), sent);
    // A turn sent some other way does not withdraw it either.
    state.tasks.on_turn_sent(&id).await;

    interrupted(&state, ASID).await;
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
}

#[tokio::test]
async fn a_stop_of_a_resumed_turn_before_it_ran_ends_the_attempt() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    interrupted(&state, ASID).await;
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();

    // A person stops the resumed turn before the agent says it runs.
    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert!(attempts[0].ended_ms.is_some(), "nobody is left on the task");
    assert_eq!(attempts[0].end_reason.as_deref(), Some("interrupted"));
    assert!(state.tasks.between_attempts(&id).await);
}

#[tokio::test]
async fn a_failure_after_a_quick_freeze_and_resume_ends_only_the_attempt() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();

    // The agent reports the frozen turn's abort as a failure.
    let aborted = status(ASID, AgentSessionStatus::Failed, None);
    state.tasks.follow(&state, &aborted).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert!(attempts[0].ended_ms.is_some());
}

#[tokio::test]
async fn an_attempt_takes_exactly_the_number_it_was_minted_for() {
    // A task whose first attempt was never recorded.
    let (state, id) = bound(FakeAgent::new("opencode").with_sessions(&[(ASID, 1)])).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let n = state.tasks.next_attempt_number(&id).await.unwrap();
    assert_eq!(n, 2, "the session already working is attempt 1");

    // A number already used is refused, and nothing changes.
    let stale = AttemptSpec {
        n: 1,
        ..codex_attempt(None)
    };
    assert!(state.tasks.begin_attempt(&state, &id, stale).await.is_err());
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].ended_ms, None);

    let spec = AttemptSpec {
        n,
        ..codex_attempt(None)
    };
    let row = state.tasks.begin_attempt(&state, &id, spec).await.unwrap();
    assert_eq!(row.n, 2);
}

#[tokio::test]
async fn a_failed_start_never_makes_the_live_attempt_look_ended() {
    let (state, id, _) = delegated(true).await;
    let nobody = AttemptSpec {
        agent: "nobody".into(),
        ..numbered(&state, &id, codex_attempt(None)).await
    };
    assert!(state
        .tasks
        .begin_attempt(&state, &id, nobody)
        .await
        .is_err());

    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());
    assert!(state.tasks.attempt_ended(&id, 2).await.unwrap());
    assert!(state.tasks.attempt_ended(&id, 9).await.unwrap());
}

#[tokio::test]
async fn a_restart_reports_every_task_between_attempts_and_a_second_changes_nothing() {
    let opencode = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    let opencode_calls = opencode.calls.clone();
    let (state, _) = bound(opencode).await;
    let row = "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, \
               end_reason, end_requested) VALUES(?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)";
    let add = |task: &TaskId,
               n: &str,
               agent: &str,
               asid: &str,
               ended: Option<&str>,
               mark: Option<&str>| {
        vec![
            Some(task.0.clone()),
            Some(n.to_owned()),
            Some(agent.to_owned()),
            Some(asid.to_owned()),
            ended.map(|_| "2".to_owned()),
            ended.map(str::to_owned),
            mark.map(str::to_owned),
        ]
    };
    // Ended for quota before the restart; the kernel may never have heard.
    let waiting = insert_bound(&state, ASID).await;
    sql(
        &state,
        row,
        add(&waiting, "1", "opencode", ASID, Some("quota"), None),
    )
    .await;
    // A takeover asked and never seen.
    let taken = insert_bound(&state, ASID).await;
    let takeover = serde_json::to_string(&AttemptEnd::TakenOver).unwrap();
    sql(
        &state,
        row,
        add(&taken, "1", "opencode", ASID, None, Some(&takeover)),
    )
    .await;
    // A freeze asked and never seen.
    let frozen = insert_bound(&state, ASID).await;
    sql(
        &state,
        row,
        add(&frozen, "1", "opencode", ASID, None, Some("suspend")),
    )
    .await;
    // A new attempt bound but never prompted.
    let starting = insert_bound(&state, "fresh").await;
    sql(
        &state,
        row,
        add(&starting, "1", "opencode", ASID, Some("quota"), None),
    )
    .await;
    sql(
        &state,
        row,
        add(&starting, "2", "opencode", "fresh", None, Some("starting")),
    )
    .await;
    // A live attempt of an agent not attached yet, whose session is gone.
    let away = insert_bound(&state, "away").await;
    sql(&state, row, add(&away, "1", "claude", "away", None, None)).await;

    let first = state.tasks.reconcile_after_restart(&state).await;
    let after_first = ledger(&state).await;
    // The asked end's, the two quota ends', the frozen session's and the
    // failed start's sessions are each stopped once; the asked end's again
    // by the sweep, as the end was made with no stop seen.
    let stopped = opencode_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| *c == "interrupt")
        .count();
    let second = state.tasks.reconcile_after_restart(&state).await;

    let mut reported: Vec<(String, u32)> = first.iter().map(|e| (e.task_id.clone(), e.n)).collect();
    reported.sort();
    let mut expected = vec![
        (waiting.0.clone(), 1),
        (taken.0.clone(), 1),
        (starting.0.clone(), 1),
    ];
    expected.sort();
    assert_eq!(reported, expected);
    assert_eq!(first, second, "a second restart reports the same");
    assert_eq!(after_first, ledger(&state).await, "and changes nothing");
    assert_eq!(stopped, 6);
    let taken_rows = state.tasks.attempts(&taken).await.unwrap();
    assert_eq!(taken_rows[0].end_requested.as_deref(), Some("unstopped"));
    let frozen_rows = state.tasks.attempts(&frozen).await.unwrap();
    assert_eq!(frozen_rows[0].end_requested.as_deref(), Some("suspended"));
    let starting_rows = state.tasks.attempts(&starting).await.unwrap();
    assert_eq!(
        starting_rows.len(),
        1,
        "the start that never got its prompt is no attempt"
    );
    assert_eq!(state.tasks.attempts(&away).await.unwrap()[0].ended_ms, None);

    // Once its agent attaches, what waited for it is done.
    state
        .agent_runtime
        .attach_for_test(FakeAgent::new("claude").manager())
        .await;
    state.tasks.finish_restart_repairs(&state).await;
    assert!(state.tasks.attempts(&away).await.unwrap()[0]
        .ended_ms
        .is_some());
}

#[tokio::test]
async fn a_start_its_agent_never_answers_gives_up_and_frees_the_task() {
    let (state, id, _) = delegated(true).await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    state
        .agent_runtime
        .attach_for_test(held_codex(&gate).manager())
        .await;
    state.tasks.follow(&state, &quota()).await;

    let spec = numbered(&state, &id, codex_attempt(Some("m1"))).await;
    let started = tokio::time::timeout(
        Duration::from_secs(5),
        super::attempts::ATTEMPT_CALL_LIMIT.scope(
            Duration::from_millis(200),
            state.tasks.begin_attempt(&state, &id, spec),
        ),
    )
    .await
    .expect("the start was not bounded");
    assert!(started.is_err());

    // A start dropped while its agent hangs frees the task too.
    let spec = numbered(&state, &id, codex_attempt(Some("m1"))).await;
    let n = spec.n;
    let dropped = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move { state.tasks.begin_attempt(&state, &id, spec).await })
    };
    claimed(&state, &id, n).await;
    dropped.abort();
    let mut freed = false;
    for _ in 0..200 {
        if state.tasks.attempt_ended(&id, n).await.unwrap() {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(freed, "the dropped start still holds the task");

    let claude = FakeAgent::new("claude").with_sessions(&[("claude_new", 1)]);
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let spec = AttemptSpec {
        agent: "claude".into(),
        ..numbered(&state, &id, codex_attempt(None)).await
    };
    assert!(state.tasks.begin_attempt(&state, &id, spec).await.is_ok());
}

#[tokio::test]
async fn a_message_between_attempts_is_refused_with_its_own_code() {
    use tower::ServiceExt as _;
    let (state, id, _) = delegated(true).await;
    state.tasks.follow(&state, &quota()).await;

    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/tasks/{}/send", id.0))
        .header("content-type", "application/json");
    for (name, value) in crate::test_support::bearer_headers("token") {
        request = request.header(name.unwrap(), value);
    }
    let body = axum::body::Body::from(serde_json::json!({"message": "carry on"}).to_string());
    let response = super::routes::mount(axum::Router::new())
        .with_state(state.clone())
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "between_attempts");
}

/// An OpenCode fake whose session [`ASID`] reads `status`.
fn agent_reading(status: AgentSessionStatus) -> FakeAgent {
    let mut session = fake_session(ASID, 1);
    session.status = status;
    let mut agent = FakeAgent::new("opencode");
    agent.sessions = vec![session];
    agent
}

/// A child of `lead`'s session [`ASID`] that has just finished.
async fn finished_child(state: &AppState) {
    let bot = insert_bound(state, "bot").await;
    let lead_session = NoticeTarget::Session {
        agent_id: "opencode".into(),
        asid: ASID.into(),
    };
    state.tasks.notify(&bot, &lead_session).await;
    let done = TaskChange {
        to: TaskState::Done,
        summary: Some("built the parser".into()),
        ..TaskChange::default()
    };
    state.tasks.move_to(&bot, done).await.unwrap();
}

/// A takeover asked of `id`'s live attempt whose stop is not seen yet
/// (its interrupt timed out).
async fn asked_end(state: &AppState, id: &TaskId) {
    state.tasks.next_attempt_number(id).await.unwrap();
    let mark = serde_json::to_string(&AttemptEnd::TakenOver).unwrap();
    state
        .db
        .call({
            let id = id.0.clone();
            move |c| {
                c.execute(
                    "UPDATE task_attempts SET end_requested = ?2 \
                     WHERE task_id = ?1 AND ended_ms IS NULL",
                    rusqlite::params![id, mark],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();
}

/// Sweep now and after the mark limit.
async fn sweep_through_the_limits(state: &AppState) {
    let now = now_ms();
    for later in [0, 11 * 60_000] {
        state.tasks.sweep_attempts_at(state, now + later).await;
    }
}

#[tokio::test]
async fn a_stopped_read_after_a_restart_does_not_cancel_a_running_bot() {
    // The read never says running, as OpenCode's cannot; nobody saw it busy.
    let (state, id) = bound(agent_reading(AgentSessionStatus::Interrupted)).await;
    state.tasks.next_attempt_number(&id).await.unwrap();
    state.tasks.reconcile_after_restart(&state).await;

    sweep_through_the_limits(&state).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_resumed_turn_the_follower_missed_is_not_ended() {
    let (state, id) = bound(agent_reading(AgentSessionStatus::Idle)).await;
    state.tasks.next_attempt_number(&id).await.unwrap();
    // Frozen while idle, then resumed; the resumed turn's busy is never seen.
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();

    sweep_through_the_limits(&state).await;

    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());
    assert!(!state.tasks.awaits_next_attempt(&id).await);
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn an_asked_end_on_an_unreadable_session_waits() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.failing = true;
    let (state, id) = bound(agent).await;
    asked_end(&state, &id).await;

    sweep_through_the_limits(&state).await;

    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].ended_ms, None);
    assert!(attempts[0].end_requested.is_some());
}

#[tokio::test]
async fn an_asked_end_on_a_gone_session_is_made_after_the_limit() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.http_404 = vec![ASID.into()];
    let (state, id) = bound(agent).await;
    asked_end(&state, &id).await;
    let now = now_ms();
    state.tasks.sweep_attempts_at(&state, now).await;
    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());

    state
        .tasks
        .sweep_attempts_at(&state, now + 11 * 60_000)
        .await;

    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn a_start_dropped_while_its_clean_up_hangs_still_frees_the_task() {
    let (state, id, _) = delegated(true).await;
    let mut codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    codex.call_gate = Some(CallGate::new("send_prompt"));
    codex.interrupt_gate = Some(CallGate::new("interrupt"));
    codex.session_deletion = true;
    let codex_calls = codex.calls.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state.tasks.follow(&state, &quota()).await;

    let spec = numbered(&state, &id, codex_attempt(None)).await;
    let n = spec.n;
    let starting = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(
            super::attempts::ATTEMPT_CALL_LIMIT.scope(Duration::from_secs(1), async move {
                state.tasks.begin_attempt(&state, &id, spec).await
            }),
        )
    };
    // The prompt times out; the clean-up's stop hangs; the caller gives up.
    let mut cleaning = false;
    for _ in 0..500 {
        if codex_calls.lock().unwrap().iter().any(|c| c == "interrupt") {
            cleaning = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cleaning, "the clean-up never began");
    starting.abort();

    assert!(state.tasks.attempt_ended(&id, n).await.unwrap());
    // The clean-up cut short is done again: the session is deleted.
    let mut deleted = false;
    for _ in 0..200 {
        if codex_calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "delete_session codex_new")
        {
            deleted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(deleted, "the started session was left behind");
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_new", 1)]);
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let spec = AttemptSpec {
        agent: "claude".into(),
        ..numbered(&state, &id, codex_attempt(None)).await
    };
    assert!(state.tasks.begin_attempt(&state, &id, spec).await.is_ok());
}

#[tokio::test]
async fn an_end_is_made_only_once_the_agent_answered_its_interrupt() {
    // The read never says running, and the follower missed the turn.
    let mut agent = agent_reading(AgentSessionStatus::Idle);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let gate = agent.interrupt_gate.clone().unwrap();
    let calls = agent.calls.clone();
    let (state, id) = bound(agent).await;
    state.tasks.next_attempt_number(&id).await.unwrap();

    let asking = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move {
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.waiting())
        .await
        .expect("the interrupt was never sent");
    assert!(calls.lock().unwrap().iter().any(|c| c == "interrupt"));
    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());

    gate.release();
    let asked = tokio::time::timeout(Duration::from_secs(5), asking)
        .await
        .expect("the interrupt never finished")
        .unwrap();
    assert!(matches!(asked, Ok(true)), "{asked:?}");
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_running_turn_whose_agent_answers_early_ends_only_at_its_stop() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;

    let asking = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(
            super::attempts::STOP_WAIT_LIMIT.scope(Duration::from_secs(5), async move {
                state
                    .tasks
                    .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
                    .await
            }),
        )
    };
    // The agent took the interrupt at once; the turn is still unwinding.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());

    interrupted(&state, ASID).await;
    let asked = tokio::time::timeout(Duration::from_secs(2), asking)
        .await
        .expect("the stop was not taken")
        .unwrap();
    assert!(matches!(asked, Ok(true)), "{asked:?}");
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn a_turn_that_never_reports_its_stop_is_ended_at_the_bound_and_stopped_again() {
    let (state, id, calls) = delegated(true).await;
    busy(&state, ASID).await;

    let asked = super::attempts::STOP_WAIT_LIMIT
        .scope(
            Duration::from_millis(300),
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        )
        .await;

    assert!(matches!(asked, Ok(true)), "{asked:?}");
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
    assert_eq!(attempts[0].end_requested.as_deref(), Some("unstopped"));
    state.tasks.sweep_attempts_at(&state, now_ms()).await;
    assert_eq!(calls.count("interrupt"), 2);
}

#[tokio::test]
async fn a_retry_of_a_kept_request_sends_the_interrupt_again() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let calls = agent.calls.clone();
    let (state, id) = bound(agent).await;
    busy(&state, ASID).await;
    let first = super::attempts::ATTEMPT_CALL_LIMIT
        .scope(
            Duration::from_millis(200),
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        )
        .await;
    assert!(first.is_err());

    let retry = super::attempts::STOP_WAIT_LIMIT
        .scope(
            Duration::from_millis(200),
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        )
        .await;

    assert!(matches!(retry, Ok(true)), "{retry:?}");
    let interrupts = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| *c == "interrupt")
        .count();
    assert_eq!(interrupts, 2);
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_first_ask_recorded_in_the_future_waits_no_longer_than_the_stop_wait() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let (state, id) = bound(agent).await;
    busy(&state, ASID).await;
    let first = super::attempts::ATTEMPT_CALL_LIMIT
        .scope(
            Duration::from_millis(200),
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        )
        .await;
    assert!(first.is_err());
    // A clock that went back since, or a stored time that is wrong.
    let later = (now_ms() + 24 * 60 * 60 * 1000).to_string();
    sql(
        &state,
        "UPDATE task_attempts SET end_asked_ms = CAST(?1 AS INTEGER)",
        vec![Some(later)],
    )
    .await;

    let retry = tokio::time::timeout(
        Duration::from_secs(5),
        super::attempts::STOP_WAIT_LIMIT.scope(
            Duration::from_millis(300),
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        ),
    )
    .await
    .expect("waited past the stop wait");

    assert!(matches!(retry, Ok(true)), "{retry:?}");
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_late_stop_after_an_adapter_timeout_is_the_end_asked() {
    // A timeout, and every answer that may work later: none is a refusal.
    let errors = [
        AgentError::Network("the request timed out".into()),
        AgentError::RequestFailed("HTTP 429 Too Many Requests: slow down".into()),
        AgentError::RequestFailed("HTTP 403 Forbidden: not now".into()),
        AgentError::RequestFailed("HTTP 409 Conflict: busy".into()),
        AgentError::RequestFailed("HTTP 503 Service Unavailable: restarting".into()),
        AgentError::RequestFailed("HTTP 4xx: unreadable".into()),
        AgentError::OpenRequired("open the session first".into()),
    ];
    for error in errors {
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.interrupt_error = Some(error.clone());
        let (state, id) = bound(agent).await;
        busy(&state, ASID).await;

        let asked = state
            .tasks
            .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
            .await;
        assert!(asked.is_err(), "{error}");
        let attempts = state.tasks.attempts(&id).await.unwrap();
        assert!(
            attempts[0].end_requested.is_some(),
            "{error}: the request was withdrawn"
        );

        interrupted(&state, ASID).await;

        assert_eq!(state_of(&state, &id).await, TaskState::Working, "{error}");
        let attempts = state.tasks.attempts(&id).await.unwrap();
        assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
    }
}

#[tokio::test]
async fn a_refused_retry_keeps_the_end_asked() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_error = Some(AgentError::InvalidRequest("refused".into()));
    let (state, id) = bound(agent).await;
    busy(&state, ASID).await;
    asked_end(&state, &id).await;

    let retry = state
        .tasks
        .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
        .await;

    assert!(retry.is_err());
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert!(
        attempts[0].end_requested.is_some(),
        "the request was withdrawn"
    );
    assert_eq!(attempts[0].ended_ms, None);
}

#[tokio::test]
async fn a_call_that_loses_to_a_concurrent_end_waits_for_its_stop() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state.tasks.next_attempt_number(&id).await.unwrap();
    let read_before = state.tasks.attempts(&id).await.unwrap().remove(0);
    // The concurrent call marked it first, and waits for the stop.
    asked_end(&state, &id).await;

    let losing = super::attempts::STOP_WAIT_LIMIT.scope(
        Duration::from_secs(3600),
        state
            .tasks
            .interrupt_attempt(&state, &id, read_before, Some(&AttemptEnd::TakenOver)),
    );
    tokio::pin!(losing);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut losing)
            .await
            .is_err(),
        "answered while the turn was still running"
    );

    interrupted(&state, ASID).await;
    let asked = tokio::time::timeout(Duration::from_secs(2), losing)
        .await
        .expect("the stop was not taken");
    assert!(matches!(asked, Ok(true)), "{asked:?}");
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_retry_after_the_bound_makes_the_end_at_once() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    let wait = Duration::from_millis(1200);
    // The caller's own timeout is shorter than the wait.
    let first = tokio::time::timeout(
        Duration::from_millis(150),
        super::attempts::STOP_WAIT_LIMIT.scope(
            wait,
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        ),
    )
    .await;
    assert!(first.is_err());
    tokio::time::sleep(wait).await;

    let retry = tokio::time::timeout(
        Duration::from_millis(800),
        super::attempts::STOP_WAIT_LIMIT.scope(
            wait,
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        ),
    )
    .await
    .expect("the retry waited from zero again");

    assert!(matches!(retry, Ok(true)), "{retry:?}");
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn an_idle_session_with_nothing_to_interrupt_is_frozen_and_can_be_ended() {
    let errors = [
        // As Codex and T3 answer an interrupt of an idle session.
        AgentError::NothingToInterrupt("no active turn".into()),
        // As ACP answers for a session it no longer holds, which it still reads.
        AgentError::SessionNotFound("not retained".into()),
    ];
    for error in errors {
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.interrupt_error = Some(error.clone());
        let (state, id) = bound(agent).await;
        // Seen busy last: the agent's answer is what counts.
        busy(&state, ASID).await;

        let frozen = state.tasks.request_interrupt(&state, &id, None).await;
        assert!(matches!(frozen, Ok(true)), "{error}: {frozen:?}");
        let attempts = state.tasks.attempts(&id).await.unwrap();
        assert_eq!(attempts[0].end_requested.as_deref(), Some("suspended"));

        let ended = state
            .tasks
            .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
            .await;
        assert!(matches!(ended, Ok(true)), "{error}: {ended:?}");
        assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
    }
}

#[tokio::test]
async fn a_resume_while_the_sweep_runs_is_not_interrupted() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let gate = agent.interrupt_gate.clone().unwrap();
    let calls = agent.calls.clone();
    let (state, id) = bound(agent).await;
    state.tasks.next_attempt_number(&id).await.unwrap();
    // A freeze whose stop is not seen yet.
    sql(
        &state,
        "UPDATE task_attempts SET end_requested = 'suspend' WHERE task_id = ?1",
        vec![Some(id.0.clone())],
    )
    .await;
    // A row the pass reaches first, whose stop the gate holds.
    sql(
        &state,
        "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason, \
         end_requested) VALUES('0', 1, 'opencode', 'earlier', 1, 1, 'taken_over', 'unstopped')",
        Vec::new(),
    )
    .await;

    let sweeping = {
        let state = state.clone();
        tokio::spawn(async move { state.tasks.sweep_attempts_at(&state, now_ms()).await })
    };
    gate.waiting().await;
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();
    gate.release();
    sweeping.await.unwrap();

    let interrupts = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| *c == "interrupt")
        .count();
    assert_eq!(interrupts, 1, "the resumed turn was interrupted");
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(
        attempts[0].end_requested.as_deref(),
        Some("resumed_pending")
    );
}

#[tokio::test]
async fn an_end_asked_while_the_agent_is_not_attached_waits() {
    let state = test_state("admin", Vec::new());
    let id = insert_bound(&state, ASID).await;
    state.tasks.next_attempt_number(&id).await.unwrap();

    let asked = state
        .tasks
        .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
        .await;

    assert!(asked.is_err());
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].ended_ms, None);
    assert!(attempts[0].end_requested.is_some());
}

#[tokio::test]
async fn an_interrupt_the_agent_refuses_is_withdrawn() {
    let errors = [
        AgentError::InvalidRequest("the agent refused the stop".into()),
        AgentError::RequestFailed("HTTP 400 Bad Request: no such route".into()),
    ];
    for error in errors {
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.interrupt_error = Some(error.clone());
        let (state, id) = bound(agent).await;
        busy(&state, ASID).await;

        let asked = state
            .tasks
            .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
            .await;

        assert!(asked.is_err(), "{error}");
        let attempts = state.tasks.attempts(&id).await.unwrap();
        assert_eq!(attempts[0].end_requested, None, "{error}");
        assert_eq!(attempts[0].ended_ms, None);
    }
}

#[tokio::test]
async fn a_stop_that_lands_after_its_interrupt_timed_out_is_the_end_asked() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let (state, id) = bound(agent).await;
    busy(&state, ASID).await;

    let asked = tokio::time::timeout(
        Duration::from_secs(5),
        super::attempts::ATTEMPT_CALL_LIMIT.scope(
            Duration::from_millis(200),
            state
                .tasks
                .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver)),
        ),
    )
    .await
    .expect("the interrupt was not bounded");
    assert!(asked.is_err());

    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
}

#[tokio::test]
async fn an_interrupt_whose_end_was_seen_meanwhile_succeeds() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let gate = agent.interrupt_gate.clone().unwrap();
    let (state, id) = bound(agent).await;
    busy(&state, ASID).await;

    let asking = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(super::attempts::ATTEMPT_CALL_LIMIT.scope(
            Duration::from_millis(500),
            async move {
                state
                    .tasks
                    .request_interrupt(&state, &id, Some(&AttemptEnd::TakenOver))
                    .await
            },
        ))
    };
    tokio::time::timeout(Duration::from_secs(5), gate.waiting())
        .await
        .expect("the interrupt was never sent");
    interrupted(&state, ASID).await;
    let asked = tokio::time::timeout(Duration::from_secs(5), asking)
        .await
        .expect("the interrupt was not bounded")
        .unwrap();

    assert!(matches!(asked, Ok(true)), "{asked:?}");
    assert!(state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_takeover_goes_on_when_the_old_session_does_not_answer() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let opencode_calls = agent.calls.clone();
    let (state, id) = bound(agent).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let spec = numbered(&state, &id, codex_attempt(None)).await;
    let started = tokio::time::timeout(
        Duration::from_secs(5),
        super::attempts::ATTEMPT_CALL_LIMIT.scope(
            Duration::from_millis(200),
            state.tasks.begin_attempt(&state, &id, spec),
        ),
    )
    .await
    .expect("the takeover was not bounded");

    assert_eq!(started.unwrap().n, 2);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
    assert_eq!(attempts[0].end_requested.as_deref(), Some("unstopped"));
    assert_eq!(attempts[1].ended_ms, None);

    let interrupts = || {
        opencode_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == "interrupt")
            .count()
    };
    // The sweep stops the old session again, and again, until the mark
    // limit has passed with the stop confirmed.
    let now = now_ms();
    state.tasks.sweep_attempts_at(&state, now).await;
    assert_eq!(interrupts(), 2);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_requested.as_deref(), Some("unstopped"));

    state
        .tasks
        .sweep_attempts_at(&state, now + 11 * 60_000)
        .await;
    assert_eq!(interrupts(), 3);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_requested, None);
}

#[tokio::test]
async fn a_takeover_dropped_at_its_interrupt_leaves_the_old_session_to_the_sweep() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let gate = agent.interrupt_gate.clone().unwrap();
    let (state, id) = bound(agent).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let spec = numbered(&state, &id, codex_attempt(None)).await;
    let starting = {
        let (state, id) = (state.clone(), id.clone());
        tokio::spawn(async move { state.tasks.begin_attempt(&state, &id, spec).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.waiting())
        .await
        .expect("the old session was never stopped");
    starting.abort();
    let _ = starting.await;

    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_reason.as_deref(), Some("taken_over"));
    assert_eq!(attempts[0].end_requested.as_deref(), Some("unstopped"));
}

#[tokio::test]
async fn a_session_left_unstopped_is_stopped_after_its_task_ended() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.interrupt_gate = Some(CallGate::new("interrupt"));
    let opencode_calls = agent.calls.clone();
    let (state, id) = bound(agent).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let spec = numbered(&state, &id, codex_attempt(None)).await;
    super::attempts::ATTEMPT_CALL_LIMIT
        .scope(
            Duration::from_millis(200),
            state.tasks.begin_attempt(&state, &id, spec),
        )
        .await
        .unwrap();
    let cancel = TaskChange {
        to: TaskState::Cancelled,
        ..TaskChange::default()
    };
    state.tasks.move_to(&id, cancel).await.unwrap();

    state.tasks.reconcile_after_restart(&state).await;

    let interrupts = opencode_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| *c == "interrupt")
        .count();
    assert_eq!(interrupts, 2);
}

#[tokio::test]
async fn a_message_sent_as_the_attempt_ended_is_refused() {
    let (state, id) = {
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.call_gate = Some(CallGate::new("send_prompt"));
        let gate = agent.call_gate.clone().unwrap();
        let (state, id) = bound(agent).await;
        state.tasks.next_attempt_number(&id).await.unwrap();
        let sending = {
            let (state, id) = (state.clone(), id.clone());
            tokio::spawn(async move {
                state
                    .tasks
                    .send_to_task(&state, &assistant(), false, &id, "carry on", None)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), gate.waiting())
            .await
            .expect("the message was never sent");
        // The attempt runs out of quota while the message is on its way.
        state.tasks.follow(&state, &quota()).await;
        gate.release();
        let sent = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .expect("the send never finished")
            .unwrap();
        assert!(matches!(sent, Err(TaskError::BetweenAttempts)), "{sent:?}");
        (state, id)
    };
    // A sweep passes; the turn the message began runs, then the gateway's
    // stop lands.
    state.tasks.sweep_attempts_at(&state, now_ms()).await;
    busy(&state, ASID).await;
    interrupted(&state, ASID).await;
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_requested, None, "the stop was seen");
    assert!(state.tasks.between_attempts(&id).await);
}

#[tokio::test]
async fn a_second_quota_failure_after_a_turn_in_an_ended_session_keeps_the_task_waiting() {
    let (state, id, _) = delegated(true).await;
    state.tasks.follow(&state, &quota()).await;
    // A turn runs in the ended session and runs out of quota again.
    busy(&state, ASID).await;
    state.tasks.follow(&state, &quota()).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
    assert!(state.tasks.between_attempts(&id).await);
    // A failure read later without its error does not fail the task.
    let failed = status(ASID, AgentSessionStatus::Failed, None);
    state.tasks.follow(&state, &failed).await;
    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn a_message_to_a_failed_run_task_is_refused() {
    let (state, id, calls) = delegated(true).await;
    let failed = status(ASID, AgentSessionStatus::Failed, None);
    state.tasks.follow(&state, &failed).await;
    assert_eq!(state_of(&state, &id).await, TaskState::Failed);
    let sent = calls.prompts.lock().unwrap().len();

    let refused = state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "try again", None)
        .await;

    assert!(
        matches!(refused, Err(TaskError::BetweenAttempts)),
        "{refused:?}"
    );
    assert_eq!(calls.prompts.lock().unwrap().len(), sent);
    assert_eq!(state_of(&state, &id).await, TaskState::Failed);
}

#[tokio::test]
async fn a_retry_during_a_quick_freeze_does_not_cancel_the_task() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();

    // The frozen turn backs off once more before its stop arrives.
    let retry = status(ASID, AgentSessionStatus::Retry, None);
    state.tasks.follow(&state, &retry).await;
    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn a_second_reconcile_does_not_fail_a_start_in_flight() {
    let (state, id, _) = delegated(true).await;
    state.tasks.reconcile_after_restart(&state).await;
    // A start begins while the gateway runs.
    sql(
        &state,
        "INSERT INTO task_attempts(task_id, n, agent, started_ms) VALUES(?1, 2, 'codex', 1)",
        vec![Some(id.0.clone())],
    )
    .await;

    state.tasks.reconcile_after_restart(&state).await;

    assert!(!state.tasks.attempt_ended(&id, 2).await.unwrap());
}

#[tokio::test]
async fn a_second_reconcile_leaves_a_pending_end_to_its_stop() {
    let (state, id, _) = delegated(true).await;
    state.tasks.reconcile_after_restart(&state).await;
    asked_end(&state, &id).await;

    state.tasks.reconcile_after_restart(&state).await;

    assert!(!state.tasks.attempt_ended(&id, 1).await.unwrap());
}

#[tokio::test]
async fn a_freeze_resumed_before_a_restart_survives_it() {
    let (state, id, _) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    state
        .tasks
        .send_to_task(&state, &assistant(), false, &id, "carry on", None)
        .await
        .unwrap();

    state.tasks.reconcile_after_restart(&state).await;
    // The freeze's own stop arrives after the restart.
    interrupted(&state, ASID).await;

    assert_eq!(state_of(&state, &id).await, TaskState::Working);
}

#[tokio::test]
async fn a_second_sweep_while_one_runs_returns_at_once() {
    let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
    agent.session_gate = Some(std::sync::Arc::new(tokio::sync::Notify::new()));
    let (state, id) = bound(agent).await;
    state.tasks.next_attempt_number(&id).await.unwrap();
    // A freeze asked, its stop not seen yet.
    sql(
        &state,
        "UPDATE task_attempts SET end_requested = 'suspend' WHERE task_id = ?1",
        vec![Some(id.0.clone())],
    )
    .await;
    let first = {
        let state = state.clone();
        tokio::spawn(async move { state.tasks.sweep_attempts_at(&state, now_ms()).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    let second = tokio::time::timeout(
        Duration::from_secs(1),
        state.tasks.sweep_attempts_at(&state, now_ms()),
    )
    .await;

    first.abort();
    assert!(second.is_ok(), "the second sweep waited for the first");
}

#[tokio::test]
async fn a_notice_waits_while_the_ledger_cannot_be_read() {
    let (state, _) = bound(FakeAgent::new("opencode").with_sessions(&[(ASID, 1)])).await;
    sql(&state, "DROP TABLE task_attempts", Vec::new()).await;

    assert!(state.tasks.holds_notices(ASID).await);
}

#[tokio::test]
async fn a_restart_sends_notices_of_earlier_sessions_to_the_live_one() {
    let (state, lead, _) = delegated(true).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let bot = insert_bound(&state, "bot").await;
    let lead_session = NoticeTarget::Session {
        agent_id: "opencode".into(),
        asid: ASID.into(),
    };
    state.tasks.notify(&bot, &lead_session).await;
    state.tasks.follow(&state, &quota()).await;
    // The next attempt was recorded, but the gateway stopped before its
    // notices were moved.
    sql(
        &state,
        "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms) \
         VALUES(?1, 2, 'codex', 'codex_new', 1)",
        vec![Some(lead.0.clone())],
    )
    .await;
    let done = TaskChange {
        to: TaskState::Done,
        summary: Some("built the parser".into()),
        ..TaskChange::default()
    };
    state.tasks.move_to(&bot, done).await.unwrap();

    state.tasks.reconcile_after_restart(&state).await;
    super::notices::deliver(&state).await;

    let told = codex_prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.contains("built the parser"))
        .count();
    assert_eq!(told, 1);
}

#[tokio::test]
async fn a_done_task_drops_a_pending_end() {
    let (state, id, _) = delegated(true).await;
    asked_end(&state, &id).await;

    state
        .tasks
        .complete(&id, "built", super::service::Outcome::Done)
        .await
        .unwrap();

    let attempts = state.tasks.attempts(&id).await.unwrap();
    assert_eq!(attempts[0].end_requested, None);
    assert_eq!(attempts[0].ended_ms, None);
}

#[tokio::test]
async fn a_frozen_bot_is_not_woken_by_a_notice() {
    let (state, id, calls) = delegated(true).await;
    busy(&state, ASID).await;
    state
        .tasks
        .request_interrupt(&state, &id, None)
        .await
        .unwrap();
    interrupted(&state, ASID).await;
    let before = calls.prompts.lock().unwrap().len();

    finished_child(&state).await;
    super::notices::deliver(&state).await;

    assert_eq!(calls.prompts.lock().unwrap().len(), before);
}

#[tokio::test]
async fn a_new_attempt_stops_a_session_that_ran_again() {
    let (state, id, calls) = delegated(true).await;
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state.tasks.follow(&state, &quota()).await;
    busy(&state, ASID).await;
    let before = calls.count("interrupt");

    let spec = numbered(&state, &id, codex_attempt(None)).await;
    state.tasks.begin_attempt(&state, &id, spec).await.unwrap();

    assert_eq!(calls.count("interrupt"), before + 1);
}

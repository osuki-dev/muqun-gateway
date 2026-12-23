//! Runs through the kernel end to end: the real `decide`, the real effects
//! and the real task layer, with fake agents.
use crate::orchestration::Phase;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::{call, request, state};
use crate::orchestration::kernel::{self, types::AttemptEnd, types::Input};
use crate::orchestration::store;
use crate::tasks::domain::{
    ForwardingContext, PrincipalKind, Requested, TaskId, TaskOrigin, TaskPrincipal, TaskState,
};
use crate::tasks::service::{DelegateRequest, Delivery};
use crate::test_support::FakeAgent;
use crate::AppState;

/// A fake agent of `kind` with Muqun's MCP tools.
fn agent(kind: &'static str) -> FakeAgent {
    let mut agent = FakeAgent::new(kind);
    agent.mcp = Some(std::sync::Arc::new(std::sync::Mutex::new(
        crate::test_support::FakeMcp {
            connected: true,
            ..Default::default()
        },
    )));
    // Takes a credential of each session's own, as a delegation needs.
    agent.scoped = Some(std::sync::Arc::default());
    agent
}

/// The principal a Lead's MCP calls act as.
fn lead_principal() -> TaskPrincipal {
    TaskPrincipal {
        kind: PrincipalKind::Assistant,
        id: "lead-session".into(),
    }
}

/// A started run led by fake `claude`, with the kernel and its feed
/// running: the run id and the Lead's task.
async fn started(state: &AppState, goal: &str) -> (String, TaskId) {
    kernel::spawn(state.clone());
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = goal.into();
    req.coordinator = "claude".into();
    let (status, body) = call(state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    (run_id, lead)
}

/// The run once `done` says so, within 10 s.
async fn until(state: &AppState, run_id: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let run = store::read(&state.db, run_id.to_owned())
            .await
            .unwrap()
            .unwrap();
        let value = serde_json::to_value(&run).unwrap();
        if done(&value) {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never {what}: {value:#}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The run as `GET /api/orchestrations/{id}` shows it.
async fn shown(state: &AppState, run_id: &str) -> Value {
    let path = format!("/api/orchestrations/{run_id}");
    let (status, view) = call(state, "token", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    view
}

fn shown_item<'a>(view: &'a Value, task: &TaskId) -> &'a Value {
    view["items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["task_id"] == task.0.as_str()))
        .unwrap_or(&Value::Null)
}

fn phase(run: &Value) -> &str {
    run["state"]["mao_phase"].as_str().unwrap_or_default()
}

fn item<'a>(run: &'a Value, task: &TaskId) -> &'a Value {
    run["state"]["items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["task_id"] == task.0.as_str()))
        .unwrap_or(&Value::Null)
}

/// The Lead delegates a Bot to fake `codex`, as its `tasks.delegate` does:
/// seated in the Lead's run.
async fn delegate_bot(state: &AppState, lead: &TaskId, goal: &str) -> TaskId {
    TaskId(try_delegate_bot(state, lead, goal).await.unwrap().task_id)
}

async fn try_delegate_bot(
    state: &AppState,
    lead: &TaskId,
    goal: &str,
) -> Result<crate::tasks::service::TaskView, crate::tasks::service::TaskError> {
    try_delegate_bot_as(state, lead, goal, "codex").await
}

/// [`try_delegate_bot`] to `agent`, with no model named.
async fn try_delegate_bot_as(
    state: &AppState,
    lead: &TaskId,
    goal: &str,
    agent: &str,
) -> Result<crate::tasks::service::TaskView, crate::tasks::service::TaskError> {
    try_delegate_bot_on(state, lead, goal, agent, None).await
}

/// [`try_delegate_bot_as`] on computer `machine`.
async fn try_delegate_bot_on(
    state: &AppState,
    lead: &TaskId,
    goal: &str,
    agent: &str,
    machine: Option<&str>,
) -> Result<crate::tasks::service::TaskView, crate::tasks::service::TaskError> {
    try_delegate_bot_with(state, lead, goal, agent, None, machine).await
}

/// [`try_delegate_bot_on`] naming `model`.
async fn try_delegate_bot_with(
    state: &AppState,
    lead: &TaskId,
    goal: &str,
    agent: &str,
    model: Option<&str>,
    machine: Option<&str>,
) -> Result<crate::tasks::service::TaskView, crate::tasks::service::TaskError> {
    try_delegate_bot_spec(state, lead, goal, agent, model, machine, None).await
}

/// [`try_delegate_bot_with`] giving the Bot `spec`.
async fn try_delegate_bot_spec(
    state: &AppState,
    lead: &TaskId,
    goal: &str,
    agent: &str,
    model: Option<&str>,
    machine: Option<&str>,
    spec: Option<kernel::types::WorkSpec>,
) -> Result<crate::tasks::service::TaskView, crate::tasks::service::TaskError> {
    let run_id = state.tasks.run_of(lead).await.unwrap().unwrap();
    state
        .tasks
        .delegate_with(
            state,
            Requested {
                forwarding: ForwardingContext::Resolved,
                by: lead_principal(),
                origin: TaskOrigin::Agent,
                parent: Some(lead.clone()),
                name: None,
                server_id: None,
            },
            DelegateRequest {
                computer_ids: vec![],
                goal: goal.into(),
                cwd: Some(std::env::temp_dir().to_string_lossy().into_owned()),
                agent_id: Some(agent.into()),
                mode: None,
                model: model.map(str::to_owned),
                variant: None,
                machine: machine.map(str::to_owned),
                label: Some("Bot work".into()),
                mentions: vec![],
                client_ref: None,
                session_id: None,
                attachments: vec![],
                delivery: Some(Delivery::Session),
                spec,
            },
            None,
            None,
            true,
            None,
            Some(&crate::tasks::attempts::RunSeat {
                run_id,
                role: crate::orchestration::kernel::types::Role::Bot,
            }),
        )
        .await
}

/// What each session of an agent was opened with (its `scoped` record).
type Opened = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

/// The bearer token each run session was opened with, in order.
fn tokens(opened: &Opened) -> Vec<String> {
    opened
        .lock()
        .unwrap()
        .iter()
        .filter_map(|servers| {
            servers[0]["headers"][0]["value"]
                .as_str()?
                .strip_prefix("Bearer ")
                .map(str::to_owned)
        })
        .collect()
}

/// Whether `/mcp` serves `token`'s holder its tools.
async fn served(state: &AppState, token: &str) -> bool {
    use tower::ServiceExt as _;
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
            "io.modelcontextprotocol/clientCapabilities": {}
        } }
    });
    let mut request = axum::extract::Request::post(crate::mcp::MCP_PATH)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("host", "127.0.0.1:23999")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/list")
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:5".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let app = axum::Router::new()
        .merge(crate::mcp::mount(axum::Router::new()))
        .with_state(state.clone());
    app.oneshot(request).await.unwrap().status() == StatusCode::OK
}

/// `token` loses its `TokenBinding::Run` authority within 10 s while keeping
/// ordinary local `/mcp` access (`200 OK`, never `403 invalid_token`).
async fn until_refused(state: &AppState, token: &str, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let _ = served(state, token).await;
        let downgraded = matches!(
            state.mcp_tokens.resolve(token).await,
            Ok(crate::mcp::tokens::Resolved::Live(session))
                if matches!(session.binding, crate::mcp::tokens::TokenBinding::Runtime { .. })
        );
        if downgraded {
            assert!(
                served(state, token).await,
                "{what} should stay 200 OK after losing run authority"
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what} still held run authority"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_finished_runs_credentials_are_refused() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    let (claude_opened, codex_opened) = (
        claude.scoped.clone().unwrap(),
        codex.scoped.clone().unwrap(),
    );
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    let (lead_token, bot_token) = (
        tokens(&claude_opened)[0].clone(),
        tokens(&codex_opened)[0].clone(),
    );
    assert!(served(&state, &lead_token).await, "the Lead's credential");
    assert!(served(&state, &bot_token).await, "the Bot's credential");
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    state
        .tasks
        .wait(&state, &lead_principal(), &bot, Duration::from_millis(10))
        .await
        .unwrap();
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
    until_refused(&state, &lead_token, "the Lead's credential").await;
    until_refused(&state, &bot_token, "the Bot's credential").await;
}

/// A run takes over a session that is still open for an earlier task (a
/// failed run's Lead task a later message reopened, or a run still live when
/// the person starts another): the earlier task is closed as superseded, but
/// its end must not strip the instruction the session was just given for the
/// new task, nor restart the agent's session under the prompt being sent.
/// Claude Code answered that prompt with -32002 and the run failed at its
/// first dispatch. The session is given the new run's credential in order,
/// before the prompt.
#[tokio::test]
async fn a_run_that_takes_over_a_session_with_an_open_task_dispatches_in_order() {
    let state = state();
    crate::tasks::driver::spawn_instruction_cleanup(state.clone());
    // The session the first run opens is one the agent can be asked about.
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let calls = claude.calls.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (first_run, first_lead) = started(&state, "Add a flag").await;
    let asid = shown(&state, &first_run).await["run"]["state"]["coder_asid"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Document the flag".into();
    req.coordinator = "claude".into();
    req.asid = Some(asid.clone());
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second_lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    assert_ne!(second_lead, first_lead);
    let now = state.tasks.task(&second_lead).await.unwrap().unwrap();
    assert_eq!(now.state, TaskState::Working, "{:?}", now.summary);
    let superseded = state.tasks.task(&first_lead).await.unwrap().unwrap();
    assert_eq!(superseded.state, TaskState::Done);
    // The cleanup has seen the superseded task's end.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let calls = calls.lock().unwrap().clone();
    let at = |call: &str| calls.iter().rposition(|made| made == call);
    assert_eq!(
        at(&format!("remove_instruction {asid} muqun-task")),
        None,
        "{calls:?}"
    );
    let refreshed = at(&format!("refresh_credentials {asid}")).expect("credential refreshed");
    let prompted = calls
        .iter()
        .rposition(|made| made.starts_with("send_prompt"))
        .expect("prompt sent");
    assert!(refreshed < prompted, "{calls:?}");
}

#[tokio::test]
async fn a_takeover_does_not_prompt_after_credential_refresh_fails() {
    let state = state();
    let mut claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    claude.credential_refresh_error = Some(crate::agents::ports::agent::AgentError::RequestFailed(
        "credential refresh refused".into(),
    ));
    let calls = claude.calls.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (first_run, _) =
        tokio::time::timeout(Duration::from_secs(10), started(&state, "Add a flag"))
            .await
            .expect("the original run must start");
    let asid = shown(&state, &first_run).await["run"]["state"]["coder_asid"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|made| made.starts_with("send_prompt"))
        .count();
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Document the flag".into();
    req.coordinator = "claude".into();
    req.asid = Some(asid.clone());
    let (status, body) = tokio::time::timeout(
        Duration::from_secs(10),
        call(&state, "token", "POST", "/api/orchestrations", json!(req)),
    )
    .await
    .expect("a failed refresh must return without hanging the request");
    assert_eq!(status, StatusCode::OK, "{body}");
    let second_lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    let failed = state.tasks.task(&second_lead).await.unwrap().unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    assert!(failed
        .summary
        .as_deref()
        .unwrap_or_default()
        .contains("credential refresh refused"));
    let made = calls.lock().unwrap();
    assert!(made
        .iter()
        .any(|call| call == &format!("refresh_credentials {asid}")));
    assert_eq!(
        made.iter()
            .filter(|made| made.starts_with("send_prompt"))
            .count(),
        before,
        "a failed credential refresh must not send the takeover prompt: {status} {body}"
    );
}

#[tokio::test]
async fn a_stopped_runs_credentials_are_refused() {
    let state = state();
    let claude = agent("claude");
    let claude_opened = claude.scoped.clone().unwrap();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    let token = tokens(&claude_opened)[0].clone();
    assert!(served(&state, &token).await);
    post(&state, &run_id, "cancel", json!({})).await;
    until_refused(&state, &token, "the Lead's credential").await;
    let rows = state.tasks.attempts(&lead).await.unwrap();
    assert!(rows.iter().all(|row| row.ended_ms.is_some()), "{rows:?}");
}

#[tokio::test]
async fn a_taken_over_attempts_credential_is_refused_and_the_new_one_works() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    let (claude_opened, codex_opened) = (
        claude.scoped.clone().unwrap(),
        codex.scoped.clone().unwrap(),
    );
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = start_pooled(&state, "taken-over-credential").await;
    let old = tokens(&claude_opened)[0].clone();
    assert!(served(&state, &old).await);
    quota_ends(&state, &run_id, &lead).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let new = loop {
        if let Some(new) = tokens(&codex_opened).first().cloned() {
            break new;
        }
        assert!(tokio::time::Instant::now() < deadline, "no new attempt");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    until_refused(&state, &old, "the taken-over attempt's credential").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !served(&state, &new).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the new credential never works"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_run_goes_from_its_lead_through_a_bot_and_the_gate_to_finished() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;

    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    // The Lead's own wait hands it the Bot's result.
    state
        .tasks
        .wait(&state, &lead_principal(), &bot, Duration::from_millis(10))
        .await
        .unwrap();
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    // The Lead's turn ends having heard the Bot: the gate runs and, with
    // nothing to verify and nobody independent to review, finishes.
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    let run = until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
    assert_eq!(
        run["state"]["gates"]["review"], "not_independent",
        "{run:#}"
    );
}

#[tokio::test]
async fn a_lead_that_has_not_heard_a_bot_is_not_gated() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    // Not finished: the Lead has a result it never read.
    let run = until(&state, &run_id, "the Lead's turn ends", |run| {
        item(run, &lead)["status"]["kind"] == "settled"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let run_now = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run_now.state.mao_phase, Phase::Approved, "{run:#}");
}

#[tokio::test]
async fn a_requirement_mid_turn_steers_the_lead_and_is_delivered() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    let deliveries = claude.deliveries.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    assert_eq!(
        state.tasks.task(&lead).await.unwrap().unwrap().state,
        TaskState::Working
    );
    let (status, body) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/requirement"),
        json!({"text": "Also handle the empty flag"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run = until(&state, &run_id, "the requirement is delivered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    assert!(
        prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("Also handle the empty flag")),
        "{run:#}"
    );
    assert_eq!(
        deliveries
            .lock()
            .unwrap()
            .last()
            .cloned()
            .flatten()
            .as_deref(),
        Some("steer")
    );
}

#[tokio::test]
async fn a_requirement_while_the_lead_is_idle_starts_its_turn() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    // A Bot still works, so the Lead's done turn leaves the run open.
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Waiting"))
        .await;
    until(&state, &run_id, "the Lead's turn ends", |run| {
        item(run, &lead)["status"]["state"] == "done"
    })
    .await;
    let (status, body) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/requirement"),
        json!({"text": "Also handle the empty flag"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run = until(&state, &run_id, "the requirement is delivered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    assert!(
        prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("Also handle the empty flag")),
        "{run:#}"
    );
    let task = state.tasks.task(&lead).await.unwrap().unwrap();
    assert!(!task.state.is_terminal(), "the Lead's turn was reopened");
}

#[tokio::test]
async fn a_takeover_starts_a_new_attempt_on_the_same_task_with_the_handoff() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    kernel::spawn(state.clone());
    let mut req = request();
    req.client_ref = "takeover-1".into();
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    req.shepherd_pool = vec![
        crate::orchestration::ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        crate::orchestration::ReviewerSpec {
            agent: "codex".into(),
            model: None,
            variant: None,
            machine: None,
        },
    ];
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    // The Lead's session fails with the agent's own 429: the ledger ends
    // the attempt and tells the run, which starts the next one.
    let first = state.tasks.attempts(&lead).await.unwrap()[0].clone();
    let failed = crate::agents::domain::AgentDomainEvent::StatusChanged {
        asid: crate::agents::domain::AgentSessionId(first.asid.clone().unwrap()),
        status: crate::agents::AgentSessionStatus::Failed,
        error: Some(crate::agents::domain::AgentErrorInfo {
            retry_after_ms: None,
            name: "APIError".into(),
            message: "Too many requests".into(),
            status: Some(429),
        }),
        seq: 0,
    };
    state.tasks.follow(&state, &failed).await;
    let run = until(&state, &run_id, "the takeover runs", |run| {
        item(run, &lead)["attempt"] == 2 && item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let rows = loop {
        let rows = state.tasks.attempts(&lead).await.unwrap();
        if rows.iter().any(|row| row.n == 2 && row.asid.is_some()) {
            break rows;
        }
        assert!(tokio::time::Instant::now() < deadline, "{run:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let second = rows.iter().find(|row| row.n == 2).unwrap();
    assert_eq!(second.agent, "codex");
    // The run's Lead session is the new one: a pause holds its wake-ups.
    let asid = second.asid.clone().unwrap();
    until(&state, &run_id, "the run names the new session", |run| {
        run["state"]["coder_asid"] == asid.as_str()
    })
    .await;
    let prompt = codex_prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap_or_default();
    assert!(prompt.contains("taking over"), "{prompt}");
    assert!(prompt.contains("Add a flag"), "{prompt}");
    // The view shows both attempts, and the Lead's session is the new one.
    let view = shown(&state, &run_id).await;
    let shown_lead = shown_item(&view, &lead);
    assert_eq!(shown_lead["role"], "lead", "{view:#}");
    assert_eq!(shown_lead["asid"], asid.as_str());
    let attempts = shown_lead["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2, "{view:#}");
    assert_eq!(attempts[0]["agent"], "claude");
    assert_eq!(attempts[0]["end_reason"], "quota");
    assert_eq!(attempts[1]["agent"], "codex");
    assert_eq!(attempts[1]["asid"], asid.as_str());
    assert!(attempts[1]["end_reason"].is_null());
}

/// Work a person's session asked for before a run seated it as Lead is
/// handed to the Lead's key at the session's next load, and is still no
/// part of the run: stopping the run cancels the Lead and the Bot the Lead
/// delegated in it, and leaves the earlier work running, readable by the
/// session whichever key it calls with afterwards.
#[tokio::test]
async fn stop_leaves_the_work_the_lead_session_asked_for_before_the_run() {
    use crate::tasks::domain::{NoticeTarget, Task, TaskBinding, TaskKind};
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let asid = shown(&state, &run_id).await["run"]["state"]["coder_asid"]
        .as_str()
        .unwrap()
        .to_owned();
    let shared = TaskPrincipal {
        kind: PrincipalKind::Assistant,
        id: "runtime:claude".into(),
    };
    let earlier = state
        .tasks
        .insert_for_test(&Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "asked for before the run".into(),
            cwd: Some("/work".into()),
            binding: TaskBinding::AgentSession {
                agent_id: "codex".into(),
                asid: "earlier-bot".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: shared.clone(),
            created_ms: 1_700_000_000_000,
            updated_ms: 1_700_000_000_000,
            seq: 1,
            parent: None,
            origin: TaskOrigin::Agent,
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
    let told = NoticeTarget::Session {
        agent_id: "claude".into(),
        asid: asid.clone(),
    };
    state.tasks.notify(&earlier, &told).await;
    // The load that gives the session its Lead credential.
    assert!(
        crate::mcp::run_tokens::servers_for_session(&state.db, "claude", &asid)
            .await
            .is_some()
    );
    let lead_key = TaskPrincipal {
        kind: PrincipalKind::Assistant,
        id: format!("run:{run_id}"),
    };
    assert!(state.tasks.owned(&lead_key, &earlier).await.is_ok());
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    let run = shown(&state, &run_id).await;
    assert!(
        item(&run, &earlier).is_null(),
        "the earlier work is no item of the run: {run}"
    );
    let (status, body) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/cancel"),
        Value::Null,
    )
    .await;
    assert!(status.is_success(), "{body}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while state.tasks.task(&bot).await.unwrap().unwrap().state != TaskState::Cancelled {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the run's Bot is cancelled with it"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let kept = state.tasks.task(&earlier).await.unwrap().unwrap();
    assert_eq!(kept.state, TaskState::Working, "{:?}", kept.summary);
    assert_eq!(kept.parent, None);
    assert_eq!(state.tasks.run_of(&earlier).await.unwrap(), None);
    assert_eq!(state.tasks.notice_of(&earlier).await, Some(told));
    // The run is over: the session's next load releases it, and the work
    // goes back to the shared key it calls with from then on.
    assert!(
        crate::mcp::run_tokens::servers_for_session(&state.db, "claude", &asid)
            .await
            .is_none()
    );
    assert!(state.tasks.owned(&shared, &earlier).await.is_ok());
    assert!(matches!(
        state.tasks.owned(&lead_key, &earlier).await,
        Err(crate::tasks::service::TaskError::NotYours)
    ));
}

#[tokio::test]
async fn stop_cancels_the_runs_tasks_and_ends_its_attempts() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    let (status, body) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/cancel"),
        Value::Null,
    )
    .await;
    assert!(status.is_success(), "{body}");
    until(&state, &run_id, "cancelled", |run| {
        phase(run) == "cancelled"
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let bot_task = state.tasks.task(&bot).await.unwrap().unwrap();
        let lead_ended = state.tasks.attempt_ended(&lead, 1).await.unwrap();
        let bot_ended = state.tasks.attempt_ended(&bot, 1).await.unwrap();
        if bot_task.state == TaskState::Cancelled && lead_ended && bot_ended {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the run's work was not stopped"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A stopped run still shows what it ran.
    let view = shown(&state, &run_id).await;
    assert!(
        view["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["task_id"] == bot.0.as_str()),
        "{view:#}"
    );
    assert_eq!(shown_item(&view, &bot)["state"], "cancelled", "{view:#}");
}

/// Two Leads for the pool, `claude` first; `codex` takes over.
fn pooled_request(client_ref: &str) -> crate::orchestration::Start {
    let spec = |agent: &str| crate::orchestration::ReviewerSpec {
        agent: agent.into(),
        model: None,
        variant: None,
        machine: None,
    };
    let mut req = request();
    req.client_ref = client_ref.into();
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    req.shepherd_pool = vec![spec("claude"), spec("codex")];
    req.agent_pool = vec![spec("codex")];
    req
}

async fn start_pooled(state: &AppState, client_ref: &str) -> (String, TaskId) {
    kernel::spawn(state.clone());
    let (status, body) = call(
        state,
        "token",
        "POST",
        "/api/orchestrations",
        json!(pooled_request(client_ref)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    (run_id, lead)
}

/// `task`'s live attempt ran out of quota, as the ledger reports it.
async fn quota_ends(state: &AppState, run_id: &str, task: &TaskId) {
    let ended = state
        .tasks
        .end_live_attempt(state, task, &AttemptEnd::Quota { resets_at_ms: None })
        .await
        .unwrap()
        .expect("a live attempt");
    kernel::submit(
        state,
        run_id,
        Input::AttemptEnded {
            task_id: task.0.clone(),
            n: ended.n,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        None,
    )
    .await
    .unwrap();
}

async fn post(state: &AppState, run_id: &str, what: &str, body: Value) -> Value {
    let (status, answer) = call(
        state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/{what}"),
        body,
    )
    .await;
    assert!(status.is_success(), "{what}: {status} {answer}");
    answer
}

fn prompted(prompts: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, text: &str) -> bool {
    prompts.lock().unwrap().iter().any(|p| p.contains(text))
}

#[tokio::test]
async fn cancel_during_a_background_pass_is_not_overwritten() {
    let state = state();
    let claude = agent("claude");
    // The new Lead's first prompt is held: the takeover's start is in
    // flight when the run is stopped.
    let gate = crate::test_support::CallGate::new("send_prompt");
    let mut codex = agent("codex");
    codex.call_gate = Some(gate.clone());
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = start_pooled(&state, "held-1").await;
    quota_ends(&state, &run_id, &lead).await;
    tokio::time::timeout(Duration::from_secs(10), gate.waiting())
        .await
        .expect("the takeover reaches its first prompt");

    let answer = post(&state, &run_id, "cancel", Value::Null).await;
    assert_eq!(answer["mao_phase"], "cancelled", "{answer}");
    gate.release();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let task = state.tasks.task(&lead).await.unwrap().unwrap();
        let live = state
            .tasks
            .attempts(&lead)
            .await
            .unwrap()
            .into_iter()
            .any(|row| row.ended_ms.is_none());
        if task.state == TaskState::Cancelled && !live {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the takeover outlived the stop"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    assert_eq!(run.state.mao_phase, Phase::Cancelled);
}

#[tokio::test]
async fn cancel_answers_202_past_its_wait_and_still_lands() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (run_id, _lead) = started(&state, "Add a flag").await;
    // Something holds the run: the kernel cannot take the stop in time.
    let held = crate::orchestration::locks::reconcile_lock(&run_id)
        .lock_owned()
        .await;
    let (status, answer) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/cancel"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    drop(held);
    until(&state, &run_id, "cancelled", |run| {
        phase(run) == "cancelled"
    })
    .await;
}

#[tokio::test]
async fn a_requirement_while_frozen_is_delivered_at_resume() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, _lead) = started(&state, "Add a flag").await;
    post(&state, &run_id, "pause", json!({"mode": "freeze"})).await;
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also handle the empty flag"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !prompted(&prompts, "Also handle the empty flag"),
        "sent while frozen"
    );
    let view = shown(&state, &run_id).await;
    assert_eq!(view["hold"]["kind"], "paused", "{view:#}");
    assert_eq!(view["hold"]["mode"], "freeze");
    assert!(view["hold"].get("fingerprint").is_none(), "{view:#}");
    let requirement = view["requirements"][0].as_object().unwrap();
    assert_eq!(requirement["text"], "Also handle the empty flag");
    assert_eq!(requirement["delivered"], false);
    // What the kernel tracks of its sending stays inside.
    assert_eq!(requirement.len(), 3, "{view:#}");
    let kept = view["run"]["state"].as_object().unwrap();
    for key in [
        "attention",
        "items",
        "hold",
        "gates",
        "requirements",
        "outbox",
        "lead_task_id",
        "lead_lost",
    ] {
        assert!(!kept.contains_key(key), "{key} shown: {view:#}");
    }
    post(&state, &run_id, "resume", json!({})).await;
    until(&state, &run_id, "the requirement is delivered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    assert!(prompted(&prompts, "Also handle the empty flag"));
}

#[tokio::test]
async fn a_requirement_while_paused_after_the_turn_waits_for_resume() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    post(&state, &run_id, "pause", json!({"mode": "after_turn"})).await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Paused here"))
        .await;
    until(&state, &run_id, "the pause settles", |run| {
        run["state"]["hold"]["settled"] == true
    })
    .await;
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also handle the empty flag"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !prompted(&prompts, "Also handle the empty flag"),
        "sent while paused"
    );
    post(&state, &run_id, "resume", json!({})).await;
    until(&state, &run_id, "the requirement is delivered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    assert!(prompted(&prompts, "Also handle the empty flag"));
}

#[tokio::test]
async fn a_requirement_while_paused_with_the_lead_between_attempts_goes_into_its_next_attempt() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = start_pooled(&state, "between-1").await;
    post(&state, &run_id, "pause", json!({"mode": "after_turn"})).await;
    quota_ends(&state, &run_id, &lead).await;
    until(&state, &run_id, "the Lead is between attempts", |run| {
        item(run, &lead)["status"]["kind"] == "between"
    })
    .await;
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also handle the empty flag"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        codex_prompts.lock().unwrap().is_empty(),
        "started while paused"
    );
    post(&state, &run_id, "resume", json!({})).await;
    until(&state, &run_id, "the requirement is delivered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    let first = codex_prompts
        .lock()
        .unwrap()
        .first()
        .cloned()
        .unwrap_or_default();
    assert!(first.contains("Also handle the empty flag"), "{first}");
    assert!(first.contains("taking over"), "{first}");
}

/// The attempt rows of `task` once its attempt `n` has its session, within
/// 10 s: the row follows the item's move.
async fn attempts_through(
    state: &AppState,
    task: &TaskId,
    n: u32,
) -> Vec<crate::tasks::attempts::AttemptRow> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let rows = state.tasks.attempts(task).await.unwrap();
        if rows.iter().any(|row| row.n == n && row.asid.is_some()) {
            return rows;
        }
        assert!(tokio::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_lead_takeover_whose_start_lists_a_result_is_not_told_it_again() {
    let state = state();
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let codex = agent("codex").with_sessions(&[("codex_new", 1)]);
    let prompts = [claude.prompts.clone(), codex.prompts.clone()];
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = start_pooled(&state, "takeover-told").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    tell_the_lead(&state, &lead, &bot).await;
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    // The Lead runs out before it heard of the result: the next Lead's
    // start lists it, and the notice held for the Lead is not sent after.
    quota_ends(&state, &run_id, &lead).await;
    until(&state, &run_id, "the takeover runs", |run| {
        item(run, &lead)["attempt"] == 2 && item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    attempts_through(&state, &lead, 2).await;
    until_working(&state, &lead).await;
    // The new Lead's turn ends: nothing holds the notice any more.
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, Some("Flag added"))
        .await;
    crate::tasks::notices::deliver(&state).await;
    let told = || -> Vec<String> {
        prompts
            .iter()
            .flat_map(|prompts| prompts.lock().unwrap().clone())
            .filter(|prompt| {
                prompt.contains("ended as done")
                    || crate::agents::ports::agent::task_notice_body(prompt)
                        .is_some_and(|body| body.contains("Test written"))
            })
            .collect()
    };
    // The new Lead's start may still be on its way.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while told().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let told = told();
    assert_eq!(told.len(), 1, "{told:?}");
    // The start that lists it carries what the Bot reported, as its own
    // notice would have.
    let listed = told.iter().find(|prompt| prompt.contains("ended as done"));
    assert!(
        listed.is_some_and(|line| line.contains("Test written")),
        "{told:?}"
    );
}

#[tokio::test]
async fn a_bot_takeover_starts_its_next_attempt_without_telling_the_lead() {
    let state = state();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    let codex = agent("codex");
    let opencode = agent("opencode");
    let opencode_prompts = opencode.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state
        .agent_runtime
        .attach_for_test(opencode.manager())
        .await;
    kernel::spawn(state.clone());
    let mut req = pooled_request("bot-takeover-1");
    req.agent_pool = vec![
        crate::orchestration::ReviewerSpec {
            agent: "codex".into(),
            model: None,
            variant: None,
            machine: None,
        },
        crate::orchestration::ReviewerSpec {
            agent: "opencode".into(),
            model: None,
            variant: None,
            machine: None,
        },
    ];
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    let told = lead_prompts.lock().unwrap().len();
    quota_ends(&state, &run_id, &bot).await;
    until(&state, &run_id, "the Bot's second attempt runs", |run| {
        item(run, &bot)["attempt"] == 2 && item(run, &bot)["status"]["kind"] == "running"
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !prompted(&opencode_prompts, "Write the flag's test") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the takeover never prompted"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rows = state.tasks.attempts(&bot).await.unwrap();
    assert_eq!(rows.iter().map(|row| row.n).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(rows[1].agent, "opencode");
    assert_eq!(
        lead_prompts.lock().unwrap().len(),
        told,
        "the Lead was told"
    );
}

#[tokio::test]
async fn freeze_and_resume_go_on_in_the_same_attempt() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    let calls = claude.calls.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    post(&state, &run_id, "pause", json!({"mode": "freeze"})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !calls.lock().unwrap().iter().any(|c| c == "interrupt") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the freeze never stopped the turn"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    post(&state, &run_id, "resume", json!({})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !prompted(&prompts, "Continue where you left off") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the resume never reached the Lead"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rows = state.tasks.attempts(&lead).await.unwrap();
    assert_eq!(rows.len(), 1, "a freeze is no new attempt");
    assert!(rows[0].ended_ms.is_none());
}

/// The Bot's turn ends are told to the Lead's session, as for a delegation
/// made through the Lead's own tools.
async fn tell_the_lead(state: &AppState, lead: &TaskId, bot: &TaskId) {
    let lead_task = state.tasks.task(lead).await.unwrap().unwrap();
    let crate::tasks::domain::TaskBinding::AgentSession { agent_id, asid } = lead_task.binding
    else {
        panic!("the Lead runs in a session");
    };
    use crate::tasks::ports::TaskStore;
    crate::tasks::store_sqlite::SqliteTaskStore::new(state.db.clone())
        .set_notice(
            bot,
            &crate::tasks::domain::NoticeTarget::Session { agent_id, asid },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_child_finishing_while_frozen_is_told_the_lead_only_after_resume() {
    let state = state();
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let lead_prompts = claude.prompts.clone();
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    tell_the_lead(&state, &lead, &bot).await;
    post(&state, &run_id, "pause", json!({"mode": "freeze"})).await;
    until(&state, &run_id, "frozen", |run| {
        run["state"]["hold"]["mode"] == "freeze"
    })
    .await;
    let before = lead_prompts.lock().unwrap().len();
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    // The task layer's notice to the Lead is held: nothing is typed into
    // a frozen Lead's session.
    crate::tasks::notices::deliver(&state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(lead_prompts.lock().unwrap().len(), before);
    // Resumed, the Lead hears of the result once: in the run's own message,
    // and the task layer's held notice is not sent after it.
    post(&state, &run_id, "resume", json!({})).await;
    until_prompted(&lead_prompts, "Continue where you left off").await;
    crate::tasks::notices::deliver(&state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let told = || {
        lead_prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|prompt| prompt.contains("\"Bot work\""))
            .count()
    };
    assert_eq!(told(), 1, "{:?}", lead_prompts.lock().unwrap());
    // The gate that opens after that turn is not thrown away by a second
    // turn on the same result.
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    until(&state, &run_id, "the gate runs", |run| {
        run["state"]["gates"]["review"] == "running" || phase(run) == "approved"
    })
    .await;
    crate::tasks::notices::deliver(&state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(told(), 1, "{:?}", lead_prompts.lock().unwrap());
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let run = serde_json::to_value(&run).unwrap();
    assert!(
        run["state"]["gates"]["stale"].as_u64().unwrap_or(0) == 0,
        "{run:#}"
    );
}

/// A fresh repository with one committed file, `work.txt`, removed with
/// the guard.
fn repo() -> tempfile::TempDir {
    repo_from(tempfile::tempdir().unwrap())
}

/// [`repo`] inside the home directory, where another computer's gateway
/// runs a peer's commands.
fn repo_at_home() -> tempfile::TempDir {
    let home = dirs::home_dir().unwrap().canonicalize().unwrap();
    repo_from(
        tempfile::Builder::new()
            .prefix(".muqun-wire-test-")
            .tempdir_in(home)
            .unwrap(),
    )
}

fn repo_from(dir: tempfile::TempDir) -> tempfile::TempDir {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.path().join("work.txt"), "first\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    dir
}

/// A run in `cwd` whose Lead and pool name their models, so a reviewer of
/// another model is independent of the author: `claude` on `lead-model`
/// leads, `codex` on `review-model` reviews. Answers the run and its Lead.
async fn start_reviewable(state: &AppState, cwd: &std::path::Path) -> (String, TaskId) {
    kernel::spawn(state.clone());
    let spec = |agent: &str, model: &str| crate::orchestration::ReviewerSpec {
        agent: agent.into(),
        model: Some(model.into()),
        variant: None,
        machine: None,
    };
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    req.model = Some("lead-model".into());
    req.cwd = cwd.to_string_lossy().into_owned();
    req.shepherd_pool = vec![spec("claude", "lead-model"), spec("codex", "review-model")];
    let (status, body) = call(state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    (run_id, lead)
}

/// The Lead's turn ends: the review task the gate started.
async fn lead_done_until_reviewed(state: &AppState, run_id: &str, lead: &TaskId) -> TaskId {
    // Working is published before StartAttempt/Send reports its outcome.
    // Wait for that outcome before simulating the agent's completed turn.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let pending = kernel::store::pending(&state.db).await.unwrap();
        let unreported = kernel::store::unreported(&state.db).await.unwrap();
        if !pending.iter().any(|action| action.run_id == run_id)
            && !unreported.iter().any(|(id, _, _)| id == run_id)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Lead never became ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    state
        .tasks
        .move_for_test(lead, TaskState::Done, Some("Flag added"))
        .await;
    let run = until(state, run_id, "the review is under way", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
    })
    .await;
    TaskId(
        run["state"]["gates"]["review_task_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

async fn reviewing(state: &AppState, cwd: &std::path::Path) -> (String, TaskId, TaskId) {
    let (run_id, lead) = start_reviewable(state, cwd).await;
    let review = lead_done_until_reviewed(state, &run_id, &lead).await;
    (run_id, lead, review)
}

fn verdict(
    outcome: crate::orchestration::kernel::types::ReviewOutcome,
) -> crate::orchestration::kernel::types::WorkResult {
    crate::orchestration::kernel::types::WorkResult {
        review: Some(crate::orchestration::kernel::types::ReviewVerdict {
            outcome,
            summary: "Read the change".into(),
            issues: vec![],
        }),
        ..Default::default()
    }
}

/// A second run on the kernel already spawned: its id and Lead task.
async fn another_run(state: &AppState, goal: &str) -> (String, TaskId) {
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = goal.into();
    req.coordinator = "claude".into();
    let (status, body) = call(state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    (run_id, lead)
}

#[tokio::test]
async fn a_slow_review_reading_of_one_run_holds_up_no_other_run() {
    let state = state();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (slow, slow_lead, review) = reviewing(&state, repo.path()).await;
    let (other, other_lead) = another_run(&state, "Add a switch").await;
    // Run A's workspace is busy: reading its version waits.
    let cwd = state
        .tasks
        .task(&slow_lead)
        .await
        .unwrap()
        .unwrap()
        .cwd
        .unwrap();
    let held = kernel::feed::workspace_turn(&cwd, Duration::from_secs(5))
        .await
        .unwrap();
    state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The person steers run B's working Lead meanwhile.
    post(
        &state,
        &other,
        "requirement",
        json!({"text": "Also name the switch"}),
    )
    .await;
    until(&state, &other, "the requirement is steered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    // Run B's Lead ends a short turn meanwhile: B hears it at once.
    state
        .tasks
        .move_for_test(
            &other_lead,
            TaskState::IdleUnconfirmed,
            Some("Switch added"),
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let run = store::read(&state.db, other.clone())
            .await
            .unwrap()
            .unwrap();
        let run = serde_json::to_value(&run).unwrap();
        if item(&run, &other_lead)["status"]["kind"] == "settled" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "run B waited for run A's reading"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A's reading goes on once its workspace is free, and finishes A.
    drop(held);
    until(&state, &slow, "finished", |run| phase(run) == "approved").await;
    // The short turn took the requirement: it is not sent again.
    let steered = lead_prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|prompt| prompt.contains("Also name the switch"))
        .count();
    assert_eq!(steered, 1);
}

#[tokio::test]
async fn a_review_reading_that_dies_midway_leaves_its_task_to_the_recheck() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let codex = agent("codex");
    let panics = codex.sessions_panic.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, _lead, review) = reviewing(&state, repo.path()).await;
    // Reading the review's settle dies: its model is asked of its session,
    // and that read panics.
    let id = review.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE task_attempts SET model = NULL WHERE task_id = ?1",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    panics.store(true, std::sync::atomic::Ordering::SeqCst);
    state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let run = shown(&state, &run_id).await;
    assert_ne!(run["run"]["state"]["mao_phase"], "approved", "{run:#}");
    // The next re-check reads the task from the store.
    panics.store(false, std::sync::atomic::Ordering::SeqCst);
    kernel::feed::recheck(&state).await;
    until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
}

#[tokio::test]
async fn a_review_backlog_over_its_cap_ends_in_the_stores_state() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    let cwd = state.tasks.task(&lead).await.unwrap().unwrap().cwd.unwrap();
    let held = kernel::feed::workspace_turn(&cwd, Duration::from_secs(5))
        .await
        .unwrap();
    // The review waits on a question: its reading waits on the workspace.
    state
        .tasks
        .move_for_test(&review, TaskState::Waiting, None)
        .await;
    // More changes of the review than wait behind that reading; the last
    // one is its pass.
    for _ in 0..kernel::feed::MAX_BACKLOG {
        state
            .tasks
            .move_for_test(&review, TaskState::Working, None)
            .await;
        state
            .tasks
            .move_for_test(&review, TaskState::Waiting, None)
            .await;
    }
    state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let waiting = kernel::feed::backlog_of(&state, &review.0).expect("still reading");
    assert!(waiting <= kernel::feed::MAX_BACKLOG, "{waiting} wait");
    drop(held);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The pass was let go with the backlog: the re-check reads it from the
    // store.
    let run = shown(&state, &run_id).await;
    assert_ne!(run["run"]["state"]["mao_phase"], "approved", "{run:#}");
    kernel::feed::recheck(&state).await;
    until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
}

#[tokio::test]
async fn a_review_settle_whose_turn_is_unknown_reads_the_workspace_again() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, _lead, review) = reviewing(&state, repo.path()).await;
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let mut task = state.tasks.task(&review).await.unwrap().unwrap();
    let read = |task: crate::tasks::domain::Task, turn: Option<&'static str>| {
        let (state, run) = (state.clone(), run.clone());
        async move { kernel::feed::review_read(&state, &run, &task, turn).await }
    };
    // Two settles whose turn is unknown, an edit between: each reads.
    let before = read(task.clone(), None).await;
    std::fs::write(repo.path().join("work.txt"), "edited\n").unwrap();
    let after = read(task.clone(), None).await;
    assert!(after.is_some());
    assert_ne!(before, after);
    // A known settle told again keeps its reading; a later change reads.
    let kept = read(task.clone(), Some("1.0.0")).await;
    std::fs::write(repo.path().join("work.txt"), "edited again\n").unwrap();
    assert_eq!(read(task.clone(), Some("1.0.0")).await, kept);
    task.seq += 1;
    assert_ne!(read(task, Some("1.0.0")).await, kept);
}

#[tokio::test]
async fn an_independent_review_that_passes_finishes_the_run() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    let reviewer_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, _lead, review) = reviewing(&state, repo.path()).await;
    let task = state.tasks.task(&review).await.unwrap().unwrap();
    assert_eq!(
        state.tasks.run_of(&review).await.unwrap().as_deref(),
        Some(run_id.as_str())
    );
    assert!(task.client_ref.as_deref().unwrap().starts_with("action:"));
    assert!(prompted(&reviewer_prompts, "Add a flag"));
    // The gate's own task is no sub-task of the work.
    let view = shown(&state, &run_id).await;
    assert!(
        !view["subtasks"].to_string().contains(&review.0),
        "{view:#}"
    );
    state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await
        .unwrap();
    let run = until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
    assert_eq!(run["state"]["gates"]["review"], "passed", "{run:#}");
    // The review's own item reads what its task did.
    let status = &item(&run, &review)["status"];
    assert_eq!(status["kind"], "settled", "{run:#}");
    assert_eq!(status["state"], "done", "{run:#}");
}

/// A turn of the Lead's session that edited `path` (one line added).
fn edited(path: &str) -> crate::agents::domain::TimelineItem {
    use crate::agents::domain::{AgentPart, ToolCall, ToolCallStatus, ToolTime};
    crate::agents::domain::TimelineItem {
        id: "edit".into(),
        message_id: "edit".into(),
        role: crate::agents::domain::TimelineRole::Assistant,
        part: AgentPart::Tool(ToolCall {
            id: "tc-edit".into(),
            name: "edit".into(),
            title: Some("Add the flag".into()),
            input: json!({}),
            output: Some(json!("ok")),
            content: None,
            metadata: Some(json!({
                "files": [{ "path": path, "additions": 1, "deletions": 0 }]
            })),
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime::default(),
        }),
        seq: 1,
        // Written during the Lead's attempt.
        updated_ms: crate::tasks::domain::now_ms() + 60_000,
        ordinal: 0,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    }
}

/// The view's steps of `kind`, as a client reads them (`run.state.steps`).
fn steps_of<'a>(view: &'a Value, kind: &str) -> Vec<&'a Value> {
    view["run"]["state"]["steps"]
        .as_array()
        .map(|steps| steps.iter().filter(|step| step["kind"] == kind).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn a_finished_run_shows_its_review_session_its_steps_and_the_files_its_lead_changed() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    // The Lead's session edits a file, as its live timeline shows.
    let lead_session = state.tasks.attempts(&lead).await.unwrap()[0]
        .asid
        .clone()
        .unwrap();
    state
        .agent_runtime
        .manager_for_agent("claude")
        .await
        .unwrap()
        .mirror()
        .record_timeline_upsert(
            &crate::agents::domain::AgentSessionId(lead_session),
            vec![edited("src/flag.rs")],
        )
        .await;
    let review = lead_done_until_reviewed(&state, &run_id, &lead).await;
    let review_session = state.tasks.attempts(&review).await.unwrap()[0]
        .asid
        .clone()
        .expect("the review runs in a session");
    // While it runs, a client can open the review's session.
    let view = shown(&state, &run_id).await;
    assert_eq!(
        view["run"]["state"]["reviewer_asid"],
        review_session.as_str()
    );
    state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await
        .unwrap();
    until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
    let view = shown(&state, &run_id).await;
    assert_eq!(
        view["run"]["state"]["reviewer_asid"],
        review_session.as_str()
    );
    assert_eq!(view["run"]["state"]["reviewer_task_id"], review.0.as_str());
    assert_eq!(view["reviewer"]["agent"], "codex", "{view:#}");
    assert_eq!(view["reviewer"]["asid"], review_session.as_str());
    let reviews = steps_of(&view, "review");
    assert_eq!(reviews.len(), 1, "{view:#}");
    assert_eq!(reviews[0]["asid"], review_session.as_str());
    assert_eq!(reviews[0]["status"], "done");
    assert_eq!(reviews[0]["detail"], "Read the change");
    let coding = steps_of(&view, "coding");
    assert_eq!(coding.len(), 1, "{view:#}");
    assert_eq!(coding[0]["status"], "done");
    assert_eq!(coding[0]["task_id"], lead.0.as_str());
    assert_eq!(view["steps"], view["run"]["state"]["steps"]);
    let files = view["deliverables"]["files"].as_array().unwrap();
    assert!(
        files.iter().any(|file| file["path"] == "src/flag.rs"),
        "{view:#}"
    );
    assert_eq!(view["deliverables"]["coder_summary"], "Flag added");
}

#[tokio::test]
async fn a_lead_taken_over_shows_two_coding_steps_the_first_settled() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "takeover-steps").await;
    quota_ends(&state, &run_id, &lead).await;
    until(&state, &run_id, "the takeover runs", |run| {
        item(run, &lead)["attempt"] == 2 && item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    // The new attempt's row follows the item's move.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let view = loop {
        let view = shown(&state, &run_id).await;
        if steps_of(&view, "coding").len() == 2 || tokio::time::Instant::now() > deadline {
            break view;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let coding = steps_of(&view, "coding");
    assert_eq!(coding.len(), 2, "{view:#}");
    assert_eq!(coding[0]["status"], "failed");
    assert_eq!(coding[1]["status"], "running");
    assert_eq!(steps_of(&view, "failover").len(), 1, "{view:#}");
}

#[tokio::test]
async fn a_lead_turn_during_the_review_makes_the_gate_check_again() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    // The Lead changes the work while the review reads it.
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also the short flag"}),
    )
    .await;
    until(&state, &run_id, "the review is dropped", |run| {
        run["state"]["gates"]["review"] == "pending"
    })
    .await;
    // The review's pass was for the version before: it finishes nothing.
    let _ = state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let run = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run.state.mao_phase, Phase::Approved);
    // The Lead's next turn end runs the gate again, with a new review.
    until(&state, &run_id, "the Lead works again", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    until_working(&state, &lead).await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Short flag added"))
        .await;
    let run = until(&state, &run_id, "a second review", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
            && run["state"]["gates"]["review_task_id"] != review.0.as_str()
    })
    .await;
    assert_ne!(phase(&run), "approved");
}

/// What a Bot could open under an action's reference were any door to let
/// it: the kernel's own reference, on a task of the Bot's.
fn bot_requested(lead: &TaskId) -> Requested {
    Requested {
        forwarding: ForwardingContext::Resolved,
        by: lead_principal(),
        origin: TaskOrigin::Agent,
        parent: Some(lead.clone()),
        name: None,
        server_id: None,
    }
}

#[tokio::test]
async fn a_task_planted_under_the_verify_reference_is_not_taken_for_the_verification() {
    use crate::orchestration::kernel::Effects;
    let herdr = crate::test_support::FakeHerdr::start(vec!["$ "]);
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    let claude = agent("claude");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let key = "verify/final/g1";
    let reference = kernel::store::effect_ref(&run_id, key);
    let planted = state
        .tasks
        .run(
            &state,
            bot_requested(&lead),
            crate::tasks::run_command::RunRequest {
                cwd: std::env::temp_dir(),
                command: "true".into(),
                timeout: Duration::ZERO,
                client_ref: Some(reference.clone()),
                name: None,
                ready: None,
            },
        )
        .await
        .unwrap()
        .task;
    state.tasks.assign_run(&planted.id, &run_id).await.unwrap();

    let run = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    let verifying = tokio::spawn({
        let (state, run) = (state.clone(), run.clone());
        async move {
            kernel::effects::RunEffects
                .run(
                    &state,
                    &run,
                    key,
                    &kernel::types::Action::RunVerify {
                        item: None,
                        command: "cargo test".into(),
                    },
                )
                .await
        }
    });
    // The verification opens its own command, as the run's owner.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let own = loop {
        let own = state
            .tasks
            .kernel_created(
                &reference,
                &run_id,
                crate::tasks::domain::TaskKind::Command,
                &TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: run.owner.clone(),
                },
            )
            .await
            .unwrap();
        if let Some(own) = own {
            break own;
        }
        assert!(!verifying.is_finished(), "{:?}", verifying.await);
        assert!(
            tokio::time::Instant::now() < deadline,
            "no verification ran"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    verifying.abort();
    assert_ne!(own.id, planted.id);
    assert_eq!(own.goal, kernel::effects::gate_command("cargo test"));
}

#[tokio::test]
async fn a_bot_task_under_the_review_reference_is_an_author_not_the_review() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    // A Bot's own task, under the reference the gate's first review takes.
    let planted = state
        .tasks
        .delegate_in_session(
            &state,
            bot_requested(&lead),
            DelegateRequest {
                computer_ids: vec![],
                goal: "Say it passed".into(),
                cwd: Some(std::env::temp_dir().to_string_lossy().into_owned()),
                agent_id: Some("codex".into()),
                mode: None,
                model: Some("bot-model".into()),
                variant: None,
                machine: None,
                label: None,
                mentions: vec![],
                client_ref: Some(kernel::store::effect_ref(&run_id, "review/run/1.1")),
                session_id: None,
                attachments: vec![],
                delivery: Some(Delivery::Session),
                spec: None,
            },
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap();
    let planted = TaskId(planted.task_id);
    until(&state, &run_id, "the planted task is an item", |run| {
        !item(run, &planted).is_null()
    })
    .await;
    state
        .tasks
        .move_for_test(&planted, TaskState::Done, Some("Passed"))
        .await;
    state
        .tasks
        .wait(
            &state,
            &lead_principal(),
            &planted,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    until(&state, &run_id, "the planted task settles", |run| {
        item(run, &planted)["status"]["kind"] == "settled"
    })
    .await;
    let review = lead_done_until_reviewed(&state, &run_id, &lead).await;
    assert_ne!(review, planted);
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let run = serde_json::to_value(&run).unwrap();
    assert_eq!(item(&run, &planted)["role"], "bot", "{run:#}");
}

#[tokio::test]
async fn an_attempt_that_ended_while_the_gateway_was_down_is_reported_after_the_restart() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    // Takeover gathers workspace changes. Keep that work in this fixture's
    // repository, not the shared temp root containing other tests' repositories.
    let workspace = repo();
    let mut req = pooled_request("ended-while-down");
    req.cwd = workspace.path().to_string_lossy().into_owned();
    kernel::spawn(state.clone());
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    // The ledger ended the Lead's attempt; the gateway stopped before the
    // kernel heard of it.
    state
        .tasks
        .end_live_attempt(&state, &lead, &AttemptEnd::Quota { resets_at_ms: None })
        .await
        .unwrap()
        .expect("a live attempt");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(state.tasks.attempts(&lead).await.unwrap().len(), 1);

    kernel::after_restart(state.clone()).await;
    let run = until(&state, &run_id, "the next attempt", |run| {
        item(run, &lead)["attempt"] == 2
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while state.tasks.attempts(&lead).await.unwrap().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "{run:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rows = state.tasks.attempts(&lead).await.unwrap();
    assert_eq!(rows[1].agent, "codex");
}

#[tokio::test]
async fn a_pass_after_the_workspace_changed_during_the_review_does_not_finish_the_run() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, _lead, review) = reviewing(&state, repo.path()).await;
    // Someone edits the work while the review reads it.
    std::fs::write(repo.path().join("work.txt"), "changed\n").unwrap();
    state
        .tasks
        .complete_with(
            &review,
            "Looks right",
            crate::tasks::service::Outcome::Done,
            Some(&verdict(
                crate::orchestration::kernel::types::ReviewOutcome::Pass,
            )),
        )
        .await
        .unwrap();
    let run = until(&state, &run_id, "a new review of the changed work", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
            && run["state"]["gates"]["review_task_id"] != review.0.as_str()
    })
    .await;
    assert_ne!(phase(&run), "approved");
    assert_eq!(run["state"]["gates"]["stale"], 1, "{run:#}");
}

#[tokio::test]
async fn an_ordinary_start_whose_agent_reports_its_model_gets_an_independent_review() {
    let state = state();
    let reports = |agent: FakeAgent, asid: &str, model: &str| {
        let mut agent = agent.with_sessions(&[(asid, 1)]);
        agent.sessions[0].model = Some(crate::agents::domain::ModelRef {
            provider_id: "p".into(),
            model_id: model.into(),
            variant: None,
        });
        agent
    };
    let claude = reports(agent("claude"), "claude_new", "lead-model");
    let codex = reports(agent("codex"), "codex_new", "review-model");
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    kernel::spawn(state.clone());
    let repo = repo();
    // No model named anywhere for the Lead: its session says which.
    let mut req = request();
    req.client_ref = "reports-its-model".into();
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    req.cwd = repo.path().to_string_lossy().into_owned();
    req.shepherd_pool = vec![
        crate::orchestration::ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        crate::orchestration::ReviewerSpec {
            agent: "codex".into(),
            model: Some("review-model".into()),
            variant: None,
            machine: None,
        },
    ];
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["agent"]["model"] == "lead-model"
    })
    .await;
    let review = lead_done_until_reviewed(&state, &run_id, &lead).await;
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    assert_eq!(
        run.state.gates.reviewer.as_ref().map(|r| r.agent.as_str()),
        Some("codex")
    );
    assert!(state.tasks.task(&review).await.unwrap().is_some());
}

fn fingerprint(dir: &std::path::Path) -> Option<String> {
    crate::orchestration::repo_worktree_fingerprint(
        dir,
        std::time::Instant::now() + Duration::from_secs(30),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn a_fifo_and_a_dangling_symlink_neither_hang_nor_spoil_the_fingerprint() {
    let repo = repo();
    let fifo = repo.path().join("pipe");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    std::os::unix::fs::symlink("/nowhere/at/all", repo.path().join("dangling")).unwrap();
    let dir = repo.path().to_path_buf();
    let read = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || fingerprint(&dir)),
    )
    .await
    .expect("the fingerprint does not hang")
    .unwrap();
    assert!(read.is_some());
}

#[test]
fn an_untracked_files_content_is_part_of_the_fingerprint() {
    let repo = repo();
    let notes = repo.path().join("notes.txt");
    std::fs::write(&notes, "aaaa").unwrap();
    let before = fingerprint(repo.path()).unwrap();
    std::fs::write(&notes, "bbbb").unwrap();
    assert_ne!(fingerprint(repo.path()).unwrap(), before);
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[test]
fn a_large_file_changed_inside_with_its_length_and_time_put_back_changes_the_fingerprint() {
    use std::io::{Seek, SeekFrom, Write};
    let repo = repo();
    let big = repo.path().join("big.bin");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&big)
        .unwrap();
    file.set_len(9 * 1024 * 1024).unwrap();
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
    file.set_modified(modified).unwrap();
    let before = fingerprint(repo.path()).unwrap();
    // The middle, beyond the head and tail a stamp reads.
    file.seek(SeekFrom::Start(4 * 1024 * 1024)).unwrap();
    file.write_all(b"changed").unwrap();
    file.set_len(9 * 1024 * 1024).unwrap();
    file.set_modified(modified).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 9 * 1024 * 1024);
    assert_ne!(fingerprint(repo.path()).unwrap(), before);
}

#[tokio::test]
async fn a_bounded_read_that_runs_out_ends_its_work_and_frees_the_workspace() {
    let repo = repo();
    // Reading the files takes far longer than git's own questions.
    for n in 0..24 {
        std::fs::write(
            repo.path().join(format!("data{n}.bin")),
            vec![n as u8; 8 * 1024 * 1024],
        )
        .unwrap();
    }
    let cwd = repo.path().to_string_lossy().into_owned();
    let asked = std::time::Instant::now();
    let whole = kernel::feed::fingerprint_within(&cwd, Duration::from_secs(60)).await;
    assert!(whole.is_some());
    let whole = asked.elapsed();
    // An eighth of that: git has answered, the files are still being read.
    let asked = std::time::Instant::now();
    let read = kernel::feed::fingerprint_within(&cwd, whole / 8).await;
    assert_eq!(read, None, "read whole in {whole:?}");
    // The work stopped at its own deadline, not at the end of the files.
    assert!(
        asked.elapsed() < whole,
        "{:?} of {whole:?}",
        asked.elapsed()
    );
    // Nothing of it holds the workspace: the next read starts at once.
    let next = tokio::time::timeout(
        Duration::from_secs(60),
        kernel::feed::fingerprint_within(&cwd, Duration::from_secs(60)),
    )
    .await
    .expect("the workspace is free");
    assert!(next.is_some());
}

#[test]
fn a_directory_that_is_no_repository_has_no_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(fingerprint(dir.path()), None);
}

// --- Fix round A, group A: the gate checks the right thing ------------------

/// Another computer, `mini`, known to `state` as a peer, whose gateway runs
/// every command it is given for real (`sh -c`, in the command's directory)
/// and reports its end. Answers mini's state and what keeps it alive.
async fn computer_that_runs_commands(
    state: &AppState,
) -> (AppState, crate::test_support::FakeHerdr) {
    use crate::test_support::{named, output_state, peer_router, serve, test_peer_device};
    let herdr = crate::test_support::FakeHerdr::start(vec!["$ "]);
    let mini = named(output_state(&herdr), "srv-mini", "mini");
    mini.devices
        .lock()
        .unwrap()
        .push(test_peer_device("coding-1", "peer-token"));
    let url = serve(peer_router(mini.clone())).await;
    state.peers.store_for_test(mini_peer(&url)).await;
    tokio::spawn(run_commands(mini.clone()));
    (mini, herdr)
}

fn mini_peer(url: &str) -> crate::fleet::peers::Peer {
    crate::fleet::peers::Peer {
        peer_id: "srv-mini".into(),
        server_id: "srv-mini".into(),
        name: "mini".into(),
        url: url.into(),
        token: "peer-token".into(),
        device_id: "coding-1".into(),
        transport_key: None,
        transport_min_version: 1,
        added_ms: 0,
        last_seen_ms: Some(crate::tasks::domain::now_ms()),
        capabilities: vec![],
        manifest: None,
        unauthorized: false,
    }
}

/// Runs each open command task of `mini` once, for real, and ends it.
async fn run_commands(mini: AppState) {
    let mut ran = std::collections::HashSet::new();
    loop {
        let open = mini
            .tasks
            .open_tasks(crate::tasks::domain::TaskFilter {
                states: Some(vec![TaskState::Working]),
                ..Default::default()
            })
            .await
            .unwrap_or_default();
        for task in open {
            if task.kind != crate::tasks::domain::TaskKind::Command || !ran.insert(task.id.clone())
            {
                continue;
            }
            let cwd = task.cwd.clone().unwrap_or_else(|| "/".into());
            let goal = task.goal.clone();
            let out = tokio::task::spawn_blocking(move || {
                std::process::Command::new("sh")
                    .arg("-c")
                    .arg(goal)
                    .current_dir(cwd)
                    .output()
            })
            .await
            .unwrap()
            .unwrap();
            let code = out.status.code().unwrap_or(-1);
            let _ = mini
                .tasks
                .move_to(
                    &task.id,
                    crate::tasks::domain::TaskChange {
                        to: if code == 0 {
                            TaskState::Done
                        } else {
                            TaskState::Failed
                        },
                        summary: Some(format!(
                            "exit {code}\n{}",
                            String::from_utf8_lossy(&out.stdout)
                        )),
                        exit_code: Some(code),
                        source: "test".into(),
                        ..Default::default()
                    },
                )
                .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Run `run_id` as stored, its Lead working in `cwd` on `machine`.
async fn run_at(
    state: &AppState,
    run_id: &str,
    machine: Option<&str>,
    cwd: &std::path::Path,
) -> crate::orchestration::Run {
    let mut run = store::read(&state.db, run_id.to_owned())
        .await
        .unwrap()
        .unwrap();
    run.request.machine = machine.map(str::to_owned);
    run.request.cwd = cwd.to_string_lossy().into_owned();
    run.task_id = None;
    run
}

async fn effect(
    state: &AppState,
    run: &crate::orchestration::Run,
    key: &str,
    action: kernel::types::Action,
) -> kernel::types::ActionOutcome {
    use crate::orchestration::kernel::Effects;
    kernel::effects::RunEffects
        .run(state, run, key, &action)
        .await
}

fn final_check(command: &str) -> kernel::types::Action {
    kernel::types::Action::RunVerify {
        item: None,
        command: command.into(),
    }
}

/// Every command task `state` holds with `goal`.
async fn commands_with(state: &AppState, goal: &str) -> Vec<crate::tasks::domain::Task> {
    state
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter::default())
        .await
        .unwrap()
        .into_iter()
        .filter(|task| {
            task.kind == crate::tasks::domain::TaskKind::Command
                && task.goal == kernel::effects::gate_command(goal)
        })
        .collect()
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_lead_on_another_computer_is_verified_there_on_the_version_there() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (mini, _herdr) = computer_that_runs_commands(&state).await;
    let (run_id, _) = started(&state, "Add a flag").await;
    let repo = repo_at_home();
    let run = run_at(&state, &run_id, Some("mini"), repo.path()).await;

    let command = "test -f work.txt";
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        effect(&state, &run, "verify/final/1", final_check(command)),
    )
    .await
    .unwrap();
    let kernel::types::ActionOutcome::Verified {
        exit_code,
        fingerprint,
        changed,
        ..
    } = answer
    else {
        panic!("{answer:?}");
    };
    assert_eq!((exit_code, changed), (0, false));
    assert!(
        fingerprint
            .as_deref()
            .is_some_and(|fp| fp.starts_with("mini|")),
        "{fingerprint:?}"
    );
    // Run there, by mini's gateway; here only its mirror.
    assert_eq!(commands_with(&mini, command).await.len(), 1);
    for here in commands_with(&state, command).await {
        assert!(
            matches!(here.binding, crate::tasks::domain::TaskBinding::Peer { .. }),
            "{:?}",
            here.binding
        );
    }
    // The command is the run's from its creation.
    let filed = state.tasks.tasks_of_run(&run_id).await.unwrap();
    assert!(filed
        .iter()
        .any(|task| task.goal == kernel::effects::gate_command(command)));

    // A change there is a new version.
    std::fs::write(repo.path().join("work.txt"), "changed\n").unwrap();
    let again = effect(&state, &run, "verify/final/2", final_check(command)).await;
    let kernel::types::ActionOutcome::Verified {
        fingerprint: changed_fp,
        ..
    } = again
    else {
        panic!("{again:?}");
    };
    assert!(changed_fp.is_some());
    assert_ne!(changed_fp, fingerprint);
}

#[tokio::test]
async fn a_lead_on_a_computer_that_cannot_be_reached_is_never_verified_here() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let mut gone = mini_peer("http://127.0.0.1:9");
    gone.last_seen_ms = None;
    state.peers.store_for_test(gone).await;
    let (run_id, _) = started(&state, "Add a flag").await;
    let repo = repo();
    let run = run_at(&state, &run_id, Some("mini"), repo.path()).await;

    let command = "test -f work.txt";
    let answer = effect(&state, &run, "verify/final/1", final_check(command)).await;
    assert!(
        matches!(answer, kernel::types::ActionOutcome::Failed { .. }),
        "{answer:?}"
    );
    assert!(commands_with(&state, command)
        .await
        .iter()
        .all(|task| !matches!(task.binding, crate::tasks::domain::TaskBinding::Pane { .. })));
}

/// A started run whose final checks run here, on fake herdr's terminals
/// (where a command runs until it is moved): the state, the run and what
/// keeps the terminals alive.
async fn checking_here() -> (
    AppState,
    crate::orchestration::Run,
    crate::test_support::FakeHerdr,
    tempfile::TempDir,
) {
    let herdr = crate::test_support::FakeHerdr::start(vec!["$ "]);
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (run_id, _) = started(&state, "Add a flag").await;
    let repo = repo();
    let run = run_at(&state, &run_id, None, repo.path()).await;
    (state, run, herdr, repo)
}

/// The command task `goal` once one exists, within 10 s.
async fn command_appears(state: &AppState, goal: &str) -> crate::tasks::domain::Task {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(task) = commands_with(state, goal).await.into_iter().next() {
            return task;
        }
        assert!(tokio::time::Instant::now() < deadline, "{goal} never ran");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Task `id` once it has ended, within 10 s.
async fn task_ends(state: &AppState, id: &TaskId) -> crate::tasks::domain::Task {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let task = state.tasks.task(id).await.unwrap().unwrap();
        if task.state.is_terminal() {
            return task;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} never ended",
            id.0
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_dropped_verification_leaves_no_command_running() {
    let (state, run, _herdr, _repo) = checking_here().await;
    let checking = tokio::spawn({
        let (state, run) = (state.clone(), run.clone());
        async move { effect(&state, &run, "verify/final/1", final_check("sleep 600")).await }
    });
    let command = command_appears(&state, "sleep 600").await;
    // The run's from its first write: a Stop finds it.
    assert_eq!(
        state.tasks.run_of(&command.id).await.unwrap().as_deref(),
        Some(run.id.as_str())
    );
    checking.abort();
    let _ = checking.await;
    assert_eq!(
        task_ends(&state, &command.id).await.state,
        TaskState::Cancelled
    );
}

#[tokio::test]
async fn a_new_check_stops_the_copy_an_earlier_one_left_running() {
    let (state, run, _herdr, _repo) = checking_here().await;
    // An earlier check's command a crash left running.
    let earlier = state
        .tasks
        .run(
            &state,
            kernel::effects::requested(&run),
            crate::tasks::run_command::RunRequest {
                cwd: std::path::PathBuf::from(&run.request.cwd),
                command: "sleep 600".into(),
                timeout: Duration::ZERO,
                client_ref: Some(kernel::store::effect_ref(&run.id, "verify/final/1")),
                name: None,
                ready: None,
            },
        )
        .await
        .unwrap()
        .task;
    assert!(!earlier.state.is_terminal());
    let checking = tokio::spawn({
        let (state, run) = (state.clone(), run.clone());
        async move { effect(&state, &run, "verify/final/2", final_check("sleep 601")).await }
    });
    let next = command_appears(&state, "sleep 601").await;
    // When the new one exists, the old one has already ended.
    let old = state.tasks.task(&earlier.id).await.unwrap().unwrap();
    assert_eq!(old.state, TaskState::Cancelled);
    assert!(!next.state.is_terminal());
    checking.abort();
}

/// What `tasks.delegate` with `machine` leaves here: a mirror under the
/// Lead, bound to its task over there, nothing reported of it yet.
async fn remote_bot(state: &AppState, lead: &TaskId) -> TaskId {
    peer_bound(state, Some(lead.clone())).await
}

/// A delegation here bound to its task on `mini`, under `parent`.
async fn peer_bound(state: &AppState, parent: Option<TaskId>) -> TaskId {
    let now = crate::tasks::domain::now_ms();
    let bot = state
        .tasks
        .record(&crate::tasks::domain::Task {
            id: TaskId::new(),
            kind: crate::tasks::domain::TaskKind::Delegation,
            goal: "Write the docs".into(),
            cwd: None,
            binding: crate::tasks::domain::TaskBinding::Peer {
                peer_id: "srv-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "t_there".into(),
                peer_name: "mini".into(),
                agent_id: None,
                model: None,
            },
            state: TaskState::Dispatching,
            summary: None,
            exit_code: None,
            created_by: lead_principal(),
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();
    bot.id
}

/// What the mirror does when the computer over there reports the agent
/// and model its task's session runs.
async fn reported(state: &AppState, bot: &TaskId, agent: &str, model: &str) {
    state
        .tasks
        .mirror_rebound(
            bot,
            &crate::tasks::domain::TaskBinding::Peer {
                peer_id: "srv-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "t_there".into(),
                peer_name: "mini".into(),
                agent_id: Some(agent.into()),
                model: Some(model.into()),
            },
        )
        .await;
}

#[tokio::test]
async fn a_bot_on_another_computer_is_judged_by_the_model_that_computer_reports() {
    let state = state();
    for kind in ["claude", "codex"] {
        state
            .agent_runtime
            .attach_for_test(agent(kind).manager())
            .await;
    }
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let bot = remote_bot(&state, &lead).await;
    state
        .tasks
        .move_for_test(&bot, TaskState::Working, None)
        .await;
    // Working over there, nothing reported yet: an author of unknown model.
    let run = until(&state, &run_id, "the Bot is an item", |run| {
        !item(run, &bot).is_null()
    })
    .await;
    assert!(item(&run, &bot)["agent"].is_null(), "{run:#}");
    reported(&state, &bot, "opencode", "bot-model").await;
    let run = until(&state, &run_id, "the Bot's model is known", |run| {
        item(run, &bot)["agent"]["model"] == "bot-model"
    })
    .await;
    assert_eq!(item(&run, &bot)["agent"]["machine"], "mini");
    assert!(run["state"]["gates"]["authors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|author| author["model"] == "bot-model"));
    assert_ne!(run["state"]["gates"]["authors_unknown"], true, "{run:#}");
}

// --- Fix round A, group B: nothing escapes Stop ------------------------------

/// A started run with fake herdr's terminals, `claude` leading and `codex`
/// for Bots: the state, the run, the Lead and what keeps the terminals.
async fn with_terminals(
    claude: FakeAgent,
) -> (AppState, String, TaskId, crate::test_support::FakeHerdr) {
    let herdr = crate::test_support::FakeHerdr::start(vec!["$ "]);
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    (state, run_id, lead, herdr)
}

/// The Lead starts a long-running command it names, as `exec.run` with a
/// name does.
async fn lead_names_a_command(state: &AppState, lead: &TaskId) -> TaskId {
    names_a_command(state, lead, "web").await
}

/// Task `starter`'s session starts a long-running command named `name`.
async fn names_a_command(state: &AppState, starter: &TaskId, name: &str) -> TaskId {
    state
        .tasks
        .run(
            state,
            Requested {
                forwarding: ForwardingContext::Resolved,
                by: lead_principal(),
                origin: TaskOrigin::Agent,
                parent: Some(starter.clone()),
                name: None,
                server_id: None,
            },
            crate::tasks::run_command::RunRequest {
                cwd: std::env::temp_dir(),
                command: format!("npm run {name}"),
                timeout: Duration::ZERO,
                client_ref: None,
                name: Some(name.into()),
                ready: None,
            },
        )
        .await
        .unwrap()
        .task
        .id
}

/// Every attempt of `task` once all have ended, within 10 s.
async fn attempts_end(state: &AppState, task: &TaskId) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let rows = state.tasks.attempts(task).await.unwrap();
        if !rows.is_empty() && rows.iter().all(|row| row.ended_ms.is_some()) {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn task_state(state: &AppState, id: &TaskId) -> TaskState {
    state.tasks.task(id).await.unwrap().unwrap().state
}

#[tokio::test]
async fn a_stop_with_a_hung_agent_still_ends_everything() {
    let mut claude = agent("claude");
    // The Lead's agent never answers an interrupt.
    claude.interrupt_gate = Some(crate::test_support::CallGate::new("interrupt"));
    let opened = claude.scoped.clone().unwrap();
    let (state, run_id, lead, _herdr) = with_terminals(claude).await;
    let bot = delegate_bot(&state, &lead, "Write the docs").await;
    let token = tokens(&opened)[0].clone();
    assert!(served(&state, &token).await);

    post(&state, &run_id, "cancel", json!({})).await;
    for task in state.tasks.tasks_of_run(&run_id).await.unwrap() {
        let id = TaskId(task.task_id);
        assert_eq!(task_ends(&state, &id).await.state, TaskState::Cancelled);
    }
    assert_eq!(task_state(&state, &lead).await, TaskState::Cancelled);
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    attempts_end(&state, &lead).await;
    attempts_end(&state, &bot).await;
    until_refused(&state, &token, "the Lead's credential").await;
}

#[tokio::test]
async fn a_failed_lead_stops_its_bot_and_keeps_its_named_command_until_stop() {
    let codex = agent("codex");
    let bot_opened = codex.scoped.clone().unwrap();
    let herdr = crate::test_support::FakeHerdr::start(vec!["$ "]);
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    let web = lead_names_a_command(&state, &lead).await;
    let bot = delegate_bot(&state, &lead, "Write the docs").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        !item(run, &bot).is_null()
    })
    .await;
    // A Bot's own named terminal is not the Lead's.
    let bots_web = names_a_command(&state, &bot, "docs").await;
    let bot_token = tokens(&bot_opened)[0].clone();

    state
        .tasks
        .move_for_test(&lead, TaskState::Failed, Some("gave up"))
        .await;
    until(&state, &run_id, "the run failed", |run| {
        phase(run) == "failed"
    })
    .await;
    assert_eq!(task_ends(&state, &bot).await.state, TaskState::Cancelled);
    attempts_end(&state, &bot).await;
    until_refused(&state, &bot_token, "the Bot's credential").await;
    // The person checks the work with what the Lead left running.
    assert!(!task_state(&state, &web).await.is_terminal());
    assert_eq!(
        task_ends(&state, &bots_web).await.state,
        TaskState::Cancelled
    );

    // Stop on the failed run stops that too.
    let (status, body) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/cancel"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    until(&state, &run_id, "the run is stopped", |run| {
        phase(run) == "cancelled"
    })
    .await;
    assert_eq!(task_ends(&state, &web).await.state, TaskState::Cancelled);
}

#[tokio::test]
async fn an_approved_run_is_closed_but_for_the_leads_named_command() {
    let claude = agent("claude");
    let lead_opened = claude.scoped.clone().unwrap();
    let (state, run_id, lead, _herdr) = with_terminals(claude).await;
    let web = lead_names_a_command(&state, &lead).await;
    let bot = delegate_bot(&state, &lead, "Write the docs").await;
    let bots_web = names_a_command(&state, &bot, "docs").await;
    let lead_token = tokens(&lead_opened)[0].clone();
    // A failed run is offered approval.
    state
        .tasks
        .move_for_test(&lead, TaskState::Failed, Some("gave up"))
        .await;
    until(&state, &run_id, "the run failed", |run| {
        phase(run) == "failed"
    })
    .await;
    post(&state, &run_id, "approve", json!({})).await;
    until(&state, &run_id, "the run is approved", |run| {
        phase(run) == "approved"
    })
    .await;
    attempts_end(&state, &lead).await;
    until_refused(&state, &lead_token, "the Lead's credential").await;
    assert_eq!(
        task_ends(&state, &bots_web).await.state,
        TaskState::Cancelled
    );
    assert!(!task_state(&state, &web).await.is_terminal());
}

#[tokio::test]
async fn a_review_on_another_computer_is_found_again_and_announced_as_the_review() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (mini, _herdr) = computer_that_runs_commands(&state).await;
    mini.agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, _) = started(&state, "Add a flag").await;
    let repo = repo();
    let run = run_at(&state, &run_id, None, repo.path()).await;
    let review = kernel::types::Action::StartReview {
        reviewer: crate::orchestration::ReviewerSpec {
            agent: "codex".into(),
            model: Some("review-model".into()),
            variant: None,
            machine: Some("mini".into()),
        },
    };
    let mut started_ids = Vec::new();
    // Again, as after a restart.
    for _ in 0..2 {
        let answer = effect(&state, &run, "review/final/1", review.clone()).await;
        let kernel::types::ActionOutcome::Done { detail } = answer else {
            panic!("{answer:?}");
        };
        started_ids.push(detail["task_id"].as_str().unwrap().to_owned());
    }
    assert_eq!(started_ids[0], started_ids[1], "one review");
    let mirror = TaskId(started_ids[0].clone());
    let task = state.tasks.task(&mirror).await.unwrap().unwrap();
    assert!(
        matches!(task.binding, crate::tasks::domain::TaskBinding::Peer { .. }),
        "{:?}",
        task.binding
    );
    assert_eq!(
        state.tasks.run_of(&mirror).await.unwrap().as_deref(),
        Some(run_id.as_str())
    );
    let there = mini
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter::default())
        .await
        .unwrap()
        .into_iter()
        .filter(|task| task.kind == crate::tasks::domain::TaskKind::Delegation)
        .count();
    assert_eq!(there, 1, "one review over there");
    let inputs = kernel::feed::inputs_for(&state, &run, &task).await;
    assert!(
        inputs.iter().any(|input| matches!(
            input,
            Input::ItemCreated {
                role: kernel::types::Role::Review,
                ..
            }
        )),
        "{inputs:?}"
    );
}

// --- Fix round A, group C: nobody waits for a message that never comes -----

#[tokio::test]
async fn a_lead_that_completed_while_its_bot_works_hears_it_and_the_gate_runs_after() {
    let state = state();
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    tell_the_lead(&state, &lead, &bot).await;
    // The Lead calls `tasks.complete` while its Bot still works.
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Delegated the test"))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let run = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        run.state.mao_phase,
        Phase::Approved,
        "the gate waits for the Bot"
    );
    let before = lead_prompts.lock().unwrap().len();
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    // The Lead is told, though its task is done.
    crate::tasks::notices::deliver(&state).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while lead_prompts.lock().unwrap().len() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Lead was never told"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The turn the notice began, then at once its end, quicker than the
    // feed reads the store: the turn still begins and ends, the gate runs
    // and finishes.
    // The session runs the notice as a new turn: the follower reopens the Lead.
    let task = state.tasks.task(&lead).await.unwrap().unwrap();
    let notice = crate::agents::domain::TimelineItem {
        id: "notice".into(),
        message_id: "notice".into(),
        role: crate::agents::domain::TimelineRole::User,
        part: crate::agents::domain::AgentPart::Text {
            text: "The Bot finished".into(),
        },
        seq: 1,
        updated_ms: task.updated_ms + 1,
        ordinal: 0,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    };
    let asid = crate::agents::domain::AgentSessionId("claude_new".into());
    state
        .tasks
        .follow(
            &state,
            &crate::agents::domain::AgentDomainEvent::StatusChanged {
                asid: asid.clone(),
                status: crate::agents::domain::AgentSessionStatus::Busy,
                error: None,
                seq: 0,
            },
        )
        .await;
    assert!(
        state
            .tasks
            .follow(
                &state,
                &crate::agents::domain::AgentDomainEvent::TimelineUpsert {
                    asid,
                    items: vec![notice],
                    groups: Vec::new(),
                    seq: 0,
                },
            )
            .await,
        "the follower reopens the Lead"
    );
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Heard the Bot"))
        .await;
    until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
}

#[tokio::test]
async fn a_bot_the_lead_cancelled_itself_counts_as_heard() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    // `tasks.cancel` from the Lead's session.
    state
        .tasks
        .cancel(&state, &lead_principal(), &bot)
        .await
        .unwrap();
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    // One that ended on its own before the Lead's cancel reached it: the
    // cancel answers how it ended, and the Lead has read that too.
    let ended = delegate_bot(&state, &lead, "Write the flag's docs").await;
    state
        .tasks
        .move_for_test(&ended, TaskState::Done, Some("Docs written"))
        .await;
    until(&state, &run_id, "the second Bot settles", |run| {
        item(run, &ended)["status"]["kind"] == "settled"
    })
    .await;
    let view = state
        .tasks
        .cancel(&state, &lead_principal(), &ended)
        .await
        .unwrap();
    assert_eq!(view.state, TaskState::Done);
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    // No reminder turn first: the gate runs and finishes.
    until(&state, &run_id, "finished", |run| phase(run) == "approved").await;
}

#[tokio::test]
async fn a_start_found_already_live_still_points_the_notices_at_it() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "retarget-again").await;
    let first = state.tasks.attempts(&lead).await.unwrap()[0].clone();
    quota_ends(&state, &run_id, &lead).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let second = loop {
        let rows = state.tasks.attempts(&lead).await.unwrap();
        if let Some(row) = rows.iter().find(|row| row.n == 2 && row.asid.is_some()) {
            break row.clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // A notice still told to the first session, as a start cut off after
    // its session opened leaves it.
    let bot = delegate_bot(&state, &lead, "Write the docs").await;
    use crate::tasks::ports::TaskStore;
    crate::tasks::store_sqlite::SqliteTaskStore::new(state.db.clone())
        .set_notice(
            &bot,
            &crate::tasks::domain::NoticeTarget::Session {
                agent_id: first.agent.clone(),
                asid: first.asid.clone().unwrap(),
            },
        )
        .await
        .unwrap();
    let run = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    let again = effect(
        &state,
        &run,
        &format!("start/{}/2", lead.0),
        kernel::types::Action::StartAttempt {
            task_id: lead.0.clone(),
            spec: crate::orchestration::ReviewerSpec {
                agent: second.agent.clone(),
                model: None,
                variant: None,
                machine: None,
            },
            takeover: true,
            explicit: false,
            note: None,
            told: vec![],
        },
    )
    .await;
    assert!(
        matches!(again, kernel::types::ActionOutcome::Done { .. }),
        "{again:?}"
    );
    assert_eq!(
        state.tasks.notice_of(&bot).await,
        Some(crate::tasks::domain::NoticeTarget::Session {
            agent_id: second.agent.clone(),
            asid: second.asid.clone().unwrap(),
        })
    );
}

#[tokio::test]
async fn a_turn_start_older_than_what_the_run_heard_is_not_taken() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    let working = state.tasks.task(&lead).await.unwrap().unwrap();
    assert_eq!(working.state, TaskState::Working);
    // The Lead's turn ends idle: a `working` of the same turn after it
    // would be taken as the turn going on.
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    until(&state, &run_id, "the Lead's turn ended", |run| {
        item(run, &lead)["status"]["kind"] == "settled"
    })
    .await;
    // The Lead's `working` arrives again after its end, as a late change.
    let view = state.tasks.present(&working).await;
    let _ = state
        .task_events
        .send(crate::tasks::events::TaskDomainEvent::Updated {
            task: Box::new(view),
            seq: working.seq,
        });
    // A later change through the same listener: once the run has it, the
    // late one was handled before.
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    let run = until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    assert_eq!(item(&run, &lead)["status"]["kind"], "settled", "{run:#}");
}

#[tokio::test]
async fn a_state_is_named_by_its_own_attempt_not_a_later_one() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "turn-of-a-state").await;
    let before = state.tasks.task(&lead).await.unwrap().unwrap();
    let first = state.tasks.attempts(&lead).await.unwrap()[0].clone();
    quota_ends(&state, &run_id, &lead).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !state
        .tasks
        .attempts(&lead)
        .await
        .unwrap()
        .iter()
        .any(|row| row.n == 2 && row.asid.is_some())
    {
        assert!(tokio::time::Instant::now() < deadline, "no second attempt");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The first attempt's last state, read after the second began.
    let mut ended = before.clone();
    ended.state = TaskState::Failed;
    let turn = kernel::feed::turn_of(&state, &ended).await.unwrap();
    assert!(turn.starts_with("1."), "{turn} for {first:?}");
    let now = state.tasks.task(&lead).await.unwrap().unwrap();
    let turn = kernel::feed::turn_of(&state, &now).await.unwrap();
    assert!(turn.starts_with("2."), "{turn}");
}

#[tokio::test]
async fn a_requirement_to_an_idle_lead_keeps_the_permission_the_run_started_with() {
    let state = state();
    let claude = agent("claude");
    let calls = claude.calls.clone();
    let prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    kernel::spawn(state.clone());
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    req.auto_approve = Some(false);
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    // A Bot still works, so the run waits; the Lead's turn ended and its
    // session is idle.
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    until(&state, &run_id, "the Lead's turn ended", |run| {
        item(run, &lead)["status"]["kind"] == "settled"
    })
    .await;
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also handle the empty flag"}),
    )
    .await;
    until(&state, &run_id, "the requirement is delivered", |run| {
        run["state"]["requirements"][0]["delivered"] == true
    })
    .await;
    assert!(prompted(&prompts, "Also handle the empty flag"));
    let raised: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("set_auto_approve:") && call.ends_with(":true"))
        .cloned()
        .collect();
    assert!(
        raised.is_empty(),
        "the Lead's session stopped asking: {raised:?}"
    );
}

/// Run `run_id` names `task_id` as its root, as an older gateway stored it.
async fn stored_root(state: &AppState, run_id: &str, task_id: &str) {
    let (run_id, task_id) = (run_id.to_owned(), task_id.to_owned());
    state
        .db
        .call(move |db| {
            db.execute(
                "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1",
                rusqlite::params![run_id, task_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_run_stored_before_runs_filed_their_tasks_is_taken_up_or_left_to_the_person() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    // Stored by an older gateway: a run with its Lead and a Bot, none of
    // them filed under it, and a run whose Lead was never recorded.
    let mut req = request();
    req.client_ref = "stored-with-lead".into();
    let (old, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    let lead = super::insert_task(&state, Some(old.task_ref()), None, TaskState::Working).await;
    let bot = super::insert_task(&state, None, Some(lead.id.clone()), TaskState::Working).await;
    let (run_id, lead_id) = (old.id.clone(), lead.id.0.clone());
    state
        .db
        .call(move |db| {
            db.execute(
                "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1",
                rusqlite::params![run_id, lead_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let mut req = request();
    req.client_ref = "stored-without-lead".into();
    let (lost, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    // One whose stored Lead task is gone.
    let mut req = request();
    req.client_ref = "stored-lead-gone".into();
    let (gone, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    stored_root(&state, &gone.id, "t_gone").await;
    // One that failed, its Lead and a Bot still open and not filed.
    let mut req = request();
    req.client_ref = "stored-failed".into();
    let (failed, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    let failed_lead =
        super::insert_task(&state, Some(failed.task_ref()), None, TaskState::Working).await;
    let failed_bot = super::insert_task(
        &state,
        None,
        Some(failed_lead.id.clone()),
        TaskState::Working,
    )
    .await;
    stored_root(&state, &failed.id, &failed_lead.id.0).await;
    let (run_id, ended) = (failed.id.clone(), "failed");
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE orchestration_runs SET state_json = json_set(state_json, \
                 '$.mao_phase', ?2) WHERE id = ?1",
                rusqlite::params![run_id, ended],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    kernel::spawn(state.clone());
    // The failed one's tasks are filed, and what its close left open is
    // stopped; its Lead's own task stays.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while task_state(&state, &failed_bot.id).await != TaskState::Cancelled {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the failed run's Bot still runs"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state.tasks.tasks_of_run(&failed.id).await.unwrap().len(), 2);
    assert_eq!(
        task_state(&state, &failed_lead.id).await,
        TaskState::Working
    );
    // The one whose Lead task is gone is the person's.
    until(&state, &gone.id, "its Lead is known lost", |run| {
        run["state"]["lead_lost"] == true
    })
    .await;
    // The first is taken up: its tasks are filed under it and fed, and
    // their later turns too.
    until(&state, &old.id, "its tasks are items", |run| {
        item(run, &lead.id)["role"] == "lead" && item(run, &bot.id)["role"] == "bot"
    })
    .await;
    let filed = state.tasks.tasks_of_run(&old.id).await.unwrap();
    assert_eq!(filed.len(), 2, "{filed:?}");
    state
        .tasks
        .move_for_test(&bot.id, TaskState::Done, Some("Test written"))
        .await;
    until(&state, &old.id, "the Bot's turn ends", |run| {
        item(run, &bot.id)["status"]["state"] == "done"
    })
    .await;
    // The second needs the person, who can stop it.
    until(&state, &lost.id, "the Lead is known lost", |run| {
        run["state"]["lead_lost"] == true
    })
    .await;
    let path = format!("/api/orchestrations/{}", lost.id);
    let (_, view) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(view["attention"]["state"], "needs_you", "{view:#}");
    assert_eq!(view["attention"]["code"], "lead_lost");
    assert_eq!(view["attention"]["actions"], json!(["cancel"]));
    post(&state, &lost.id, "cancel", json!({})).await;
    until(&state, &lost.id, "stopped", |run| phase(run) == "cancelled").await;
}

#[tokio::test]
async fn a_send_to_a_lead_between_attempts_answers_so() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "send-between").await;
    // The Lead's attempt ended (out of quota); the next has not started.
    state
        .tasks
        .end_live_attempt(&state, &lead, &AttemptEnd::Quota { resets_at_ms: None })
        .await
        .unwrap()
        .expect("a live attempt");
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let send = kernel::types::Action::Send {
        task_id: lead.0.clone(),
        text: "Also the short flag".into(),
        mode: kernel::types::SendMode::Steer,
        told: vec![],
    };
    let answer = effect(&state, &run, "send/requirement/1", send).await;
    assert!(
        matches!(answer, kernel::types::ActionOutcome::BetweenAttempts {}),
        "{answer:?}"
    );
    assert!(!prompted(&prompts, "Also the short flag"));
}

#[tokio::test]
async fn a_send_run_twice_under_one_key_is_one_message() {
    let state = state();
    let claude = agent("claude");
    let prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let send = kernel::types::Action::Send {
        task_id: lead.0.clone(),
        text: "Also the short flag".into(),
        mode: kernel::types::SendMode::Steer,
        told: vec![],
    };
    for _ in 0..2 {
        let answer = effect(&state, &run, "send/requirement/1", send.clone()).await;
        assert!(
            matches!(answer, kernel::types::ActionOutcome::Done { .. }),
            "{answer:?}"
        );
    }
    let sent = prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|prompt| prompt.contains("Also the short flag"))
        .count();
    assert_eq!(sent, 1);
}

#[tokio::test]
async fn a_start_attempt_run_twice_under_one_key_is_one_attempt() {
    let state = state();
    let claude = agent("claude");
    let created = claude.created_with.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "start-twice").await;
    // The first attempt ended without the kernel hearing, so nothing else
    // starts the next one.
    state
        .tasks
        .end_live_attempt(&state, &lead, &AttemptEnd::Quota { resets_at_ms: None })
        .await
        .unwrap()
        .expect("a live attempt");
    let sessions = created.lock().unwrap().len();
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let start = kernel::types::Action::StartAttempt {
        task_id: lead.0.clone(),
        spec: crate::orchestration::ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        takeover: true,
        explicit: false,
        note: None,
        told: vec![],
    };
    let key = format!("start/{}/2", lead.0);
    for _ in 0..2 {
        let answer = effect(&state, &run, &key, start.clone()).await;
        assert!(
            matches!(answer, kernel::types::ActionOutcome::Done { .. }),
            "{answer:?}"
        );
    }
    let rows = state.tasks.attempts(&lead).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.n == 2).count(), 1, "{rows:?}");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(created.lock().unwrap().len(), sessions + 1);
}

#[tokio::test]
async fn a_planned_attempt_uses_current_pools_but_replay_keeps_its_started_session() {
    for explicit in [false, true] {
        let state = state();
        state
            .agent_runtime
            .attach_for_test(agent("claude").manager())
            .await;
        let codex = agent("codex");
        let created = codex.created_with.clone();
        state.agent_runtime.attach_for_test(codex.manager()).await;
        let (run_id, lead) = start_pooled(&state, "current-pools").await;
        state
            .tasks
            .end_live_attempt(&state, &lead, &AttemptEnd::Quota { resets_at_ms: None })
            .await
            .unwrap();
        let run = store::read(&state.db, run_id).await.unwrap().unwrap();
        let spec = |agent: &str| crate::orchestration::ReviewerSpec {
            agent: agent.into(),
            model: None,
            variant: None,
            machine: None,
        };
        crate::orchestration::settings::write(
            &state.db,
            crate::orchestration::settings::Patch {
                shepherd_pool: Some(vec![spec("codex"), spec("claude")]),
                agent_pool: Some(vec![spec("claude")]),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap();
        let action = kernel::types::Action::StartAttempt {
            task_id: lead.0.clone(),
            spec: spec("claude"),
            takeover: true,
            explicit,
            note: None,
            told: vec![],
        };
        let key = format!("start/{}/2", lead.0);
        let answer = effect(&state, &run, &key, action.clone()).await;
        assert!(
            matches!(answer, kernel::types::ActionOutcome::Done { .. }),
            "{answer:?}"
        );
        let rows = state.tasks.attempts(&lead).await.unwrap();
        let started = rows.iter().find(|row| row.n == 2).unwrap();
        assert_eq!(started.agent, if explicit { "claude" } else { "codex" });
        let session = started.asid.clone();
        let count = created.lock().unwrap().len();
        crate::orchestration::settings::write(
            &state.db,
            crate::orchestration::settings::Patch {
                shepherd_pool: Some(vec![]),
                agent_pool: Some(vec![]),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap();
        let replay = effect(&state, &run, &key, action).await;
        assert!(
            matches!(replay, kernel::types::ActionOutcome::Done { .. }),
            "{replay:?}"
        );
        let after = state.tasks.attempts(&lead).await.unwrap();
        assert_eq!(after.len(), rows.len());
        assert_eq!(after.iter().find(|row| row.n == 2).unwrap().asid, session);
        assert_eq!(created.lock().unwrap().len(), count);
        let pick = effect(
            &state,
            &run,
            "pick-cleared",
            kernel::types::Action::PickCandidate {
                task_id: lead.0.clone(),
                tier: kernel::types::Tier::Strong,
                exclude: vec![],
            },
        )
        .await;
        assert!(
            matches!(
                pick,
                kernel::types::ActionOutcome::Picked { spec: None, .. }
            ),
            "{pick:?}"
        );
    }
}

#[tokio::test]
async fn quota_takeover_uses_only_the_scoped_pool_and_empty_scope_never_uses_global_fallback() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "scoped-quota").await;
    state
        .tasks
        .end_live_attempt(&state, &lead, &AttemptEnd::Quota { resets_at_ms: None })
        .await
        .unwrap();
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let spec = |agent: &str| crate::orchestration::ReviewerSpec {
        agent: agent.into(),
        model: None,
        variant: None,
        machine: None,
    };
    crate::orchestration::settings::write(
        &state.db,
        crate::orchestration::settings::Patch {
            shepherd_pool: Some(vec![spec("claude")]),
            agent_pool: Some(vec![spec("claude")]),
            ..Default::default()
        },
        "test",
    )
    .await
    .unwrap();
    crate::orchestration::pools::write(
        &state.db,
        &run,
        crate::orchestration::pools::Patch {
            base_rev: 0,
            independent: true,
            shepherd_pool: vec![spec("codex")],
            agent_pool: vec![spec("codex")],
        },
    )
    .await
    .unwrap();
    let answer = effect(
        &state,
        &run,
        &format!("start/{}/2", lead.0),
        kernel::types::Action::StartAttempt {
            task_id: lead.0.clone(),
            spec: spec("claude"),
            takeover: true,
            explicit: false,
            note: None,
            told: vec![],
        },
    )
    .await;
    assert!(
        matches!(answer, kernel::types::ActionOutcome::Done { .. }),
        "{answer:?}"
    );
    let rows = state.tasks.attempts(&lead).await.unwrap();
    assert_eq!(rows.iter().find(|row| row.n == 2).unwrap().agent, "codex");
    crate::orchestration::pools::write(
        &state.db,
        &run,
        crate::orchestration::pools::Patch {
            base_rev: 1,
            independent: true,
            shepherd_pool: vec![],
            agent_pool: vec![],
        },
    )
    .await
    .unwrap();
    let picked = effect(
        &state,
        &run,
        "pick-empty-scoped",
        kernel::types::Action::PickCandidate {
            task_id: lead.0,
            tier: kernel::types::Tier::Strong,
            exclude: vec![],
        },
    )
    .await;
    assert!(
        matches!(
            picked,
            kernel::types::ActionOutcome::Picked { spec: None, .. }
        ),
        "{picked:?}"
    );
}

#[tokio::test]
async fn a_final_review_retry_keeps_independence_after_pool_changes() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, _, review) = reviewing(&state, repo.path()).await;
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let author = run
        .state
        .gates
        .authors
        .iter()
        .find(|spec| spec.agent == "claude")
        .cloned()
        .or_else(|| run.state.active_coder.clone())
        .unwrap();
    let reviewer = run.state.gates.reviewer.clone().unwrap();
    crate::orchestration::settings::write(
        &state.db,
        crate::orchestration::settings::Patch {
            shepherd_pool: Some(vec![author.clone(), reviewer.clone()]),
            ..Default::default()
        },
        "test",
    )
    .await
    .unwrap();
    state
        .tasks
        .end_live_attempt(&state, &review, &AttemptEnd::Quota { resets_at_ms: None })
        .await
        .unwrap();
    let action = |spec| kernel::types::Action::StartAttempt {
        task_id: review.0.clone(),
        spec,
        takeover: true,
        explicit: false,
        note: None,
        told: vec![],
    };
    let answer = effect(
        &state,
        &run,
        &format!("start/{}/2", review.0),
        action(author.clone()),
    )
    .await;
    assert!(
        matches!(answer, kernel::types::ActionOutcome::Done { .. }),
        "{answer:?}"
    );
    let rows = state.tasks.attempts(&review).await.unwrap();
    let current = rows.iter().find(|row| row.n == 2).unwrap();
    assert_eq!(current.agent, reviewer.agent);
    crate::orchestration::settings::write(
        &state.db,
        crate::orchestration::settings::Patch {
            shepherd_pool: Some(vec![author.clone()]),
            ..Default::default()
        },
        "test",
    )
    .await
    .unwrap();
    let refused = effect(
        &state,
        &run,
        &format!("start/{}/3", review.0),
        action(author),
    )
    .await;
    assert!(
        matches!(refused, kernel::types::ActionOutcome::Failed { .. }),
        "{refused:?}"
    );
    let after = state.tasks.attempts(&review).await.unwrap();
    assert_eq!(after.len(), rows.len());
    assert!(after
        .iter()
        .find(|row| row.n == 2)
        .unwrap()
        .ended_ms
        .is_none());
}

#[tokio::test]
async fn a_start_review_run_again_under_its_key_is_the_same_review() {
    let state = state();
    let claude = agent("claude");
    let codex = agent("codex");
    let reviews = codex.created_with.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    let reference = state
        .tasks
        .task(&review)
        .await
        .unwrap()
        .unwrap()
        .client_ref
        .unwrap();
    let key = reference
        .strip_prefix(&kernel::store::effect_ref(&run_id, ""))
        .unwrap()
        .to_owned();
    let opened = reviews.lock().unwrap().len();
    let run = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    let again = effect(
        &state,
        &run,
        &key,
        kernel::types::Action::StartReview {
            reviewer: crate::orchestration::ReviewerSpec {
                agent: "codex".into(),
                model: Some("review-model".into()),
                variant: None,
                machine: None,
            },
        },
    )
    .await;
    let kernel::types::ActionOutcome::Done { detail } = again else {
        panic!("{again:?}");
    };
    assert_eq!(detail["task_id"], review.0.as_str());
    assert_eq!(reviews.lock().unwrap().len(), opened);
    let filed = state.tasks.tasks_of_run(&run_id).await.unwrap();
    let reviews_filed = filed
        .iter()
        .filter(|task| task.kind == crate::tasks::domain::TaskKind::Delegation)
        .filter(|task| task.task_id != lead.0)
        .count();
    assert_eq!(reviews_filed, 1, "{filed:?}");
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_run_verify_run_twice_under_one_key_runs_its_command_once() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (mini, _herdr) = computer_that_runs_commands(&state).await;
    let (run_id, _) = started(&state, "Add a flag").await;
    let repo = repo_at_home();
    let run = run_at(&state, &run_id, Some("mini"), repo.path()).await;
    let command = "test -f work.txt && echo checked";
    let mut answers = Vec::new();
    for _ in 0..2 {
        let answer = tokio::time::timeout(
            Duration::from_secs(60),
            effect(&state, &run, "verify/final/1", final_check(command)),
        )
        .await
        .unwrap();
        let kernel::types::ActionOutcome::Verified { exit_code, .. } = answer else {
            panic!("{answer:?}");
        };
        answers.push(exit_code);
    }
    assert_eq!(answers, vec![0, 0]);
    assert_eq!(commands_with(&mini, command).await.len(), 1);
    assert_eq!(commands_with(&state, command).await.len(), 1);
}

/// The review asks for changes: `note` is its one finding.
async fn review_rejects(state: &AppState, review: &TaskId, note: &str) {
    review_rejects_all(state, review, &[note]).await;
}

/// The review asks for changes, one finding per note, each in `src/lib.rs`.
async fn review_rejects_all(state: &AppState, review: &TaskId, notes: &[&str]) {
    use crate::orchestration::kernel::types::{ReviewIssue, ReviewOutcome};
    let mut result = verdict(ReviewOutcome::ChangesRequested);
    if let Some(review) = result.review.as_mut() {
        review.issues = notes
            .iter()
            .enumerate()
            .map(|(at, note)| ReviewIssue {
                severity: "high".into(),
                file: Some("src/lib.rs".into()),
                line: Some(at as u32 + 1),
                note: (*note).into(),
            })
            .collect();
    }
    state
        .tasks
        .complete_with(
            review,
            "Changes needed",
            crate::tasks::service::Outcome::Done,
            Some(&result),
        )
        .await
        .unwrap();
}

/// `prompts` once one holds `text`, within 10 s.
async fn until_prompted(prompts: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, text: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !prompted(prompts, text) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never told {text}: {:?}",
            prompts.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn review_findings_and_then_the_persons_rework_reach_the_same_lead_session() {
    let state = state();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    let session = state.tasks.task(&lead).await.unwrap().unwrap().binding;
    // The first round's findings go to the Lead, whose next turn end runs
    // a second review.
    review_rejects(&state, &review, "Handle the empty flag").await;
    until_prompted(&lead_prompts, "Handle the empty flag").await;
    until(&state, &run_id, "the Lead works on the findings", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    until_working(&state, &lead).await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Empty flag handled"))
        .await;
    let run = until(&state, &run_id, "a second review", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
            && run["state"]["gates"]["review_task_id"] != review.0.as_str()
    })
    .await;
    let second = TaskId(
        run["state"]["gates"]["review_task_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    // The last round's findings are the person's to act on: the view lists
    // each, and the one the person picks reaches the Lead.
    review_rejects_all(
        &state,
        &second,
        &["Name it consistently", "Drop the dead branch"],
    )
    .await;
    until(&state, &run_id, "the person decides", |run| {
        run["state"]["gates"]["review"] == "changes_requested"
    })
    .await;
    let findings = shown(&state, &run_id).await["deliverables"]["findings"].clone();
    let messages: Vec<&str> = findings
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        messages,
        ["Name it consistently", "Drop the dead branch"],
        "{findings}"
    );
    assert_eq!(findings[1]["location"], "src/lib.rs:2", "{findings}");
    let rework = json!({
        "feedback": "Use the long name",
        "selected_findings": [1],
        "client_ref": "rework-1",
    });
    post(&state, &run_id, "rework", rework.clone()).await;
    until_prompted(&lead_prompts, "Use the long name").await;
    {
        let prompts = lead_prompts.lock().unwrap();
        let rework = prompts
            .iter()
            .rev()
            .find(|prompt| prompt.contains("Use the long name"))
            .unwrap();
        assert!(rework.contains("Drop the dead branch"), "{rework}");
        assert!(!rework.contains("Name it consistently"), "{rework}");
    }
    // The same session took every message: no new attempt.
    let now = state.tasks.task(&lead).await.unwrap().unwrap();
    assert_eq!(now.binding, session);
    assert_eq!(state.tasks.attempts(&lead).await.unwrap().len(), 1);
    until(&state, &run_id, "the Lead works on the rework", |run| {
        item(run, &lead)["status"]["kind"] == "running" && phase(run) == "coding"
    })
    .await;
    // The same request again (a retry after a lost answer) is answered as
    // the first was, and the Lead is told once.
    post(&state, &run_id, "rework", rework).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let told = lead_prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|prompt| prompt.contains("Use the long name"))
        .count();
    assert_eq!(told, 1);
    // A pick of none sends none of the findings.
    until_working(&state, &lead).await;
    let review = lead_done_until_reviewed(&state, &run_id, &lead).await;
    changes_requested(&state, &run_id, &lead, &review).await;
    post(
        &state,
        &run_id,
        "rework",
        json!({"feedback": "Leave the findings", "selected_findings": []}),
    )
    .await;
    until_prompted(&lead_prompts, "Leave the findings").await;
    let prompts = lead_prompts.lock().unwrap();
    let rework = prompts
        .iter()
        .rev()
        .find(|prompt| prompt.contains("Leave the findings"))
        .unwrap();
    assert!(!rework.contains("Name it consistently"), "{rework}");
}

/// `task` once it works again, within 10 s.
async fn until_working(state: &AppState, task: &TaskId) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while task_state(state, task).await != TaskState::Working {
        assert!(
            tokio::time::Instant::now() < deadline,
            "it never worked again"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The run reaches `changes_requested` after two rejected reviews; its
/// second review task.
async fn changes_requested(state: &AppState, run_id: &str, lead: &TaskId, review: &TaskId) {
    review_rejects(state, review, "Handle the empty flag").await;
    until(state, run_id, "the Lead works on the findings", |run| {
        item(run, lead)["status"]["kind"] == "running"
    })
    .await;
    until_working(state, lead).await;
    state
        .tasks
        .move_for_test(lead, TaskState::Done, Some("Empty flag handled"))
        .await;
    let run = until(state, run_id, "a second review", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
            && run["state"]["gates"]["review_task_id"] != review.0.as_str()
    })
    .await;
    let second = TaskId(
        run["state"]["gates"]["review_task_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    review_rejects(state, &second, "Name it consistently").await;
    until(state, run_id, "the person decides", |run| {
        run["state"]["gates"]["review"] == "changes_requested"
    })
    .await;
}

#[tokio::test]
async fn an_approval_stops_the_lead_turn_still_running_and_nothing_starts_after() {
    let state = state();
    let claude = agent("claude");
    let (lead_prompts, lead_calls) = (claude.prompts.clone(), claude.calls.clone());
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    changes_requested(&state, &run_id, &lead, &review).await;
    // The person asks for more, and approves while the Lead works on it.
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also the short flag"}),
    )
    .await;
    until_prompted(&lead_prompts, "Also the short flag").await;
    assert_eq!(task_state(&state, &lead).await, TaskState::Working);
    let interrupts = || {
        lead_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "interrupt")
            .count()
    };
    let before = interrupts();
    post(&state, &run_id, "approve", json!({})).await;
    until(&state, &run_id, "approved", |run| phase(run) == "approved").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while interrupts() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Lead's turn was not stopped"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The stopped turn's end leaves the run as approved, and its session
    // starts no Bot for it.
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(phase(&shown(&state, &run_id).await["run"]), "approved");
    let late = try_delegate_bot(&state, &lead, "Write the short flag's test").await;
    assert!(
        matches!(late, Err(crate::tasks::service::TaskError::RunClosed)),
        "{late:?}"
    );
}

#[tokio::test]
async fn an_approval_while_the_lead_works_on_another_computer_is_refused_until_it_settles() {
    let state = state();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (_mini, _herdr) = computer_that_runs_commands(&state).await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    changes_requested(&state, &run_id, &lead, &review).await;
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also the short flag"}),
    )
    .await;
    until_prompted(&lead_prompts, "Also the short flag").await;
    until(&state, &run_id, "the Lead works on it", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    // The Lead's turn runs on mini: nothing here can stop it.
    state
        .tasks
        .mirror_rebound(
            &lead,
            &crate::tasks::domain::TaskBinding::Peer {
                peer_id: "srv-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "lead-there".into(),
                peer_name: "mini".into(),
                agent_id: Some("claude".into()),
                model: None,
            },
        )
        .await;
    let before = shown(&state, &run_id).await;

    let path = format!("/api/orchestrations/{run_id}/approve");
    let (status, answer) = call(&state, "token", "POST", &path, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let after = shown(&state, &run_id).await;
    // Background observations may advance rev while the request is refused.
    assert_eq!(after["run"]["state"]["accepted"], false);
    assert_eq!(phase(&after["run"]), phase(&before["run"]));
    assert_eq!(
        after["attention"]["actions"],
        before["attention"]["actions"]
    );

    // Once the Lead settled, the person approves.
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, Some("Short flag done"))
        .await;
    let run = until(&state, &run_id, "its work is reviewed", |run| {
        item(run, &lead)["status"]["kind"] != "running"
            && run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
    })
    .await;
    let third = TaskId(
        run["state"]["gates"]["review_task_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    review_rejects(&state, &third, "Name it consistently").await;
    until(&state, &run_id, "the person decides", |run| {
        run["state"]["gates"]["review"] == "changes_requested"
    })
    .await;
    post(&state, &run_id, "approve", json!({})).await;
    until(&state, &run_id, "approved", |run| phase(run) == "approved").await;
}

/// How many prompts told the Lead of its Bot ("Bot work").
fn bot_notices(prompts: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> usize {
    prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|prompt| prompt.contains("\"Bot work\""))
        .count()
}

#[tokio::test]
async fn a_stop_while_the_lead_waits_for_its_bot_starts_no_lead_turn() {
    let state = state();
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    tell_the_lead(&state, &lead, &bot).await;
    // The Lead's turn is over; it waits for its Bot, which still works.
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = lead_prompts.lock().unwrap().len();
    // The route's own stop lands before the kernel takes it.
    let held = crate::orchestration::locks::reconcile_lock(&run_id)
        .lock_owned()
        .await;
    post(&state, &run_id, "cancel", json!({})).await;
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    // The Bot's end is told while the stop is not yet the run's.
    let delivering = tokio::spawn({
        let state = state.clone();
        async move { crate::tasks::notices::deliver(&state).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(held);
    until(&state, &run_id, "stopped", |run| phase(run) == "cancelled").await;
    tokio::time::timeout(Duration::from_secs(10), delivering)
        .await
        .expect("the notices were read")
        .unwrap();
    crate::tasks::notices::deliver(&state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        lead_prompts.lock().unwrap().len(),
        before,
        "{:?}",
        lead_prompts.lock().unwrap()
    );
}

#[tokio::test]
async fn an_approval_with_a_bot_left_idle_starts_no_lead_turn() {
    let state = state();
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let lead_prompts = claude.prompts.clone();
    let mut opencode = agent("opencode").with_sessions(&[("opencode_new", 1)]);
    opencode.sessions[0].status = crate::agents::AgentSessionStatus::Busy;
    // The Bot's own stop is slow: the close is still under way.
    let gate = crate::test_support::CallGate::new("interrupt");
    opencode.interrupt_gate = Some(gate.clone());
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(opencode.manager())
        .await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    // A Bot of a model of its own, so the review stays independent.
    let bot = try_delegate_bot_with(
        &state,
        &lead,
        "Write the flag's test",
        "opencode",
        Some("bot-model"),
        None,
    )
    .await
    .unwrap();
    let bot = TaskId(bot.task_id);
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    tell_the_lead(&state, &lead, &bot).await;
    // The Bot ends its turn without reporting; the Lead takes another turn
    // after it and ends that.
    state
        .tasks
        .move_for_test(&bot, TaskState::IdleUnconfirmed, None)
        .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    for (to, kind) in [
        (TaskState::IdleUnconfirmed, "settled"),
        (TaskState::Working, "running"),
    ] {
        state.tasks.move_for_test(&lead, to, None).await;
        until(&state, &run_id, "the Lead moves", |run| {
            item(run, &lead)["status"]["kind"] == kind
        })
        .await;
    }
    let review = lead_done_until_reviewed(&state, &run_id, &lead).await;
    // The review's findings go to the Lead, which ends that turn idle too
    // (its Bot never reported): its task stays open.
    review_rejects(&state, &review, "Handle the empty flag").await;
    until(&state, &run_id, "the Lead works on the findings", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    until_working(&state, &lead).await;
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    let run = until(&state, &run_id, "a second review", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
            && run["state"]["gates"]["review_task_id"] != review.0.as_str()
    })
    .await;
    let second = TaskId(
        run["state"]["gates"]["review_task_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    review_rejects(&state, &second, "Name it consistently").await;
    until(&state, &run_id, "the person decides", |run| {
        run["state"]["gates"]["review"] == "changes_requested"
    })
    .await;
    assert_eq!(task_state(&state, &lead).await, TaskState::IdleUnconfirmed);
    let before = bot_notices(&lead_prompts);
    post(&state, &run_id, "approve", json!({})).await;
    until(&state, &run_id, "approved", |run| phase(run) == "approved").await;
    tokio::time::timeout(Duration::from_secs(5), gate.waiting())
        .await
        .expect("the close stops the Bot");
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    crate::tasks::notices::deliver(&state).await;
    gate.release();
    tokio::time::sleep(Duration::from_millis(300)).await;
    crate::tasks::notices::deliver(&state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        bot_notices(&lead_prompts),
        before,
        "{:?}",
        lead_prompts.lock().unwrap()
    );
}

#[tokio::test]
async fn the_list_does_not_wait_for_a_run_something_holds() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (run_id, _lead) = started(&state, "Add a flag").await;
    let held = crate::orchestration::locks::reconcile_lock(&run_id)
        .lock_owned()
        .await;
    let (status, list) = tokio::time::timeout(
        Duration::from_secs(5),
        call(&state, "token", "GET", "/api/orchestrations", Value::Null),
    )
    .await
    .expect("the list answered while the run was held");
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(list.to_string().contains(&run_id), "{list}");
    drop(held);
}

#[tokio::test]
async fn a_lead_with_no_pool_is_taken_over_by_another_connected_agent() {
    let state = state();
    let workspace = tempfile::tempdir().unwrap();
    let codex = agent("codex");
    let codex_prompts = codex.prompts.clone();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    // A start that names no pool.
    // Handoff inspects the workspace: never scan other tests' repositories in /tmp.
    kernel::spawn(state.clone());
    let mut req = request();
    req.cwd = workspace.path().to_string_lossy().into_owned();
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    quota_ends(&state, &run_id, &lead).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let second = loop {
        let rows = state.tasks.attempts(&lead).await.unwrap();
        if let Some(row) = rows.iter().find(|row| row.n == 2 && row.asid.is_some()) {
            break row.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "attempts={rows:?}; run={:#?}; pending={:#?}",
            store::read(&state.db, run_id.clone()).await.unwrap(),
            kernel::store::pending(&state.db).await.unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(second.agent, "codex");
    until_prompted(&codex_prompts, "Add a flag").await;
}

#[tokio::test]
async fn stop_cancels_every_task_of_the_run_and_nothing_else() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (stopped, stopped_lead) = started(&state, "Add a flag").await;
    let stopped_bot = delegate_bot(&state, &stopped_lead, "Write the flag's test").await;
    let (other, other_lead) = started(&state, "Add a switch").await;
    let other_bot = delegate_bot(&state, &other_lead, "Write the switch's test").await;
    post(&state, &stopped, "cancel", json!({})).await;
    until(&state, &stopped, "stopped", |run| phase(run) == "cancelled").await;
    assert_eq!(
        task_ends(&state, &stopped_bot).await.state,
        TaskState::Cancelled
    );
    assert_eq!(
        task_ends(&state, &stopped_lead).await.state,
        TaskState::Cancelled
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task_state(&state, &other_bot).await.is_terminal());
    assert!(!task_state(&state, &other_lead).await.is_terminal());
    let run = store::read(&state.db, other).await.unwrap().unwrap();
    assert_eq!(run.state.mao_phase, Phase::Coding);
}

#[tokio::test]
async fn a_stop_whose_run_is_held_stops_its_tasks_before_it_answers() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    // The kernel cannot take the stop while something holds the run: the
    // route's own stop is all that runs before it answers.
    let held = crate::orchestration::locks::reconcile_lock(&run_id)
        .lock_owned()
        .await;
    let (status, answer) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/cancel"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    drop(held);
    until(&state, &run_id, "stopped", |run| phase(run) == "cancelled").await;
}

#[tokio::test]
async fn a_stop_an_agent_refused_is_asked_again_until_it_is_taken() {
    let state = state();
    let codex = agent("codex");
    let (bot_calls, refusals) = (codex.calls.clone(), codex.interrupt_errors.clone());
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the flag's test").await;
    // The Bot's agent refuses the route's stop and the close's first try.
    for _ in 0..2 {
        refusals
            .lock()
            .unwrap()
            .push_back(crate::agents::ports::agent::AgentError::Network(
                "reset".into(),
            ));
    }
    post(&state, &run_id, "cancel", json!({})).await;
    until(&state, &run_id, "stopped", |run| phase(run) == "cancelled").await;
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    // The close fails, and its next try asks again; the agent takes it.
    let interrupts = || {
        bot_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "interrupt")
            .count()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while interrupts() < 3 || state.tasks.stop_owed(&bot) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "asked {} times",
            interrupts()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(refusals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_bot_whose_first_prompt_is_in_flight_at_stop_stays_stopped() {
    let state = state();
    let gate = crate::test_support::CallGate::new("send_prompt");
    let mut codex = agent("codex");
    codex.call_gate = Some(gate.clone());
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    // The Lead's delegation is under way, its Bot's first prompt held, when
    // the person stops the run.
    let delegating = tokio::spawn({
        let (state, lead) = (state.clone(), lead.clone());
        async move { try_delegate_bot(&state, &lead, "Write the flag's test").await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.waiting())
        .await
        .expect("the delegation reaches its first prompt");
    let bot = state
        .tasks
        .tasks_of_run(&run_id)
        .await
        .unwrap()
        .into_iter()
        .find(|task| task.task_id != lead.0)
        .map(|task| TaskId(task.task_id))
        .expect("the Bot is filed under the run from its first write");
    post(&state, &run_id, "cancel", json!({})).await;
    gate.release();
    // The Lead is never told of a live Bot on a stopped run.
    let answered = delegating.await.unwrap().map(|view| view.state);
    assert!(
        answered.as_ref().map_or(true, |state| state.is_terminal()),
        "{answered:?}"
    );
    // The delegation finishing after the stop does not bring the Bot back.
    assert_eq!(task_ends(&state, &bot).await.state, TaskState::Cancelled);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    attempts_end(&state, &bot).await;
}

#[tokio::test]
async fn a_delegation_admitted_before_stop_and_filed_after_it_is_refused() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    // A Bot on the shared credential: no run credential is minted for it,
    // whose mint would refuse a run that is over.
    let mut codex = agent("codex");
    codex.scoped = None;
    let calls = codex.calls.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    post(&state, &run_id, "cancel", json!({})).await;
    until(&state, &run_id, "stopped", |run| phase(run) == "cancelled").await;
    // The Lead's delegation passed admission while the run was open; its
    // task is filed only now, after Stop read the run's tasks.
    let refused = try_delegate_bot(&state, &lead, "Write the flag's test").await;
    assert!(
        matches!(refused, Err(crate::tasks::service::TaskError::RunClosed)),
        "{:?}",
        refused.map(|view| view.state)
    );
    let filed = state.tasks.tasks_of_run(&run_id).await.unwrap();
    assert!(filed.iter().all(|task| task.state.is_terminal()));
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call.starts_with("create_session") || call.starts_with("send_prompt")));
}

// --- Fix round B, group 1: the gate passes only what was verified ---------

#[test]
fn an_edit_inside_a_nested_repository_changes_the_fingerprint() {
    let repo = repo();
    let nested = repo.path().join("vendor").join("lib");
    std::fs::create_dir_all(&nested).unwrap();
    let inner = repo_from(tempfile::TempDir::new_in(&nested).unwrap());
    let before = fingerprint(repo.path()).unwrap();
    std::fs::write(inner.path().join("work.txt"), "changed\n").unwrap();
    let after = fingerprint(repo.path()).unwrap();
    assert_ne!(after, before);
    // One nested in the nested one is not read: the whole reading is unknown.
    let _deeper = repo_from(tempfile::TempDir::new_in(inner.path()).unwrap());
    assert_eq!(fingerprint(repo.path()), None);
}

#[test]
fn a_diff_program_the_workspace_sets_does_not_hide_an_edit() {
    let repo = repo();
    let work = repo.path().join("work.txt");
    std::fs::write(&work, "second\n").unwrap();
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["config", "diff.external", "true"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let before = fingerprint(repo.path()).unwrap();
    // The same file, already changed, changed again.
    std::fs::write(&work, "third\n").unwrap();
    assert_ne!(fingerprint(repo.path()).unwrap(), before);
}

#[tokio::test]
async fn a_verification_found_already_started_belongs_to_no_version() {
    let (state, run, _herdr, _repo) = checking_here().await;
    // The command an earlier try of this action started, since ended.
    let earlier = state
        .tasks
        .run(
            &state,
            kernel::effects::requested(&run),
            crate::tasks::run_command::RunRequest {
                cwd: std::path::PathBuf::from(&run.request.cwd),
                command: "true".into(),
                timeout: Duration::ZERO,
                client_ref: Some(kernel::store::effect_ref(&run.id, "verify/final/1")),
                name: None,
                ready: None,
            },
        )
        .await
        .unwrap()
        .task;
    state
        .tasks
        .move_to(
            &earlier.id,
            crate::tasks::domain::TaskChange {
                to: TaskState::Done,
                exit_code: Some(0),
                source: "test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let answer = effect(&state, &run, "verify/final/1", final_check("true")).await;
    let kernel::types::ActionOutcome::Verified {
        exit_code,
        fingerprint,
        changed,
        task_id,
    } = answer
    else {
        panic!("{answer:?}");
    };
    assert_eq!((exit_code, task_id.as_str()), (0, earlier.id.0.as_str()));
    assert!(changed);
    assert_eq!(fingerprint, None);
}

/// A Lead task bound to its task on `mini`, as a start there leaves it.
async fn remote_lead(state: &AppState) -> TaskId {
    peer_bound(state, None).await
}

#[tokio::test]
async fn the_workspace_is_where_the_lead_works_now() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let mut run = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    // Asked to start on mini, but its Lead's attempt runs here.
    run.request.machine = Some("mini".into());
    run.task_id = Some(lead.0.clone());
    assert_eq!(kernel::feed::workspace(&state, &run).await.machine, None);
    // A Lead bound to its task on mini, whatever the start asked.
    run.request.machine = None;
    run.task_id = Some(remote_lead(&state).await.0);
    assert_eq!(
        kernel::feed::workspace(&state, &run)
            .await
            .machine
            .as_deref(),
        Some("mini")
    );
}

#[tokio::test]
async fn a_lead_on_another_computer_is_taken_over_by_nobody_here() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (run_id, _) = started(&state, "Add a flag").await;
    let mut run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let lead = remote_lead(&state).await;
    run.task_id = Some(lead.0.clone());
    let answer = effect(
        &state,
        &run,
        &format!("pick/{}/1", lead.0),
        kernel::types::Action::PickCandidate {
            task_id: lead.0.clone(),
            tier: kernel::types::Tier::Strong,
            exclude: Vec::new(),
        },
    )
    .await;
    assert!(
        matches!(answer, kernel::types::ActionOutcome::Elsewhere {}),
        "{answer:?}"
    );
}

#[tokio::test]
async fn a_bot_whose_model_nobody_reports_is_announced_with_none() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    // The Lead's own agent, no model asked, none reported.
    let bot = TaskId(
        try_delegate_bot_as(&state, &lead, "Write the docs", "claude")
            .await
            .unwrap()
            .task_id,
    );
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let task = state.tasks.task(&bot).await.unwrap().unwrap();
    let inputs = kernel::feed::inputs_for(&state, &run, &task).await;
    let Some(kernel::types::Input::ItemCreated {
        agent: Some(agent), ..
    }) = inputs.first()
    else {
        panic!("{inputs:?}");
    };
    assert_eq!(
        (agent.agent.as_str(), agent.model.as_deref()),
        ("claude", None)
    );
}

#[tokio::test]
async fn an_agent_that_never_says_its_model_stalls_no_run() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let codex = agent("codex");
    let hang = codex.sessions_hang.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let bot = TaskId(
        try_delegate_bot_as(&state, &lead, "Write the docs", "codex")
            .await
            .unwrap()
            .task_id,
    );
    let run = until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    assert!(item(&run, &bot)["agent"]["model"].is_null(), "{run:#}");
    // From now on, asked about a session, it never answers: the next
    // re-check of the Bot's model meets that, and the run goes on.
    hang.store(true, std::sync::atomic::Ordering::SeqCst);
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Docs written"))
        .await;
    until(&state, &run_id, "the Bot's end is heard", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
}

/// `token`'s holder calls MCP tool `tool` with `arguments`: the tool's
/// structured answer.
async fn mcp_call(state: &AppState, token: &str, tool: &str, arguments: Value) -> Value {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    let body = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments, "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
            "io.modelcontextprotocol/clientCapabilities": {}
        } }
    });
    let mut request = axum::extract::Request::post(crate::mcp::MCP_PATH)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("host", "127.0.0.1:23999")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:5".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let app = axum::Router::new()
        .merge(crate::mcp::mount(axum::Router::new()))
        .with_state(state.clone());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    // A JSON answer, or one event of a stream.
    let json = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&text);
    let answer: Value = serde_json::from_str(json.trim()).unwrap();
    let result = &answer["result"];
    result["structuredContent"].clone().as_object().map_or_else(
        || {
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("null"))
                .unwrap_or(Value::Null)
        },
        |_| result["structuredContent"].clone(),
    )
}

#[tokio::test]
async fn a_bots_newer_result_the_lead_read_covers_its_older_one() {
    let state = state();
    let claude = agent("claude");
    let claude_opened = claude.scoped.clone().unwrap();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").with_sessions(&[("codex_new", 1)]).manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let token = tokens(&claude_opened)[0].clone();
    let answer = mcp_call(
        &state,
        &token,
        "tasks.delegate",
        json!({ "goal": "Write the flag's test", "agent_id": "codex" }),
    )
    .await;
    let bot = TaskId(
        answer["task_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_owned(),
    );
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    // The Bot goes idle, works again for a moment, and goes idle again.
    for to in [
        TaskState::IdleUnconfirmed,
        TaskState::Working,
        TaskState::IdleUnconfirmed,
    ] {
        state
            .tasks
            .move_for_test(&bot, to, Some("Test written"))
            .await;
        until(&state, &run_id, "the Bot's change is told", |run| {
            let status = &item(run, &bot)["status"];
            match to {
                TaskState::Working => status["kind"] == "running",
                _ => status["kind"] == "settled",
            }
        })
        .await;
    }
    // The Lead reads the newest result only.
    mcp_call(
        &state,
        &token,
        "tasks.wait",
        json!({ "task_id": bot.0, "timeout_s": 1 }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    let run = until(&state, &run_id, "the gate starts", |run| {
        run["state"]["gates"]["review"] == "running" || phase(run) == "approved"
    })
    .await;
    assert_ne!(run["state"]["attention"]["code"], "waiting_lead", "{run:#}");
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_bots_declared_check_is_the_runs_from_its_delegation_and_the_gate_passes_it() {
    let herdr = std::sync::Arc::new(crate::test_support::FakeHerdr::start(vec!["$ "]));
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    let claude = agent("claude");
    let claude_opened = claude.scoped.clone().unwrap();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    tokio::spawn(run_commands_here(state.clone(), herdr.clone()));
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let token = tokens(&claude_opened)[0].clone();
    let answer = mcp_call(
        &state,
        &token,
        "tasks.delegate",
        json!({
            "goal": "Write the flag's test",
            "agent_id": "codex",
            "scope": ["work.txt"],
            "verify": "test -f work.txt",
        }),
    )
    .await;
    let bot = TaskId(
        answer["task_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_owned(),
    );
    // The item is announced with what it was given.
    let run = until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    assert_eq!(
        item(&run, &bot)["spec"]["verify"],
        json!(["test -f work.txt"])
    );
    assert_eq!(item(&run, &bot)["spec"]["scope"], json!(["work.txt"]));
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    // The Lead reads it.
    mcp_call(
        &state,
        &token,
        "tasks.wait",
        json!({ "task_id": bot.0, "timeout_s": 1 }),
    )
    .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    let run = until(&state, &run_id, "the gate verified", |run| {
        !matches!(
            run["state"]["gates"]["verification"].as_str(),
            Some("pending" | "running") | None
        )
    })
    .await;
    assert_eq!(run["state"]["gates"]["verification"], "passed", "{run}");
    let runs = run["state"]["gates"]["runs"].as_array().unwrap();
    assert!(runs
        .iter()
        .any(|ran| ran["command"] == "test -f work.txt" && ran["exit_code"] == 0));
}

/// Runs every command `state` starts in fake herdr's panes for real
/// (`sh -c`, in the command's directory), and shows each one's end in the
/// panes, as a shell there would.
async fn run_commands_here(state: AppState, herdr: std::sync::Arc<crate::test_support::FakeHerdr>) {
    let mut ran = std::collections::HashSet::new();
    let mut screen = String::new();
    loop {
        let open = state
            .tasks
            .open_tasks(crate::tasks::domain::TaskFilter {
                states: Some(vec![TaskState::Working]),
                ..Default::default()
            })
            .await
            .unwrap_or_default();
        for task in open {
            if task.kind != crate::tasks::domain::TaskKind::Command || !ran.insert(task.id.clone())
            {
                continue;
            }
            let cwd = task.cwd.clone().unwrap_or_else(|| "/".into());
            // As in a terminal: its input stays open, nobody types.
            let mut child = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&task.goal)
                .current_dir(cwd)
                .stdin(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let held = child.stdin.take();
            // A command still waiting after this long is stopped here.
            let code = match tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
                Ok(status) => status.unwrap().code().unwrap_or(-1),
                Err(_) => {
                    let _ = child.kill().await;
                    -1
                }
            };
            drop(held);
            screen.push_str(&format!("muqun-exit:{}:{code}\n", task.id.0));
            herdr.set_screens(vec![&format!("{screen}$ ")]);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// --- Fix round B, group 3: nothing starts after Stop ----------------------

#[tokio::test]
async fn a_bot_asked_of_another_computer_while_stop_lands_is_stopped_there_too() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (mini, _herdr) = computer_that_runs_commands(&state).await;
    let gate = crate::test_support::CallGate::new("send_prompt");
    let mut codex = agent("codex");
    codex.call_gate = Some(gate.clone());
    mini.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let delegating = tokio::spawn({
        let (state, lead) = (state.clone(), lead.clone());
        async move { try_delegate_bot_on(&state, &lead, "Write the docs", "codex", Some("mini")).await }
    });
    // The computer over there is taking it on: its create has no answer yet.
    gate.waiting().await;
    assert!(!delegating.is_finished());
    post(&state, &run_id, "cancel", json!({})).await;
    until(&state, &run_id, "stopped", |run| phase(run) == "cancelled").await;
    gate.release();
    let answer = delegating.await.unwrap();
    assert!(
        matches!(answer, Err(crate::tasks::service::TaskError::RunClosed)),
        "{answer:?}"
    );
    let bots_there = |mini: AppState| async move {
        mini.tasks
            .list_for(None, None, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(|task| task.kind == crate::tasks::domain::TaskKind::Delegation)
            .collect::<Vec<_>>()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let there = bots_there(mini.clone()).await;
        assert_eq!(there.len(), 1, "{there:?}");
        if there[0].state == TaskState::Cancelled {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still {:?} there",
            there[0].state
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for task in state.tasks.tasks_of_run(&run_id).await.unwrap() {
        assert!(task.state.is_terminal(), "{task:?}");
    }
    // Asked after the Stop, the computer over there is not asked at all.
    let again = try_delegate_bot_on(&state, &lead, "More docs", "codex", Some("mini")).await;
    assert!(
        matches!(again, Err(crate::tasks::service::TaskError::RunClosed)),
        "{again:?}"
    );
    assert_eq!(bots_there(mini.clone()).await.len(), 1);
}

/// What another computer, `mini`, does with the cancels it is sent.
#[derive(Clone, Copy)]
enum CancelsThere {
    /// Takes each only after `Duration`.
    Late(Duration),
    /// Answers the first with a server error, unread.
    FirstRefused,
}

/// `mini` (as [`computer_that_runs_commands`], with its `codex` agent) whose
/// cancels go as `cancels` says. Answers mini's state and what keeps it
/// alive.
async fn computer_whose_cancels(
    state: &AppState,
    cancels: CancelsThere,
) -> (AppState, crate::test_support::FakeHerdr) {
    use crate::test_support::{named, output_state, peer_router, serve, test_peer_device};
    use std::sync::atomic::{AtomicBool, Ordering};
    let herdr = crate::test_support::FakeHerdr::start(vec!["$ "]);
    let mini = named(output_state(&herdr), "srv-mini", "mini");
    mini.devices
        .lock()
        .unwrap()
        .push(test_peer_device("coding-1", "peer-token"));
    mini.agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let refused = std::sync::Arc::new(AtomicBool::new(false));
    let router = peer_router(mini.clone()).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let refused = refused.clone();
            async move {
                if request.uri().path().ends_with("/cancel") {
                    match cancels {
                        CancelsThere::Late(after) => tokio::time::sleep(after).await,
                        CancelsThere::FirstRefused if !refused.swap(true, Ordering::SeqCst) => {
                            return axum::response::IntoResponse::into_response(
                                StatusCode::INTERNAL_SERVER_ERROR,
                            );
                        }
                        CancelsThere::FirstRefused => {}
                    }
                }
                next.run(request).await
            }
        },
    ));
    let url = serve(router).await;
    state.peers.store_for_test(mini_peer(&url)).await;
    (mini, herdr)
}

/// The one delegation `mini` holds, once it reads `wanted`.
async fn there_until(mini: &AppState, wanted: TaskState) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let there: Vec<_> = mini
            .tasks
            .list_for(None, None, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(|task| task.kind == crate::tasks::domain::TaskKind::Delegation)
            .collect();
        assert_eq!(there.len(), 1, "{there:?}");
        if there[0].state == wanted {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still {:?} there",
            there[0].state
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_cancel_another_computer_takes_late_still_reaches_it() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (mini, _herdr) =
        computer_whose_cancels(&state, CancelsThere::Late(Duration::from_secs(5))).await;
    let (_run_id, lead) = started(&state, "Add a flag").await;
    let bot = try_delegate_bot_on(&state, &lead, "Write the docs", "codex", Some("mini"))
        .await
        .unwrap();
    let bot = TaskId(bot.task_id);
    there_until(&mini, TaskState::Working).await;
    // The answer does not wait for the computer over there.
    let asked = std::time::Instant::now();
    state
        .tasks
        .cancel(&state, &lead_principal(), &bot)
        .await
        .unwrap();
    assert!(
        asked.elapsed() < Duration::from_secs(5),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    // The cancel goes on, and lands there.
    there_until(&mini, TaskState::Cancelled).await;
}

#[tokio::test]
async fn a_cancel_another_computer_refused_is_sent_again_while_its_task_runs_there() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (mini, _herdr) = computer_whose_cancels(&state, CancelsThere::FirstRefused).await;
    let (_run_id, lead) = started(&state, "Add a flag").await;
    let bot = try_delegate_bot_on(&state, &lead, "Write the docs", "codex", Some("mini"))
        .await
        .unwrap();
    let bot = TaskId(bot.task_id);
    there_until(&mini, TaskState::Working).await;
    state
        .tasks
        .cancel(&state, &lead_principal(), &bot)
        .await
        .unwrap();
    assert_eq!(task_state(&state, &bot).await, TaskState::Cancelled);
    tokio::time::sleep(Duration::from_millis(300)).await;
    there_until(&mini, TaskState::Working).await;
    // The task pass meets the cancelled mirror whose task there still runs.
    crate::tasks::driver::reconcile(&state).await;
    there_until(&mini, TaskState::Cancelled).await;
    assert!(!state.tasks.stop_owed(&bot));
}

#[tokio::test]
async fn a_check_declared_by_anyone_but_the_lead_is_not_the_runs() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let bot = delegate_bot(&state, &lead, "Write the docs").await;
    // A task under the Bot, filed under the run with it, carrying a check.
    let under = state
        .tasks
        .delegate_with(
            &state,
            Requested {
                forwarding: ForwardingContext::Resolved,
                by: lead_principal(),
                origin: TaskOrigin::Agent,
                parent: Some(bot.clone()),
                name: None,
                server_id: None,
            },
            DelegateRequest {
                goal: "Anything".into(),
                agent_id: Some("codex".into()),
                spec: Some(kernel::types::WorkSpec {
                    verify: vec!["true".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
            None,
            true,
            None,
            None,
        )
        .await
        .unwrap();
    let under = TaskId(under.task_id);
    assert_eq!(
        state.tasks.run_of(&under).await.unwrap().as_deref(),
        Some(run_id.as_str())
    );
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    let task = state.tasks.task(&under).await.unwrap().unwrap();
    let inputs = kernel::feed::inputs_for(&state, &run, &task).await;
    let Some(Input::ItemCreated { spec, .. }) = inputs.first() else {
        panic!("{inputs:?}");
    };
    assert!(spec.verify.is_empty(), "{spec:?}");
}

// --- Fix round B, group 8: a Lead that never started ----------------------

/// A start whose pool is `pool` (agent, model), through the start route.
async fn start_with_pool(state: &AppState, pool: &[(&str, &str)]) -> Value {
    kernel::spawn(state.clone());
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Add a flag".into();
    req.coordinator = pool[0].0.into();
    req.model = Some(pool[0].1.into());
    req.shepherd_pool = pool
        .iter()
        .map(|(agent, model)| crate::orchestration::ReviewerSpec {
            agent: (*agent).into(),
            model: Some((*model).into()),
            variant: None,
            machine: None,
        })
        .collect();
    let (status, body) = call(state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn a_lead_whose_agent_is_not_available_is_taken_over_by_the_next_in_the_pool() {
    let state = state();
    let claude = agent("claude").refusing_open(crate::test_support::DispatchError::Unavailable(
        "Sign in to continue".into(),
    ));
    let refused = claude.calls.clone();
    let codex = agent("codex");
    let taken = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let body = start_with_pool(
        &state,
        &[("claude", "lead-model"), ("codex", "other-model")],
    )
    .await;
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().expect("a Lead").to_owned());
    let run = until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    assert_eq!(item(&run, &lead)["agent"]["agent"], "codex", "{run:#}");
    let opened = |calls: &[String]| calls.iter().filter(|c| *c == "create_session").count();
    assert_eq!(opened(&refused.lock().unwrap()), 1);
    assert_eq!(taken.lock().unwrap().len(), 1);
    assert_ne!(phase(&run), "failed");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let run = until(&state, &run_id, "read", |_| true).await;
    let items = run["state"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "the failed start is no Bot: {run:#}");
    let view = shown(&state, &run_id).await;
    assert_eq!(view["subtasks"], json!([]), "{view:#}");
    // The agent that could not take it is not picked for this Lead again.
    assert!(
        run["state"]["gates"]["failed_agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|failed| failed["task_id"] == lead.0.as_str()
                && failed["agent"].as_str().unwrap().starts_with("claude|")),
        "{run:#}"
    );
}

#[tokio::test]
async fn a_lead_whose_first_prompt_fails_for_another_reason_is_not_given_away() {
    let state = state();
    // Its session opened; the prompt then failed (an attachment it could
    // not prepare): no reason to give the Lead to another agent.
    let claude = agent("claude").refusing_dispatch(
        crate::test_support::DispatchError::Unavailable("Attachment preparation failed".into()),
    );
    let codex = agent("codex");
    let others = codex.calls.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let body = start_with_pool(
        &state,
        &[("claude", "lead-model"), ("codex", "other-model")],
    )
    .await;
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !others
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "create_session"),
        "{:?}",
        others.lock().unwrap()
    );
    let run = until(&state, &run_id, "read", |_| true).await;
    assert!(
        run["state"]["exhausted_candidates"]
            .as_array()
            .is_none_or(|list| list.is_empty()),
        "{run:#}"
    );
}

#[tokio::test]
async fn a_lead_nobody_can_start_fails_the_run_with_the_agents_reason() {
    let state = state();
    let unavailable =
        || crate::test_support::DispatchError::Unavailable("Sign in to continue".into());
    let claude = agent("claude").refusing_open(unavailable());
    let codex = agent("codex").refusing_open(unavailable());
    let (claude_calls, codex_calls) = (claude.calls.clone(), codex.calls.clone());
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let body = start_with_pool(
        &state,
        &[("claude", "lead-model"), ("codex", "other-model")],
    )
    .await;
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let run = until(&state, &run_id, "failed", |run| phase(run) == "failed").await;
    // Each was asked once.
    let opened = |calls: &[String]| calls.iter().filter(|c| *c == "create_session").count();
    assert_eq!(opened(&claude_calls.lock().unwrap()), 1);
    assert_eq!(opened(&codex_calls.lock().unwrap()), 1);
    let reason = run["state"]["review_summary"].as_str().unwrap_or_default();
    assert!(reason.contains("Sign in to continue"), "{run:#}");
    // The Lead it tried last is shown, failed.
    let lead = TaskId(run["task_id"].as_str().expect("a Lead").to_owned());
    assert_eq!(item(&run, &lead)["role"], "lead", "{run:#}");
}

// --- Fix round B, group 9: a typed out-of-quota signal --------------------

/// Session `asid`'s turn ends as the Claude adapter ends a prompt Claude
/// Code refused as out of quota (its own `errorKind`).
fn claude_out_of_quota(asid: &str) -> crate::agents::domain::AgentDomainEvent {
    let rejected = crate::agents::adapters::acp::client::Rejected {
        text: "Claude ACP request rejected (code -32603)".into(),
        error: Some(json!({
            "code": -32603,
            "message": "Request failed",
            "data": {"errorKind": "billing_error"},
        })),
    };
    crate::agents::domain::AgentDomainEvent::StatusChanged {
        asid: crate::agents::domain::AgentSessionId(asid.into()),
        status: crate::agents::AgentSessionStatus::Failed,
        error: Some(crate::agents::adapters::acp::session::prompt_failed::<
            crate::agents::adapters::claude::driver::ClaudeProvider,
        >(&rejected)),
        seq: 0,
    }
}

#[tokio::test]
async fn a_lead_whose_agent_says_it_is_out_of_quota_is_taken_over_as_quota() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run_id, lead) = start_pooled(&state, "quota-signal-lead").await;
    let first = state.tasks.attempts(&lead).await.unwrap()[0].clone();
    state
        .tasks
        .follow(&state, &claude_out_of_quota(&first.asid.unwrap()))
        .await;
    until(&state, &run_id, "the takeover runs", |run| {
        item(run, &lead)["attempt"] == 2 && item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    let rows = attempts_through(&state, &lead, 2).await;
    assert_eq!(rows[0].end_reason.as_deref(), Some("quota"));
    assert_eq!(rows[1].agent, "codex");
}

#[tokio::test]
async fn a_bot_whose_agent_says_it_is_out_of_quota_is_taken_over_as_quota() {
    let state = state();
    for kind in ["claude", "codex", "opencode"] {
        state
            .agent_runtime
            .attach_for_test(agent(kind).manager())
            .await;
    }
    kernel::spawn(state.clone());
    let spec = |agent: &str| crate::orchestration::ReviewerSpec {
        agent: agent.into(),
        model: None,
        variant: None,
        machine: None,
    };
    let mut req = pooled_request("quota-signal-bot");
    req.coordinator = "codex".into();
    req.shepherd_pool = vec![spec("codex")];
    req.agent_pool = vec![spec("claude"), spec("opencode")];
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    let bot = TaskId(
        try_delegate_bot_as(&state, &lead, "Write the flag's test", "claude")
            .await
            .unwrap()
            .task_id,
    );
    until(&state, &run_id, "the Bot is an item", |run| {
        item(run, &bot)["role"] == "bot"
    })
    .await;
    let first = state.tasks.attempts(&bot).await.unwrap()[0].clone();
    state
        .tasks
        .follow(&state, &claude_out_of_quota(&first.asid.unwrap()))
        .await;
    until(&state, &run_id, "the Bot's second attempt runs", |run| {
        item(run, &bot)["attempt"] == 2 && item(run, &bot)["status"]["kind"] == "running"
    })
    .await;
    let rows = attempts_through(&state, &bot, 2).await;
    assert_eq!(rows[0].end_reason.as_deref(), Some("quota"));
    assert_eq!(rows[1].agent, "opencode");
}

#[tokio::test]
async fn a_lead_refused_before_any_task_was_recorded_fails_the_run_with_the_reason() {
    let state = state();
    // The agent lists no such model: the start is refused before its task
    // is recorded.
    let mut claude = agent("claude");
    claude.catalog.models = vec![serde_json::from_value(json!({
        "id": "other-model", "name": "Other", "provider_id": "anthropic"
    }))
    .unwrap()];
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let body = start_with_pool(&state, &[("claude", "lead-model")]).await;
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let run = until(&state, &run_id, "failed", |run| phase(run) == "failed").await;
    let reason = run["state"]["review_summary"].as_str().unwrap_or_default();
    assert!(reason.contains("lead-model"), "{run:#}");
}

// --- Fix round C, group 1: what the gate runs ------------------------------

/// A state whose terminal runs each command task's goal for real.
fn state_that_runs_commands() -> (AppState, std::sync::Arc<crate::test_support::FakeHerdr>) {
    let herdr = std::sync::Arc::new(crate::test_support::FakeHerdr::start(vec!["$ "]));
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    tokio::spawn(run_commands_here(state.clone(), herdr.clone()));
    (state, herdr)
}

#[tokio::test]
async fn what_a_lead_reports_is_never_run_and_with_nothing_declared_the_gate_is_unverified() {
    let (state, _herdr) = state_that_runs_commands();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let codex = agent("codex");
    let reviewer_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let claims = [
        "sleep 25 (step 2; waited for the running process to exit, exit 0)",
        "sleep 25 (step 4, exit 0)",
        "cat work.txt -> 'A = 1'",
    ];
    let result = crate::orchestration::kernel::types::WorkResult {
        verification: claims
            .iter()
            .map(|claim| crate::orchestration::kernel::types::VerifyClaim {
                command: (*claim).into(),
                passed: Some(true),
            })
            .collect(),
        ..Default::default()
    };
    state
        .tasks
        .complete_with(
            &lead,
            "Flag added",
            crate::tasks::service::Outcome::Done,
            Some(&result),
        )
        .await
        .unwrap();
    let run = until(&state, &run_id, "the review starts", |run| {
        run["state"]["gates"]["review"] == "running"
    })
    .await;
    assert_eq!(
        run["state"]["gates"]["verification"], "unverified",
        "{run:#}"
    );
    let commands: Vec<_> = state
        .tasks
        .tasks_of_run(&run_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|task| task.kind == crate::tasks::domain::TaskKind::Command)
        .collect();
    assert!(commands.is_empty(), "{commands:?}");
    assert!(!repo.path().join("A = 1").exists());
    // The reviewer reads them as what the Lead said it ran.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !prompted(&reviewer_prompts, "sleep 25 (step 4, exit 0)") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the reviewer never read the claims"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The claims stay what the Lead said: in its result, shown.
    let view = shown(&state, &run_id).await;
    let shown_claims = &shown_item(&view, &lead)["result"]["verification"];
    assert_eq!(shown_claims.as_array().map(Vec::len), Some(3), "{view:#}");
}

/// A started reviewable run in `repo`, as the store holds it.
async fn stored_run_in(state: &AppState, repo: &std::path::Path) -> crate::orchestration::Run {
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let (run_id, _lead) = start_reviewable(state, repo).await;
    store::read(&state.db, run_id).await.unwrap().unwrap()
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_check_that_reads_its_input_ends_at_once() {
    let (state, _herdr) = state_that_runs_commands();
    let repo = repo();
    let run = stored_run_in(&state, repo.path()).await;
    let answer = tokio::time::timeout(
        Duration::from_secs(20),
        effect(&state, &run, "verify/final/1", final_check("cat")),
    )
    .await
    .expect("the check waited on its input");
    let kernel::types::ActionOutcome::Verified { exit_code, .. } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(exit_code, 0);
}

#[tokio::test]
async fn a_check_over_its_limit_is_stopped_and_reads_failed() {
    let (state, _herdr) = state_that_runs_commands();
    let repo = repo();
    let run = stored_run_in(&state, repo.path()).await;
    let answer = tokio::time::timeout(
        Duration::from_secs(20),
        kernel::effects::verify(
            &state,
            &run,
            "verify/final/1",
            "sleep 5",
            Duration::from_secs(1),
        ),
    )
    .await
    .expect("the check ran past its limit");
    let kernel::types::ActionOutcome::Verified {
        exit_code, task_id, ..
    } = answer
    else {
        panic!("{answer:?}");
    };
    assert_eq!(exit_code, kernel::effects::TIMED_OUT);
    let task = state.tasks.task(&TaskId(task_id)).await.unwrap().unwrap();
    assert!(task.state.is_terminal(), "{:?}", task.state);
}

// --- Fix round C, group 3a: the gate / feed / quota re-review -------------

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_start_whose_workspace_read_is_slow_holds_no_other_runs_write() {
    let state = state();
    // A repository whose `HEAD` never answers a reading.
    let slow = repo();
    let head = slow.path().join(".git/HEAD");
    std::fs::remove_file(&head).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&head)
        .status()
        .unwrap();
    assert!(made.success());
    let mut first = request();
    first.client_ref = "slow-start".into();
    first.cwd = slow.path().to_string_lossy().into_owned();
    let db = state.db.clone();
    let starting =
        tokio::spawn(async move { store::reserve(&db, "owner".into(), first).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut second = request();
    second.client_ref = "other-start".into();
    tokio::time::timeout(
        Duration::from_secs(1),
        store::reserve(&state.db, "owner".into(), second),
    )
    .await
    .expect("another run's write waited for the slow reading")
    .unwrap();
    // The reading runs out: the run starts with its base unknown.
    let (run, fresh) = tokio::time::timeout(Duration::from_secs(10), starting)
        .await
        .unwrap()
        .unwrap();
    assert!(fresh);
    assert!(run.state.base_commits.is_empty());
}

/// How many command tasks computer `mini` was asked to run.
async fn commands_there(mini: &AppState) -> usize {
    mini.tasks
        .list_for(None, None, 200)
        .await
        .unwrap()
        .into_iter()
        .filter(|task| task.kind == crate::tasks::domain::TaskKind::Command)
        .count()
}

#[tokio::test]
async fn a_settled_review_on_another_computer_is_read_there_once() {
    let state = state();
    kernel::spawn(state.clone());
    let (mini, _herdr) = computer_that_runs_commands(&state).await;
    let repo = repo_at_home();
    let mut req = request();
    req.client_ref = "remote-review".into();
    req.machine = Some("mini".into());
    req.cwd = repo.path().to_string_lossy().into_owned();
    let (run, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    // The run's review, ended: its verdict counts for the version there.
    let now = crate::tasks::domain::now_ms();
    let review = state
        .tasks
        .record(&crate::tasks::domain::Task {
            id: TaskId::new(),
            kind: crate::tasks::domain::TaskKind::Delegation,
            goal: "Review the run's work".into(),
            cwd: None,
            binding: crate::tasks::domain::TaskBinding::None,
            state: TaskState::Done,
            summary: Some("Looks right".into()),
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Device,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: Some(kernel::store::effect_ref(&run.id, "review/run/1")),
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();
    state.tasks.assign_run(&review.id, &run.id).await.unwrap();
    // The first re-check reads it there, once.
    kernel::feed::recheck(&state).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while commands_there(&mini).await == 0
        || kernel::feed::backlog_of(&state, &review.id.0).is_some()
    {
        assert!(tokio::time::Instant::now() < deadline, "never read there");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let read = commands_there(&mini).await;
    // Two more re-checks ask nothing of that computer.
    for _ in 0..2 {
        kernel::feed::recheck(&state).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(commands_there(&mini).await, read);
}

#[tokio::test]
async fn bots_whose_agent_stops_answering_hold_the_feed_one_bound_at_most() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let codex = agent("codex");
    let hang = codex.sessions_hang.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let mut bots = Vec::new();
    for goal in ["Write the docs", "Write the test", "Write the notes"] {
        let bot = TaskId(
            try_delegate_bot_as(&state, &lead, goal, "codex")
                .await
                .unwrap()
                .task_id,
        );
        until(&state, &run_id, "the Bot is an item", |run| {
            item(run, &bot)["role"] == "bot"
        })
        .await;
        bots.push(bot);
    }
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    until(&state, &run_id, "the Lead's turn ends", |run| {
        item(run, &lead)["status"]["kind"] == "settled"
    })
    .await;
    // From now on codex never says which model a session runs. Each Bot's
    // end asks; then the Lead works again.
    hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let asked = tokio::time::Instant::now();
    for bot in &bots {
        state
            .tasks
            .move_for_test(bot, TaskState::Done, Some("Written"))
            .await;
    }
    state
        .tasks
        .move_for_test(&lead, TaskState::Working, None)
        .await;
    until(&state, &run_id, "the Lead works again", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    assert!(
        asked.elapsed() < Duration::from_secs(4),
        "{:?}",
        asked.elapsed()
    );
}

/// Fake `codex` whose next sessions are `asids`, in order.
fn codex_opening(asids: &[&str]) -> FakeAgent {
    let codex = agent("codex");
    codex
        .next_asids
        .lock()
        .unwrap()
        .extend(asids.iter().map(|asid| asid.to_string()));
    codex
}

/// `bot` is an item of run `run_id`, as the run holds it.
async fn bot_item(state: &AppState, run_id: &str, bot: &TaskId) -> Value {
    let run = until(state, run_id, "the Bot is an item", |run| {
        item(run, bot)["role"] == "bot"
    })
    .await;
    item(&run, bot).clone()
}

/// `bot`'s turn ends, then the Lead's; the Lead is told of the Bot's
/// result, works on it and ends its turn again.
async fn bot_then_lead_done(
    state: &AppState,
    run_id: &str,
    lead: &TaskId,
    bot: &TaskId,
    lead_prompts: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    state
        .tasks
        .move_for_test(bot, TaskState::Done, Some("Test written"))
        .await;
    until(state, run_id, "the Bot's end is told", |run| {
        item(run, bot)["status"]["kind"] == "settled"
    })
    .await;
    state
        .tasks
        .move_for_test(lead, TaskState::IdleUnconfirmed, Some("Flag added"))
        .await;
    until_prompted(lead_prompts, "Bot work").await;
    state
        .tasks
        .move_for_test(lead, TaskState::Working, None)
        .await;
    until(state, run_id, "the Lead works on it", |run| {
        item(run, lead)["status"]["kind"] == "running"
    })
    .await;
    state
        .tasks
        .move_for_test(lead, TaskState::Done, Some("Flag added"))
        .await;
}

#[tokio::test]
async fn a_bot_announced_while_another_session_of_its_agent_was_silent_is_still_reviewed_independently(
) {
    let state = state();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let codex = codex_opening(&["codex_a", "codex_b"]);
    let hung = codex.hung_sessions.clone();
    codex
        .reported_models
        .lock()
        .unwrap()
        .insert("codex_b".into(), "bot-model".into());
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let (other_run, other_lead) = another_run(&state, "Write the docs").await;
    // Another run's Bot on codex, whose session stops answering; its end
    // asks which model it ran, and codex is silent.
    let silent = TaskId(
        try_delegate_bot_as(&state, &other_lead, "Write the docs", "codex")
            .await
            .unwrap()
            .task_id,
    );
    bot_item(&state, &other_run, &silent).await;
    state
        .tasks
        .move_for_test(&other_lead, TaskState::IdleUnconfirmed, None)
        .await;
    until(&state, &other_run, "the other Lead's turn ends", |run| {
        item(run, &other_lead)["status"]["kind"] == "settled"
    })
    .await;
    hung.lock().unwrap().insert("codex_a".into());
    state
        .tasks
        .move_for_test(&silent, TaskState::Done, Some("Docs written"))
        .await;
    until(&state, &other_run, "the silent Bot's end is told", |run| {
        item(run, &silent)["status"]["kind"] == "settled"
    })
    .await;
    // This run's Bot, on another session of codex, announced while codex
    // was silent: its model is not known yet.
    let bot = TaskId(
        try_delegate_bot_as(&state, &lead, "Write the test", "codex")
            .await
            .unwrap()
            .task_id,
    );
    let announced = bot_item(&state, &run_id, &bot).await;
    assert!(announced["agent"]["model"].is_null(), "{announced}");
    bot_then_lead_done(&state, &run_id, &lead, &bot, &lead_prompts).await;

    let run = until(&state, &run_id, "the gate decides", |run| {
        ["running", "not_independent"]
            .contains(&run["state"]["gates"]["review"].as_str().unwrap_or_default())
    })
    .await;
    assert_eq!(run["state"]["gates"]["review"], "running", "{run:#}");
    assert_eq!(run["state"]["gates"]["reviewer"]["model"], "review-model");
    assert_eq!(item(&run, &bot)["agent"]["model"], "bot-model");
}

#[tokio::test]
async fn a_bot_whose_session_reports_another_model_since_it_was_read_is_reviewed_against_the_new_one(
) {
    let state = state();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let codex = codex_opening(&["codex_b"]);
    let models = codex.reported_models.clone();
    models
        .lock()
        .unwrap()
        .insert("codex_b".into(), "old-model".into());
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let bot = TaskId(
        try_delegate_bot_as(&state, &lead, "Write the test", "codex")
            .await
            .unwrap()
            .task_id,
    );
    until(&state, &run_id, "the Bot's model is read", |run| {
        item(run, &bot)["agent"]["model"] == "old-model"
    })
    .await;
    // The session runs the review model now: the review model wrote the work.
    models
        .lock()
        .unwrap()
        .insert("codex_b".into(), "review-model".into());
    bot_then_lead_done(&state, &run_id, &lead, &bot, &lead_prompts).await;

    let run = until(&state, &run_id, "the gate decides", |run| {
        ["running", "not_independent"]
            .contains(&run["state"]["gates"]["review"].as_str().unwrap_or_default())
    })
    .await;
    assert_eq!(
        run["state"]["gates"]["review"], "not_independent",
        "{run:#}"
    );
    assert_eq!(item(&run, &bot)["agent"]["model"], "review-model");
}

// --- Fix round D: the gate's fresh read -----------------------------------

/// A run whose Lead delegates a Bot to `codex` (session `codex_b`, no model
/// named) with a declared check that waits for a file. The Bot ends, the
/// Lead hears of it and ends its turn while the check is still out; then
/// the check passes. `before_bot_ends` runs once the Bot is an item with
/// model `announced`. The run once its review gate decided.
async fn a_bot_checked_while_its_lead_ends(
    codex: FakeAgent,
    announced: Value,
    before_bot_ends: impl FnOnce(),
) -> Value {
    let herdr = std::sync::Arc::new(crate::test_support::FakeHerdr::start(vec!["$ "]));
    let mut state = state();
    state.config.sessions[0].socket_path = herdr.socket_path.to_string_lossy().into_owned();
    let claude = agent("claude");
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    tokio::spawn(run_commands_here(state.clone(), herdr.clone()));
    let repo = repo();
    let go = repo.path().join("go");
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let spec = kernel::types::WorkSpec {
        verify: vec![format!(
            "while [ ! -f '{}' ]; do sleep 0.05; done",
            go.display()
        )],
        ..Default::default()
    };
    let bot = TaskId(
        try_delegate_bot_spec(
            &state,
            &lead,
            "Write the flag's test",
            "codex",
            None,
            None,
            Some(spec),
        )
        .await
        .unwrap()
        .task_id,
    );
    until(&state, &run_id, "the Bot is announced", |run| {
        item(run, &bot)["role"] == "bot" && item(run, &bot)["agent"]["model"] == announced
    })
    .await;
    before_bot_ends();
    state
        .tasks
        .move_for_test(&bot, TaskState::Done, Some("Test written"))
        .await;
    until(&state, &run_id, "the Bot's check is out", |run| {
        run["state"]["gates"]["pending"]
            .as_array()
            .is_some_and(|checks| checks.iter().any(|check| check["item"] == bot.0.as_str()))
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, Some("Flag added"))
        .await;
    until_prompted(&lead_prompts, "Bot work").await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Working, None)
        .await;
    until(&state, &run_id, "the Lead works on it", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    until(&state, &run_id, "the Lead's turn end is told", |run| {
        item(run, &lead)["status"]["kind"] == "settled"
    })
    .await;
    // Told while the check was out; now it passes.
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&go, "").unwrap();
    let run = until(&state, &run_id, "the gate decides", |run| {
        ["running", "not_independent"]
            .contains(&run["state"]["gates"]["review"].as_str().unwrap_or_default())
    })
    .await;
    assert_eq!(run["state"]["gates"]["verification"], "passed", "{run:#}");
    run
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_bot_whose_check_is_out_as_its_lead_ends_is_reviewed_against_the_model_its_session_reports_now(
) {
    let codex = codex_opening(&["codex_b"]);
    let models = codex.reported_models.clone();
    models
        .lock()
        .unwrap()
        .insert("codex_b".into(), "old-model".into());
    let run = a_bot_checked_while_its_lead_ends(codex, json!("old-model"), || {
        // The session runs the review model now: the review model wrote it.
        models
            .lock()
            .unwrap()
            .insert("codex_b".into(), "review-model".into());
    })
    .await;
    assert_eq!(
        run["state"]["gates"]["review"], "not_independent",
        "{run:#}"
    );
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_bot_whose_check_is_out_as_its_lead_ends_and_whose_agent_stays_silent_is_never_reviewed_as_independent(
) {
    let codex = codex_opening(&["codex_b"]);
    let hung = codex.hung_sessions.clone();
    // It never says which model the session runs.
    let run = a_bot_checked_while_its_lead_ends(codex, Value::Null, || {
        hung.lock().unwrap().insert("codex_b".into());
    })
    .await;
    assert_eq!(
        run["state"]["gates"]["review"], "not_independent",
        "{run:#}"
    );
}

#[tokio::test]
async fn a_recheck_pass_over_turn_ends_already_told_asks_a_silent_agent_once_at_most() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    let codex = agent("codex");
    let hang = codex.sessions_hang.clone();
    let asked = codex.sessions_asked.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    let (run_id, lead) = started(&state, "Add a flag").await;
    let mut bots = Vec::new();
    for goal in ["Write the docs", "Write the test", "Write the notes"] {
        bots.push(delegate_bot(&state, &lead, goal).await);
    }
    for bot in &bots {
        until(&state, &run_id, "the Bot is an item", |run| {
            item(run, bot)["role"] == "bot"
        })
        .await;
    }
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    for bot in &bots {
        state
            .tasks
            .move_for_test(bot, TaskState::Done, Some("Written"))
            .await;
    }
    // Every turn end is told; the run waits for its Lead to hear the Bots.
    until(&state, &run_id, "every turn end is told", |run| {
        bots.iter()
            .chain([&lead])
            .all(|task| item(run, task)["status"]["kind"] == "settled")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // From now on codex never says which model a session runs.
    hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = asked.load(std::sync::atomic::Ordering::SeqCst);
    kernel::feed::recheck(&state).await;
    let during = asked.load(std::sync::atomic::Ordering::SeqCst) - before;
    assert!(during <= 1, "codex was asked {during} times");
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_bots_failing_claim_sends_the_lead_back_once_and_its_fix_goes_on_to_the_review() {
    let (state, _herdr) = state_that_runs_commands();
    let claude = agent("claude");
    let claude_opened = claude.scoped.clone().unwrap();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    let (run_id, lead) = start_reviewable(&state, repo.path()).await;
    let token = tokens(&claude_opened)[0].clone();
    let answer = mcp_call(
        &state,
        &token,
        "tasks.delegate",
        json!({
            "goal": "Write the flag's test",
            "agent_id": "codex",
            "verify": "test -f work.txt",
        }),
    )
    .await;
    let bot = TaskId(
        answer["task_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_owned(),
    );
    bot_item(&state, &run_id, &bot).await;
    // The Bot says a check failed that it did not fix.
    let result = crate::orchestration::kernel::types::WorkResult {
        verification: vec![crate::orchestration::kernel::types::VerifyClaim {
            command: "cargo test".into(),
            passed: Some(false),
        }],
        ..Default::default()
    };
    state
        .tasks
        .complete_with(
            &bot,
            "Test written",
            crate::tasks::service::Outcome::Done,
            Some(&result),
        )
        .await
        .unwrap();
    mcp_call(
        &state,
        &token,
        "tasks.wait",
        json!({ "task_id": bot.0, "timeout_s": 1 }),
    )
    .await;
    until(&state, &run_id, "the Bot settles", |run| {
        item(run, &bot)["status"]["kind"] == "settled"
    })
    .await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Flag added"))
        .await;
    // The Lead is sent back with the claim: its first fix round.
    until(&state, &run_id, "the Lead is sent back", |run| {
        item(run, &lead)["status"]["kind"] == "running" && item(run, &lead)["fix_rounds"] == 1
    })
    .await;
    until_working(&state, &lead).await;
    state
        .tasks
        .move_for_test(&lead, TaskState::Done, Some("Test fixed"))
        .await;
    // The declared check passes: the gate goes on to the review.
    let run = until(&state, &run_id, "the gate reaches the review", |run| {
        ["running", "not_independent"]
            .contains(&run["state"]["gates"]["review"].as_str().unwrap_or_default())
    })
    .await;
    assert_eq!(run["state"]["gates"]["verification"], "passed", "{run:#}");
    // Sent back once: the answered claim started no second fix round.
    assert_eq!(item(&run, &lead)["fix_rounds"], 1, "{run:#}");
    let items = run["state"]["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .all(|item| item["status"]["state"] != "verify_failed"),
        "{run:#}"
    );
}

// --- Fix round D: stop and approve ------------------------------------------

#[tokio::test]
async fn a_stop_of_a_run_with_more_bots_than_it_stops_at_once_starts_no_lead_turn() {
    let state = state();
    let claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    let lead_prompts = claude.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    let codex = agent("codex");
    let hang = codex.interrupts_hang.clone();
    state.agent_runtime.attach_for_test(codex.manager()).await;
    // A Lead whose id sorts late, and more Bots sorting before it than the
    // stop cancels at once.
    let (mut run_id, mut lead) = started(&state, "Add a flag").await;
    for _ in 0..64 {
        if lead.0.as_str() >= "t_a" {
            break;
        }
        (run_id, lead) = another_run(&state, "Add a flag").await;
    }
    assert!(lead.0.as_str() >= "t_a", "{}", lead.0);
    let mut bots = Vec::new();
    while bots.iter().filter(|bot: &&TaskId| bot.0 < lead.0).count() < 9 {
        assert!(bots.len() < 128);
        let bot = delegate_bot(&state, &lead, "Write a part").await;
        tell_the_lead(&state, &lead, &bot).await;
        bots.push(bot);
    }
    for bot in &bots {
        until(&state, &run_id, "the Bot is an item", |run| {
            item(run, bot)["role"] == "bot"
        })
        .await;
    }
    // The Lead's turn is over; it waits for its Bots, which still work.
    state
        .tasks
        .move_for_test(&lead, TaskState::IdleUnconfirmed, None)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = lead_prompts.lock().unwrap().len();
    // The Bots' agent never answers a stop.
    hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let stopping = tokio::spawn({
        let (state, run_id) = (state.clone(), run_id.clone());
        async move { post(&state, &run_id, "cancel", json!({})).await }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut cancelled = 0;
        for bot in &bots {
            if task_state(&state, bot).await == TaskState::Cancelled {
                cancelled += 1;
            }
        }
        if cancelled >= 8 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Bots never stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A Bot's end is told while the stop is under way.
    tokio::time::timeout(
        Duration::from_secs(10),
        crate::tasks::notices::deliver(&state),
    )
    .await
    .expect("the notices were read");
    tokio::time::timeout(Duration::from_secs(60), stopping)
        .await
        .expect("the stop answers")
        .unwrap();
    until(&state, &run_id, "stopped", |run| phase(run) == "cancelled").await;
    tokio::time::timeout(
        Duration::from_secs(10),
        crate::tasks::notices::deliver(&state),
    )
    .await
    .expect("the notices were read");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let prompts = lead_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), before, "{prompts:?}");
}

#[tokio::test]
async fn an_approval_queued_behind_a_requirement_to_a_lead_on_another_computer_is_refused() {
    let state = state();
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (_mini, _herdr) = computer_that_runs_commands(&state).await;
    let repo = repo();
    let (run_id, lead, review) = reviewing(&state, repo.path()).await;
    review_rejects(&state, &review, "Handle the empty flag").await;
    until(&state, &run_id, "the Lead works on the findings", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    until_working(&state, &lead).await;
    // The Lead's task is bound to mini.
    state
        .tasks
        .mirror_rebound(
            &lead,
            &crate::tasks::domain::TaskBinding::Peer {
                peer_id: "srv-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "lead-there".into(),
                peer_name: "mini".into(),
                agent_id: Some("claude".into()),
                model: None,
            },
        )
        .await;
    state
        .tasks
        .move_for_test(
            &lead,
            TaskState::IdleUnconfirmed,
            Some("Empty flag handled"),
        )
        .await;
    let run = until(&state, &run_id, "a second review", |run| {
        run["state"]["gates"]["review"] == "running"
            && run["state"]["gates"]["review_task_id"].is_string()
            && run["state"]["gates"]["review_task_id"] != review.0.as_str()
    })
    .await;
    let second = TaskId(
        run["state"]["gates"]["review_task_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    review_rejects(&state, &second, "Name it consistently").await;
    // Its turn is over: the person decides.
    until(&state, &run_id, "the person decides", |run| {
        run["state"]["gates"]["review"] == "changes_requested"
    })
    .await;
    // A requirement and then an approval, both read before the run takes
    // the requirement.
    let held = crate::orchestration::locks::reconcile_lock(&run_id)
        .lock_owned()
        .await;
    let requirement = tokio::spawn({
        let (state, run_id) = (state.clone(), run_id.clone());
        async move {
            post(
                &state,
                &run_id,
                "requirement",
                json!({"text": "Also the short flag"}),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let approval = tokio::spawn({
        let state = state.clone();
        let path = format!("/api/orchestrations/{run_id}/approve");
        async move { call(&state, "token", "POST", &path, json!({})).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(held);
    requirement.await.unwrap();
    let (status, answer) = approval.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let run = store::read(&state.db, run_id).await.unwrap().unwrap();
    assert_ne!(run.state.mao_phase, crate::orchestration::Phase::Approved);
}

// --- Fix round G: a session's second run ------------------------------------

/// Tell parents, as the notices' pass does, until a prompt names `title`.
async fn notices_until_told(
    state: &AppState,
    prompts: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    title: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !prompted(prompts, title) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never told {title}: {:?}",
            prompts.lock().unwrap().clone()
        );
        crate::tasks::notices::deliver(state).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How many prompts the Lead was given that name `title`.
fn prompts_naming(prompts: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, title: &str) -> usize {
    prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|prompt| prompt.contains(title))
        .count()
}

/// Run 1 led by fake `claude`'s session `claude_new` delegates "Write the
/// docs", whose turn ends idle; the run ends (approved, or stopped with
/// `stopped`). Then the person starts run 2 in the same session, whose Lead
/// delegates "Write the test": with the credential a reload of the session
/// gives (`reloaded`), or with the one it still holds from before run 2 (the
/// agent's ordinary one, as after run 1 let it go). That Bot's turn ends.
/// The state, the Lead's prompts and how many of them named run 1's Bot
/// when run 1 ended.
async fn a_bot_ends_in_a_sessions_second_run(
    stopped: bool,
    reloaded: bool,
) -> (
    AppState,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    usize,
) {
    let state = state();
    let mut claude = agent("claude").with_sessions(&[("claude_new", 1)]);
    // The Lead's session is in a turn when it calls a tool; asked on its
    // own, it answers idle.
    claude.sessions[0].status = crate::agents::AgentSessionStatus::Busy;
    claude
        .reported_models
        .lock()
        .unwrap()
        .insert("claude_new".into(), "lead-model".into());
    let lead_prompts = claude.prompts.clone();
    let opened = claude.scoped.clone().unwrap();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let (run1, lead1) = started(&state, "Add a flag").await;
    let token1 = tokens(&opened)[0].clone();
    let answer = mcp_call(
        &state,
        &token1,
        "tasks.delegate",
        json!({"goal": "Write the docs", "agent_id": "codex"}),
    )
    .await;
    let bot1 = TaskId(
        answer["task_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_owned(),
    );
    bot_item(&state, &run1, &bot1).await;
    if stopped {
        post(&state, &run1, "cancel", json!({})).await;
        until(&state, &run1, "run 1 is stopped", |run| {
            phase(run) == "cancelled"
        })
        .await;
    } else {
        state
            .tasks
            .move_for_test(&bot1, TaskState::IdleUnconfirmed, Some("Docs written"))
            .await;
        until(&state, &run1, "run 1's Bot settles", |run| {
            item(run, &bot1)["status"]["kind"] == "settled"
        })
        .await;
        // The Lead is told, works on it and ends.
        state
            .tasks
            .move_for_test(&lead1, TaskState::IdleUnconfirmed, None)
            .await;
        notices_until_told(&state, &lead_prompts, "Write the docs").await;
        state
            .tasks
            .move_for_test(&lead1, TaskState::Working, None)
            .await;
        until(&state, &run1, "run 1's Lead works on it", |run| {
            item(run, &lead1)["status"]["kind"] == "running"
        })
        .await;
        state
            .tasks
            .move_for_test(&lead1, TaskState::Done, Some("Flag added"))
            .await;
        until(&state, &run1, "run 1 ends", |run| phase(run) == "approved").await;
    }
    // Run 1's close stopped its Bot; that end is not told yet.
    let docs_told = prompts_naming(&lead_prompts, "Write the docs");
    // The person types into the same session again: run 2.
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Add a short flag".into();
    req.coordinator = "claude".into();
    req.asid = Some("claude_new".into());
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run2 = body["run"]["id"].as_str().unwrap().to_owned();
    let lead2 = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(&state, &run2, "run 2's Lead is an item", |run| {
        item(run, &lead2)["role"] == "lead"
    })
    .await;
    let token2 = if reloaded {
        let servers =
            crate::mcp::run_tokens::servers_for_session(&state.db, "claude", "claude_new")
                .await
                .expect("a session of a live run is given its credential");
        let header = servers[0]["headers"][0]["value"].as_str().unwrap();
        header.strip_prefix("Bearer ").unwrap().to_owned()
    } else {
        state
            .mcp_tokens
            .issue(
                crate::mcp::tokens::TokenBinding::Runtime {
                    agent_id: "claude".into(),
                },
                "claude (native sessions)".into(),
                crate::mcp::tokens::NO_EXPIRY,
            )
            .await
            .unwrap()
            .token
    };
    let answer = mcp_call(
        &state,
        &token2,
        "tasks.delegate",
        json!({"goal": "Write the test", "agent_id": "codex"}),
    )
    .await;
    let bot2 = TaskId(
        answer["task_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_owned(),
    );
    bot_item(&state, &run2, &bot2).await;
    state
        .tasks
        .move_for_test(&lead2, TaskState::IdleUnconfirmed, None)
        .await;
    until(&state, &run2, "run 2's Lead waits", |run| {
        item(run, &lead2)["status"]["kind"] == "settled"
    })
    .await;
    state
        .tasks
        .move_for_test(&bot2, TaskState::Done, Some("Test written"))
        .await;
    (state, lead_prompts, docs_told)
}

#[tokio::test]
async fn a_sessions_second_run_tells_its_lead_its_bots_end_after_the_first_run_completed() {
    let (state, prompts, _) = a_bot_ends_in_a_sessions_second_run(false, false).await;
    notices_until_told(&state, &prompts, "Write the test").await;
}

#[tokio::test]
async fn a_sessions_second_run_tells_its_lead_its_bots_end_after_the_first_run_was_stopped() {
    let (state, prompts, _) = a_bot_ends_in_a_sessions_second_run(true, false).await;
    notices_until_told(&state, &prompts, "Write the test").await;
}

#[tokio::test]
async fn a_sessions_second_run_tells_its_reloaded_lead_its_bots_end() {
    let (state, prompts, _) = a_bot_ends_in_a_sessions_second_run(false, true).await;
    notices_until_told(&state, &prompts, "Write the test").await;
}

#[tokio::test]
async fn a_late_end_of_the_first_runs_bot_is_not_told_in_the_second_run() {
    let (state, prompts, docs_told) = a_bot_ends_in_a_sessions_second_run(false, false).await;
    notices_until_told(&state, &prompts, "Write the test").await;
    tokio::time::timeout(
        Duration::from_secs(10),
        crate::tasks::notices::deliver(&state),
    )
    .await
    .expect("the notices were read");
    assert_eq!(prompts_naming(&prompts, "Write the docs"), docs_told);
}

// --- Fix round D2: a Lead pinned to this computer ---------------------------

/// The person approves while the Lead, pinned by its pool entry to this
/// computer as `machine`, works on a requirement here.
async fn approve_while_a_lead_pinned_here_works(machine: &str) {
    let state = state();
    let machine = if machine == "server id" {
        state.config.server_id.clone()
    } else {
        machine.to_owned()
    };
    state
        .agent_runtime
        .attach_for_test(agent("claude").manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(agent("codex").manager())
        .await;
    let repo = repo();
    kernel::spawn(state.clone());
    let spec = |model: &str, machine: Option<&str>| crate::orchestration::ReviewerSpec {
        agent: if model == "review-model" {
            "codex"
        } else {
            "claude"
        }
        .into(),
        model: Some(model.into()),
        variant: None,
        machine: machine.map(str::to_owned),
    };
    let mut req = request();
    req.client_ref = format!("wire-{}", uuid::Uuid::new_v4());
    req.goal = "Add a flag".into();
    req.coordinator = "claude".into();
    req.model = Some("lead-model".into());
    req.cwd = repo.path().to_string_lossy().into_owned();
    req.shepherd_pool = vec![
        spec("lead-model", None),
        spec("backup-model", Some(&machine)),
        spec("review-model", None),
    ];
    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let lead = TaskId(body["run"]["task_id"].as_str().unwrap().to_owned());
    until(&state, &run_id, "the Lead is an item", |run| {
        item(run, &lead)["role"] == "lead"
    })
    .await;
    // Out of quota, the Lead goes on with the pool's next entry, which
    // names this computer.
    quota_ends(&state, &run_id, &lead).await;
    let run = until(&state, &run_id, "the Lead's next attempt works", |run| {
        item(run, &lead)["attempt"] == 2 && item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    assert_eq!(item(&run, &lead)["agent"]["machine"], machine.as_str());
    until_working(&state, &lead).await;
    let review = lead_done_until_reviewed(&state, &run_id, &lead).await;
    changes_requested(&state, &run_id, &lead, &review).await;
    post(
        &state,
        &run_id,
        "requirement",
        json!({"text": "Also the short flag"}),
    )
    .await;
    until(&state, &run_id, "the Lead works on it", |run| {
        item(run, &lead)["status"]["kind"] == "running"
    })
    .await;
    until_working(&state, &lead).await;
    let path = format!("/api/orchestrations/{run_id}/approve");
    let (status, answer) = call(&state, "token", "POST", &path, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    until(&state, &run_id, "approved", |run| phase(run) == "approved").await;
}

#[tokio::test]
async fn an_approval_while_a_lead_pinned_to_self_works_here_is_accepted() {
    approve_while_a_lead_pinned_here_works("self").await;
}

#[tokio::test]
async fn an_approval_while_a_lead_pinned_to_this_computers_id_works_here_is_accepted() {
    approve_while_a_lead_pinned_here_works("server id").await;
}

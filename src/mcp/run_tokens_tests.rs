//! Run credentials through `/mcp` as a run's sessions use them. Tokens are
//! minted by the real functions and only ever sent; no assertion message
//! formats one.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt as _;

use super::*;
use crate::mcp::tokens::Resolved;
use crate::tasks::domain::{
    NoticeTarget, PrincipalKind, Task, TaskBinding, TaskChange, TaskKind, TaskOrigin,
    TaskPrincipal, TaskState,
};

const RUN: &str = "o_run-under-test";
const AGENT: &str = "claude";

fn app(state: &AppState) -> Router {
    Router::new()
        .merge(crate::mcp::mount(Router::new()))
        .with_state(state.clone())
}

fn rpc(token: &str, method: &str, mut params: Value, name: Option<&str>) -> Request {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut request = Request::post(crate::mcp::MCP_PATH)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("host", "127.0.0.1:23999")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method)
        .header("authorization", format!("Bearer {token}"));
    if let Some(name) = name {
        request = request.header("mcp-name", name);
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5".parse::<SocketAddr>().unwrap()));
    request
}

async fn send(state: &AppState, request: Request) -> (StatusCode, Value) {
    let response = app(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn tools(state: &AppState, token: &str) -> (StatusCode, Vec<String>) {
    let (status, body) = send(state, rpc(token, "tools/list", json!({}), None)).await;
    let names = body["result"]["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default();
    (status, names)
}

/// `name(arguments)`: the HTTP status, and the tool's error code if it failed.
async fn call(
    state: &AppState,
    token: &str,
    name: &str,
    arguments: Value,
) -> (StatusCode, Option<String>, Value) {
    let request = rpc(
        token,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
        Some(name),
    );
    let (status, body) = send(state, request).await;
    let result = &body["result"];
    let error = (result["isError"] == true)
        .then(|| {
            let text = result["content"][0]["text"].as_str()?;
            let answer: Value = serde_json::from_str(text).ok()?;
            answer["error"].as_str().map(str::to_owned)
        })
        .flatten();
    (status, error, body)
}

/// A tool's answer: its structured content, else its text parsed.
fn answer(body: &Value) -> Value {
    let result = &body["result"];
    if result["structuredContent"].is_object() {
        return result["structuredContent"].clone();
    }
    result["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

async fn with_agent() -> AppState {
    let state = crate::test_state("admin", Vec::new());
    state
        .agent_runtime
        .attach_for_test(crate::test_support::FakeAgent::new(AGENT).manager())
        .await;
    state
}

/// A delegation to session `asid`, filed under [`RUN`].
async fn run_task(
    state: &AppState,
    asid: &str,
    task_state: TaskState,
    reopen_count: u64,
) -> TaskId {
    let task = Task {
        id: TaskId::new(),
        kind: TaskKind::Delegation,
        goal: "work for the run".into(),
        cwd: Some("/work".into()),
        binding: TaskBinding::AgentSession {
            agent_id: AGENT.into(),
            asid: asid.into(),
        },
        state: task_state,
        summary: None,
        exit_code: None,
        created_by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: "phone".into(),
        },
        created_ms: 1_700_000_000_000,
        updated_ms: 1_700_000_000_000,
        seq: 1,
        parent: None,
        origin: TaskOrigin::Mcp,
        label: None,
        requester_name: None,
        session_title: None,
        mentions: Vec::new(),
        client_ref: None,
        requester_server_id: None,
        reopened_ms: (reopen_count > 0).then_some(1_700_000_000_000),
        reopen_count,
    };
    let id = state.tasks.insert_for_test(&task).await;
    state.tasks.assign_run(&id, RUN).await.unwrap();
    id
}

/// Mint attempt `attempt`'s token for `task` and record it as handed to
/// `asid`. Returns the token and its id.
async fn handed(
    state: &AppState,
    task: &TaskId,
    attempt: u32,
    role: Role,
    asid: &str,
) -> (String, String) {
    let (issued, _) = mint(state, RUN, &task.0, attempt, role, AGENT)
        .await
        .unwrap();
    record(
        state,
        asid,
        &issued.session.binding,
        Some(&issued.session.token_id),
    )
    .await
    .unwrap();
    (issued.token, issued.session.token_id)
}

async fn live(state: &AppState, token: &str) -> bool {
    matches!(
        state.mcp_tokens.resolve(token).await.unwrap(),
        Resolved::Live(_)
    )
}

async fn isolated(state: &AppState, asid: &str) -> bool {
    let asid = asid.to_owned();
    state
        .db
        .call(move |c| crate::mcp::session_tokens::session_isolated(c, AGENT, &asid))
        .await
        .unwrap()
}

fn token_of(servers: &Value) -> String {
    let header = servers[0]["headers"][0]["value"].as_str().unwrap();
    header.strip_prefix("Bearer ").unwrap().to_owned()
}

/// Review item 1 and design 8.10: a Bot, reviewer or verifier sees and
/// calls its own work only; its own task still completes.
#[tokio::test]
async fn a_bot_credential_cannot_delegate() {
    let state = with_agent().await;
    for role in [Role::Bot, Role::Review, Role::Verify] {
        let task = run_task(&state, "bot-asid", TaskState::Working, 0).await;
        let (token, _) = handed(&state, &task, 1, role, "bot-asid").await;

        let (status, names) = tools(&state, &token).await;
        assert_eq!(status, StatusCode::OK, "{role:?}");
        for hidden in ["tasks.delegate", "tasks.send", "tasks.wait", "tasks.cancel"] {
            assert!(!names.iter().any(|n| n == hidden), "{role:?} sees {hidden}");
        }
        for shown in ["exec.run", "tasks.read", "tasks.complete"] {
            assert!(names.iter().any(|n| n == shown), "{role:?} misses {shown}");
        }

        for (name, arguments) in [
            ("tasks.delegate", json!({ "goal": "more work" })),
            ("tasks_delegate", json!({ "goal": "more work" })),
            ("tasks.send", json!({ "task_id": task.0, "message": "go" })),
            ("tasks.wait", json!({ "task_id": task.0, "timeout_s": 1 })),
            ("tasks.cancel", json!({ "task_id": task.0 })),
        ] {
            let (status, error, body) = call(&state, &token, name, arguments).await;
            assert_eq!(status, StatusCode::OK, "{role:?} {name}: {body}");
            assert_eq!(
                error.as_deref(),
                Some("tool_unavailable"),
                "{role:?} {name}: {body}"
            );
        }
        // Nor through the protocol's own task methods.
        for method in ["tasks/get", "tasks/cancel"] {
            let request = rpc(&token, method, json!({ "taskId": task.0 }), None);
            let (_, body) = send(&state, request).await;
            assert!(body["error"].is_object(), "{role:?} {method}: {body}");
        }
        assert_eq!(
            state.tasks.task(&task).await.unwrap().unwrap().state,
            TaskState::Working,
            "nothing reached the task"
        );

        let (_, error, body) = call(
            &state,
            &token,
            "tasks.complete",
            json!({ "task_id": task.0, "summary": "built" }),
        )
        .await;
        assert_eq!(error, None, "{role:?}: {body}");
        assert!(state
            .tasks
            .task(&task)
            .await
            .unwrap()
            .unwrap()
            .state
            .is_terminal());
        // Its task is over: so is its credential.
        let (status, _) = tools(&state, &token).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role:?}");
        assert!(!live(&state, &token).await, "{role:?}");
    }
}

/// A Lead lists every tool, and what it delegates is filed under its task
/// and its run, with its end told to the Lead's recorded session.
#[tokio::test]
async fn a_lead_credential_files_children_under_its_run() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;

    let (status, names) = tools(&state, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert!(names.iter().any(|n| n == "tasks.delegate"), "{names:?}");

    let (_, error, body) = call(
        &state,
        &token,
        "tasks.delegate",
        json!({ "goal": "write the parser", "agent_id": AGENT, "cwd": "/tmp" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
    let child = TaskId(answer(&body)["task_id"].as_str().unwrap().to_owned());
    let stored = state.tasks.task(&child).await.unwrap().unwrap();
    assert_eq!(stored.parent, Some(lead.clone()));
    assert_eq!(
        state.tasks.run_of(&child).await.unwrap().as_deref(),
        Some(RUN)
    );
    let id = child.0.clone();
    let notice: Option<String> = state
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT target FROM task_notices WHERE task_id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
        })
        .await
        .unwrap();
    let notice: NoticeTarget = serde_json::from_str(&notice.expect("a notice target")).unwrap();
    assert_eq!(
        notice,
        NoticeTarget::Session {
            agent_id: AGENT.into(),
            asid: "lead-asid".into()
        }
    );
    let caller = run_caller(
        &state,
        &state
            .mcp_tokens
            .resolve(&token)
            .await
            .unwrap()
            .live()
            .unwrap(),
        &Call {
            tool: "tasks.delegate",
            args: Vec::new(),
        },
    )
    .await;
    assert_eq!(
        caller,
        Some(RunCaller {
            run_id: RUN.into(),
            task_id: lead.0.clone(),
            role: Role::Lead,
            asid: "lead-asid".into(),
        })
    );
}

/// Review item 2: a Lead's task is reopened by every wake and may be ended
/// between its turns; its credential keeps serving the Lead's tools. A
/// cancelled run's Lead task ends it.
#[tokio::test]
async fn a_reopened_lead_task_keeps_its_credential() {
    let state = with_agent().await;
    for (task_state, reopen_count) in [(TaskState::Working, 3), (TaskState::Done, 1)] {
        let lead = run_task(&state, "lead-asid", task_state, reopen_count).await;
        let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
        let (status, names) = tools(&state, &token).await;
        assert_eq!(status, StatusCode::OK, "{task_state:?}");
        assert!(
            names.iter().any(|n| n == "tasks.delegate"),
            "{task_state:?}"
        );
    }
    let lead = run_task(&state, "lead-asid", TaskState::Cancelled, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let (status, _) = tools(&state, &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!live(&state, &token).await);
}

/// A Lead that takes over owns what the Lead before it created.
#[tokio::test]
async fn a_takeover_lead_reads_its_predecessors_tasks() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-1", TaskState::Working, 0).await;
    let (first, _) = handed(&state, &lead, 1, Role::Lead, "lead-1").await;
    let (_, error, body) = call(
        &state,
        &first,
        "tasks.delegate",
        json!({ "goal": "write the parser", "agent_id": AGENT, "cwd": "/tmp" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
    let child = answer(&body)["task_id"].as_str().unwrap().to_owned();

    revoke_attempt(&state, &lead.0, 1).await.unwrap();
    let (second, _) = handed(&state, &lead, 2, Role::Lead, "lead-2").await;
    let (_, error, body) = call(
        &state,
        &second,
        "tasks.read",
        json!({ "task_id": child, "what": "summary" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
}

/// Review item 3: ending one attempt revokes that attempt's token by its
/// id, not every token its owner key shares; the attempt's sessions, with
/// a token or still without one, get neither a run token nor the shared
/// credential again.
#[tokio::test]
async fn an_ended_attempts_credential_stops_working() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-1", TaskState::Working, 0).await;
    let (first, _) = handed(&state, &lead, 1, Role::Lead, "lead-1").await;
    let (second, _) = handed(&state, &lead, 2, Role::Lead, "lead-2").await;
    // A session of the same attempt recorded before it had a token.
    let pending = TokenBinding::Run {
        run_id: RUN.into(),
        task_id: lead.0.clone(),
        attempt: 1,
        role: "lead".into(),
        agent_id: AGENT.into(),
    };
    record(&state, "lead-pending", &pending, None)
        .await
        .unwrap();

    revoke_attempt(&state, &lead.0, 1).await.unwrap();
    let (status, body) = send(&state, rpc(&first, "tools/list", json!({}), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "invalid_token", "{body}");
    let (status, _) = tools(&state, &second).await;
    assert_eq!(status, StatusCode::OK, "the next attempt is untouched");

    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-1").await,
        None,
        "an ended attempt is not given a new token"
    );
    assert!(isolated(&state, "lead-1").await);
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-pending").await,
        None,
        "nor is one that never had a token"
    );
    assert!(isolated(&state, "lead-pending").await);
    assert!(servers_for_session(&state.db, AGENT, "lead-2")
        .await
        .is_some());
}

/// The credential outlives a restart: the restart keeps a recorded live
/// attempt's token, and the session's next load gets a fresh one that
/// replaces it. Review item 4: the restart revokes run tokens whose task is
/// over and those never handed to a session.
#[tokio::test]
async fn a_run_session_gets_a_fresh_credential_after_restart() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (earlier, earlier_id) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let bot = run_task(&state, "bot-asid", TaskState::Working, 0).await;
    let (bot_token, _) = handed(&state, &bot, 1, Role::Bot, "bot-asid").await;
    let (orphan, _) = mint(&state, RUN, &bot.0, 2, Role::Bot, AGENT)
        .await
        .unwrap();
    state
        .tasks
        .move_to(
            &bot,
            TaskChange {
                to: TaskState::Done,
                source: "test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // A run session recorded before it had a token of its own.
    let pending = run_task(&state, "pending-asid", TaskState::Working, 0).await;
    let binding = TokenBinding::Run {
        run_id: RUN.into(),
        task_id: pending.0.clone(),
        attempt: 1,
        role: "lead".into(),
        agent_id: AGENT.into(),
    };
    record(&state, "pending-asid", &binding, None)
        .await
        .unwrap();

    crate::mcp::session_tokens::end_after_restart(&state).await;
    assert!(live(&state, &earlier).await, "a live attempt survives");
    assert!(!live(&state, &bot_token).await, "its task ended");
    assert!(
        !live(&state, &orphan.token).await,
        "never handed to a session"
    );

    let servers = servers_for_session(&state.db, AGENT, "lead-asid")
        .await
        .expect("a recorded session gets servers");
    let fresh = token_of(&servers);
    let session = state.mcp_tokens.resolve(&fresh).await.unwrap().live();
    let session = session.expect("the fresh token resolves");
    assert_ne!(session.token_id, earlier_id);
    assert!(matches!(
        &session.binding,
        TokenBinding::Run { task_id, attempt: 1, role, .. } if *task_id == lead.0 && role == "lead"
    ));
    assert!(
        !live(&state, &earlier).await,
        "the earlier token is replaced"
    );
    assert!(isolated(&state, "lead-asid").await);
    let (status, _) = tools(&state, &fresh).await;
    assert_eq!(status, StatusCode::OK);

    let servers = servers_for_session(&state.db, AGENT, "pending-asid").await;
    assert!(live(&state, &token_of(&servers.expect("minted at load"))).await);
    assert_eq!(
        servers_for_session(&state.db, AGENT, "bot-asid").await,
        None
    );
    assert_eq!(
        servers_for_session(&state.db, AGENT, "never-recorded").await,
        None
    );
}

/// Review item 4: the token sweep revokes a run token whose task is over
/// or gone, and leaves a Lead between its turns alone.
#[tokio::test]
async fn the_sweep_revokes_run_tokens_whose_task_is_over() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Done, 0).await;
    let (lead_token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let bot = run_task(&state, "bot-asid", TaskState::Failed, 0).await;
    let (bot_token, _) = handed(&state, &bot, 1, Role::Bot, "bot-asid").await;
    let (elsewhere, _) = mint(&state, "o_another-run", &lead.0, 1, Role::Lead, AGENT)
        .await
        .unwrap();

    crate::mcp::issue::sweep_task_tokens(&state).await;
    assert!(live(&state, &lead_token).await);
    assert!(!live(&state, &bot_token).await);
    assert!(!live(&state, &elsewhere.token).await, "not that run's task");
}

/// A finished run revokes its tokens and gives its sessions back.
#[tokio::test]
async fn a_finished_run_releases_its_sessions() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    assert!(isolated(&state, "lead-asid").await);
    assert_eq!(revoke_run(&state, RUN).await.unwrap(), 1);
    assert!(!live(&state, &token).await);
    assert!(!isolated(&state, "lead-asid").await);
}

/// No run token reaches the log, at mint, record, a call, a restart, a
/// reload or a revoke.
#[tokio::test]
async fn tokens_never_reach_the_log() {
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);

    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let bot = run_task(&state, "bot-asid", TaskState::Working, 0).await;
    let (bot_token, _) = handed(&state, &bot, 1, Role::Bot, "bot-asid").await;
    let _ = call(&state, &bot_token, "tasks.delegate", json!({ "goal": "g" })).await;
    let _ = tools(&state, &token).await;
    crate::mcp::session_tokens::end_after_restart(&state).await;
    let fresh = token_of(
        &servers_for_session(&state.db, AGENT, "lead-asid")
            .await
            .unwrap(),
    );
    revoke_attempt(&state, &lead.0, 1).await.unwrap();
    let _ = tools(&state, &fresh).await;
    tracing::info!("run token log capture marker");

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("run token log capture marker"),
        "capture works"
    );
    for secret in [&token, &bot_token, &fresh] {
        assert!(!log.contains(secret.as_str()), "a token reached the log");
    }
}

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

/// Run `run_id` exists and is live (its phase is `coding`).
async fn live_run(state: &AppState, run_id: &str) {
    let run_id = run_id.to_owned();
    state
        .db
        .call(move |c| {
            c.execute(
                "INSERT OR IGNORE INTO orchestration_runs(id, owner, client_ref, request, \
                 created_ms, state_json) VALUES(?1, 'phone', ?1, '{}', 0, \
                 '{\"mao_phase\":\"coding\"}')",
                [run_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Run `run_id` reached `phase` (`approved`, `cancelled`, `failed`), with
/// nothing revoked.
async fn set_phase(state: &AppState, run_id: &str, phase: &str) {
    let (run_id, phase) = (run_id.to_owned(), phase.to_owned());
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE orchestration_runs SET state_json = json_set(state_json, \
                 '$.mao_phase', ?2) WHERE id = ?1",
                rusqlite::params![run_id, phase],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// A delegation to session `asid`, filed under [`RUN`], which is live.
async fn run_task(
    state: &AppState,
    asid: &str,
    task_state: TaskState,
    reopen_count: u64,
) -> TaskId {
    run_task_in(state, RUN, asid, task_state, reopen_count).await
}

/// A delegation to session `asid`, filed under `run`, which is live.
async fn run_task_in(
    state: &AppState,
    run: &str,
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
    live_run(state, run).await;
    let id = state.tasks.insert_for_test(&task).await;
    state.tasks.assign_run(&id, run).await.unwrap();
    claimed(state, &id, 1, asid).await;
    id
}

/// Attempt `n` of `task`, in session `asid`, stands in the attempts
/// ledger, live: what the credential layer asks before it mints for it.
async fn claimed(state: &AppState, task: &TaskId, n: u32, asid: &str) {
    let (task, asid) = (task.0.clone(), asid.to_owned());
    state
        .db
        .call(move |c| {
            c.execute(
                "INSERT OR IGNORE INTO task_attempts(task_id, n, agent, asid, started_ms) \
                 VALUES(?1, ?2, ?3, ?4, 1)",
                rusqlite::params![task, n, AGENT, asid],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Move `task` to `to`, as its run would.
async fn move_task(state: &AppState, task: &TaskId, to: TaskState) {
    state
        .tasks
        .move_to(
            task,
            TaskChange {
                to,
                source: "test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// A run token for `task` stored as is, with none of `mint`'s checks.
async fn raw_token(state: &AppState, run_id: &str, task: &TaskId, attempt: u32) -> String {
    state
        .mcp_tokens
        .issue(
            TokenBinding::Run {
                run_id: run_id.into(),
                task_id: task.0.clone(),
                attempt,
                role: "lead".into(),
                agent_id: AGENT.into(),
            },
            "claude (run session)".into(),
            crate::mcp::tokens::NO_EXPIRY,
        )
        .await
        .unwrap()
        .token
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
    claimed(state, task, attempt, asid).await;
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
        // Nor through the protocol's own task methods, even on a task its
        // own principal owns.
        let principal = state
            .mcp_tokens
            .resolve(&token)
            .await
            .unwrap()
            .live()
            .unwrap()
            .principal();
        let mut owned = state.tasks.get_for_test(&task).await;
        owned.id = TaskId::new();
        owned.binding = TaskBinding::None;
        owned.created_by = principal;
        let owned = state.tasks.insert_for_test(&owned).await;
        for method in ["tasks/get", "tasks/cancel"] {
            let request = rpc(&token, method, json!({ "taskId": owned.0 }), None);
            let (_, body) = send(&state, request).await;
            assert!(body["error"].is_object(), "{role:?} {method}: {body}");
        }
        for id in [&task, &owned] {
            assert_eq!(
                state.tasks.task(id).await.unwrap().unwrap().state,
                TaskState::Working,
                "nothing reached the task"
            );
        }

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
    }
}

/// A Lead lists every tool, and what it delegates is filed under its task
/// and its run, with its end told to the Lead's recorded session.
#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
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

/// Review item 2: a Lead's task is reopened by every wake and may be ended,
/// interrupted, or errored between turns while its run stays live; its
/// credential keeps serving the Lead's tools. Once the run itself ends, a warm
/// Lead token degrades to ordinary local `Runtime` authority instead of 403.
#[tokio::test]
async fn a_reopened_lead_task_keeps_its_credential() {
    let state = with_agent().await;
    for (task_state, reopen_count) in [
        (TaskState::Working, 3),
        (TaskState::Done, 1),
        (TaskState::Cancelled, 1),
        (TaskState::Failed, 1),
    ] {
        let lead = run_task(&state, "lead-asid", task_state, reopen_count).await;
        let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
        let (status, names) = tools(&state, &token).await;
        assert_eq!(status, StatusCode::OK, "{task_state:?}");
        assert!(
            names.iter().any(|n| n == "tasks.delegate"),
            "{task_state:?}"
        );
    }
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    move_task(&state, &lead, TaskState::Cancelled).await;
    state.tasks.pay_revocations(&state).await;
    let (status, names) = tools(&state, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert!(names.iter().any(|n| n == "tasks.delegate"));
    let session = state
        .mcp_tokens
        .resolve(&token)
        .await
        .unwrap()
        .live()
        .unwrap();
    assert!(matches!(session.binding, TokenBinding::Run { .. }));

    // Ending the run itself drops Lead run attribution while keeping ordinary
    // local tools working without 403.
    set_phase(&state, RUN, "cancelled").await;
    let (status, _) = tools(&state, &token).await;
    assert_eq!(status, StatusCode::OK);
    let session = state
        .mcp_tokens
        .resolve(&token)
        .await
        .unwrap()
        .live()
        .unwrap();
    assert_eq!(
        session.binding,
        TokenBinding::Runtime {
            agent_id: AGENT.into(),
        }
    );
}

/// A Lead that takes over owns what the Lead before it created.
#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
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

/// Review item 3: ending one attempt strips that attempt's run authority
/// without breaking the next attempt or stranding ordinary local sessions
/// without tools; peer-isolated sessions still fail closed.
#[tokio::test]
async fn an_ended_attempts_credential_stops_working() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-1", TaskState::Working, 0).await;
    let (first, _) = handed(&state, &lead, 1, Role::Lead, "lead-1").await;
    let (second, _) = handed(&state, &lead, 2, Role::Lead, "lead-2").await;

    let peer_task = run_task(&state, "peer-bot", TaskState::Working, 0).await;
    crate::mcp::session_tokens::record(&state, AGENT, "peer-bot", &peer_task)
        .await
        .unwrap();
    let (peer_token, _) = handed(&state, &peer_task, 1, Role::Bot, "peer-bot").await;

    revoke_attempt(&state, &lead.0, 1).await.unwrap();
    revoke_attempt(&state, &peer_task.0, 1).await.unwrap();

    // Local `lead-1` loses run-Lead authority (`Runtime` fallback, not `Run`),
    // while keeping ordinary local tool access (`200 OK`, not `403`).
    let (status, _) = tools(&state, &first).await;
    assert_eq!(status, StatusCode::OK);
    let first_resolved = state
        .mcp_tokens
        .resolve(&first)
        .await
        .unwrap()
        .live()
        .unwrap();
    assert_eq!(
        first_resolved.binding,
        TokenBinding::Runtime {
            agent_id: AGENT.into(),
        }
    );
    assert_eq!(
        run_caller(
            &state,
            &first_resolved,
            &Call {
                tool: "tasks.delegate",
                args: Vec::new(),
            }
        )
        .await,
        None
    );

    // Peer-isolated session is hard-revoked and remains isolated.
    let (peer_status, peer_body) =
        send(&state, rpc(&peer_token, "tools/list", json!({}), None)).await;
    assert_eq!(peer_status, StatusCode::FORBIDDEN, "{peer_body}");
    assert_eq!(peer_body["error"]["code"], "invalid_token", "{peer_body}");
    assert!(isolated(&state, "peer-bot").await);

    let (status, _) = tools(&state, &second).await;
    assert_eq!(status, StatusCode::OK, "the next attempt is untouched");

    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-1").await,
        None,
        "an ended attempt is not given a new run token"
    );
    assert!(
        !isolated(&state, "lead-1").await,
        "released back to shared local runtime credential"
    );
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
    claimed(&state, &bot, 2, "bot-asid-2").await;
    let (orphan, _) = mint(&state, RUN, &bot.0, 2, Role::Bot, AGENT)
        .await
        .unwrap();
    state
        .tasks
        .move_to(
            &bot,
            TaskChange {
                to: TaskState::Failed,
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
    assert!(!live(&state, &bot_token).await, "its task failed");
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

/// Review item 4 and ruling 3: the token sweep revokes a run token when
/// its task failed, was cancelled or is in another run, when its attempt
/// ended, or when its run is over; it keeps the token of a done task of a
/// live run whose attempt is still the live one, Lead or Bot.
#[tokio::test]
async fn the_sweep_revokes_run_tokens_whose_task_is_over() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Done, 0).await;
    let (lead_token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let done = run_task(&state, "done-asid", TaskState::Done, 0).await;
    let (done_token, _) = handed(&state, &done, 1, Role::Bot, "done-asid").await;
    let failed = run_task(&state, "failed-asid", TaskState::Working, 0).await;
    let (failed_token, _) = handed(&state, &failed, 1, Role::Bot, "failed-asid").await;
    move_task(&state, &failed, TaskState::Failed).await;
    let cancelled = run_task(&state, "cancelled-asid", TaskState::Working, 0).await;
    let (cancelled_token, _) = handed(&state, &cancelled, 1, Role::Bot, "cancelled-asid").await;
    move_task(&state, &cancelled, TaskState::Cancelled).await;
    let elsewhere = raw_token(&state, "o_another-run", &lead, 1).await;
    // The attempts ledger says attempt 1 of this task ended.
    let ended = run_task(&state, "ended-asid", TaskState::Working, 0).await;
    let (ended_token, _) = handed(&state, &ended, 1, Role::Bot, "ended-asid").await;
    let id = ended.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE task_attempts SET ended_ms = 1, end_reason = 'takeover' \
                 WHERE task_id = ?1 AND n = 1",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    crate::mcp::issue::sweep_task_tokens(&state).await;
    let binding_of = |tok: String| {
        let state = state.clone();
        async move {
            state
                .mcp_tokens
                .resolve(&tok)
                .await
                .unwrap()
                .live()
                .map(|s| s.binding)
        }
    };
    assert!(
        matches!(
            binding_of(lead_token.clone()).await,
            Some(TokenBinding::Run { .. })
        ),
        "a Lead between turns stays a run credential"
    );
    assert!(
        matches!(
            binding_of(done_token.clone()).await,
            Some(TokenBinding::Run { .. })
        ),
        "a done Bot awaiting review stays a run credential"
    );
    let runtime_binding = Some(TokenBinding::Runtime {
        agent_id: AGENT.into(),
    });
    assert_eq!(binding_of(failed_token).await, runtime_binding);
    assert_eq!(binding_of(cancelled_token).await, runtime_binding);
    assert!(
        !live(&state, &elsewhere).await,
        "unrecorded foreign-run token is revoked"
    );
    assert_eq!(binding_of(ended_token).await, runtime_binding);

    set_phase(&state, RUN, "approved").await;
    crate::mcp::issue::sweep_task_tokens(&state).await;
    assert_eq!(
        binding_of(lead_token).await,
        runtime_binding,
        "finished run degrades warm local Lead to Runtime"
    );
    assert_eq!(
        binding_of(done_token).await,
        runtime_binding,
        "finished run degrades warm local Bot to Runtime"
    );
}

/// A finished run settles its tokens (downgrading warm local sessions to
/// `Runtime`) and releases its sessions for future loads.
#[tokio::test]
async fn a_finished_run_releases_its_sessions() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    assert!(isolated(&state, "lead-asid").await);
    set_phase(&state, RUN, "approved").await;
    assert_eq!(revoke_run(&state, RUN).await.unwrap(), 1);
    assert_eq!(
        state
            .mcp_tokens
            .resolve(&token)
            .await
            .unwrap()
            .live()
            .map(|s| s.binding),
        Some(TokenBinding::Runtime {
            agent_id: AGENT.into(),
        })
    );
    assert!(!isolated(&state, "lead-asid").await);
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-asid").await,
        None
    );
}

/// Ruling 1: a run credential acts as a run caller only while its run is live.
/// A warm local Lead token of a finished run degrades cleanly to ordinary
/// `Runtime` authority on its next call even if nobody called `revoke_run`,
/// while an unrecorded token on a missing run is refused with 403.
#[tokio::test]
async fn a_finished_runs_lead_credential_is_refused() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    set_phase(&state, RUN, "approved").await;
    let (status, _) = tools(&state, &token).await;
    assert_eq!(status, StatusCode::OK);
    let resolved = state
        .mcp_tokens
        .resolve(&token)
        .await
        .unwrap()
        .live()
        .expect("warm local token stays live as Runtime");
    assert_eq!(
        resolved.binding,
        TokenBinding::Runtime {
            agent_id: AGENT.into(),
        }
    );
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-asid").await,
        None
    );
    assert!(!isolated(&state, "lead-asid").await, "released");

    // A task filed under a run that no longer exists, with an unrecorded raw token.
    let gone = "o_deleted-run";
    let task = run_task(&state, "other-asid", TaskState::Working, 0).await;
    let id = task.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE tasks SET run_id = ?1 WHERE id = ?2",
                [gone, id.as_str()],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(mint(&state, gone, &task.0, 1, Role::Lead, AGENT)
        .await
        .is_err());
    let token = raw_token(&state, gone, &task, 1).await;
    let (status, _) = tools(&state, &token).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unrecorded missing-run token"
    );
}

/// Ruling 3: a Bot's credential follows its attempt, not its task's first
/// end: done, then reopened for rework in the same attempt, it still reads
/// and completes its own task, with the revoker running.
#[tokio::test]
async fn a_bot_keeps_its_credential_through_rework() {
    let state = with_agent().await;
    crate::mcp::session_tokens::spawn_revoker(state.clone());
    let bot = run_task(&state, "bot-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &bot, 1, Role::Bot, "bot-asid").await;
    let (_, error, body) = call(
        &state,
        &token,
        "tasks.complete",
        json!({ "task_id": bot.0, "summary": "built" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    crate::mcp::issue::sweep_task_tokens(&state).await;
    assert!(
        live(&state, &token).await,
        "a done task does not end the attempt"
    );

    let done = state.tasks.get_for_test(&bot).await;
    state.tasks.reopen(&done, now_ms()).await.unwrap();
    let (_, error, body) = call(
        &state,
        &token,
        "tasks.read",
        json!({ "task_id": bot.0, "what": "summary" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
    let (_, error, body) = call(
        &state,
        &token,
        "tasks.complete",
        json!({ "task_id": bot.0, "summary": "reworked" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
}

/// Ruling 4: recording a new token onto a session revokes the one it held
/// in the same step, and an ended attempt cannot be recorded again.
#[tokio::test]
async fn record_never_leaves_a_second_live_token() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (first, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let (second, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    assert!(!live(&state, &first).await, "replaced");
    assert!(live(&state, &second).await);

    revoke_attempt(&state, &lead.0, 1).await.unwrap();
    let binding = TokenBinding::Run {
        run_id: RUN.into(),
        task_id: lead.0.clone(),
        attempt: 1,
        role: "lead".into(),
        agent_id: AGENT.into(),
    };
    assert!(record(&state, "lead-asid", &binding, None).await.is_err());
    assert!(record(&state, "another-asid", &binding, None)
        .await
        .is_err());
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-asid").await,
        None
    );
}

/// Ruling C: an ended attempt never gets a live token again. `mint` refuses
/// it even when no session of it was ever recorded, and a `record` that is
/// refused revokes the token it was given.
#[tokio::test]
async fn an_ended_attempt_never_gets_a_live_token_again() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (unrecorded, _) = mint(&state, RUN, &lead.0, 1, Role::Lead, AGENT)
        .await
        .unwrap();
    revoke_attempt(&state, &lead.0, 1).await.unwrap();
    assert!(!live(&state, &unrecorded.token).await);
    assert!(
        mint(&state, RUN, &lead.0, 1, Role::Lead, AGENT)
            .await
            .is_err(),
        "the same attempt is not minted again"
    );

    // The ledger ends attempt 2 between its mint and its record.
    claimed(&state, &lead, 2, "lead-asid-2").await;
    let (issued, _) = mint(&state, RUN, &lead.0, 2, Role::Lead, AGENT)
        .await
        .unwrap();
    let id = lead.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE task_attempts SET ended_ms = 1, end_reason = 'takeover' \
                 WHERE task_id = ?1 AND n = 2",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(record(
        &state,
        "lead-asid",
        &issued.session.binding,
        Some(&issued.session.token_id)
    )
    .await
    .is_err());
    assert!(
        !live(&state, &issued.token).await,
        "the refused token is revoked"
    );
    let (status, _) = tools(&state, &issued.token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A token recorded against another attempt's binding is refused too.
    claimed(&state, &lead, 3, "lead-asid-3").await;
    let (third, _) = mint(&state, RUN, &lead.0, 3, Role::Lead, AGENT)
        .await
        .unwrap();
    let other = TokenBinding::Run {
        run_id: RUN.into(),
        task_id: lead.0.clone(),
        attempt: 4,
        role: "lead".into(),
        agent_id: AGENT.into(),
    };
    assert!(
        record(&state, "lead-asid", &other, Some(&third.session.token_id))
            .await
            .is_err()
    );
    assert!(!live(&state, &third.token).await);
}

/// Ruling B: a run that failed and was let go of comes back to life with a
/// rework; its Lead's session is loaded with a run credential again, never
/// the ordinary entry, and the token is served.
#[tokio::test]
async fn a_reworked_run_gives_its_sessions_run_credentials_again() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;

    set_phase(&state, RUN, "failed").await;
    revoke_run(&state, RUN).await.unwrap();
    assert_eq!(
        state
            .mcp_tokens
            .resolve(&token)
            .await
            .unwrap()
            .live()
            .map(|s| s.binding),
        Some(TokenBinding::Runtime {
            agent_id: AGENT.into(),
        })
    );
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-asid").await,
        None
    );
    assert!(!isolated(&state, "lead-asid").await, "ordinary while over");

    set_phase(&state, RUN, "coding").await;
    assert!(
        isolated(&state, "lead-asid").await,
        "never the ordinary entry"
    );
    let servers = servers_for_session(&state.db, AGENT, "lead-asid").await;
    let fresh = token_of(&servers.expect("a run entry again"));
    assert!(
        !live(&state, &token).await,
        "load rotated the degraded warm token"
    );
    let (status, names) = tools(&state, &fresh).await;
    assert_eq!(status, StatusCode::OK);
    assert!(names.iter().any(|n| n == "tasks.delegate"));
}

/// Fix round 3: a run whose state cannot be told refuses the call but
/// revokes nothing. Neither the call, the sweep nor the restart check takes
/// the token away, and the same token works again once the run's phase is
/// one known to be in progress.
#[tokio::test]
async fn an_unknown_phase_refuses_but_never_revokes() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (lead_token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    let bot = run_task(&state, "bot-asid", TaskState::Working, 0).await;
    let (bot_token, _) = handed(&state, &bot, 1, Role::Bot, "bot-asid").await;

    set_phase(&state, RUN, "merging").await;
    for token in [&lead_token, &bot_token] {
        let (status, _) = tools(&state, token).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    crate::mcp::issue::sweep_task_tokens(&state).await;
    crate::mcp::session_tokens::end_after_restart(&state).await;
    assert!(live(&state, &lead_token).await, "not revoked");
    assert!(live(&state, &bot_token).await, "not revoked");

    set_phase(&state, RUN, "reviewing").await;
    for token in [&lead_token, &bot_token] {
        let (status, _) = tools(&state, token).await;
        assert_eq!(status, StatusCode::OK, "the same token works again");
    }
}

/// Ruling A: a phase this build does not know is neither live nor over. The
/// token is refused and the session gets no tools at all, not the ordinary
/// entry; so does a run whose phase is missing.
#[tokio::test]
async fn an_unknown_phase_refuses_the_token_and_gives_no_tools() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;
    set_phase(&state, RUN, "merging").await;
    let (status, _) = tools(&state, &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-asid").await,
        None
    );
    assert!(isolated(&state, "lead-asid").await, "no ordinary entry");

    state
        .db
        .call(|c| {
            c.execute(
                "UPDATE orchestration_runs SET state_json = json_remove(state_json, '$.mao_phase')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        servers_for_session(&state.db, AGENT, "lead-asid").await,
        None
    );
    assert!(isolated(&state, "lead-asid").await, "a missing phase");
}

/// A run token whose role this build cannot read acts for nothing.
#[tokio::test]
async fn an_unreadable_role_answers_403() {
    let state = with_agent().await;
    let task = run_task(&state, "odd-asid", TaskState::Working, 0).await;
    let issued = state
        .mcp_tokens
        .issue(
            TokenBinding::Run {
                run_id: RUN.into(),
                task_id: task.0.clone(),
                attempt: 1,
                role: "overseer".into(),
                agent_id: AGENT.into(),
            },
            "claude (run session)".into(),
            crate::mcp::tokens::NO_EXPIRY,
        )
        .await
        .unwrap();
    let (status, _) = tools(&state, &issued.token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A deleted agent session takes its run credential and its record with it.
#[tokio::test]
async fn a_deleted_session_loses_its_run_credential() {
    let state = with_agent().await;
    let bot = run_task(&state, "bot-asid", TaskState::Working, 0).await;
    let (token, _) = handed(&state, &bot, 1, Role::Bot, "bot-asid").await;
    crate::mcp::session_tokens::session_deleted(&state, AGENT, "bot-asid").await;
    assert!(!live(&state, &token).await);
    assert!(!isolated(&state, "bot-asid").await);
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

/// The agent's shared runtime credential, as its driver hands every
/// ordinary session of it.
async fn shared_token(state: &AppState) -> String {
    state
        .mcp_tokens
        .issue(
            TokenBinding::Runtime {
                agent_id: AGENT.into(),
            },
            "claude (native sessions)".into(),
            crate::mcp::tokens::NO_EXPIRY,
        )
        .await
        .unwrap()
        .token
}

/// A delegation session `asid` asked for with the shared runtime credential,
/// as `tasks.delegate` stores it: owned by the runtime key, with no parent,
/// its end told to `asid`.
async fn delegated_from(state: &AppState, asid: &str, task_state: TaskState) -> TaskId {
    let task = Task {
        id: TaskId::new(),
        kind: TaskKind::Delegation,
        goal: format!("work {asid} asked for"),
        cwd: Some("/work".into()),
        binding: TaskBinding::AgentSession {
            agent_id: AGENT.into(),
            asid: format!("{asid}-child"),
        },
        state: task_state,
        summary: None,
        exit_code: None,
        created_by: TaskPrincipal {
            kind: PrincipalKind::Assistant,
            id: format!("runtime:{AGENT}"),
        },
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
    };
    let id = state.tasks.insert_for_test(&task).await;
    state.tasks.notify(&id, &told(asid)).await;
    id
}

fn told(asid: &str) -> NoticeTarget {
    NoticeTarget::Session {
        agent_id: AGENT.into(),
        asid: asid.into(),
    }
}

/// Attempt 1 of Lead task `task` of run `run`, as the start records a
/// person's existing session for it: without a token.
async fn seat_existing(state: &AppState, run: &str, task: &TaskId, asid: &str) {
    let binding = TokenBinding::Run {
        run_id: run.into(),
        task_id: task.0.clone(),
        attempt: 1,
        role: "lead".into(),
        agent_id: AGENT.into(),
    };
    record(state, asid, &binding, None).await.unwrap();
    // What a gateway that serves `/mcp` knows before any session loads.
    remember_endpoint(state);
}

/// The session's next load: the token it is given then.
async fn load(state: &AppState, asid: &str) -> String {
    token_of(
        &servers_for_session(&state.db, AGENT, asid)
            .await
            .expect("a Lead of a live run gets a token at load"),
    )
}

/// Whether `token` reads `task`; any other refusal than "not yours" fails.
async fn reads(state: &AppState, token: &str, task: &TaskId) -> bool {
    let (_, error, body) = call(
        state,
        token,
        "tasks.read",
        json!({ "task_id": task.0, "what": "summary" }),
    )
    .await;
    match error.as_deref() {
        None => true,
        Some("task_not_found") => false,
        Some(other) => panic!("{other}: {body}"),
    }
}

/// What a Lead delegates through `token`.
async fn delegate(state: &AppState, token: &str) -> TaskId {
    let (_, error, body) = call(
        state,
        token,
        "tasks.delegate",
        json!({ "goal": "write the parser", "agent_id": AGENT, "cwd": "/tmp" }),
    )
    .await;
    assert_eq!(error, None, "{body}");
    TaskId(answer(&body)["task_id"].as_str().unwrap().to_owned())
}

/// A person's session seated as a run's Lead keeps what it delegated with
/// the shared credential before: the load that gives it the Lead's key
/// hands that work to the key, open or finished, with its notice target
/// kept. It stays outside the run, with no parent: a run that ends cancels
/// every open task filed under it, and this work was never the run's (the
/// run of 2026-12-18 that failed its first dispatch cancelled a Bot the
/// session had started before it). Another session's work under the same
/// shared key stays where it is. The key survives the token's next rotation.
#[tokio::test]
async fn a_session_seated_as_lead_keeps_what_it_delegated_before() {
    let state = with_agent().await;
    let shared = shared_token(&state).await;
    let earlier = delegated_from(&state, "person-asid", TaskState::Working).await;
    let finished = delegated_from(&state, "person-asid", TaskState::Done).await;
    let others = delegated_from(&state, "other-asid", TaskState::Working).await;
    let lead = run_task(&state, "person-asid", TaskState::Working, 0).await;
    // The start records the Lead task on its run.
    let lead_id = lead.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE orchestration_runs SET task_id = ?1, request = ?3 WHERE id = ?2",
                rusqlite::params![
                    lead_id,
                    RUN,
                    r#"{"client_ref":"c","goal":"g","cwd":"/tmp","coordinator":"claude","model":null,"variant":null}"#
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    seat_existing(&state, RUN, &lead, "person-asid").await;
    assert!(
        reads(&state, &shared, &earlier).await,
        "until its next load the session calls with the shared key"
    );

    let seq = state.tasks.get_for_test(&earlier).await.seq;
    let first = load(&state, "person-asid").await;
    for task in [&earlier, &finished] {
        assert!(reads(&state, &first, task).await);
    }
    let (_, error, body) = call(
        &state,
        &first,
        "tasks.wait",
        json!({ "task_id": finished.0, "timeout_s": 1 }),
    )
    .await;
    assert_eq!(error, None, "{body}");
    let (_, error, body) = call(
        &state,
        &first,
        "tasks.send",
        json!({ "task_id": earlier.0, "message": "cover the empty input too" }),
    )
    .await;
    assert_ne!(error.as_deref(), Some("task_not_found"), "{body}");
    let moved = state.tasks.get_for_test(&earlier).await;
    assert_eq!(moved.parent, None, "it is not the Lead task's work");
    assert_eq!(moved.seq, seq, "nothing is told again");
    assert_eq!(state.tasks.run_of(&earlier).await.unwrap(), None);
    let of_run = state.tasks.tasks_of_run(RUN).await.unwrap();
    assert!(
        of_run.iter().all(|task| task.task_id != earlier.0),
        "the end of the run cancels what is filed under it: not this"
    );
    assert_eq!(
        state.tasks.notice_of(&earlier).await,
        Some(told("person-asid"))
    );
    let (earlier_id, restored_id) = (earlier.0.clone(), earlier.0.clone());
    let local_root = state
        .db
        .call(|c| crate::tasks::store_sqlite::runtime_registration_allowed(c, AGENT))
        .await
        .unwrap();
    assert!(
        local_root,
        "its ancestry ends at the Lead task's local owner"
    );
    // The key's shape alone is no local owner: the same work under the Lead
    // key of a run that is not stored withholds the owner credential.
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE tasks SET created_by = ?1 WHERE id = ?2",
                rusqlite::params![r#"{"kind":"assistant","id":"run:o_unknown"}"#, earlier_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let unattributed = state
        .db
        .call(|c| crate::tasks::store_sqlite::runtime_registration_allowed(c, AGENT))
        .await
        .unwrap();
    assert!(!unattributed, "an unknown run gives no local owner");
    let lead_key = serde_json::to_string(&moved.created_by).unwrap();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE tasks SET created_by = ?1 WHERE id = ?2",
                rusqlite::params![lead_key, restored_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    assert!(!reads(&state, &first, &others).await);
    assert!(reads(&state, &shared, &others).await);
    assert_eq!(state.tasks.get_for_test(&others).await.parent, None);
    assert_eq!(state.tasks.run_of(&others).await.unwrap(), None);

    let second = load(&state, "person-asid").await;
    assert!(!live(&state, &first).await);
    assert!(reads(&state, &second, &earlier).await);
}

/// A run that is over gives its Lead's session back to the shared key at
/// its next load, and what the session asked for, before the run and as its
/// Lead, goes back with it; a later run with the same session as Lead takes
/// it again.
#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_released_lead_session_keeps_what_it_delegated() {
    const NEXT: &str = "o_next-run";
    let state = with_agent().await;
    let shared = shared_token(&state).await;
    let earlier = delegated_from(&state, "person-asid", TaskState::Working).await;
    let lead = run_task(&state, "person-asid", TaskState::Working, 0).await;
    seat_existing(&state, RUN, &lead, "person-asid").await;
    let first = load(&state, "person-asid").await;
    let child = delegate(&state, &first).await;
    assert!(!reads(&state, &shared, &child).await);

    set_phase(&state, RUN, "approved").await;
    revoke_run(&state, RUN).await.unwrap();
    assert_eq!(
        servers_for_session(&state.db, AGENT, "person-asid").await,
        None
    );
    for task in [&earlier, &child] {
        assert!(reads(&state, &shared, task).await);
    }

    let next = run_task_in(&state, NEXT, "person-asid", TaskState::Working, 0).await;
    seat_existing(&state, NEXT, &next, "person-asid").await;
    let again = load(&state, "person-asid").await;
    for task in [&earlier, &child] {
        assert!(reads(&state, &again, task).await);
    }
}

/// A Lead seated in another run before any load released it from the one
/// that is over: the new record hands that run's work back to the shared
/// key, so the new Lead key takes it at the next load.
#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn a_lead_seated_again_before_a_load_keeps_its_work() {
    const NEXT: &str = "o_next-run";
    let state = with_agent().await;
    let shared = shared_token(&state).await;
    let lead = run_task(&state, "person-asid", TaskState::Working, 0).await;
    seat_existing(&state, RUN, &lead, "person-asid").await;
    let first = load(&state, "person-asid").await;
    let child = delegate(&state, &first).await;
    set_phase(&state, RUN, "approved").await;

    let next = run_task_in(&state, NEXT, "person-asid", TaskState::Working, 0).await;
    seat_existing(&state, NEXT, &next, "person-asid").await;
    assert!(reads(&state, &shared, &child).await);
    let again = load(&state, "person-asid").await;
    assert!(reads(&state, &again, &child).await);
}

#[tokio::test]
async fn lead_run_token_refuses_tasks_complete_and_omits_completion_reminder() {
    let state = with_agent().await;
    let lead = run_task(&state, "lead-asid", TaskState::Working, 0).await;
    let (lead_token, _) = handed(&state, &lead, 1, Role::Lead, "lead-asid").await;

    // A native subagent sharing Lead's Run token must never prematurely end Lead.
    let (_, error, body) = call(
        &state,
        &lead_token,
        "tasks.complete",
        json!({ "summary": "subagent verification done" }),
    )
    .await;
    assert_eq!(error.as_deref(), Some("task_not_found"), "{body}");
    assert_eq!(
        state.tasks.get_for_test(&lead).await.state,
        TaskState::Working
    );

    // Reading own task as Lead does not instruct calling tasks.complete.
    let (_, err_read, read_body) = call(&state, &lead_token, "tasks.read", json!({})).await;
    assert_eq!(err_read, None, "{read_body}");
    let when_finished = read_body["result"]["structuredContent"]["when_finished"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !when_finished.contains("tasks.complete"),
        "Lead tasks.read must not prompt calling tasks.complete: {when_finished}"
    );
}

#[tokio::test]
async fn queued_send_blocks_premature_done_until_follow_up_user_turn_arrives() {
    let state = with_agent().await;
    let bot = run_task(&state, "bot-q", TaskState::Working, 0).await;
    let (bot_token, _) = handed(&state, &bot, 1, Role::Bot, "bot-q").await;

    state.tasks.note_queued_send(&bot);
    let queued_at = now_ms();

    let (_, error, body) = call(
        &state,
        &bot_token,
        "tasks.complete",
        json!({
            "task_id": bot.0,
            "summary": "turn 1 finished before reading queued follow-up",
            "result": { "files": ["src/lib.rs"] }
        }),
    )
    .await;
    assert_eq!(error.as_deref(), Some("queued_messages_pending"), "{body}");
    assert_eq!(
        state.tasks.get_for_test(&bot).await.state,
        TaskState::Working,
        "task must remain Working so no premature completion notice fires"
    );
    assert_eq!(
        state
            .tasks
            .result_of(&bot)
            .await
            .unwrap()
            .expect("partial WorkResult preserved")
            .files,
        vec!["src/lib.rs".to_string()]
    );

    // Once the queued follow-up prompt enters the session timeline as Turn 2,
    // `tasks.complete` drains `queued_sends` and completes cleanly.
    let fake_with_turn2 = crate::test_support::FakeAgent::new(AGENT)
        .with_sessions(&[("bot-q", 1)])
        .with_timeline(vec![crate::agents::domain::TimelineItem {
            id: "u-follow".into(),
            message_id: "m-follow".into(),
            role: crate::agents::domain::TimelineRole::User,
            part: crate::agents::domain::AgentPart::Text {
                text: "Also fix item 2 from review".into(),
            },
            seq: 2,
            updated_ms: queued_at + 5,
            ordinal: 1,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }]);
    state
        .agent_runtime
        .attach_for_test(fake_with_turn2.manager())
        .await;

    let (_, error2, body2) = call(
        &state,
        &bot_token,
        "tasks.complete",
        json!({
            "task_id": bot.0,
            "summary": "completed turn 1 and queued follow-up"
        }),
    )
    .await;
    assert_eq!(error2, None, "{body2}");
    assert_eq!(state.tasks.get_for_test(&bot).await.state, TaskState::Done);
    assert_eq!(state.tasks.pending_queued_sends(&bot), 0);
}

#[tokio::test]
async fn warm_idle_unconfirmed_children_do_not_block_parent_completion() {
    let state = with_agent().await;
    let parent = run_task(&state, "parent-bot", TaskState::Working, 0).await;
    let (parent_token, _) = handed(&state, &parent, 1, Role::Bot, "parent-bot").await;

    // Seed a child task under `parent` that is actively Working -> blocks completion.
    let child_id = state
        .tasks
        .insert_for_test(&Task {
            id: TaskId("t_child_warm".into()),
            kind: TaskKind::Delegation,
            goal: "Inspect schema".into(),
            cwd: None,
            binding: TaskBinding::AgentSession {
                agent_id: AGENT.into(),
                asid: "warm-child-asid".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "phone".into(),
            },
            created_ms: 100,
            updated_ms: 100,
            seq: 1,
            parent: Some(parent.clone()),
            origin: TaskOrigin::Agent,
            label: Some("Warm helper".into()),
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await;

    let (_, err_working, body_working) = call(
        &state,
        &parent_token,
        "tasks.complete",
        json!({ "task_id": parent.0, "summary": "parent done" }),
    )
    .await;
    assert_eq!(
        err_working.as_deref(),
        Some("children_open"),
        "{body_working}"
    );

    // Once the child finishes its turn naturally (`IdleUnconfirmed`, session kept warm)
    // and its report has been delivered/read (`told_task`), `children_open` no longer blocks.
    state
        .tasks
        .notify(
            &child_id,
            &NoticeTarget::Session {
                agent_id: AGENT.into(),
                asid: "parent-bot".into(),
            },
        )
        .await;
    move_task(&state, &child_id, TaskState::IdleUnconfirmed).await;
    let settled_child = state.tasks.get_for_test(&child_id).await;
    state.tasks.told_task(&settled_child).await;
    let (_, err_idle, body_idle) = call(
        &state,
        &parent_token,
        "tasks.complete",
        json!({ "task_id": parent.0, "summary": "parent done" }),
    )
    .await;
    assert_eq!(err_idle, None, "{body_idle}");
    assert_eq!(
        state.tasks.get_for_test(&parent).await.state,
        TaskState::Done
    );
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn interrupted_live_lead_heals_after_restart_when_damaged_by_older_gateway() {
    let state = with_agent().await;
    let lead = run_task(&state, "damaged-lead-asid", TaskState::Cancelled, 1).await;
    let lead_id = lead.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE orchestration_runs SET task_id = ?1, request = ?3 WHERE id = ?2",
                rusqlite::params![
                    lead_id,
                    RUN,
                    r#"{"client_ref":"c","goal":"g","cwd":"/tmp","coordinator":"claude","model":null,"variant":null}"#
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (old_token, _) = handed(&state, &lead, 1, Role::Lead, "damaged-lead-asid").await;

    // Simulate the damaged state written by an older gateway when a single
    // Lead chat turn was interrupted: attempt 1 settled as `interrupted` +
    // `run_session_credentials.token_id = 'ended'` + synthetic attempt marker.
    let damaged_task = lead.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE task_attempts SET ended_ms = 100, end_reason = 'interrupted', \
                 end_requested = 'settled' WHERE task_id = ?1 AND n = 1",
                [&damaged_task],
            )?;
            c.execute(
                "UPDATE run_session_credentials SET token_id = 'ended' \
                 WHERE agent_id = ?1 AND asid = 'damaged-lead-asid'",
                [AGENT],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO run_session_credentials(agent_id, asid, run_id, task_id, \
                 attempt, role, token_id, created_ms) VALUES('', ?1, ?2, ?3, 1, '', 'ended', 100)",
                rusqlite::params![format!("attempt:{damaged_task}:1"), RUN, damaged_task],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let _ = state.mcp_tokens.revoke(&old_token).await;

    crate::mcp::session_tokens::end_after_restart(&state).await;

    let servers = servers_for_session(&state.db, AGENT, "damaged-lead-asid")
        .await
        .expect("damaged live Shepherd Lead heals and receives a fresh run credential");
    let healed_token = token_of(&servers);
    let child = delegate(&state, &healed_token).await;
    assert_eq!(
        state.tasks.run_of(&child).await.unwrap().as_deref(),
        Some(RUN)
    );
}

#[tokio::test]
async fn warm_reused_bot_token_switches_to_new_task_in_place_without_403() {
    let state = with_agent().await;
    let first_task = run_task(&state, "bot-warm", TaskState::Working, 0).await;
    let (warm_token, _) = handed(&state, &first_task, 1, Role::Bot, "bot-warm").await;

    let (_, err_done, body_done) = call(
        &state,
        &warm_token,
        "tasks.complete",
        json!({ "task_id": first_task.0, "summary": "research complete" }),
    )
    .await;
    assert_eq!(err_done, None, "{body_done}");

    // Reassign the same warm session to a second task in the run (`token_id: None`),
    // without restarting the child process (`warm_token` is still sent by the client).
    let second_task = run_task(&state, "bot-warm", TaskState::Working, 0).await;
    let second_binding = TokenBinding::Run {
        run_id: RUN.into(),
        task_id: second_task.0.clone(),
        attempt: 1,
        role: "bot".into(),
        agent_id: AGENT.into(),
    };
    record(&state, "bot-warm", &second_binding, None)
        .await
        .unwrap();

    let (status_read, err_read, read_body) =
        call(&state, &warm_token, "tasks.read", json!({})).await;
    assert_eq!(status_read, StatusCode::OK, "{read_body}");
    assert_eq!(err_read, None, "{read_body}");
    assert_eq!(
        answer(&read_body)["your_task"]["task_id"].as_str(),
        Some(second_task.0.as_str()),
        "{read_body}"
    );

    let (status_complete, err_complete, complete_body) = call(
        &state,
        &warm_token,
        "tasks.complete",
        json!({ "summary": "implementation complete" }),
    )
    .await;
    assert_eq!(status_complete, StatusCode::OK, "{complete_body}");
    assert_eq!(err_complete, None, "{complete_body}");
    assert_eq!(
        state.tasks.get_for_test(&second_task).await.state,
        TaskState::Done
    );
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn warm_lead_token_keeps_reading_run_children_after_run_approves() {
    let state = with_agent().await;
    let lead = run_task(&state, "warm-lead", TaskState::Working, 0).await;
    let (warm_lead_token, _) = handed(&state, &lead, 1, Role::Lead, "warm-lead").await;
    let child = delegate(&state, &warm_lead_token).await;

    set_phase(&state, RUN, "approved").await;
    revoke_run(&state, RUN).await.unwrap();

    // Without reloading the session, the warm process's existing token still
    // works with 200 OK and reads the child task it delegated during the run.
    let (status, _) = tools(&state, &warm_lead_token).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reads(&state, &warm_lead_token, &child).await);
}

#[tokio::test]
async fn unattributed_session_restriction_never_revokes_other_local_bot_or_lead_tokens() {
    let state = with_agent().await;
    // Simulate an older pruned parent task leaving an uncleared `unattributed`
    // row in `task_restricted_sessions` for this agent, which sets
    // `runtime_block(c, AGENT) == Some(...)`.
    state
        .db
        .call(|c| {
            c.execute(
                "INSERT INTO task_restricted_sessions(agent_id, asid, title, cwd, since_ms, \
                 reason) VALUES(?1, 'pruned-old-session', 'Old session', '/tmp', 50, \
                 'unattributed')",
                [AGENT],
            )?;
            assert!(crate::tasks::store_sqlite::runtime_block(c, AGENT)?.is_some());
            Ok(())
        })
        .await
        .unwrap();

    let bot = run_task(&state, "local-bot-quota", TaskState::Working, 0).await;
    let (bot_token, _) = handed(&state, &bot, 1, Role::Bot, "local-bot-quota").await;

    // Ending the Bot's attempt (e.g. on quota exhaustion) and running the
    // background token sweeper must downgrade the warm local token to
    // `TokenBinding::Runtime` (`200 OK`), never hard-revoking it into `403`.
    revoke_attempt(&state, &bot.0, 1).await.unwrap();
    crate::mcp::issue::sweep_task_tokens(&state).await;

    let (status, names) = tools(&state, &bot_token).await;
    assert_eq!(status, StatusCode::OK);
    assert!(names.iter().any(|n| n == "tasks.read"));
    assert_eq!(
        state
            .mcp_tokens
            .resolve(&bot_token)
            .await
            .unwrap()
            .live()
            .map(|s| s.binding),
        Some(TokenBinding::Runtime {
            agent_id: AGENT.into(),
        })
    );
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn live_lead_quota_attempt_with_failed_failover_heals_on_mcp_call() {
    let state = with_agent().await;
    let lead = run_task(&state, "quota-lead-asid", TaskState::Working, 0).await;
    let lead_id = lead.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE orchestration_runs SET task_id = ?1, request = ?3 WHERE id = ?2",
                rusqlite::params![
                    lead_id,
                    RUN,
                    r#"{"client_ref":"c","goal":"g","cwd":"/tmp","coordinator":"claude","model":null,"variant":null}"#
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (lead_token, _) = handed(&state, &lead, 1, Role::Lead, "quota-lead-asid").await;
    let first_child = delegate(&state, &lead_token).await;

    // Simulate attempt 1 ending on `quota`, `revoke_attempt` downgrading the
    // warm token, and failover attempt 2 failing to start (`asid IS NULL`).
    let quota_task = lead.0.clone();
    state
        .db
        .call(move |c| {
            c.execute(
                "UPDATE task_attempts SET ended_ms = 100, end_reason = 'quota', \
                 end_requested = 'settled' WHERE task_id = ?1 AND n = 1",
                [&quota_task],
            )?;
            c.execute(
                "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, \
                 end_reason, end_requested) VALUES(?1, 2, ?2, NULL, 110, 120, 'start_failed', \
                 'settled')",
                rusqlite::params![quota_task, AGENT],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    revoke_attempt(&state, &lead.0, 1).await.unwrap();

    // When the user continues conversing in `quota-lead-asid` (e.g. after
    // switching model or quota reset), its warm token auto-heals back to the
    // live run's Lead credential on `/mcp`, reads existing Bots, and delegates
    // new Bots under `RUN`.
    assert!(reads(&state, &lead_token, &first_child).await);
    let second_child = delegate(&state, &lead_token).await;
    assert_eq!(
        state.tasks.run_of(&second_child).await.unwrap().as_deref(),
        Some(RUN)
    );
}

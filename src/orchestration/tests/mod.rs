mod decide;
mod intake;
mod kernel;

use std::sync::{Arc, Mutex};

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::{store, ReviewerSpec, Run, Start};
use crate::tasks::{
    domain::{
        PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
    },
    ports::TaskStore,
    store_sqlite::SqliteTaskStore,
};
use crate::test_support::{FakeAgent, FakeMcp};
use crate::{test_device, test_state, AppState};

fn request() -> Start {
    Start {
        client_ref: "request-1".into(),
        goal: "Investigate terminal delay and verify the fix".into(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        coordinator: "opencode".into(),
        model: None,
        variant: None,
        asid: None,
        attachments: vec![],
        mode: None,
        reviewer: None,
        max_review_rounds: None,
        computer_ids: vec![],
        mentions: vec![],
        machine: None,
        auto_approve: None,
        shepherd_pool: vec![],
        agent_pool: vec![],
        auto_failover: None,
        auto_review: None,
    }
}

fn state() -> AppState {
    test_state(
        "admin",
        vec![
            test_device("owner", "token"),
            test_device("other", "other-token"),
            crate::test_support::test_peer_device("peer", "peer-token"),
        ],
    )
}

async fn call(
    state: &AppState,
    token: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = super::mount(Router::new())
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn concurrent_reservations_have_one_dispatch_owner_and_survive_reopen() {
    let path =
        crate::test_state_dir().join(format!("orchestration-{}.sqlite3", uuid::Uuid::new_v4()));
    let db = crate::platform::store::sqlite::SqliteStore::open(&path, None, &[store::MIGRATION])
        .unwrap();
    let (a, b) = tokio::join!(
        store::reserve(&db, "owner".into(), request()),
        store::reserve(&db, "owner".into(), request())
    );
    let (a, first) = a.unwrap();
    let (b, second) = b.unwrap();
    assert_eq!(a.id, b.id);
    assert_ne!(first, second);
    drop(db);
    let db = crate::platform::store::sqlite::SqliteStore::open(&path, None, &[store::MIGRATION])
        .unwrap();
    let (replayed, fresh) = store::reserve(&db, "owner".into(), request())
        .await
        .unwrap();
    assert!(!fresh);
    assert_eq!(replayed.id, a.id);
    assert!(store::by_ref(&db, "other".into(), request().client_ref)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_dispatches_once_and_conflicting_replay_never_sends() {
    let state = state();
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("opencode_new", 1)]);
    agent.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let body = json!(request());
    let (status, first) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert!(first["run"]["task_id"].is_string(), "{first}");
    assert_eq!(prompts.lock().unwrap().len(), 1);
    let (_, second) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(first["run"]["id"], second["run"]["id"]);
    let mut changed = body;
    changed["goal"] = json!("Do different work");
    assert_eq!(
        call(&state, "token", "POST", "/api/orchestrations", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn uncertain_dispatch_is_shared_with_paired_apps_and_refuses_unknown_tokens() {
    let state = state();
    let mut requested = request();
    requested.cwd = "/directory-no-longer-present".into();
    let (run, _) = store::reserve(&state.db, "owner".into(), requested.clone())
        .await
        .unwrap();
    let (status, replayed) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations",
        json!(requested),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed["phase"], "dispatch_unconfirmed");
    let path = format!("/api/orchestrations/{}", run.id);
    assert_eq!(
        call(&state, "other-token", "GET", &path, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&state, "invalid", "GET", &path, Value::Null).await.0,
        StatusCode::FORBIDDEN
    );
    let (_, listed) = call(
        &state,
        "other-token",
        "GET",
        "/api/orchestrations",
        Value::Null,
    )
    .await;
    assert_eq!(listed["runs"].as_array().unwrap().len(), 1);
    for (method, path, body) in [
        ("GET", path.as_str(), Value::Null),
        ("POST", "/api/orchestrations", json!(request())),
    ] {
        assert_eq!(
            call(&state, "peer-token", method, path, body).await.0,
            StatusCode::FORBIDDEN
        );
    }
}

async fn insert_task(
    state: &AppState,
    reference: Option<String>,
    parent: Option<TaskId>,
    status: TaskState,
) -> Task {
    SqliteTaskStore::new(state.db.clone())
        .insert(&Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "bounded work".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: status,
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
            client_ref: reference,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn recovers_lost_binding_and_never_calls_an_idle_coordinator_verified() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let task = insert_task(
        &state,
        Some(run.task_ref()),
        None,
        TaskState::IdleUnconfirmed,
    )
    .await;
    let path = format!("/api/orchestrations/{}", run.id);
    let (_, idle) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(idle["run"]["task_id"], task.id.0);
    assert_eq!(idle["phase"], "awaiting_review");
    assert_eq!(idle["accepted"], false);
    insert_task(&state, None, Some(task.id), TaskState::Working).await;
    let (_, working) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(working["phase"], "working");
    assert_eq!(working["tasks"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn unavailable_coordinator_is_rejected_before_reserving_work() {
    let state = state();
    let (status, _) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations",
        json!(request()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(store::list(&state.db).await.unwrap().is_empty());
}

#[tokio::test]
async fn existing_composer_session_is_reused_and_busy_session_is_not_dispatched() {
    let state = state();
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("existing", 1), ("busy", 2)]);
    agent.sessions[1].status = crate::agents::AgentSessionStatus::Busy;
    agent.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let calls = agent.calls.clone();
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let mut body = json!(request());
    body["asid"] = json!("existing");
    let (status, result) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["tasks"][0]["binding"]["asid"], "existing");
    assert!(!calls.lock().unwrap().iter().any(|v| v == "create_session"));
    assert_eq!(prompts.lock().unwrap().len(), 1);
    body["client_ref"] = json!("busy-request");
    body["asid"] = json!("busy");
    let (status, _) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert_eq!(store::list(&state.db).await.unwrap().len(), 1);
}

#[test]
fn reviewer_spec_included_in_prompt_and_round_bounds_validated() {
    let mut req = request();
    req.reviewer = Some(ReviewerSpec {
        agent: "claude".into(),
        model: Some("anthropic/opus-4.6".into()),
        variant: Some("high".into()),
        machine: Some("mac-studio".into()),
    });
    req.max_review_rounds = Some(3);
    let run = Run {
        id: "o_test".into(),
        owner: "owner".into(),
        request: req.clone(),
        created_ms: 1,
        task_id: None,
        state: super::RunState::for_request(&req),
        rev: 0,
    };
    let prompt = run.prompt();
    assert!(prompt.contains("claude"));
    assert!(prompt.contains("anthropic/opus-4.6"));
    assert!(prompt.contains("high"));
    assert!(prompt.contains("3 review round(s)"));
    let parsed: Start = serde_json::from_value(json!(req)).unwrap();
    assert_eq!(parsed, run.request);
}

#[tokio::test]
async fn mao_pipeline_exposes_universal_deliverables_gates_and_control_actions() {
    let state = state();
    let agent = FakeAgent::new("opencode").with_sessions(&[("coder-s", 1), ("rev-s", 2)]);
    state.agent_runtime.attach_for_test(agent.manager()).await;

    let mut req = request();
    req.asid = Some("coder-s".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.max_review_rounds = Some(2);

    let (status, created) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let run_id = created["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["mao_phase"], "coding");
    assert_eq!(created["coder"]["agent"], "opencode");
    assert_eq!(created["reviewer"]["agent"], "opencode");
    assert_eq!(created["quality_gates"].as_array().unwrap().len(), 4);

    let approve_path = format!("/api/orchestrations/{run_id}/approve");

    let (status, approved) = call(&state, "token", "POST", &approve_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["accepted"], true);
    assert_eq!(approved["mao_phase"], "approved");
    assert_eq!(approved["phase"], "completed");
}

#[test]
fn parses_findings_and_strips_protocol_markers_from_summary() {
    let reply = "\
Missing null check before indexing sessions.
- MAO_ISSUE: [HIGH] src/routes.rs:42 | Guard empty session slice before unwrap
* MAO_ISSUE: [LOW] src/tests.rs:19 | Add boundary case
MAO_VERDICT: CHANGES_REQUESTED";

    let findings = super::parse_findings(reply);
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0].severity, "high");
    assert_eq!(findings[0].location, "src/routes.rs:42");
    assert_eq!(
        findings[0].message,
        "Guard empty session slice before unwrap"
    );
    assert_eq!(findings[1].severity, "low");
    assert_eq!(findings[1].location, "src/tests.rs:19");

    let (verdict, summary) = super::parse_verdict(reply);
    assert_eq!(verdict, "changes_requested");
    assert!(!summary.contains("MAO_VERDICT:"));
    assert!(!summary.contains("MAO_ISSUE:"));
    assert!(summary.contains("Missing null check"));
}

#[test]
fn low_severity_only_findings_auto_approve_in_gateway() {
    let reply = "\
Clean fix overall.\n\
- MAO_ISSUE: [LOW] src/routes.rs:12 | Consider renaming helper\n\
MAO_VERDICT: CHANGES_REQUESTED";

    let (verdict, summary) = super::parse_verdict(reply);
    assert_eq!(verdict, "approved");
    assert!(!summary.contains("MAO_VERDICT:"));
}

#[tokio::test]
async fn round_two_rework_tracks_new_rework_task_rather_than_settled_root() {
    let state = state();
    let mut req = request();
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    let (mut run, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Done).await;
    let rework_task = insert_task(
        &state,
        Some(format!("{}:rework:2", run.task_ref())),
        Some(root.id.clone()),
        TaskState::Working,
    )
    .await;

    run.state.round = 2;
    run.state.reviewed_round = 1;
    run.state.steps.push(super::PipelineStep {
        kind: "rework".into(),
        round: 2,
        title: "Rework #2 · opencode".into(),
        detail: "Fix edge case".into(),
        status: "running".into(),
        asid: None,
        task_id: Some(rework_task.id.0.clone()),
        time_ms: 2,
    });
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{}", run.id);
    let (status, fetched) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["round"], 2);
    assert_eq!(fetched["mao_phase"], "coding");
    assert!(fetched["reviewer"]["asid"].is_null());
}

#[test]
fn discovers_and_tracks_multiple_git_repositories_in_workspace() {
    let ws = crate::test_state_dir().join(format!("multi-repo-{}", uuid::Uuid::new_v4()));
    let repo_a = ws.join("gateway");
    let repo_b = ws.join("app");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    for (repo, file, content) in [
        (&repo_a, "api.rs", "pub fn v() -> u8 { 1 }\n"),
        (&repo_b, "client.ts", "export const v = 1;\n"),
    ] {
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(&args)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(repo.join(file), content).unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(&args)
                .status()
                .unwrap()
                .success());
        }
    }

    let base_commits = super::capture_base_commits(&ws.to_string_lossy(), "Sync gateway and app");
    assert_eq!(base_commits.len(), 2);

    // Modify repo_a in working tree and commit a change in repo_b mid-task.
    std::fs::write(repo_a.join("api.rs"), "pub fn v() -> u8 { 2 }\n").unwrap();
    std::fs::write(repo_b.join("client.ts"), "export const v = 2;\n").unwrap();
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_b)
        .args(["commit", "-am", "bump v"])
        .status()
        .unwrap()
        .success());

    let (files, summary) = super::collect_local_repos_diff_since(
        &ws.to_string_lossy(),
        "Sync gateway and app",
        &base_commits,
        &Default::default(),
        None,
    );
    let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"gateway/api.rs"), "{paths:?}");
    assert!(paths.contains(&"app/client.ts"), "{paths:?}");
    assert!(summary.contains("Repository: gateway"));
    assert!(summary.contains("Repository: app"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn extract_timeline_evidence_captures_mcp_and_tool_file_changes() {
    use crate::agents::domain::{AgentPart, ToolCall, ToolCallStatus, ToolTime};

    let parts = [
        AgentPart::Tool(ToolCall {
            id: "tc-1".into(),
            name: "edit".into(),
            title: Some("Apply cross-repo patch".into()),
            input: json!({}),
            output: Some(json!("ok")),
            content: None,
            metadata: Some(json!({
                "files": [{
                    "path": "/remote/repo/app.ts",
                    "additions": 4,
                    "deletions": 1,
                    "diff": "+export const remoteReady = true;\n"
                }]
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
        AgentPart::Tool(ToolCall {
            id: "tc-2".into(),
            name: "muqun_tasks_delegate".into(),
            title: Some("Delegate remote mac test".into()),
            input: json!({"goal": "Run cargo test on mac-mini"}),
            output: Some(json!({"task_id": "t_remote_1", "state": "done"})),
            content: None,
            metadata: Some(json!({"exitCode": 0})),
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime::default(),
        }),
        AgentPart::Diff {
            file: String::new(),
            diff: "+aggregated\n".into(),
        },
        AgentPart::Shell {
            shell_id: "sh-1".into(),
            command: "bun test".into(),
            status: "completed".into(),
            exit: Some(0.0),
            output: Some("2 pass".into()),
            truncated: false,
        },
    ];

    let (files, summary) = super::extract_timeline_evidence(parts.iter());
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "/remote/repo/app.ts");
    assert_eq!(files[0].additions, 4);
    assert_eq!(files[0].deletions, 1);

    let mut merged = vec![super::ChangedFile {
        path: "repo/app.ts".into(),
        additions: 2,
        deletions: 1,
    }];
    super::merge_changed_files("/remote", &mut merged, files);
    super::merge_changed_files(
        "/remote",
        &mut merged,
        vec![
            super::ChangedFile {
                path: String::new(),
                additions: 99,
                deletions: 99,
            },
            super::ChangedFile {
                path: "/home/ryu/.gemini/antigravity-cli/brain/abc/scratch/e2e.py".into(),
                additions: 492,
                deletions: 20,
            },
            super::ChangedFile {
                path: "/tmp/throwaway.py".into(),
                additions: 10,
                deletions: 0,
            },
        ],
    );
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].path, "repo/app.ts");
    assert_eq!(merged[0].additions, 4);
    assert_eq!(merged[0].deletions, 1);

    let mut tmp_repo_files = Vec::new();
    super::merge_changed_files(
        "/tmp/isolated-worktree",
        &mut tmp_repo_files,
        vec![super::ChangedFile {
            path: "/tmp/isolated-worktree/src/main.rs".into(),
            additions: 12,
            deletions: 2,
        }],
    );
    assert_eq!(tmp_repo_files.len(), 1);
    assert_eq!(tmp_repo_files[0].path, "src/main.rs");
    assert!(summary.contains("Session Tool & MCP Execution Evidence"));
    assert!(summary.contains("muqun_tasks_delegate"));
    assert!(summary.contains("remoteReady"));
    assert!(summary.contains("bun test"));
}

#[tokio::test]
async fn remote_peer_child_task_prevents_skipping_review_when_local_git_empty() {
    let state = state();
    let agent = FakeAgent::new("opencode").with_sessions(&[("coder-s", 1), ("rev-s", 2)]);
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;

    let ws = crate::test_state_dir().join(format!("non-git-remote-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let mut req = request();
    req.cwd = ws.to_string_lossy().into_owned();
    req.asid = Some("coder-s".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    let (status, created) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let run_id = created["run"]["id"].as_str().unwrap().to_string();
    let root_tid = created["tasks"][0]["task_id"].as_str().unwrap().to_string();

    // Mark coder done and insert a remote Peer child task delegated via Muqun MCP.
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .insert(&Task {
            id: TaskId("t_peer_child".into()),
            kind: TaskKind::Delegation,
            goal: "Run verification on remote build Mac".into(),
            cwd: None,
            binding: TaskBinding::Peer {
                peer_id: "peer-1".into(),
                peer_server_id: "srv-mac".into(),
                remote_task_id: "t_remote_99".into(),
                peer_name: "Mac-Build".into(),
            },
            state: TaskState::Done,
            summary: Some("All remote tests passed on Mac-Build".into()),
            exit_code: Some(0),
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            created_ms: 10,
            updated_ms: 20,
            seq: 1,
            parent: Some(TaskId(root_tid.clone())),
            origin: TaskOrigin::Device,
            label: Some("remote-check".into()),
            requester_name: None,
            session_title: None,
            mentions: vec!["Mac-Build".into()],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();
    task_store
        .transition(
            &TaskId(root_tid.clone()),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Delegated work to Mac-Build via MCP".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{run_id}");
    let (status, fetched) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["mao_phase"], "reviewing");

    let captured_prompts = prompts.lock().unwrap();
    let review_prompt = captured_prompts
        .iter()
        .find(|p| p.contains("Read-Only Code Reviewer"))
        .expect("reviewer must be triggered even without local git diff");
    assert!(review_prompt.contains("Muqun MCP & Remote Computer Tasks"));
    assert!(review_prompt.contains("Mac-Build"));
    assert!(review_prompt.contains("All remote tests passed on Mac-Build"));
    drop(captured_prompts);
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn preexisting_dirty_files_unchanged_during_turn_are_ignored_by_deliverables_gate() {
    let ws = crate::test_state_dir().join(format!("dirty-preturn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("app.rs"), "fn main() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    // Pre-existing dirty working tree BEFORE the turn begins.
    std::fs::write(
        ws.join("app.rs"),
        "fn main() { println!(\"old dirty\"); }\n",
    )
    .unwrap();

    let cwd = ws.to_string_lossy().into_owned();
    let base_commits = super::capture_base_commits(&cwd, "Move cards to review");
    let base_fps = super::capture_worktree_fingerprints(&cwd, "Move cards to review");

    // Turn did NOT modify the repo -> pre-existing dirty file must NOT be misattributed!
    let (files, summary) = super::collect_local_repos_diff_since(
        &cwd,
        "Move cards to review",
        &base_commits,
        &base_fps,
        None,
    );
    assert!(
        files.is_empty(),
        "unchanged dirty repo should yield no diff: {files:?}"
    );
    assert!(summary.trim().is_empty());

    // Once the turn actually modifies a file in the dirty repo, deliverables ARE collected!
    std::fs::write(
        ws.join("app.rs"),
        "fn main() { println!(\"new edit in this turn\"); }\n",
    )
    .unwrap();
    let (files2, summary2) =
        super::collect_local_repos_diff_since(&cwd, "Fix main", &base_commits, &base_fps, None);
    assert_eq!(files2.len(), 1);
    assert!(summary2.contains("app.rs"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn pre_dispatch_skips_quota_exhausted_coder_and_switches_to_configured_pool_agent() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let state = state();
    let mut claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    claude.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "primary".into(),
            name: Some("5h window".into()),
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: Some("5-hour usage limit reached".into()),
            windows: vec![AccountLimitWindow {
                id: "5h".into(),
                label: Some("5h".into()),
                unit: "percent".into(),
                used: Some(100.0),
                limit: Some(100.0),
                remaining: Some(0.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    });
    let claude_prompts = claude.prompts.clone();

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();

    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "pre-failover-1".into();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("gpt-5.6".into()),
            variant: None,
            machine: None,
        },
    ];

    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["coder"]["agent"], "codex");
    assert_eq!(body["coder"]["model"], "gpt-5.6");
    assert_eq!(body["failover_count"], 1);
    assert!(claude_prompts.lock().unwrap().is_empty());
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
    let steps = body["steps"].as_array().unwrap();
    assert!(steps.iter().any(|s| s["kind"] == "failover"));
}

#[tokio::test]
async fn runtime_coder_quota_failure_auto_switches_to_next_configured_agent() {
    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "runtime-coder-fo-1".into();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("gpt-5.6".into()),
            variant: None,
            machine: None,
        },
    ];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Simulate primary Coder failing due to rate limit / quota exhaustion.
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: Some("HTTP 429 rate limit exceeded: quota exhausted".into()),
                summary: Some(
                    "HTTP 429 rate limit exceeded: usage limit reached for claude".into(),
                ),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, fetched) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["mao_phase"], "coding");
    assert_eq!(fetched["coder"]["agent"], "codex");
    assert_eq!(fetched["coder"]["model"], "gpt-5.6");
    assert_eq!(fetched["failover_count"], 1);
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
    assert!(fetched["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "failover"));
}

#[tokio::test]
async fn runtime_reviewer_rate_limit_failure_auto_switches_to_next_configured_agent() {
    let ws = crate::test_state_dir().join(format!("rev-fo-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("lib.rs"), "pub fn a() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let antigravity = FakeAgent::new("antigravity").with_sessions(&[("ag_s1", 1)]);
    let ag_prompts = antigravity.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state
        .agent_runtime
        .attach_for_test(antigravity.manager())
        .await;

    let mut req = request();
    req.client_ref = "runtime-rev-fo-1".into();
    req.cwd = ws.to_string_lossy().into_owned();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "codex".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "antigravity".into(),
            model: Some("gemini-4-neon".into()),
            variant: None,
            machine: None,
        },
    ];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Coder edits file and finishes.
    std::fs::write(ws.join("lib.rs"), "pub fn a() -> i32 { 42 }\n").unwrap();
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Updated lib.rs".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    // First read dispatches Reviewer (codex).
    let (status, reviewing) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reviewing}");
    assert_eq!(reviewing["mao_phase"], "reviewing");
    let rev_tid = reviewing["run"]["state"]["reviewer_task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Simulate Reviewer failing due to quota exhaustion.
    task_store
        .transition(
            &TaskId(rev_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: Some("insufficient_quota: model credits exhausted".into()),
                summary: Some("insufficient_quota: model credits exhausted".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    // Next read automatically switches Reviewer to antigravity!
    let (status, switched) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert_eq!(switched["mao_phase"], "reviewing");
    assert_eq!(switched["reviewer"]["agent"], "antigravity");
    assert_eq!(switched["reviewer"]["model"], "gemini-4-neon");
    assert_eq!(switched["failover_count"], 1);
    assert_eq!(ag_prompts.lock().unwrap().len(), 1);
    assert!(switched["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "failover"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn account_limits_with_no_extra_credits_but_open_rate_window_is_not_exhausted() {
    use crate::agents::domain::account_limits::{
        AccountLimit, AccountLimitWindow, AccountLimits, Credits,
    };

    let limits = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "sub".into(),
            name: Some("Plus".into()),
            plan_type: Some("plus".into()),
            model_id: None,
            credits: Some(Credits {
                has_credits: Some(false),
                unlimited: Some(false),
                balance: Some("0".into()),
                currency: None,
            }),
            individual_limit: None,
            spend_control_reached: Some(false),
            limit_reached_reason: None,
            windows: vec![AccountLimitWindow {
                id: "5h".into(),
                label: Some("5h".into()),
                unit: "percent".into(),
                used: Some(25.0),
                limit: Some(100.0),
                remaining: Some(75.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    };
    assert!(
        super::is_account_limits_exhausted(&limits, None).is_none(),
        "has_credits=false must not mark an account with remaining rate windows as exhausted"
    );
}

#[test]
fn pi_multi_provider_exhaustion_scopes_per_target_provider_and_requires_all_when_unscoped() {
    use crate::agents::domain::account_limits::{
        AccountLimit, AccountLimitWindow, AccountLimits, Credits,
    };

    let mixed = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![
            AccountLimit {
                id: "pi-deepseek-cny".into(),
                name: Some("DeepSeek (CNY)".into()),
                plan_type: None,
                model_id: None,
                credits: Some(Credits {
                    has_credits: Some(false),
                    unlimited: Some(false),
                    balance: Some("0.00".into()),
                    currency: Some("CNY".into()),
                }),
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: Some("insufficient_balance".into()),
                windows: Vec::new(),
            },
            AccountLimit {
                id: "pi-openai-codex".into(),
                name: Some("OpenAI Codex".into()),
                plan_type: Some("plus".into()),
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: None,
                windows: vec![AccountLimitWindow {
                    id: "primary".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(25.0),
                    limit: Some(100.0),
                    remaining: Some(75.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
            },
        ],
    };

    assert!(
        super::is_account_limits_exhausted(&mixed, None).is_none(),
        "one exhausted Pi provider alongside a healthy provider must not mark Pi exhausted"
    );
    assert_eq!(
        super::is_account_limits_exhausted(&mixed, Some("deepseek/deepseek-chat")),
        Some(("insufficient_balance".into(), false))
    );
    assert!(super::is_account_limits_exhausted(&mixed, Some("openai-codex/gpt-5.4")).is_none());
    assert!(
        super::is_account_limits_exhausted(&mixed, Some("anthropic/claude-sonnet-4")).is_none()
    );

    let all_exhausted = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![
            mixed.limits[0].clone(),
            AccountLimit {
                windows: vec![AccountLimitWindow {
                    id: "primary".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(100.0),
                    limit: Some(100.0),
                    remaining: Some(0.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
                ..mixed.limits[1].clone()
            },
        ],
    };
    assert_eq!(
        super::is_account_limits_exhausted(&all_exhausted, None),
        Some(("insufficient_balance".into(), true))
    );
}

#[tokio::test]
async fn pool_instruction_reaches_coder_on_turn_one_and_failover_skips_same_agent_default_and_persists_task_id(
) {
    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let claude_prompts = claude.prompts.clone();
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "pool-turn1-1".into();
    req.coordinator = "claude".into();
    req.model = Some("anthropic/claude-opus-4-6".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    // Pool includes a model-less `claude` entry BEFORE `codex`: exhausting `claude` with
    // an explicit model must NOT bounce back to `claude (model: None)`!
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: None,
            variant: None,
            machine: None,
        },
    ];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    // Turn 1 coder prompt received the compact Advisor-Coordinator instruction!
    {
        let turn1_prompts = claude_prompts.lock().unwrap();
        assert_eq!(turn1_prompts.len(), 1);
        assert!(
            turn1_prompts[0].contains("Shepherd Lead mode"),
            "expected turn 1 prompt to carry Shepherd Lead instruction: {}",
            turn1_prompts[0]
        );
    }

    // Persisted task_id is saved in SQLite right away.
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let persisted = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.task_id.is_some());

    // Fail primary coder with quota error -> switches straight to codex (skipping claude default),
    // and completing codex with zero workspace changes does NOT misreport the `:failover:` task
    // as an MCP child task!
    let root_tid = persisted.task_id.unwrap();
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: None,
                summary: Some("HTTP 429 rate limit exceeded".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, after_fo) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_fo}");
    assert_eq!(after_fo["coder"]["agent"], "codex");
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
    let fo_tid = after_fo["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["kind"] == "coding")
        .and_then(|s| s["task_id"].as_str())
        .unwrap()
        .to_string();

    // Mark fallback coder done with no git diff -> must skip review (failover child excluded).
    task_store
        .transition(
            &TaskId(fo_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Answered directly, no code changes".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, done) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        done["mao_phase"], "approved",
        "internal failover child task must not force code review when no files changed: {done}"
    );
}

#[tokio::test]
async fn rework_and_second_round_review_reuse_agent_session_without_terminal_session_error() {
    let ws = crate::test_state_dir().join(format!("mao-r2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("main.rs"), "fn main() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1), ("claude_new", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_rev_1", 1), ("codex_new", 1)]);
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "r2-reuse-1".into();
    req.cwd = ws.to_string_lossy().into_owned();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.max_review_rounds = Some(2);

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();
    let task_store = SqliteTaskStore::new(state.db.clone());

    // Round 1 edit -> review #1
    std::fs::write(ws.join("main.rs"), "fn main() { let x = 1; }\n").unwrap();
    task_store
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Round 1 edit".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (_, r1) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(r1["mao_phase"], "reviewing", "{r1}");
    let rev1_tid = r1["run"]["state"]["reviewer_task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Reviewer #1 requests changes -> triggers Rework #2 in existing coder_asid (must NOT fail with TerminalUnknown!)
    task_store
        .transition(
            &TaskId(rev1_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Please print x.\nMAO_VERDICT: CHANGES_REQUESTED".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (_, rw2) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        rw2["mao_phase"], "coding",
        "rework #2 must dispatch into existing coder session without TerminalUnknown: {rw2}"
    );
    let rw2_tid = rw2["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["kind"] == "rework")
        .and_then(|s| s["task_id"].as_str())
        .expect("rework #2 task_id")
        .to_string();

    // Round 2 edit -> Review #2 in existing reviewer_asid (must NOT fail with TerminalUnknown!)
    std::fs::write(ws.join("main.rs"), "fn main() { println!(\"1\"); }\n").unwrap();
    task_store
        .transition(
            &TaskId(rw2_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Printed 1".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (_, r2) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        r2["mao_phase"], "reviewing",
        "review #2 must dispatch cleanly without TerminalUnknown: {r2}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn signal_cascade_preserves_warm_sticky_parent_and_fast_paths_lightweight_qa() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("sticky_s1", now)]);
    let cursor = FakeAgent::new("cursor").with_sessions(&[("cursor_rev", now)]);
    let cursor_prompts = cursor.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(cursor.manager()).await;

    let mut req = request();
    req.client_ref = "sticky-qa-1".into();
    req.goal = "为什么这里重启后会重置？".into();
    req.coordinator = "claude".into();
    req.asid = Some("sticky_s1".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "cursor".into(),
        model: None,
        variant: None,
        machine: None,
    });

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["route_decision"]["cache_warm"], true);
    assert_eq!(started["route_decision"]["action"], "direct_fast");
    assert_eq!(started["skip_review"], true);
    assert_eq!(started["coder"]["agent"], "claude");
    assert_eq!(started["coder"]["asid"], "sticky_s1");

    // Coder completes without editing any files -> fast path accepts directly (0 reviewer calls!)
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Explained root cause cleanly.".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, done) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["mao_phase"], "approved");
    assert_eq!(done["accepted"], true);
    assert!(
        cursor_prompts.lock().unwrap().is_empty(),
        "lightweight Q&A fast path must not spin up a cold reviewer session"
    );
}

#[tokio::test]
async fn on_demand_advisor_consults_different_healthy_agent_without_touching_sticky_parent() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("sticky_main", now)]);
    let cursor = FakeAgent::new("cursor").with_sessions(&[("cursor_adv", now)]);
    let cursor_prompts = cursor.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(cursor.manager()).await;

    let mut req = request();
    req.client_ref = "advisor-1".into();
    req.goal = "Refactor the authentication middleware safely".into();
    req.coordinator = "claude".into();
    req.asid = Some("sticky_main".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "cursor".into(),
        model: None,
        variant: None,
        machine: None,
    });

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();

    // Consult on-demand Advisor -> automatically picks different healthy agent (`cursor`)
    let (status, advising) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/advisor"),
        json!({ "question": "Check whether middleware token rotation has a race condition" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{advising}");
    assert_eq!(advising["advisor"]["agent"], "cursor");
    assert_eq!(advising["advisor"]["running"], true);
    assert_eq!(advising["coder"]["asid"], "sticky_main");
    let adv_tid = advising["advisor"]["task_id"]
        .as_str()
        .expect("advisor task_id")
        .to_string();
    assert_eq!(cursor_prompts.lock().unwrap().len(), 1);
    assert!(cursor_prompts.lock().unwrap()[0].contains("Read-Only Senior Technical Advisor"));

    // Advisor finishes -> summary recorded and advisor step completes
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(adv_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("- Guard token refresh with a single-flight mutex.".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, updated) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["advisor"]["running"], false);
    assert!(updated["advisor"]["summary"]
        .as_str()
        .unwrap_or_default()
        .contains("single-flight mutex"));
    assert!(updated["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "advisor" && s["status"] == "completed"));
}

#[tokio::test]
async fn model_led_orchestration_completes_without_forcing_cold_reviewer() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("lead_main", now)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_rev", now)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "model-led-1".into();
    req.goal = "Implement batch wait support cleanly".into();
    req.coordinator = "claude".into();
    req.asid = Some("lead_main".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_review = Some(false);

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["auto_review"], false);
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Mark the Lead Model task Done.
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Implemented batch wait and verified tests.".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, finished) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    assert_eq!(finished["mao_phase"], "approved");
    assert_eq!(finished["accepted"], true);
    assert_eq!(finished["deliverables"]["verdict"], "model_led");
    assert!(
        codex_prompts.lock().unwrap().is_empty(),
        "Gateway must NOT spawn a cold Reviewer when auto_review is false"
    );
}

#[test]
fn antigravity_model_group_buckets_scope_exhaustion_per_family() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let limits = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![
            AccountLimit {
                id: "antigravity-gemini".into(),
                name: Some("Gemini Models".into()),
                plan_type: Some("Google AI Ultra".into()),
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: None,
                windows: vec![AccountLimitWindow {
                    id: "gemini-5h".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(20.0),
                    limit: Some(100.0),
                    remaining: Some(80.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
            },
            AccountLimit {
                id: "antigravity-3p".into(),
                name: Some("Claude and GPT models".into()),
                plan_type: None,
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: Some("quota_exhausted".into()),
                windows: vec![AccountLimitWindow {
                    id: "3p-5h".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(100.0),
                    limit: Some(100.0),
                    remaining: Some(0.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
            },
        ],
    };

    // Exhausted 3P (Claude/GPT) group must not block Gemini models or whole-agent selection.
    assert!(super::is_account_limits_exhausted(&limits, None).is_none());
    assert!(super::is_account_limits_exhausted(&limits, Some("gemini-4-hydrogen")).is_none());
    let claude_hit = super::is_account_limits_exhausted(&limits, Some("claude-sonnet-5-5"))
        .expect("exhausted 3p group should report model-scoped exhaustion");
    assert!(!claude_hit.1, "single-group hit must not be agent-wide");
}

#[tokio::test]
async fn zero_config_auto_failover_switches_exhausted_coder_to_connected_healthy_agent() {
    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "zero-cfg-fo-1".into();
    req.coordinator = "claude".into();
    req.auto_review = Some(false);
    req.auto_failover = Some(true);
    req.agent_pool = Vec::new(); // Empty pool: should auto-discover connected healthy agents!

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: Some("HTTP 429 rate_limit_error: quota exhausted".into()),
                summary: Some("HTTP 429 rate_limit_error: quota exhausted".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, after_fo) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_fo}");
    assert_eq!(after_fo["coder"]["agent"], "codex");
    assert_eq!(after_fo["failover_count"], 1);
    assert_eq!(after_fo["mao_phase"], "coding");
    let prompts = codex_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("git status"),
        "failover handoff should tell fallback coder to inspect existing workspace diff: {}",
        prompts[0]
    );
}

#[tokio::test]
async fn active_child_subtask_prevents_premature_coder_settlement() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("lead_s1", now)]);
    state.agent_runtime.attach_for_test(claude.manager()).await;

    let mut req = request();
    req.client_ref = "barrier-subtask-1".into();
    req.coordinator = "claude".into();
    req.asid = Some("lead_s1".into());
    req.auto_review = Some(false);

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Insert an active child sub-task (e.g. delegated to a remote machine or subagent).
    let child_id = TaskId("t_child_remote_work_0001".into());
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .insert(&crate::tasks::domain::Task {
            id: child_id.clone(),
            kind: crate::tasks::domain::TaskKind::Delegation,
            goal: "Run remote build on mini".into(),
            cwd: None,
            binding: crate::tasks::domain::TaskBinding::Peer {
                peer_id: "p_mini".into(),
                peer_server_id: "srv_mini".into(),
                remote_task_id: "t_remote_1".into(),
                peer_name: "mini".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: "dev_test".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: Some(TaskId(root_tid.clone())),
            origin: crate::tasks::domain::TaskOrigin::Agent,
            label: Some("mini build".into()),
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: Some("subtask-mini-1".into()),
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();

    // Parent session pauses (`IdleUnconfirmed`) waiting for child notice.
    task_store
        .transition(
            &TaskId(root_tid.clone()),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::IdleUnconfirmed,
                source: "test".into(),
                note: None,
                summary: Some("Waiting for mini build...".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, mid) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{mid}");
    assert_eq!(
        mid["mao_phase"], "coding",
        "must remain coding while child task on mini is still Working"
    );
    assert_eq!(mid["accepted"], false);

    // Once the child task finishes, reconciliation settles cleanly.
    task_store
        .transition(
            &child_id,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Remote build passed on mini".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, done) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["mao_phase"], "approved");
    assert_eq!(done["accepted"], true);
}

#[tokio::test]
async fn on_demand_audit_reviews_existing_session_and_pauses_findings_for_user_rework() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let repo_dir = crate::state_dir()
        .unwrap()
        .join(format!("audit-repo-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&repo_dir).unwrap();
    let run_git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "dev@example.com"]);
    run_git(&["config", "user.name", "Dev"]);
    std::fs::write(repo_dir.join("service.rs"), "pub fn calc() -> i32 { 1 }\n").unwrap();
    run_git(&["add", "service.rs"]);
    run_git(&["commit", "-m", "init"]);
    // Simulate uncommitted coding changes made earlier in an ordinary session!
    std::fs::write(
        repo_dir.join("service.rs"),
        "pub fn calc() -> i32 { 1 / 0 }\n",
    )
    .unwrap();

    let claude = FakeAgent::new("claude").with_sessions(&[("coder_warm", now)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("auditor_s1", now)]);
    let claude_prompts = claude.prompts.clone();
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let (status, audited) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations/audit",
        json!({
            "client_ref": "audit-now-1",
            "cwd": repo_dir.display().to_string(),
            "coordinator": "claude",
            "asid": "coder_warm",
            "reviewer": {
                "agent": "codex",
                "model": "gpt-5-codex",
                "variant": "high"
            },
            "scope": "working",
            "focus": "Check arithmetic safety"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{audited}");
    assert_eq!(audited["mao_phase"], "reviewing");
    assert_eq!(audited["coder"]["asid"], "coder_warm");
    assert!(
        claude_prompts.lock().unwrap().is_empty(),
        "Audit must NOT send a coding prompt to the warm coder session"
    );
    {
        let rev_prompts = codex_prompts.lock().unwrap();
        assert_eq!(rev_prompts.len(), 1);
        assert!(
            rev_prompts[0].contains("1 / 0"),
            "Auditor must receive the existing uncommitted workspace diff: {}",
            rev_prompts[0]
        );
        assert!(rev_prompts[0].contains("Check arithmetic safety"));
    }

    let run_id = audited["run"]["id"].as_str().unwrap().to_string();
    let rev_tid = audited["run"]["state"]["reviewer_task_id"]
        .as_str()
        .unwrap()
        .to_string();
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(rev_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some(
                    "Division by zero found.\nMAO_ISSUE: [HIGH] service.rs:1 | Guard against zero divisor\nMAO_VERDICT: CHANGES_REQUESTED"
                        .into(),
                ),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, paused) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(
        paused["mao_phase"], "changes_requested",
        "On-demand audit must pause with structured findings for developer review instead of editing silently"
    );
    assert_eq!(
        paused["deliverables"]["findings"].as_array().unwrap().len(),
        1
    );
    assert!(claude_prompts.lock().unwrap().is_empty());

    // Developer clicks "Fix selected" -> dispatches rework straight into `coder_warm`!
    let (status, reworked) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/rework"),
        json!({ "selected_findings": [0] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reworked}");
    assert_eq!(reworked["mao_phase"], "coding");
    assert_eq!(claude_prompts.lock().unwrap().len(), 1);
    assert!(claude_prompts.lock().unwrap()[0].contains("service.rs:1"));
}

#[tokio::test]
async fn dual_tier_shepherd_pool_rotates_within_strong_tier_and_injects_worker_quota_briefing() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let state = state();
    let mut claude = FakeAgent::new("claude").with_sessions(&[("claude_lead", 1)]);
    claude.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "weekly".into(),
            name: Some("7-day".into()),
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: Some("quota_exhausted".into()),
            windows: vec![AccountLimitWindow {
                id: "7d".into(),
                label: None,
                unit: "percent".into(),
                used: Some(100.0),
                limit: Some(100.0),
                remaining: Some(0.0),
                window_duration_minutes: Some(10_080),
                resets_at_ms: None,
            }],
        }],
    });
    let mut codex = FakeAgent::new("codex").with_sessions(&[("codex_lead", 1)]);
    codex.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "5h".into(),
            name: None,
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: None,
            windows: vec![AccountLimitWindow {
                id: "5h".into(),
                label: None,
                unit: "percent".into(),
                used: Some(25.0),
                limit: Some(100.0),
                remaining: Some(75.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    });
    let mut opencode = FakeAgent::new("opencode").with_sessions(&[("worker_fast", 1)]);
    opencode.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "monthly".into(),
            name: None,
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: None,
            windows: vec![AccountLimitWindow {
                id: "m".into(),
                label: None,
                unit: "percent".into(),
                used: Some(15.0),
                limit: Some(100.0),
                remaining: Some(85.0),
                window_duration_minutes: Some(43_200),
                resets_at_ms: None,
            }],
        }],
    });

    let codex_prompts = codex.prompts.clone();
    let opencode_prompts = opencode.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state
        .agent_runtime
        .attach_for_test(opencode.manager())
        .await;

    let mut req = request();
    req.client_ref = "shepherd-dual-pool-1".into();
    req.goal = "Implement feature X and verify tests".into();
    req.coordinator = "claude".into();
    req.auto_review = Some(false);
    req.shepherd_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: Some("claude-opus-4-7".into()),
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("openai/gpt-6.2-astra".into()),
            variant: Some("high".into()),
            machine: None,
        },
    ];
    req.agent_pool = vec![ReviewerSpec {
        agent: "opencode".into(),
        model: Some("deepseek/deepseek-flash".into()),
        variant: None,
        machine: None,
    }];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    // Exhausted claude must rotate ONLY within shepherd_pool -> codex (NOT opencode worker!)
    assert_eq!(started["coder"]["agent"], "codex");
    assert_eq!(started["coder"]["model"], "openai/gpt-6.2-astra");
    assert_eq!(started["failover_count"], 1);
    assert!(
        opencode_prompts.lock().unwrap().is_empty(),
        "fast worker pool must not be promoted to Shepherd Lead"
    );
    let sent = codex_prompts.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("Shepherd Lead mode")
            && sent[0].contains("opencode (deepseek/deepseek-flash) [85%]")
            && sent[0].contains("tasks.send"),
        "Shepherd Lead Turn 1 must receive live Worker Pool quota % and tasks.send guidance: {}",
        sent[0]
    );
}

#[tokio::test]
async fn tasks_send_steers_active_worker_and_resumes_settled_warm_worker_session() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let mut worker = FakeAgent::new("codex").with_sessions(&[("worker_warm_s1", now)]);
    worker.sessions[0].status = crate::agents::AgentSessionStatus::Busy;
    let prompts = worker.prompts.clone();
    let deliveries = worker.deliveries.clone();
    state.agent_runtime.attach_for_test(worker.manager()).await;

    let by = TaskPrincipal {
        kind: PrincipalKind::Device,
        id: "owner".into(),
    };
    let tid = TaskId("t_worker_comm_00001".into());
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .insert(&Task {
            id: tid.clone(),
            kind: TaskKind::Delegation,
            goal: "Build initial parser module".into(),
            cwd: Some(std::env::temp_dir().to_string_lossy().into_owned()),
            binding: TaskBinding::AgentSession {
                agent_id: "codex".into(),
                asid: "worker_warm_s1".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: by.clone(),
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: Some("worker".into()),
            requester_name: None,
            session_title: Some("Parser worker".into()),
            mentions: vec![],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();

    // 1. Mid-turn steering while worker is actively running (`Working`).
    let steered = state
        .tasks
        .send_to_task(
            &state,
            &by,
            true,
            &tid,
            "User added requirement: support UTF-8 BOM at start of file.",
            Some("steer"),
        )
        .await
        .unwrap();
    assert_eq!(steered.state, TaskState::Working);
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert!(prompts.lock().unwrap()[0].contains("UTF-8 BOM"));
    assert_eq!(
        deliveries.lock().unwrap().first().cloned().flatten(),
        Some("steer".to_string())
    );

    // 2. Settle worker (`Done`), then send review rework instructions via `send_to_task` -> reopens warm session!
    task_store
        .transition(
            &tid,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Parser complete".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let resumed = state
        .tasks
        .send_to_task(
            &state,
            &by,
            true,
            &tid,
            "Shepherd Review: handle empty slice in parse_header without panicking.",
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.state, TaskState::Working);
    assert_eq!(prompts.lock().unwrap().len(), 2);
    assert!(prompts.lock().unwrap()[1].contains("parse_header"));
}

#[tokio::test]
async fn worker_pool_defaults_apply_model_and_effort_to_tasks_delegate() {
    let state = state();
    let mut req = request();
    req.client_ref = "worker-pool-defaults-1".into();
    req.goal = "Implement #968".into();
    req.coordinator = "codex".into();
    req.model = Some("openai/gpt-6.2-astra".into());
    req.variant = Some("medium".into());
    req.shepherd_pool = vec![ReviewerSpec {
        agent: "codex".into(),
        model: Some("openai/gpt-6.2-astra".into()),
        variant: Some("medium".into()),
        machine: None,
    }];
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("openai/gpt-6.2-sol".into()),
            variant: Some("xhigh".into()),
            machine: None,
        },
        ReviewerSpec {
            agent: "opencode".into(),
            model: Some("opencode-go/deepseek-v4.1-flash".into()),
            variant: Some("max".into()),
            machine: None,
        },
    ];
    let (mut run, _) = super::store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    run.state.coder_asid = Some("shepherd-asid-1".into());
    run.state.worker_statuses = vec![
        super::router::CandidateStatus {
            spec: run.request.agent_pool[0].clone(),
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(50),
            resets_at_ms: None,
        },
        super::router::CandidateStatus {
            spec: run.request.agent_pool[1].clone(),
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(80),
            resets_at_ms: None,
        },
    ];
    super::store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();

    // 1. Omitting agent_id/model/variant inherits Worker #1 (Codex · GPT-6.2-Sol · xhigh).
    let mut bare = crate::tasks::service::DelegateRequest {
        goal: "Subtask A".into(),
        ..Default::default()
    };
    super::apply_worker_pool_defaults(&state.db, Some("shepherd-asid-1"), None, &mut bare, false)
        .await
        .unwrap();
    assert_eq!(bare.agent_id.as_deref(), Some("codex"));
    assert_eq!(bare.model.as_deref(), Some("openai/gpt-6.2-sol"));
    assert_eq!(bare.variant.as_deref(), Some("xhigh"));

    // 2. Naming agent_id="opencode" without model/variant inherits OpenCode's configured model & effort.
    let mut by_agent = crate::tasks::service::DelegateRequest {
        goal: "Subtask B".into(),
        agent_id: Some("opencode".into()),
        ..Default::default()
    };
    super::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut by_agent,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        by_agent.model.as_deref(),
        Some("opencode-go/deepseek-v4.1-flash")
    );
    assert_eq!(by_agent.variant.as_deref(), Some("max"));

    // 3. Naming bare model="gpt-6.2-sol" without variant inherits Worker #1's variant="xhigh".
    let mut bare_model = crate::tasks::service::DelegateRequest {
        goal: "Subtask C".into(),
        agent_id: Some("codex".into()),
        model: Some("gpt-6.2-sol".into()),
        ..Default::default()
    };
    super::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut bare_model,
        false,
    )
    .await
    .unwrap();
    assert_eq!(bare_model.variant.as_deref(), Some("xhigh"));

    // 4. An agent in none of the run's pools is refused, naming the allowed ones.
    let outside = || crate::tasks::service::DelegateRequest {
        goal: "Subtask D".into(),
        agent_id: Some("claude".into()),
        ..Default::default()
    };
    let mut refused = outside();
    let refusal = super::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut refused,
        false,
    )
    .await
    .unwrap_err();
    assert!(refusal.contains("`claude`"), "{refusal}");
    assert!(refusal.ends_with("codex, opencode"), "{refusal}");

    // 5. Once the run has finished, the pools no longer limit a delegation.
    run.state.mao_phase = "approved".into();
    super::store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    let mut after = outside();
    super::apply_worker_pool_defaults(&state.db, Some("shepherd-asid-1"), None, &mut after, false)
        .await
        .unwrap();
    assert_eq!(after.agent_id.as_deref(), Some("claude"));
}

/// A run in "coding" whose coder task is done and left a finished child task,
/// with a reviewer configured: the next pass dispatches the reviewer.
async fn run_ready_for_review(state: &AppState) -> (Run, Task) {
    let ws = crate::test_state_dir().join(format!("ready-for-review-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let mut req = request();
    req.cwd = ws.to_string_lossy().into_owned();
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    let (run, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    let root = insert_task(state, Some(run.task_ref()), None, TaskState::Done).await;
    let child = insert_task(state, None, Some(root.id), TaskState::Done).await;
    (run, child)
}

/// A pass parked inside the reviewer dispatch of a run ready for review, with
/// an advisor task still working.
async fn hold_a_pass(
    state: &AppState,
) -> (
    Run,
    Task,
    crate::test_support::CallGate,
    tokio::task::JoinHandle<(StatusCode, Value)>,
) {
    let gate = crate::test_support::CallGate::new("send_prompt");
    let mut agent = FakeAgent::new("opencode");
    agent.call_gate = Some(gate.clone());
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let (mut run, _) = run_ready_for_review(state).await;
    let root = store::recover(&state.db, run.clone())
        .await
        .unwrap()
        .task_id
        .unwrap();
    let advisor = insert_task(
        state,
        Some(format!("{}:advisor:1", run.task_ref())),
        Some(TaskId(root)),
        TaskState::Working,
    )
    .await;
    run.state.advisor_task_id = Some(advisor.id.0.clone());
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    let pass = tokio::spawn({
        let (state, path) = (state.clone(), format!("/api/orchestrations/{}", run.id));
        async move { call(&state, "token", "GET", &path, Value::Null).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.waiting())
        .await
        .expect("the pass reaches the reviewer dispatch");
    (run, advisor, gate, pass)
}

async fn task_state(state: &AppState, task: &Task) -> TaskState {
    SqliteTaskStore::new(state.db.clone())
        .get(&task.id)
        .await
        .unwrap()
        .unwrap()
        .state
}

#[tokio::test]
async fn cancel_during_a_background_pass_is_not_overwritten() {
    let state = state();
    let (run, advisor, gate, pass) = hold_a_pass(&state).await;
    let path = format!("/api/orchestrations/{}", run.id);
    let cancel = tokio::spawn({
        let (state, path) = (state.clone(), format!("{path}/cancel"));
        async move { call(&state, "token", "POST", &path, Value::Null).await }
    });
    // Cancel stops the run's tasks without waiting for the held pass.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while task_state(&state, &advisor).await != TaskState::Cancelled {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancel stops the tasks while the pass is held");
    assert!(!pass.is_finished());

    gate.release();
    let (status, cancelled) = cancel.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    pass.await.unwrap();
    let (_, view) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(view["mao_phase"], "cancelled", "{view}");
    let (_, again) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(again["mao_phase"], "cancelled");
    assert_eq!(again["rev"], view["rev"]);
}

#[tokio::test]
async fn cancel_answers_202_past_its_wait_and_still_lands() {
    let state = state();
    let (run, _, gate, pass) = hold_a_pass(&state).await;
    let path = format!("/api/orchestrations/{}", run.id);
    let (status, queued) = call(
        &state,
        "token",
        "POST",
        &format!("{path}/cancel"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");

    gate.release();
    pass.await.unwrap();
    let (_, view) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(view["mao_phase"], "cancelled", "{view}");
}

#[tokio::test]
async fn another_paired_device_can_request_rework() {
    let state = state();
    let agent = FakeAgent::new("opencode").with_sessions(&[("coder-s", 1)]);
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let (mut run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Done).await;
    store::set_task_id(&state.db, run.id.clone(), root.id.0.clone())
        .await
        .unwrap();
    run.state.mao_phase = "changes_requested".into();
    run.state.coder_asid = Some("coder-s".into());
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{}/rework", run.id);
    let (status, reworked) = call(&state, "other-token", "POST", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{reworked}");
    assert_eq!(reworked["mao_phase"], "coding");
    assert_eq!(reworked["round"], 2);
    assert!(prompts
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.contains("Shepherd Manual Rework")));
}

#[tokio::test]
async fn another_paired_device_can_cancel_and_approve() {
    let state = state();
    let (first, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let mut second_request = request();
    second_request.client_ref = "request-2".into();
    let (second, _) = store::reserve(&state.db, "owner".into(), second_request)
        .await
        .unwrap();

    let approve = format!("/api/orchestrations/{}/approve", first.id);
    let cancel = format!("/api/orchestrations/{}/cancel", second.id);
    for path in [&approve, &cancel] {
        let (status, denied) = call(&state, "peer-token", "POST", path, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
        assert_eq!(denied["error"]["code"], "peer_forbidden");
    }

    let (status, approved) = call(&state, "other-token", "POST", &approve, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["mao_phase"], "approved");
    let (status, cancelled) = call(&state, "other-token", "POST", &cancel, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["mao_phase"], "cancelled");
}

async fn run_event_count(state: &AppState, run_id: &str) -> i64 {
    let run_id = run_id.to_owned();
    state
        .db
        .call(move |db| {
            Ok(db.query_row(
                "SELECT COUNT(1) FROM run_events WHERE run_id=?1",
                [run_id],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unchanged_pass_assigns_no_revision() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    insert_task(&state, Some(run.task_ref()), None, TaskState::Working).await;
    let path = format!("/api/orchestrations/{}", run.id);
    // The first pass binds the task and records it on the coding step.
    let (_, first) = call(&state, "token", "GET", &path, Value::Null).await;
    assert!(first["rev"].as_u64().unwrap() > 0, "{first}");
    let events = run_event_count(&state, &run.id).await;

    let (_, again) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(again["rev"], first["rev"]);
    assert_eq!(run_event_count(&state, &run.id).await, events);
}

#[tokio::test]
async fn state_changed_before_a_failing_step_is_still_committed() {
    let state = state();
    let gate = crate::test_support::CallGate::new("send_prompt");
    let mut agent = FakeAgent::new("opencode");
    agent.call_gate = Some(gate.clone());
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let (run, child) = run_ready_for_review(&state).await;
    let path = format!("/api/orchestrations/{}", run.id);

    let pass = tokio::spawn({
        let (state, path) = (state.clone(), path.clone());
        async move { call(&state, "token", "GET", &path, Value::Null).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.waiting())
        .await
        .expect("the pass reaches the reviewer dispatch");
    // The reviewer is being delegated; make the tree read after it fail.
    state
        .db
        .call(move |db| {
            db.execute(
                "UPDATE tasks SET binding='{\"kind\":\"unknown\"}' WHERE id=?1",
                [child.id.0],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    gate.release();
    let (status, failed) = pass.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{failed}");

    let stored = store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state.mao_phase, "reviewing");
    let reviewer_task = stored
        .state
        .reviewer_task_id
        .clone()
        .expect("reviewer task recorded");
    let step = stored.state.steps.last().unwrap();
    assert_eq!(step.kind, "review");
    assert_eq!(step.task_id.as_deref(), Some(reviewer_task.as_str()));
}

#[tokio::test]
async fn listing_skips_a_run_whose_lock_is_held() {
    let state = state();
    let (run, _, gate, pass) = hold_a_pass(&state).await;
    let (status, listed) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call(&state, "token", "GET", "/api/orchestrations", Value::Null),
    )
    .await
    .expect("the list does not wait for the held run");
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["runs"][0]["id"], run.id);
    assert_eq!(listed["runs"][0]["state"]["mao_phase"], "coding");
    gate.release();
    pass.await.unwrap();
}

#[tokio::test]
async fn a_run_skipped_while_locked_is_reconciled_when_the_lock_is_released() {
    let state = state();
    let (run, _, gate, pass) = hold_a_pass(&state).await;
    super::spawn_reconciler(state.clone());

    // The reviewer the held pass is delegating finishes, and its event reaches
    // the background loop while the run's lock is held.
    let root = store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap()
        .task_id
        .unwrap();
    let review_ref = format!("{}:review:1", run.task_ref());
    let reviewer = state
        .tasks
        .tree(&TaskId(root), None, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.client_ref.as_deref() == Some(review_ref.as_str()))
        .expect("the held pass delegated the reviewer");
    let reviewer = SqliteTaskStore::new(state.db.clone())
        .get(&TaskId(reviewer.task_id))
        .await
        .unwrap()
        .unwrap();
    state
        .tasks
        .settle(
            &reviewer,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Looks right.\nMAO_VERDICT: APPROVED".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !super::routes::is_marked_skipped(&run.id) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the background loop skips the locked run");

    gate.release();
    pass.await.unwrap();
    // No client reads the run. The cap stays under the loop's 4 s tick, so
    // only the pass run on release can approve it.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let stored = store::read(&state.db, run.id.clone())
                .await
                .unwrap()
                .unwrap();
            if stored.state.mao_phase == "approved" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the skipped run is reconciled once its lock is released");
}

#[tokio::test]
async fn cancel_stops_a_live_rework_task() {
    let state = state();
    let (mut run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Done).await;
    store::set_task_id(&state.db, run.id.clone(), root.id.0.clone())
        .await
        .unwrap();
    let rework = insert_task(
        &state,
        Some(format!("{}:rework:2", run.task_ref())),
        Some(root.id.clone()),
        TaskState::Working,
    )
    .await;
    run.state.round = 2;
    run.state.reviewed_round = 1;
    run.state.steps.push(super::PipelineStep {
        kind: "rework".into(),
        round: 2,
        title: "Rework #2 · opencode".into(),
        detail: "Fix edge case".into(),
        status: "running".into(),
        asid: None,
        task_id: Some(rework.id.0.clone()),
        time_ms: 2,
    });
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{}/cancel", run.id);
    let (status, cancelled) = call(&state, "token", "POST", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["mao_phase"], "cancelled");
    assert_eq!(task_state(&state, &rework).await, TaskState::Cancelled);
}

/// A tool call `name` in a Lead session's timeline, answered `output`.
fn lead_call(
    n: usize,
    name: &str,
    input: Value,
    output: Value,
) -> crate::agents::domain::TimelineItem {
    serde_json::from_value(json!({
        "id": format!("i{n}"), "message_id": format!("m{n}"), "role": "assistant",
        "seq": n, "updated_ms": n,
        "part": {
            "type": "tool", "id": format!("c{n}"), "name": name,
            "input": input, "output": output,
            "state": "completed", "status": "completed"
        }
    }))
    .unwrap()
}

/// A delegate result as the tool returns it: a text part holding the task
/// view as JSON, a free-text goal included.
fn delegated(task: &Task, goal: &str) -> Value {
    let view = json!({ "goal": goal, "state": "working", "task_id": task.id.0 });
    json!([{ "type": "text", "text": view.to_string() }])
}

/// A working run `client_ref` whose Lead is session `lead`.
async fn working_run(state: &AppState, client_ref: &str, lead: &str) -> Run {
    let mut req = request();
    req.client_ref = client_ref.into();
    let (mut run, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    let root = insert_task(state, Some(run.task_ref()), None, TaskState::Working).await;
    store::set_task_id(&state.db, run.id.clone(), root.id.0.clone())
        .await
        .unwrap();
    run.state.coder_asid = Some(lead.into());
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    run
}

async fn set_created(state: &AppState, task: &Task, created_ms: u64) {
    let id = task.id.0.clone();
    state
        .db
        .call(move |db| {
            db.execute(
                "UPDATE tasks SET created_ms=?1 WHERE id=?2",
                rusqlite::params![created_ms as i64, id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn cancel_run(state: &AppState, run: &Run) {
    let path = format!("/api/orchestrations/{}/cancel", run.id);
    let (status, cancelled) = call(state, "token", "POST", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["mao_phase"], "cancelled");
}

#[tokio::test]
async fn cancel_stops_the_tasks_the_lead_delegated() {
    let state = state();
    // Delegated by the Lead: no parent, and the run record names it nowhere.
    // It belongs to the run only through the Lead session's delegate call,
    // whose result each agent wraps its own way.
    let as_text = insert_task(&state, None, None, TaskState::Working).await;
    let as_mcp_result = insert_task(&state, None, None, TaskState::Working).await;
    let as_content_part = insert_task(&state, None, None, TaskState::Working).await;
    let view = |task: &Task| json!({ "goal": "parser", "task_id": task.id.0 }).to_string();
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("lead-s", 1)]);
    agent.session_timelines.insert(
        "lead-s".into(),
        vec![
            lead_call(
                1,
                "muqun_tasks_delegate",
                json!({ "goal": "write the parser" }),
                delegated(&as_text, "write the parser"),
            ),
            // The MCP result object itself, as a Codex Lead stores it.
            lead_call(
                2,
                "muqun:tasks.delegate",
                json!({ "goal": "parser" }),
                json!({
                    "content": [{ "type": "text", "text": view(&as_mcp_result) }],
                    "structuredContent": null,
                    "_meta": null
                }),
            ),
            // A content part, as an ACP agent sends it.
            lead_call(
                3,
                "muqun_tasks_delegate",
                json!({ "goal": "parser" }),
                json!([{
                    "type": "content",
                    "content": { "type": "text", "text": view(&as_content_part) }
                }]),
            ),
        ],
    );
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let run = working_run(&state, "request-1", "lead-s").await;
    // Created with the run, as a real delegation is.
    for worker in [&as_text, &as_mcp_result, &as_content_part] {
        set_created(&state, worker, run.created_ms).await;
    }

    cancel_run(&state, &run).await;
    for worker in [&as_text, &as_mcp_result, &as_content_part] {
        assert_eq!(task_state(&state, worker).await, TaskState::Cancelled);
    }
}

/// Stop takes only the tasks a Lead started: an id it waits on, or that
/// shows up in a goal or a command's output, may be another run's worker.
#[tokio::test]
async fn stopping_a_run_leaves_another_runs_worker_alone() {
    let state = state();
    let worker_a = insert_task(&state, None, None, TaskState::Working).await;
    let worker_b = insert_task(&state, None, None, TaskState::Working).await;
    let a = &worker_a.id.0;
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("lead-a", 1), ("lead-b", 2)]);
    agent.session_timelines.insert(
        "lead-a".into(),
        vec![lead_call(
            1,
            "muqun_tasks_delegate",
            json!({ "goal": "parser" }),
            delegated(&worker_a, "parser"),
        )],
    );
    agent.session_timelines.insert(
        "lead-b".into(),
        vec![
            lead_call(
                1,
                "muqun_tasks_delegate",
                json!({ "goal": format!("check how {a} is doing") }),
                delegated(&worker_b, &format!("check how {a} is doing")),
            ),
            lead_call(
                2,
                "muqun_tasks_wait",
                json!({ "task_id": a }),
                json!({ "task_id": a, "state": "working" }),
            ),
            lead_call(
                3,
                "muqun_exec_run",
                json!({ "command": "muqun tasks list" }),
                json!(format!("{a}  working  parser")),
            ),
        ],
    );
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let run_a = working_run(&state, "request-a", "lead-a").await;
    let run_b = working_run(&state, "request-b", "lead-b").await;
    set_created(&state, &worker_a, run_a.created_ms).await;
    set_created(&state, &worker_b, run_b.created_ms).await;

    cancel_run(&state, &run_b).await;
    assert_eq!(task_state(&state, &worker_b).await, TaskState::Cancelled);
    assert_eq!(task_state(&state, &worker_a).await, TaskState::Working);
}

/// A Lead session that delegated many times before the run still has the
/// run's newest delegation stopped; the older ones are not the run's.
#[tokio::test]
async fn cancel_reaches_a_fresh_delegation_behind_many_older_ones() {
    let state = state();
    let mut older = Vec::new();
    for _ in 0..30 {
        older.push(insert_task(&state, None, None, TaskState::Working).await);
    }
    let fresh = insert_task(&state, None, None, TaskState::Working).await;
    let mut timeline: Vec<_> = older
        .iter()
        .enumerate()
        .map(|(n, task)| {
            lead_call(
                n + 1,
                "muqun_tasks_delegate",
                json!({ "goal": "earlier work" }),
                delegated(task, "earlier work"),
            )
        })
        .collect();
    timeline.push(lead_call(
        older.len() + 1,
        "muqun_tasks_delegate",
        json!({ "goal": "this run's work" }),
        delegated(&fresh, "this run's work"),
    ));
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("lead-s", 1)]);
    agent.session_timelines.insert("lead-s".into(), timeline);
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let run = working_run(&state, "request-1", "lead-s").await;
    set_created(&state, &fresh, run.created_ms).await;

    cancel_run(&state, &run).await;
    assert_eq!(task_state(&state, &fresh).await, TaskState::Cancelled);
    assert_eq!(task_state(&state, &older[0]).await, TaskState::Working);
}

/// A cancel from a screen that has not seen the run finish leaves the run as
/// it ended: same phase, same revision, no event, no task stopped.
#[tokio::test]
async fn cancel_of_a_finished_run_changes_nothing() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Done).await;
    store::set_task_id(&state.db, run.id.clone(), root.id.0.clone())
        .await
        .unwrap();
    let live = insert_task(
        &state,
        Some(format!("{}:rework:2", run.task_ref())),
        Some(root.id.clone()),
        TaskState::Working,
    )
    .await;
    let path = format!("/api/orchestrations/{}", run.id);

    // Approved by the person.
    let (status, approved) = call(
        &state,
        "token",
        "POST",
        &format!("{path}/approve"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["attention"]["state"], "done", "{approved}");
    let events = run_event_count(&state, &run.id).await;
    let (status, cancelled) = call(
        &state,
        "other-token",
        "POST",
        &format!("{path}/cancel"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["mao_phase"], "approved", "{cancelled}");
    assert_eq!(cancelled["rev"], approved["rev"]);
    assert_eq!(cancelled["attention"], approved["attention"]);
    assert_eq!(run_event_count(&state, &run.id).await, events);
    assert_eq!(task_state(&state, &live).await, TaskState::Working);

    // Completed by the model.
    let mut stored = store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap();
    stored.state.verdict = Some("model_led".into());
    store::commit(&state.db, run.id.clone(), stored.state.clone(), "test")
        .await
        .unwrap();
    let (_, completed) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(completed["attention"]["state"], "done", "{completed}");
    let events = run_event_count(&state, &run.id).await;
    let (status, cancelled) = call(
        &state,
        "token",
        "POST",
        &format!("{path}/cancel"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["mao_phase"], "approved", "{cancelled}");
    assert_eq!(
        cancelled["deliverables"]["verdict"], "model_led",
        "{cancelled}"
    );
    assert_eq!(cancelled["attention"]["code"], "completed_model_led");
    assert_eq!(cancelled["rev"], completed["rev"]);
    assert_eq!(run_event_count(&state, &run.id).await, events);
    let steps = cancelled["steps"].as_array().unwrap();
    assert!(
        steps.iter().all(|step| step["title"] != "Stopped"),
        "{cancelled}"
    );
    assert_eq!(task_state(&state, &live).await, TaskState::Working);
}

fn task_view(
    id: &str,
    client_ref: Option<String>,
    state: TaskState,
) -> crate::tasks::service::TaskView {
    crate::tasks::service::TaskView {
        task_id: id.into(),
        state,
        kind: TaskKind::Delegation,
        goal: "bounded work".into(),
        summary: None,
        exit_code: None,
        binding: TaskBinding::None,
        created_ms: 1,
        updated_ms: 1,
        reopened_ms: None,
        reopen_count: 0,
        parent_task_id: None,
        origin: Default::default(),
        label: None,
        title: id.into(),
        requested_by: None,
        children: Default::default(),
        progress: None,
        peer_reachable: None,
        peer_last_seen_ms: None,
        mentions: Vec::new(),
        client_ref,
        model: None,
        variant: None,
        reason: None,
    }
}

fn failed_step(detail: &str) -> super::PipelineStep {
    super::PipelineStep {
        kind: "coding".into(),
        round: 1,
        title: "Coding".into(),
        detail: detail.into(),
        status: "failed".into(),
        asid: None,
        task_id: None,
        time_ms: 1,
    }
}

#[test]
fn attention_follows_the_run_state() {
    use super::attention::{attention, Attention, AttentionParams};
    use TaskState::{Done, Waiting, Working};
    let run_in = |phase: &str, edit: &dyn Fn(&mut super::RunState)| {
        let mut state = super::RunState {
            mao_phase: phase.into(),
            round: 2,
            max_rounds: 3,
            ..Default::default()
        };
        edit(&mut state);
        Run {
            id: "o_1".into(),
            owner: "owner".into(),
            request: request(),
            created_ms: 1,
            task_id: Some("root".into()),
            state,
            rev: 4,
        }
    };
    let none = |_: &mut super::RunState| {};
    let internal = Some("orchestration:o_1:review:1".to_owned());
    let no_params = AttentionParams::default();
    let round_of = |round, max_rounds| AttentionParams {
        round: Some(round),
        max_rounds,
        count: None,
    };
    let expect = |state: &'static str,
                  line: &str,
                  actions: &[&'static str],
                  code: &'static str,
                  params: AttentionParams| Attention {
        state,
        line: line.into(),
        actions: actions.to_vec(),
        code,
        params,
    };
    let cases = [
        (
            "approved by the reviewer",
            run_in("approved", &none),
            vec![task_view("root", None, Done)],
            expect("done", "Approved", &[], "approved", no_params),
        ),
        (
            "approved by the lead",
            run_in("approved", &|s| s.verdict = Some("model_led".into())),
            vec![],
            expect(
                "done",
                "Completed (model-led)",
                &[],
                "completed_model_led",
                no_params,
            ),
        ),
        (
            "cancelled, even with a session still waiting",
            run_in("cancelled", &none),
            vec![task_view("root", None, Waiting)],
            expect("cancelled", "Stopped", &[], "cancelled", no_params),
        ),
        (
            "failed: the last failed step says why",
            run_in("failed", &|s| {
                s.steps = vec![failed_step("first"), failed_step("Coder crashed")];
                s.steps.push(super::PipelineStep {
                    status: "done".into(),
                    ..failed_step("later, not failed")
                });
            }),
            vec![],
            expect("failed", "Coder crashed", &["rework"], "failed", no_params),
        ),
        (
            "failed: a failed step without detail",
            run_in("failed", &|s| s.steps = vec![failed_step("")]),
            vec![],
            expect("failed", "Failed", &["rework"], "failed", no_params),
        ),
        (
            "failed as the coder failure path leaves it: the reason, not the goal",
            run_in("failed", &|s| {
                s.steps = vec![failed_step("Investigate terminal delay and verify the fix")];
                s.review_summary =
                    Some("\n  Coder task failed: provider quota exhausted  \nstack trace".into());
            }),
            vec![],
            expect(
                "failed",
                "Coder task failed: provider quota exhausted",
                &["rework"],
                "failed",
                no_params,
            ),
        ),
        (
            "changes requested",
            run_in("changes_requested", &none),
            vec![task_view("root", None, Waiting)],
            expect(
                "needs_you",
                "Review requested changes (round 2 of 3)",
                &["rework", "approve", "cancel"],
                "changes_requested",
                round_of(2, Some(3)),
            ),
        ),
        (
            "a waiting session while reviewing",
            run_in("reviewing", &none),
            vec![
                task_view("root", None, Done),
                task_view("review", internal.clone(), Waiting),
            ],
            expect(
                "needs_you",
                "A session is waiting for your answer",
                &["cancel"],
                "waiting_answer",
                no_params,
            ),
        ),
        (
            "a waiting session wins over working sub-tasks",
            run_in("coding", &none),
            vec![
                task_view("root", None, Working),
                task_view("a", None, Waiting),
                task_view("b", None, Working),
                task_view("c", None, Working),
            ],
            expect(
                "needs_you",
                "A session is waiting for your answer",
                &["cancel"],
                "waiting_answer",
                no_params,
            ),
        ),
        (
            "coding with sub-tasks; root, step tasks and finished ones do not count",
            run_in("coding", &none),
            vec![
                task_view("root", None, Working),
                task_view("review", internal.clone(), Working),
                task_view("a", None, Working),
                task_view("b", None, TaskState::Queued),
                task_view("c", None, Done),
            ],
            expect(
                "waiting_children",
                "Waiting for 2 sub-task(s)",
                &["cancel"],
                "waiting_children",
                AttentionParams {
                    count: Some(2),
                    ..AttentionParams::default()
                },
            ),
        ),
        (
            "reviewing",
            run_in("reviewing", &none),
            vec![
                task_view("root", None, Done),
                task_view("review", internal.clone(), Working),
            ],
            expect(
                "working",
                "Reviewing (round 2 of 3)",
                &["cancel"],
                "reviewing",
                round_of(2, Some(3)),
            ),
        ),
        (
            "coding alone",
            run_in("coding", &none),
            vec![
                task_view("root", None, Working),
                task_view("review", internal, Working),
            ],
            expect(
                "working",
                "Working (round 2)",
                &["cancel"],
                "working",
                round_of(2, None),
            ),
        ),
        (
            "coding with an idle sub-task: nothing waits on it",
            run_in("coding", &none),
            vec![
                task_view("root", None, Working),
                task_view("a", None, TaskState::IdleUnconfirmed),
            ],
            expect(
                "working",
                "Working (round 2)",
                &["cancel"],
                "working",
                round_of(2, None),
            ),
        ),
    ];
    for (case, run, tasks, expected) in cases {
        assert_eq!(attention(&run, &tasks), expected, "{case}");
    }
}

#[tokio::test]
async fn a_committed_change_is_published_once_with_its_revision() {
    use tokio::sync::broadcast::error::TryRecvError;
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let mut events = state.orchestration_events.subscribe();

    let path = format!("/api/orchestrations/{}", run.id);
    let (status, approved) = call(
        &state,
        "token",
        "POST",
        &format!("{path}/approve"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
        .await
        .expect("the approval is published")
        .unwrap();
    let event = run_update(event);
    assert_eq!(event.run_id, run.id);
    assert_eq!(json!(event.rev), event.view["rev"]);
    assert_eq!(event.view["mao_phase"], "approved");
    assert_eq!(event.view["attention"]["state"], "done");

    // The view is the run as a client reads it; reading changes nothing.
    let (_, read) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(read, event.view);
    call(&state, "token", "GET", &path, Value::Null).await;
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn listed_runs_carry_rev_and_attention() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Working).await;
    insert_task(&state, None, Some(root.id), TaskState::Working).await;

    let (status, listed) = call(&state, "token", "GET", "/api/orchestrations", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let item = &listed["runs"][0];
    assert_eq!(item["id"], run.id);
    let (_, read) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{}", run.id),
        Value::Null,
    )
    .await;
    assert_eq!(item["rev"], read["rev"]);
    // The copy a run keeps to notice attention changes stays internal.
    assert!(item["state"].get("attention").is_none(), "{item}");
    assert!(read["run"]["state"].get("attention").is_none(), "{read}");
    let stored = store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.state.attention.map(|mark| mark.state).as_deref(),
        Some("waiting_children")
    );
    assert_eq!(item["attention"], read["attention"]);
    assert_eq!(
        item["attention"],
        json!({
            "state": "waiting_children",
            "line": "Waiting for 1 sub-task(s)",
            "actions": ["cancel"],
            "code": "waiting_children",
            "params": {"count": 1}
        })
    );
}

#[tokio::test]
async fn a_task_change_that_moves_attention_commits_and_publishes_once() {
    use tokio::sync::broadcast::error::TryRecvError;
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Working).await;
    let child = insert_task(&state, None, Some(root.id), TaskState::Working).await;
    let path = format!("/api/orchestrations/{}", run.id);
    let (_, before) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(before["attention"]["state"], "waiting_children", "{before}");
    let mut events = state.orchestration_events.subscribe();

    // The child asks the user something; nothing about the run itself moves.
    state
        .tasks
        .settle(
            &child,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Waiting,
                source: "test".into(),
                note: None,
                summary: None,
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();
    let (_, after) = call(&state, "token", "GET", &path, Value::Null).await;
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
        .await
        .expect("the attention change is published")
        .unwrap();
    let event = run_update(event);
    assert_eq!(
        event.view["attention"]["state"], "needs_you",
        "{}",
        event.view
    );
    assert_eq!(event.rev, before["rev"].as_u64().unwrap() + 1);
    assert_eq!(after["rev"], json!(event.rev));
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

    let (_, again) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(again["rev"], after["rev"]);
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
}

const SETTINGS: &str = "/api/orchestrations/settings";

async fn put_settings(state: &AppState, token: &str, body: Value) -> (StatusCode, Value) {
    call(state, token, "PUT", SETTINGS, body).await
}

async fn stored_settings(state: &AppState) -> Value {
    let (status, settings) = call(state, "token", "GET", SETTINGS, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    settings
}

#[tokio::test]
async fn settings_round_trip_and_revision() {
    let state = state();
    assert_eq!(
        stored_settings(&state).await,
        json!({"rev": 0, "enabled": false, "shepherd_pool": [], "agent_pool": []})
    );

    let (status, written) = put_settings(
        &state,
        "token",
        json!({"enabled":true,"shepherd_pool":[{"agent":"claude","model":"opus"}],"agent_pool":[{"agent":"codex"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{written}");
    let expected = json!({
        "rev": 1,
        "enabled": true,
        "shepherd_pool": [{"agent": "claude", "model": "opus"}],
        "agent_pool": [{"agent": "codex"}],
    });
    assert_eq!(written, expected);
    assert_eq!(stored_settings(&state).await, expected);

    let (status, disabled) = put_settings(&state, "token", json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    let mut expected = expected;
    expected["rev"] = json!(2);
    expected["enabled"] = json!(false);
    assert_eq!(disabled, expected);

    let (status, again) = put_settings(&state, "token", json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, expected);
    assert_eq!(stored_settings(&state).await, expected);
}

#[tokio::test]
async fn settings_write_with_a_stale_base_rev_is_refused() {
    let state = state();
    put_settings(&state, "token", json!({"enabled": true})).await;
    let before = stored_settings(&state).await;
    let (status, refused) = put_settings(
        &state,
        "token",
        json!({"enabled": false, "agent_pool": [{"agent": "codex"}], "base_rev": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["rev"], 1);
    assert_eq!(refused, before);
    assert_eq!(stored_settings(&state).await, before);
}

#[tokio::test]
async fn settings_reject_invalid_pools() {
    let state = state();
    put_settings(&state, "token", json!({"agent_pool": [{"agent": "codex"}]})).await;
    let before = stored_settings(&state).await;
    let thirteen: Vec<Value> = (0..13).map(|i| json!({"agent": format!("a{i}")})).collect();
    for body in [
        json!({"enabled": true, "shepherd_pool": thirteen}),
        json!({"enabled": true, "agent_pool": [{"agent": ""}]}),
        json!({"enabled": true, "agent_pool": [{"agent": "codex", "effort": "high"}]}),
        json!({"enabled": true, "pools": []}),
    ] {
        let (status, refused) = put_settings(&state, "token", body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {refused}");
        assert_eq!(stored_settings(&state).await, before, "{body}");
    }
}

#[tokio::test]
async fn another_paired_device_can_change_settings() {
    let state = state();
    let (status, _) = put_settings(&state, "token", json!({"enabled": true})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, written) = put_settings(
        &state,
        "other-token",
        json!({"agent_pool": [{"agent": "codex"}], "base_rev": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{written}");
    assert_eq!(written["rev"], 2);
    assert_eq!(written["enabled"], true);

    let (status, denied) = put_settings(&state, "peer-token", json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["error"]["code"], "peer_forbidden");
    assert_eq!(stored_settings(&state).await["rev"], 2);
}

/// Healthy agents able to run the Lead.
async fn attach_lead_candidates(state: &AppState, kinds: &[&'static str]) {
    for kind in kinds {
        let asid = format!("{kind}_s1");
        let (kind, asid) = (*kind, asid.as_str());
        let mut agent = FakeAgent::new(kind).with_sessions(&[(asid, 1)]);
        agent.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
        state.agent_runtime.attach_for_test(agent.manager()).await;
    }
}

#[tokio::test]
async fn start_without_pools_uses_the_stored_pools() {
    let state = state();
    // The coordinator `request()` names is not connected, so the Lead comes
    // from the pools.
    attach_lead_candidates(&state, &["claude"]).await;
    let (status, _) = put_settings(
        &state,
        "token",
        json!({"shepherd_pool":[{"agent":"claude","model":"opus"}],"agent_pool":[{"agent":"codex"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let body = json!(request());
    assert!(body.get("shepherd_pool").is_none() && body.get("agent_pool").is_none());
    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let stored = store::read(&state.db, started["run"]["id"].as_str().unwrap().into())
        .await
        .unwrap()
        .unwrap();
    let spec = |agent: &str, model: Option<&str>| ReviewerSpec {
        agent: agent.into(),
        model: model.map(Into::into),
        variant: None,
        machine: None,
    };
    assert_eq!(
        stored.request.shepherd_pool,
        vec![spec("claude", Some("opus"))]
    );
    assert_eq!(stored.request.agent_pool, vec![spec("codex", None)]);
    assert_eq!(started["coder"]["agent"], "claude", "{started}");
    assert_eq!(started["coder"]["model"], "opus");
}

#[tokio::test]
async fn start_with_pools_ignores_the_stored_pools() {
    let state = state();
    attach_lead_candidates(&state, &["opencode", "claude"]).await;
    put_settings(
        &state,
        "token",
        json!({"shepherd_pool":[{"agent":"claude","model":"opus"}],"agent_pool":[{"agent":"codex"}]}),
    )
    .await;

    let mut body = json!(request());
    body["agent_pool"] = json!([{"agent": "opencode"}]);
    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let stored = store::read(&state.db, started["run"]["id"].as_str().unwrap().into())
        .await
        .unwrap()
        .unwrap();
    assert!(stored.request.shepherd_pool.is_empty());
    assert_eq!(
        stored.request.agent_pool,
        vec![ReviewerSpec {
            agent: "opencode".into(),
            model: None,
            variant: None,
            machine: None,
        }]
    );
    assert_eq!(started["coder"]["agent"], "opencode", "{started}");
}

fn run_update(event: super::events::OrchestrationEvent) -> super::events::OrchestrationUpdated {
    match event {
        super::events::OrchestrationEvent::Updated(update) => update,
        other => panic!("expected a run update, got {other:?}"),
    }
}

#[tokio::test]
async fn a_session_starting_to_wait_is_published_without_waiting_for_the_tick() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Working).await;
    let child = insert_task(&state, None, Some(root.id), TaskState::Working).await;
    let path = format!("/api/orchestrations/{}", run.id);
    call(&state, "token", "GET", &path, Value::Null).await;
    let mut events = state.orchestration_events.subscribe();
    super::spawn_reconciler(state.clone());
    // Past the loop's first, immediate tick; its next is 4 s away.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    state
        .tasks
        .settle(
            &child,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Waiting,
                source: "test".into(),
                note: None,
                summary: None,
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .expect("the task event triggers a pass before the next tick")
        .unwrap();
    assert_eq!(run_update(event).view["attention"]["state"], "needs_you");
}

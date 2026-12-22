mod decide;
mod intake;
mod kernel;
mod pools;
mod wire;

use crate::orchestration::Phase;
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

pub(super) fn request() -> Start {
    Start {
        client_ref: "request-1".into(),
        goal: "Investigate terminal delay and verify the fix".into(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        coordinator: "opencode".into(),
        preferred_coordinator: None,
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

pub(super) fn state() -> AppState {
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

    // Approving work under way is not offered: refused, the run unchanged.
    let (status, refused) = call(&state, "token", "POST", &approve_path, Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "action_unavailable");
    assert_eq!(refused["run"]["mao_phase"], "coding");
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

#[test]
fn opencode_go_exhaustion_never_blocks_third_party_provider_models_or_other_configured_providers() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let go_exhausted_only = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "opencode-go".into(),
            name: Some("OpenCode Go".into()),
            plan_type: Some("Go".into()),
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: Some("quota_exhausted".into()),
            windows: vec![AccountLimitWindow {
                id: "rolling".into(),
                label: None,
                unit: "percent".into(),
                used: Some(100.0),
                limit: Some(100.0),
                remaining: Some(0.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    };

    // Third-party provider models (e.g. Nexus Fireworks, OpenRouter, Anthropic)
    // and OpenCode API models must neither be marked exhausted nor report 0%.
    assert!(super::is_account_limits_exhausted(
        &go_exhausted_only,
        Some("nexus-fireworks/nexus-auto")
    )
    .is_none());
    assert_eq!(
        super::account_limits_min_remaining_pct(
            &go_exhausted_only,
            Some("nexus-fireworks/nexus-auto")
        ),
        None
    );
    assert!(
        super::is_account_limits_exhausted(&go_exhausted_only, Some("openrouter/deepseek-v3"))
            .is_none()
    );

    // Explicit `opencode-go/...` models DO observe the OpenCode Go quota.
    assert_eq!(
        super::is_account_limits_exhausted(&go_exhausted_only, Some("opencode-go/glm-5")),
        Some(("quota_exhausted".into(), false))
    );
    assert_eq!(
        super::account_limits_min_remaining_pct(&go_exhausted_only, Some("opencode-go/glm-5")),
        Some(0.0)
    );

    // When OpenCode also has third-party providers configured (`ordinary_usage_allowed = Some(true)`),
    // even unpinned `target_model = None` ("Use agent default") remains usable.
    let go_exhausted_with_other_providers = AccountLimits {
        ordinary_usage_allowed: Some(true),
        ..go_exhausted_only
    };
    assert!(super::is_account_limits_exhausted(&go_exhausted_with_other_providers, None).is_none());
    assert_eq!(
        super::account_limits_min_remaining_pct(&go_exhausted_with_other_providers, None),
        None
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
    req.model = Some("claude-opus-4-7".into());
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
    super::admission::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut bare,
        false,
    )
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
    super::admission::apply_worker_pool_defaults(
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
    super::admission::apply_worker_pool_defaults(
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
    let refusal = super::admission::apply_worker_pool_defaults(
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
    run.state.mao_phase = Phase::Approved;
    super::store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    let mut after = outside();
    super::admission::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut after,
        false,
    )
    .await
    .unwrap();
    assert_eq!(after.agent_id.as_deref(), Some("claude"));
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
async fn another_paired_device_can_request_rework() {
    let state = state();
    let (mut run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Done).await;
    store::set_task_id(&state.db, run.id.clone(), root.id.0.clone())
        .await
        .unwrap();
    run.state.mao_phase = Phase::ChangesRequested;
    run.state.coder_asid = Some("coder-s".into());
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{}/rework", run.id);
    let (status, reworked) = call(&state, "other-token", "POST", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{reworked}");
    assert_eq!(reworked["mao_phase"], "coding");
    assert_eq!(reworked["round"], 2);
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

    needs_you(&state, &first).await;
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
        // Not the run's: what approving stops is no concern here.
        None,
        TaskState::Working,
    )
    .await;
    needs_you(&state, &run).await;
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

    // Completed by the model, once the approval's close is through.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while crate::orchestration::kernel::store::pending(&state.db)
        .await
        .unwrap()
        .iter()
        .any(|pending| pending.run_id == run.id)
        || crate::orchestration::kernel::store::unreported(&state.db)
            .await
            .unwrap()
            .iter()
            .any(|(id, _, _)| id == &run.id)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the close never ran"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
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
        seq: 1,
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
        progress_updated_ms: None,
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

/// Put `run` where it needs the person (review asked for changes), where
/// `approve` is offered.
async fn needs_you(state: &AppState, run: &Run) {
    let mut held = store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap();
    held.state.mao_phase = Phase::ChangesRequested;
    store::commit(&state.db, run.id.clone(), held.state, "test")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_committed_change_is_published_once_with_its_revision() {
    use tokio::sync::broadcast::error::TryRecvError;
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    needs_you(&state, &run).await;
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

    // The read records what the tree moved; the list, which never writes,
    // shows the run as recorded.
    let (_, read) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{}", run.id),
        Value::Null,
    )
    .await;
    let (status, listed) = call(&state, "token", "GET", "/api/orchestrations", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let item = &listed["runs"][0];
    assert_eq!(item["id"], run.id);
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
            "actions": ["pause", "freeze", "cancel", "requirement"],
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
    // Omitting the coordinator asks the Gateway to choose from its stored pool.
    attach_lead_candidates(&state, &["claude"]).await;
    let (status, _) = put_settings(
        &state,
        "token",
        json!({"shepherd_pool":[{"agent":"claude","model":"opus"}],"agent_pool":[{"agent":"codex"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut body = json!(request());
    body.as_object_mut().unwrap().remove("coordinator");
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

#[test]
fn a_stored_phase_keeps_its_name_and_one_this_build_does_not_know_reads_as_failed() {
    let mut stored = serde_json::to_value(super::RunState::default()).unwrap();
    stored["mao_phase"] = json!("changes_requested");
    let known: super::RunState = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(known.mao_phase, Phase::ChangesRequested);
    assert_eq!(
        serde_json::to_value(&known).unwrap()["mao_phase"],
        "changes_requested"
    );
    stored["mao_phase"] = json!("auditing");
    let unknown: super::RunState = serde_json::from_value(stored).unwrap();
    assert_eq!(unknown.mao_phase, Phase::Failed);
}

#[test]
fn a_run_stored_with_the_workspace_readings_of_its_start_still_loads() {
    let mut stored = serde_json::to_value(super::RunState::default()).unwrap();
    stored["base_worktree_fingerprints"] = serde_json::json!({ "/work": "abc" });
    let state: super::RunState = serde_json::from_value(stored).unwrap();
    assert_eq!(state, super::RunState::default());
}

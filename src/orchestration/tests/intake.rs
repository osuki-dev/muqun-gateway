//! How a message enters orchestration: the Lead's briefing on a later run in
//! the same session, routing in the gateway, the Lead from the stored pool
//! and the per-session switch.
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;

use super::{call, lead_call, request, state};
use crate::orchestration::router::SHEPHERD_LEAD_PREFIX;
use crate::orchestration::ReviewerSpec;
use crate::test_support::{FakeAgent, FakeMcp};

fn spec(agent: &str) -> ReviewerSpec {
    ReviewerSpec {
        agent: agent.into(),
        model: None,
        variant: None,
        machine: None,
    }
}

#[tokio::test]
async fn a_second_run_in_the_same_lead_session_is_briefed_again() {
    let state = state();
    let mut lead = FakeAgent::new("opencode").with_sessions(&[("lead_s1", 1)]);
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    assert!(crate::mcp::inject::enabled(&state.config));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;

    let mut first = request();
    first.client_ref = "briefing-1".into();
    first.asid = Some("lead_s1".into());
    first.auto_review = Some(false);
    first.agent_pool = vec![spec("opencode")];
    let (status, run) = call(&state, "token", "POST", "/api/orchestrations", json!(first)).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let cancel = format!(
        "/api/orchestrations/{}/cancel",
        run["run"]["id"].as_str().unwrap()
    );
    let (status, cancelled) = call(&state, "token", "POST", &cancel, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");

    let mut second = first.clone();
    second.client_ref = "briefing-2".into();
    second.goal = "Add a retry to the upload and verify it".into();
    let (status, run) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations",
        json!(second),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");

    // The agent took no per-session instruction (the fake answers `false`),
    // so the instruction the gateway set for each run reaches its prompt.
    let sent = prompts.lock().unwrap();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[0]);
    assert!(sent[1].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[1]);
}

/// An agent that keeps no per-session instruction gets the briefing in its
/// first prompt, where it stays in the conversation: a later run in that
/// session is not briefed again, a run in a new session is.
#[tokio::test]
async fn a_lead_without_session_instructions_is_briefed_once_per_session() {
    let state = state();
    let mut lead = FakeAgent::new("opencode")
        .with_sessions(&[("lead_s1", 1), ("lead_s2", 1)])
        .without_session_instructions();
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;

    let ask = |client_ref: &str, asid: &str| {
        let mut body = request();
        body.client_ref = client_ref.into();
        body.asid = Some(asid.into());
        body.auto_review = Some(false);
        body.agent_pool = vec![spec("opencode")];
        body
    };
    for (client_ref, asid) in [
        ("once-1", "lead_s1"),
        ("once-2", "lead_s1"),
        ("once-3", "lead_s2"),
    ] {
        let (status, run) = call(
            &state,
            "token",
            "POST",
            "/api/orchestrations",
            json!(ask(client_ref, asid)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{run}");
        let cancel = format!(
            "/api/orchestrations/{}/cancel",
            run["run"]["id"].as_str().unwrap()
        );
        let (status, cancelled) = call(&state, "token", "POST", &cancel, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
    }

    let sent = prompts.lock().unwrap();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent[0].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[0]);
    assert!(!sent[1].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[1]);
    assert!(sent[2].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[2]);
}

/// An agent whose session `asid` already has a message.
fn with_a_message(mut agent: FakeAgent, asid: &str) -> FakeAgent {
    agent.session_timelines.insert(
        asid.into(),
        vec![lead_call(1, "read", json!({}), json!("done"))],
    );
    agent
}

fn routed_body(client_ref: &str, goal: &str) -> serde_json::Value {
    json!({
        "client_ref": client_ref,
        "goal": goal,
        "cwd": std::env::temp_dir().to_string_lossy(),
    })
}

async fn run_count(state: &crate::AppState) -> usize {
    let (status, list) = call(state, "token", "GET", "/api/orchestrations", json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list["runs"].as_array().unwrap().len()
}

#[tokio::test]
async fn every_idle_message_routes_straight_to_the_lead_without_keyword_or_question_heuristics() {
    let state = state();
    let mut lead = FakeAgent::new("opencode");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let pools = json!({
        "shepherd_pool": [{"agent": "opencode", "model": "deepseek/deepseek-pro"}],
        "agent_pool": [{"agent": "opencode"}],
    });
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let uploads = crate::uploads_dir().unwrap();
    std::fs::create_dir_all(&uploads).unwrap();
    let staged = uploads.join(format!("test-intake-{}.png", uuid::Uuid::new_v4()));
    std::fs::write(&staged, b"png").unwrap();
    struct RemoveOnDrop(std::path::PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = RemoveOnDrop(staged.clone());
    let staged_str = staged.to_string_lossy().into_owned();

    for (idx, (goal, attachments)) in [
        ("what does this function do?", json!([])),
        ("这个是什么问题啊？", json!([])),
        ("为什么这里会报错？", json!([])),
        ("[Image #1]", json!([staged_str])),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = routed_body(&format!("lead-msg-{idx}"), goal);
        body["attachments"] = attachments;
        let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
        assert_eq!(status, StatusCode::OK, "{goal}: {answer}");
        assert_eq!(answer["routed"], "run", "{goal}: {answer}");
    }
    assert_eq!(run_count(&state).await, 4);
    let sent = prompts.lock().unwrap();
    assert_eq!(sent.len(), 4);
    assert!(sent[0].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[0]);
}

#[tokio::test]
async fn a_start_without_coordinator_takes_the_lead_from_the_stored_pool() {
    let state = state();
    let mut lead = FakeAgent::new("opencode");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let pools = json!({
        "shepherd_pool": [
            {"agent": "codex", "model": "openai/gpt-6"},
            {"agent": "opencode", "model": "deepseek/deepseek-pro", "variant": "high"},
        ],
        "agent_pool": [{"agent": "opencode"}],
    });
    let (status, stored) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stored}");

    // `codex` is not connected, so the Lead is the next entry.
    let body = routed_body("pick-1", "Add a retry to the upload and verify it");
    let (status, first) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["routed"], "run");
    let picked = &first["run"]["request"];
    assert_eq!(picked["coordinator"], "opencode", "{first}");
    assert_eq!(picked["model"], "deepseek/deepseek-pro");
    assert_eq!(picked["variant"], "high");
    assert!(first["route_decision"].is_object(), "{first}");
    {
        // No review-mode keys: the Lead still gets the Shepherd Lead briefing.
        let sent = prompts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains(SHEPHERD_LEAD_PREFIX), "{}", sent[0]);
    }

    // The repeat answers the same run, even once the pool has changed.
    let change = json!({"shepherd_pool": [{"agent": "opencode"}]});
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        change,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, again) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["run"]["id"], first["run"]["id"]);
    assert_eq!(again["routed"], "run");
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert_eq!(run_count(&state).await, 1);
}

#[tokio::test]
async fn a_start_in_an_existing_session_keeps_that_session_as_the_lead() {
    let state = state();
    let mut first_in_pool = FakeAgent::new("codex");
    first_in_pool.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let pool_prompts = first_in_pool.prompts.clone();
    let mut owner = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    owner.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = owner.prompts.clone();
    state
        .agent_runtime
        .attach_for_test(first_in_pool.manager())
        .await;
    state.agent_runtime.attach_for_test(owner.manager()).await;
    let pools = json!({
        "shepherd_pool": [{"agent": "codex"}, {"agent": "opencode"}],
        "agent_pool": [{"agent": "codex"}],
    });
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut body = routed_body("session-1", "Add a retry to the upload and verify it");
    body["asid"] = json!("s1");
    let (status, run) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["routed"], "run");
    assert_eq!(run["run"]["request"]["coordinator"], "opencode", "{run}");
    assert_eq!(run["coder"]["asid"], "s1", "{run}");
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert!(pool_prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_session_switched_off_starts_no_run() {
    let state = state();
    let lead = FakeAgent::new("opencode").with_sessions(&[("s1", 1)]);
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let path = "/api/orchestrations/sessions/s1";
    let (status, _) = call(&state, "token", "PUT", path, json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::OK);

    let mut body = routed_body("off-1", "Add a retry to the upload and verify it");
    body["asid"] = json!("s1");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["error"]["code"], "shepherd_off");
    assert_eq!(run_count(&state).await, 0);
    assert!(prompts.lock().unwrap().is_empty());
}

/// A start naming a session no connected agent owns is refused: that
/// session's switch cannot be read, and unknown is never "on". The body
/// names its Lead, so nothing else would have stopped it.
#[tokio::test]
async fn a_start_in_a_session_no_agent_owns_is_refused() {
    let state = state();
    let mut lead = FakeAgent::new("opencode");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;

    let mut body = request();
    body.client_ref = "unowned-1".into();
    body.asid = Some("nobody-s".into());
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", json!(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "lead_unavailable");
    assert_eq!(run_count(&state).await, 0);
    assert!(prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn session_switch_round_trip() {
    let state = state();
    let owner = FakeAgent::new("opencode").with_sessions(&[("s1", 1)]);
    state.agent_runtime.attach_for_test(owner.manager()).await;
    let path = "/api/orchestrations/sessions/s1";
    let (status, read) = call(&state, "token", "GET", path, json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read, json!({"asid": "s1", "enabled": null}));

    let (status, written) =
        call(&state, "other-token", "PUT", path, json!({"enabled": true})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(written, json!({"asid": "s1", "enabled": true}));
    let (_, read) = call(&state, "token", "GET", path, json!(null)).await;
    assert_eq!(read, json!({"asid": "s1", "enabled": true}));
    // No connected agent owns `s2`: its switch can be neither read nor set.
    let (status, other) = call(
        &state,
        "token",
        "GET",
        "/api/orchestrations/sessions/s2",
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{other}");
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/sessions/s2",
        json!({"enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(&state, "token", "PUT", path, json!({"enabled": "yes"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, read) = call(&state, "token", "GET", path, json!(null)).await;
    assert_eq!(read["enabled"], true);
}

/// A write that changes a session's switch tells every listener in one
/// `orchestration.settings` frame naming the session; a write that changes
/// nothing tells nobody.
#[tokio::test]
async fn a_session_switch_write_sends_one_frame_and_an_unchanged_one_none() {
    use crate::orchestration::events::OrchestrationEvent;
    let state = state();
    let owner = FakeAgent::new("opencode").with_sessions(&[("s1", 1)]);
    state.agent_runtime.attach_for_test(owner.manager()).await;
    let mut events = state.orchestration_events.subscribe();
    let path = "/api/orchestrations/sessions/s1";
    for enabled in [true, true] {
        let (status, _) = call(&state, "token", "PUT", path, json!({"enabled": enabled})).await;
        assert_eq!(status, StatusCode::OK);
    }
    let event = events.try_recv().unwrap();
    assert!(matches!(
        &event,
        OrchestrationEvent::SessionSwitch { asid, enabled: true } if asid == "s1"
    ));
    assert!(
        events.try_recv().is_err(),
        "an unchanged write sent a frame"
    );

    let frame: serde_json::Value =
        serde_json::from_str(&crate::agents::ws_routes::orchestration_event_frame(&event)).unwrap();
    assert_eq!(frame["event"], "orchestration.settings");
    assert_eq!(frame["data"], json!({"asid": "s1", "enabled": true}));
}

#[tokio::test]
async fn an_existing_session_whose_agent_cannot_lead_is_refused_not_moved() {
    let state = state();
    let mut pool_lead = FakeAgent::new("codex");
    pool_lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let pool_prompts = pool_lead.prompts.clone();
    // The session's agent has no Muqun tools, so it cannot lead.
    let owner = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    let prompts = owner.prompts.clone();
    state
        .agent_runtime
        .attach_for_test(pool_lead.manager())
        .await;
    state.agent_runtime.attach_for_test(owner.manager()).await;
    let pools = json!({"shepherd_pool": [{"agent": "codex"}, {"agent": "opencode"}], "agent_pool": [{"agent": "codex"}]});
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut body = routed_body("moved-1", "Add a retry to the upload and verify it");
    body["asid"] = json!("s1");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "lead_unavailable");
    assert_eq!(run_count(&state).await, 0);
    assert!(prompts.lock().unwrap().is_empty());
    assert!(pool_prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn attachments_in_a_running_lead_session_use_plain_delivery_without_sending_twice() {
    let state = state();
    let mut lead = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let mut first = routed_body(
        "attachment-run",
        "Add retries and verify the implementation",
    );
    first["asid"] = json!("s1");
    let (status, run) = call(&state, "token", "POST", "/api/orchestrations", first).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let before = prompts.lock().unwrap().len();
    let mut more = routed_body("attachment-followup", "Check the attached failure");
    more["asid"] = json!("s1");
    more["attachments"] = json!(["/tmp/failure.png"]);
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", more).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"routed": "plain"}));
    assert_eq!(prompts.lock().unwrap().len(), before);
    assert_eq!(run_count(&state).await, 1);
}

#[tokio::test]
async fn lead_chat_bypasses_the_busy_run_and_repeated_routing_never_resends_it() {
    let state = state();
    let mut lead = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let mut first = routed_body("run-1", "Add a retry to the upload and verify it");
    first["asid"] = json!("s1");
    let (status, run) = call(&state, "token", "POST", "/api/orchestrations", first).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let before = prompts.lock().unwrap().len();
    let run_id = run["run"]["id"].as_str().unwrap();
    // Holding the kernel lock reproduces a busy orchestrator. Chat routing
    // must answer promptly and leave actual delivery to the normal adapter.
    let held = crate::orchestration::locks::reconcile_lock(run_id)
        .lock_owned()
        .await;
    let mut more = routed_body("more-1", "Log every retry as well");
    more["asid"] = json!("s1");
    for _ in 0..2 {
        let (status, answer) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            call(&state, "token", "POST", "/api/orchestrations", more.clone()),
        )
        .await
        .expect("chat routing waited for the run lock");
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer, json!({"routed": "plain"}));
    }
    // The real HTTP prompt route can deliver while that same lock is held.
    // Its receipt is observed later, once, without a second agent prompt.
    use tower::ServiceExt;
    let prompt = axum::http::Request::builder()
        .method("POST")
        .uri("/api/agent-sessions/s1/prompt")
        .header("authorization", "Bearer token")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({"text": "Log every retry as well", "client_ref": "followup-1"}).to_string(),
        ))
        .unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::agents::routes::mount(axum::Router::new())
            .with_state(state.clone())
            .oneshot(prompt),
    )
    .await
    .expect("ordinary chat waited for orchestration")
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(prompts.lock().unwrap().len(), before + 1);
    drop(held);
    crate::orchestration::kernel::submit(
        &state,
        run_id,
        crate::orchestration::kernel::types::Input::LeadPromptAccepted {
            text: "Log every retry as well".into(),
        },
        Some("native-prompt:followup-1".into()),
    )
    .await
    .unwrap();
    let observed = crate::orchestration::store::read(&state.db, run_id.into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.state.requirements.len(), 1);
    assert!(observed.state.requirements[0].delivered);
    assert_eq!(run_count(&state).await, 1);
    assert_eq!(prompts.lock().unwrap().len(), before + 1);
    more["goal"] = json!("Log only failed retries");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", more).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "client_ref_conflict");
}

#[tokio::test]
async fn a_repeated_plain_message_is_answered_plain_again() {
    let state = state();
    let mut lead = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    state.agent_runtime.attach_for_test(lead.manager()).await;

    // Start a run so a follow-up in `s1` is routed as `plain`, then cancel the
    // run and verify repeating the recorded `plain` client_ref still answers
    // `plain` rather than starting a new run.
    let mut work = routed_body("run-1", "Add a retry to the upload and verify it");
    work["asid"] = json!("s1");
    let (status, run) = call(&state, "token", "POST", "/api/orchestrations", work).await;
    assert_eq!(status, StatusCode::OK, "{run}");

    let mut followup = routed_body("ask-1", "also cover timeout errors");
    followup["asid"] = json!("s1");
    let (_, answer) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations",
        followup.clone(),
    )
    .await;
    assert_eq!(answer, json!({"routed": "plain"}));

    let cancel = format!(
        "/api/orchestrations/{}/cancel",
        run["run"]["id"].as_str().unwrap()
    );
    let (status, _) = call(&state, "token", "POST", &cancel, json!({})).await;
    assert_eq!(status, StatusCode::OK);

    let (status, again) = call(&state, "token", "POST", "/api/orchestrations", followup).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, json!({"routed": "plain"}));
    assert_eq!(run_count(&state).await, 1);
}

#[tokio::test]
async fn a_session_whose_agent_is_away_is_refused_not_moved() {
    let state = state();
    let mut pool_lead = FakeAgent::new("codex");
    pool_lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let pool_prompts = pool_lead.prompts.clone();
    state
        .agent_runtime
        .attach_for_test(pool_lead.manager())
        .await;
    let pools = json!({"shepherd_pool": [{"agent": "codex"}], "agent_pool": [{"agent": "codex"}]});
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // No attached agent owns `s1`.
    let mut body = routed_body("away-1", "Add a retry to the upload and verify it");
    body["asid"] = json!("s1");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "lead_unavailable");
    assert_eq!(run_count(&state).await, 0);
    assert!(pool_prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_start_is_evaluated_afresh_on_retry() {
    let state = state();
    // The session's agent has no Muqun tools: the first try is refused.
    let owner = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    state.agent_runtime.attach_for_test(owner.manager()).await;
    let mut body = routed_body("retry-1", "Add a retry to the upload and verify it");
    body["asid"] = json!("s1");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "lead_unavailable");

    // Switched off since: the retry is refused for that, not replayed.
    let path = "/api/orchestrations/sessions/s1";
    let (status, _) = call(&state, "token", "PUT", path, json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["error"]["code"], "shepherd_off");
}

#[tokio::test]
async fn a_lead_taken_over_at_dispatch_is_the_one_the_request_names() {
    let state = state();
    let mut first = request();
    first.client_ref = "takeover-1".into();
    first.coordinator = "codex".into();
    first.model = Some("openai/gpt-6".into());
    let (mut run, _) = crate::orchestration::store::reserve(&state.db, "owner".into(), first)
        .await
        .unwrap();
    let fallback = ReviewerSpec {
        agent: "opencode".into(),
        model: Some("deepseek/deepseek-pro".into()),
        variant: Some("high".into()),
        machine: None,
    };
    crate::orchestration::intake::take_over(&state.db, &mut run, &fallback, true)
        .await
        .unwrap();

    // Read back from the store, not the value in hand.
    let stored = crate::orchestration::store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state.active_coder.as_ref(), Some(&fallback));
    assert_eq!(stored.state.coder_asid, None);
    let view = serde_json::to_value(&stored).unwrap();
    assert_eq!(view["request"]["coordinator"], "opencode", "{view}");
    assert_eq!(view["request"]["model"], "deepseek/deepseek-pro");
    assert_eq!(view["request"]["variant"], "high");
    // The revision carries the attention it gives, as every commit does.
    let now = crate::orchestration::attention::attention(&stored, &[]);
    let mark = stored.state.attention.as_ref().expect("attention recorded");
    assert_eq!((mark.state.as_str(), &mark.line), (now.state, &now.line));
}

/// The Lead the gateway picked runs out of quota at its first prompt: the
/// run the store holds names the agent that took over, through the start
/// route.
#[tokio::test]
async fn a_start_whose_lead_fails_over_at_dispatch_stores_the_lead_that_took_over() {
    let state = state();
    let mut exhausted =
        FakeAgent::new("opencode").refusing_dispatch(crate::test_support::DispatchError::Quota);
    exhausted.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let mut fallback = FakeAgent::new("codex");
    fallback.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let taken = fallback.prompts.clone();
    state
        .agent_runtime
        .attach_for_test(exhausted.manager())
        .await;
    state
        .agent_runtime
        .attach_for_test(fallback.manager())
        .await;
    let pools = json!({
        "shepherd_pool": [
            {"agent": "opencode", "model": "deepseek/deepseek-pro", "variant": "high"},
            {"agent": "codex", "model": "openai/gpt-6", "variant": "medium", "machine": "server-1"},
        ],
        "agent_pool": [{"agent": "codex"}],
    });
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let body = routed_body("failover-1", "Add a retry to the upload and verify it");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(taken.lock().unwrap().len(), 1, "{answer}");

    let id = answer["run"]["id"].as_str().unwrap().to_owned();
    let stored = crate::orchestration::store::read(&state.db, id)
        .await
        .unwrap()
        .unwrap();
    let request = serde_json::to_value(&stored).unwrap()["request"].clone();
    assert_eq!(request["coordinator"], "codex", "{request}");
    assert_eq!(request["model"], "openai/gpt-6");
    assert_eq!(request["variant"], "medium");
    assert_eq!(request["machine"], "server-1");
    assert_eq!(
        stored
            .state
            .active_coder
            .as_ref()
            .map(|lead| lead.agent.as_str()),
        Some("codex")
    );
}

#[tokio::test]
async fn a_start_that_loses_the_reserve_race_keeps_its_record() {
    let state = state();
    let gate = Arc::new(tokio::sync::Notify::new());
    let mut lead = with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
    lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    lead.session_gate = Some(gate.clone());
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let settings = "/api/orchestrations/settings";
    let pools = json!({"shepherd_pool": [{"agent": "opencode"}], "agent_pool": []});
    let (status, _) = call(&state, "token", "PUT", settings, pools).await;
    assert_eq!(status, StatusCode::OK);

    let mut body = routed_body("race-1", "Add a retry to the upload and verify it");
    body["asid"] = json!("s1");
    let losing = {
        let (state, body) = (state.clone(), body.clone());
        tokio::spawn(
            async move { call(&state, "token", "POST", "/api/orchestrations", body).await },
        )
    };
    // Let the start through exactly one session read: the lookup of the
    // session's owner, which records its route. It has then passed the
    // replay check and read the pools, and waits at its next session read.
    gate.notify_one();
    while state.agent_runtime.retained_manager("s1").await.is_none() {
        tokio::task::yield_now().await;
    }

    // Meanwhile a copy of the same message, read with other pools, records
    // and reserves the run first.
    let mut winner: crate::orchestration::Start = serde_json::from_value({
        let mut first = body.clone();
        first["coordinator"] = json!("opencode");
        first
    })
    .unwrap();
    winner.shepherd_pool = vec![spec("codex")];
    let hash = crate::orchestration::intake::body_hash(&body);
    crate::orchestration::intake::record(
        &state.db,
        "owner",
        "race-1",
        &hash,
        &crate::orchestration::intake::Routed::Run,
    )
    .await
    .unwrap();
    let (won, fresh) = crate::orchestration::store::reserve(&state.db, "owner".into(), winner)
        .await
        .unwrap();
    assert!(fresh);

    let releaser = {
        let gate = gate.clone();
        tokio::spawn(async move {
            loop {
                gate.notify_one();
                tokio::task::yield_now().await;
            }
        })
    };
    let (status, lost) = losing.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{lost}");
    assert_eq!(lost["error"]["code"], "client_ref_conflict");

    // A run exists, so the record stays, and the repeat answers that run.
    let recorded = crate::orchestration::intake::recorded(&state.db, "owner", "race-1")
        .await
        .unwrap();
    assert!(recorded.is_some());
    let (status, again) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    releaser.abort();
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["run"]["id"], json!(won.id));
    assert!(prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_recorded_run_that_never_started_is_routed_afresh() {
    let state = state();
    let mut lead = FakeAgent::new("opencode").with_sessions(&[("s1", 1)]);
    lead.sessions[0].status = crate::agents::AgentSessionStatus::Busy;
    state.agent_runtime.attach_for_test(lead.manager()).await;

    // The gateway stopped between recording `run` and reserving it; by the
    // time the client retries, `s1` is already busy so fresh routing records `plain`.
    let mut body = routed_body("stale-1", "continue checking the upload path");
    body["asid"] = json!("s1");
    let hash = crate::orchestration::intake::body_hash(&body);
    use crate::orchestration::intake::{record, recorded, Routed};
    record(&state.db, "owner", "stale-1", &hash, &Routed::Run)
        .await
        .unwrap();

    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"routed": "plain"}));
    let now = recorded(&state.db, "owner", "stale-1").await.unwrap();
    assert_eq!(now.map(|recorded| recorded.routed), Some(Routed::Plain));
    assert_eq!(run_count(&state).await, 0);
}

#[tokio::test]
async fn session_model_and_reasoning_overrides_are_not_restricted_by_pool_defaults() {
    for (model, variant) in [("fast", "high"), ("strong", "low")] {
        for explicit in [false, true] {
            let state = state();
            let mut lead =
                with_a_message(FakeAgent::new("opencode").with_sessions(&[("s1", 1)]), "s1");
            lead.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
            lead.sessions[0].model = Some(crate::agents::domain::ModelRef {
                provider_id: "provider".into(),
                model_id: model.into(),
                variant: Some(variant.into()),
            });
            let prompts = lead.prompts.clone();
            state.agent_runtime.attach_for_test(lead.manager()).await;
            let mut body = routed_body("pool-guard", "Implement this isolated change");
            body["asid"] = json!("s1");
            body["shepherd_pool"] =
                json!([{"agent":"opencode", "model":"provider/strong", "variant":"high"}]);
            if explicit {
                body["coordinator"] = json!("opencode");
                body["model"] = json!(format!("provider/{model}"));
                body["variant"] = json!(variant);
            }
            let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(run_count(&state).await, 1);
            let id = answer["run"]["id"].as_str().unwrap();
            let run = crate::orchestration::store::read(&state.db, id.into())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                run.request.model.as_deref(),
                Some(format!("provider/{model}").as_str())
            );
            assert_eq!(run.request.variant.as_deref(), Some(variant));
            assert_eq!(run.state.coder_asid.as_deref(), Some("s1"));
            assert_eq!(prompts.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn a_busy_session_continues_normally_after_its_run_has_ended() {
    let state = state();
    let mut lead = FakeAgent::new("opencode").with_sessions(&[("s1", 1)]);
    lead.sessions[0].status = crate::agents::AgentSessionStatus::Busy;
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;
    let mut body = routed_body("busy-followup", "Continue the remaining implementation");
    body["asid"] = json!("s1");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"routed": "plain"}));
    assert_eq!(run_count(&state).await, 0);
    assert!(
        prompts.lock().unwrap().is_empty(),
        "the client delivers the prompt once"
    );
}

#[tokio::test]
async fn a_scoped_credential_lead_can_lead_even_when_shared_runtime_mcp_is_withheld() {
    let state = state();
    // Reproduce Antigravity / Claude when a retained session withholds the
    // driver-wide `Runtime` token (`mcp == None`, `adds_mcp_servers() == false`)
    // while per-run scoped credentials (`scoped.is_some()`) remain operational.
    let mut lead = with_a_message(
        FakeAgent::new("antigravity").with_sessions(&[("s1", 1)]),
        "s1",
    );
    lead.mcp = None;
    lead.scoped = Some(Arc::default());
    let prompts = lead.prompts.clone();
    state.agent_runtime.attach_for_test(lead.manager()).await;

    let pools = json!({
        "shepherd_pool": [{"agent": "antigravity", "model": "antigravity/gemini-pro-orchestrator"}],
        "agent_pool": []
    });
    let (status, _) = call(
        &state,
        "token",
        "PUT",
        "/api/orchestrations/settings",
        pools,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 1. Existing Antigravity session leads without throwing `lead_unavailable`.
    let mut in_session = routed_body("scoped-lead-session", "Implement the retry policy");
    in_session["asid"] = json!("s1");
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", in_session).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(run_count(&state).await, 1);
    assert_eq!(prompts.lock().unwrap().len(), 1);
}

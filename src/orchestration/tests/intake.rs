//! How a message enters orchestration: the Lead's briefing on a later run in
//! the same session, routing in the gateway, the Lead from the stored pool
//! and the per-session switch.
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;

use super::{call, request, state};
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

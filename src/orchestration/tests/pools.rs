use super::*;
use crate::orchestration::{pools, settings};

fn spec(model: &str) -> ReviewerSpec {
    ReviewerSpec {
        agent: "opencode".into(),
        model: Some(model.into()),
        variant: Some("max".into()),
        machine: None,
    }
}

#[tokio::test]
async fn scoped_pools_override_dispatch_and_warm_bots_without_changing_global_settings() {
    let state = state();
    let mut req = request();
    req.asid = Some("lead-one".into());
    let (run, _) = store::reserve(&state.db, "owner".into(), req.clone())
        .await
        .unwrap();
    settings::write(
        &state.db,
        settings::Patch {
            agent_pool: Some(vec![spec("api/old")]),
            ..Default::default()
        },
        "owner",
    )
    .await
    .unwrap();
    let path = format!("/api/orchestrations/{}/pools", run.id);
    let patch = json!({"base_rev":0,"independent":true,"shepherd_pool":[spec("go/lead")],"agent_pool":[spec("go/worker")]});
    assert_eq!(
        call(&state, "bad-token", "PUT", &path, patch.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&state, "token", "PUT", &path, patch.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&state, "other-token", "PUT", &path, patch).await.0,
        StatusCode::CONFLICT
    );
    settings::write(
        &state.db,
        settings::Patch {
            agent_pool: Some(vec![spec("api/new")]),
            ..Default::default()
        },
        "owner",
    )
    .await
    .unwrap();
    let effective = settings::for_dispatch(&state.db, &run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(effective.request.agent_pool, vec![spec("go/worker")]);
    let mut taken_over = run.clone();
    taken_over.request.asid = None;
    taken_over.state.coder_asid = Some("replacement-lead".into());
    assert_eq!(
        pools::effective(&state.db, &taken_over)
            .await
            .unwrap()
            .agent_pool,
        vec![spec("go/worker")]
    );
    assert_eq!(
        settings::read(&state.db).await.unwrap().agent_pool,
        vec![spec("api/new")]
    );
    store::record_session_parent(&state.db, "warm-bot".into(), "lead-one".into(), None, 1)
        .await
        .unwrap();
    let current = pools::for_caller(&state.db, Some("warm-bot"), None)
        .await
        .unwrap();
    assert_eq!(current.agent_pool, vec![spec("go/worker")]);
    // A new turn in this Lead conversation inherits the scope, not a frozen copy.
    req.client_ref = "next-turn".into();
    let (next, _) = store::reserve(&state.db, "owner".into(), req.clone())
        .await
        .unwrap();
    assert_eq!(
        pools::effective(&state.db, &next).await.unwrap().agent_pool,
        current.agent_pool
    );
    req.client_ref = "other-conversation".into();
    req.asid = Some("lead-two".into());
    let (other, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    assert_eq!(
        pools::effective(&state.db, &other)
            .await
            .unwrap()
            .agent_pool,
        vec![spec("api/new")]
    );
    // Empty overrides stay empty; no paid global fallback is introduced.
    assert_eq!(
        call(
            &state,
            "token",
            "PUT",
            &path,
            json!({"base_rev":1,"independent":true,"shepherd_pool":[],"agent_pool":[]})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(pools::effective(&state.db, &next)
        .await
        .unwrap()
        .agent_pool
        .is_empty());
    assert_eq!(
        call(
            &state,
            "token",
            "PUT",
            &path,
            json!({"base_rev":2,"independent":false,"shepherd_pool":[],"agent_pool":[]})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        pools::effective(&state.db, &next).await.unwrap().agent_pool,
        vec![spec("api/new")]
    );
}

#[tokio::test]
async fn invalid_scoped_pools_leave_the_saved_revision_and_models_unchanged() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let path = format!("/api/orchestrations/{}/pools", run.id);
    let bad =
        json!({"base_rev":0,"independent":true,"shepherd_pool":[],"agent_pool":[{"agent":""}]});
    assert_eq!(
        call(&state, "token", "PUT", &path, bad).await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, stored) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(stored["rev"], 0);
    assert_eq!(stored["independent"], false);
}

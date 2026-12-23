use std::sync::Arc;

use super::store::{self, Wrote};
use super::*;
use crate::platform::store::sqlite::SqliteStore;

fn db() -> Arc<SqliteStore> {
    let path = crate::test_state_dir().join(format!("bots-{}.sqlite3", uuid::Uuid::new_v4()));
    SqliteStore::open(&path, None, &[store::MIGRATION]).unwrap()
}

fn spec(agent: &str, model: Option<&str>) -> ReviewerSpec {
    ReviewerSpec {
        agent: agent.into(),
        model: model.map(Into::into),
        variant: None,
        machine: None,
    }
}

fn new(name: &str, agent: &str) -> NewBot {
    NewBot {
        name: name.into(),
        role: String::new(),
        spec: spec(agent, None),
        fallback: Vec::new(),
    }
}

fn with_role(mut bot: NewBot, role: &str) -> NewBot {
    bot.role = role.into();
    bot
}

fn with_fallback(mut bot: NewBot, count: usize) -> NewBot {
    bot.fallback = (0..count)
        .map(|n| spec(&format!("agent{n}"), None))
        .collect();
    bot
}

fn patch_name(name: &str) -> BotPatch {
    BotPatch {
        name: Some(name.into()),
        ..BotPatch::default()
    }
}

fn patch_role(role: &str, base_rev: Option<u64>) -> BotPatch {
    BotPatch {
        role: Some(role.into()),
        base_rev,
        ..BotPatch::default()
    }
}

fn created(wrote: Wrote) -> Bot {
    match wrote {
        Wrote::Created(bot) => bot,
        other => panic!("expected Created, got {other:?}"),
    }
}

#[tokio::test]
async fn names_are_unique_ignoring_case_and_spaces() {
    let db = db();
    let a = created(
        store::create(&db, new("Émile", "claude"), "dev")
            .await
            .unwrap(),
    );
    let Wrote::NameTaken(holder) = store::create(&db, new("  émile ", "codex"), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(holder.id, a.id);
    let b = created(
        store::create(&db, new("Rex", "codex"), "dev")
            .await
            .unwrap(),
    );
    let Wrote::NameTaken(_) = store::update(&db, &b.id, patch_name("ÉMILE"), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(store::get(&db, &b.id).await.unwrap().unwrap().name, "Rex");
    assert_eq!(
        store::resolve(&db, "émile").await.unwrap().unwrap().id,
        a.id
    );
    assert_eq!(
        store::resolve(&db, &b.id).await.unwrap().unwrap().name,
        "Rex"
    );
}

#[test]
fn each_rule_refuses_what_it_names() {
    assert_eq!(normalize_new(new("", "claude")).unwrap_err(), Invalid::Name);
    assert_eq!(
        normalize_new(new(&"x".repeat(41), "claude")).unwrap_err(),
        Invalid::Name
    );
    assert_eq!(
        normalize_new(new("BOT", "claude")).unwrap_err(),
        Invalid::NameReserved
    );
    assert_eq!(
        normalize_new(new(&format!("b_{}", "a".repeat(32)), "claude")).unwrap_err(),
        Invalid::Name
    );
    assert_eq!(
        normalize_new(with_role(new("Ada", "claude"), &"r".repeat(2001))).unwrap_err(),
        Invalid::Role
    );
    assert_eq!(normalize_new(new("Ada", "")).unwrap_err(), Invalid::Spec);
    assert_eq!(
        normalize_new(with_fallback(new("Ada", "claude"), 5)).unwrap_err(),
        Invalid::Fallback
    );
}

#[test]
fn fallback_drops_the_bots_own_model_and_repeats() {
    let bot = NewBot {
        spec: spec("claude", Some("opus")),
        fallback: vec![
            spec("claude", Some("opus")),
            spec("codex", Some("gpt")),
            spec("CODEX", Some("GPT")),
        ],
        ..new("Ada", "claude")
    };
    assert_eq!(
        normalize_new(bot).unwrap().fallback,
        vec![spec("codex", Some("gpt"))]
    );
}

#[tokio::test]
async fn an_unchanged_update_adds_no_revision_and_a_stale_one_changes_nothing() {
    let db = db();
    let ada = created(
        store::create(&db, new("Ada", "claude"), "dev")
            .await
            .unwrap(),
    );
    assert_eq!(ada.rev, 1);
    let Wrote::Changed(changed) = store::update(&db, &ada.id, patch_role("x", Some(1)), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((changed.rev, changed.role.as_str()), (2, "x"));
    let Wrote::Unchanged(same) = store::update(&db, &ada.id, patch_role("x", None), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(same.rev, 2);
    let Wrote::Conflict(stored) = store::update(&db, &ada.id, patch_role("y", Some(1)), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((stored.rev, stored.role.as_str()), (2, "x"));
    assert_eq!(store::get(&db, &ada.id).await.unwrap().unwrap(), stored);
}

#[tokio::test]
async fn the_thirty_third_bot_is_refused() {
    let db = db();
    for n in 0..32 {
        created(
            store::create(&db, new(&format!("Bot {n}"), "claude"), "dev")
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        store::create(&db, new("Late", "claude"), "dev")
            .await
            .unwrap(),
        Wrote::TooMany
    );
    assert_eq!(store::list(&db).await.unwrap().len(), 32);
}

const BOTS: &str = "/api/orchestrations/bots";

fn state() -> crate::AppState {
    crate::test_state(
        "admin",
        vec![
            crate::test_device("owner", "token"),
            crate::test_device("other", "other-token"),
            crate::test_support::test_peer_device("peer", "peer-token"),
        ],
    )
}

async fn call(
    state: &crate::AppState,
    token: &str,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> (axum::http::StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = super::super::routes::mount(crate::agents::routes::mount(axum::Router::new()))
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

mod routes {
    use axum::http::StatusCode;
    use serde_json::{json, Value};

    use super::super::{orchestration_bots_frame, BotsChange};
    use super::{call, state, BOTS};
    use crate::orchestration::events::OrchestrationEvent;

    #[tokio::test]
    async fn bots_round_trip_through_the_routes() {
        let s = state();
        let (st, ada) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude","model":"opus"}}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(ada["rev"], 1);
        assert!(ada["id"].as_str().unwrap().starts_with("b_"));
        let (_, listed) = call(&s, "token", "GET", BOTS, Value::Null).await;
        assert_eq!(listed["bots"], json!([ada.clone()]));
        let path = format!("{BOTS}/{}", ada["id"].as_str().unwrap());
        let (st, edited) = call(
            &s,
            "other-token",
            "PUT",
            &path,
            json!({"role":"Reviews Go.","base_rev":1}),
        )
        .await;
        assert_eq!(
            (st, edited["rev"].clone(), edited["role"].clone()),
            (StatusCode::OK, json!(2), json!("Reviews Go."))
        );
        let (st, del) = call(
            &s,
            "token",
            "POST",
            &format!("{path}/delete"),
            json!({"base_rev":2}),
        )
        .await;
        assert_eq!(
            (st, del),
            (StatusCode::OK, json!({"deleted": ada["id"], "rev": 3}))
        );
        assert_eq!(
            call(&s, "token", "GET", BOTS, Value::Null).await.1,
            json!({"bots": []})
        );
    }

    #[tokio::test]
    async fn a_stale_edit_or_a_name_taken_in_another_case_changes_nothing() {
        let s = state();
        let (_, ada) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","spec":{"agent":"claude"}}),
        )
        .await;
        let ada_path = format!("{BOTS}/{}", ada["id"].as_str().unwrap());
        let (st, _) = call(
            &s,
            "token",
            "PUT",
            &ada_path,
            json!({"role":"Reviews Rust."}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, rex) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Rex","spec":{"agent":"codex"}}),
        )
        .await;
        let rex_path = format!("{BOTS}/{}", rex["id"].as_str().unwrap());
        let snapshot = call(&s, "token", "GET", BOTS, Value::Null).await.1;
        let (st, body) = call(
            &s,
            "other-token",
            "PUT",
            &ada_path,
            json!({"role":"x","base_rev":1}),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(body["rev"], 2);
        assert_eq!(body["id"], ada["id"]);
        let (st, body) = call(&s, "token", "PUT", &rex_path, json!({"name":"ADA"})).await;
        assert_eq!(
            (st, body["error"]["code"].clone(), body["bot"]["id"].clone()),
            (StatusCode::CONFLICT, json!("name_taken"), ada["id"].clone())
        );
        let (st, body) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"ada ","spec":{"agent":"codex"}}),
        )
        .await;
        assert_eq!(
            (st, body["error"]["code"].clone()),
            (StatusCode::CONFLICT, json!("name_taken"))
        );
        assert_eq!(
            call(&s, "token", "GET", BOTS, Value::Null).await.1,
            snapshot
        );
    }

    #[tokio::test]
    async fn invalid_bodies_and_peers_are_refused() {
        let s = state();
        let (st, _) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","spec":{"agent":"claude","effort":"high"}}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","spec":{"agent":"claude"},"colour":1}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, body) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"bot","spec":{"agent":"claude"}}),
        )
        .await;
        assert_eq!(
            (st, body["error"]["code"].clone()),
            (StatusCode::BAD_REQUEST, json!("name_reserved"))
        );
        let (st, body) = call(
            &s,
            "token",
            "PUT",
            &format!("{BOTS}/b_{}", "0".repeat(32)),
            json!({"role":"x"}),
        )
        .await;
        assert_eq!(
            (st, body["error"]["code"].clone()),
            (StatusCode::NOT_FOUND, json!("bot_not_found"))
        );
        // A peer gateway may neither read nor change the Bots.
        for (method, path, body) in [
            ("GET", BOTS.to_owned(), Value::Null),
            (
                "POST",
                BOTS.to_owned(),
                json!({"name":"Ada","spec":{"agent":"claude"}}),
            ),
        ] {
            let (st, body) = call(&s, "peer-token", method, &path, body).await;
            assert_eq!(
                (st, body["error"]["code"].clone()),
                (StatusCode::FORBIDDEN, json!("peer_forbidden")),
                "{method}"
            );
        }
        assert_eq!(
            call(&s, "token", "GET", BOTS, Value::Null).await.1,
            json!({"bots": []})
        );
    }

    #[tokio::test]
    async fn each_change_is_announced_once_in_order() {
        let s = state();
        let mut rx = s.orchestration_events.subscribe();
        let (_, ada) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude"}}),
        )
        .await;
        let path = format!("{BOTS}/{}", ada["id"].as_str().unwrap());
        call(&s, "token", "PUT", &path, json!({"role":"Reviews Rust."})).await;
        call(&s, "token", "PUT", &path, json!({"role":"Reviews Go."})).await;
        call(&s, "token", "POST", &format!("{path}/delete"), json!({})).await;
        let mut kinds = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                OrchestrationEvent::Bots(BotsChange::Upsert(bot)) => {
                    kinds.push(("upsert", bot.rev))
                }
                OrchestrationEvent::Bots(BotsChange::Deleted { id, rev }) => {
                    assert_eq!(json!(id), ada["id"]);
                    kinds.push(("deleted", rev))
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(kinds, [("upsert", 1), ("upsert", 2), ("deleted", 3)]);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn the_bots_frame_carries_the_change_with_its_revision() {
        let frame: Value = serde_json::from_str(&orchestration_bots_frame(&BotsChange::Deleted {
            id: "b_1".into(),
            rev: 4,
        }))
        .unwrap();
        assert_eq!(
            frame,
            json!({"t":"orchestration","seq":4,"event":"orchestration.bots","data":{"change":"deleted","id":"b_1","rev":4}})
        );
    }
}

fn bot(name: &str, spec: ReviewerSpec) -> Bot {
    Bot {
        spec,
        ..bot_for_test(name, "unused")
    }
}

fn status(spec: ReviewerSpec, health: &str, remaining_pct: Option<u8>) -> CandidateStatus {
    CandidateStatus {
        spec,
        health: health.into(),
        reason: None,
        remaining_pct,
        resets_at_ms: None,
    }
}

fn keys(list: &[ReviewerSpec]) -> Vec<String> {
    list.iter().map(candidate_key).collect()
}

#[test]
fn two_bots_on_one_model_keep_their_names_and_share_quota() {
    let (ada, rex) = (
        bot("Ada", spec("claude", Some("opus"))),
        bot("Rex", spec("claude", Some("opus"))),
    );
    let low = status(spec("claude", Some("opus")), "healthy", Some(40));
    let entries = bot_entries(&[ada.clone(), rex.clone()], &[low]);
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.name.as_str(), e.health.as_str(), e.remaining_pct))
            .collect::<Vec<_>>(),
        [("Ada", "healthy", Some(40)), ("Rex", "healthy", Some(40))]
    );
    let gone = status(spec("claude", Some("opus")), "exhausted", None);
    assert!(bot_entries(&[ada.clone(), rex.clone()], &[gone])
        .iter()
        .all(|e| e.health == "exhausted"));
    assert_eq!(allowed_agents(&[ada, rex]), vec!["claude".to_string()]);
}

#[test]
fn takeover_pools_put_the_bots_own_models_first_and_keep_the_tier() {
    use crate::orchestration::handoff::Pools;
    use crate::orchestration::kernel::types::Tier;
    let own = [spec("a", None), spec("b", None), spec("c", None)];
    let run = Pools {
        strong: vec![spec("s1", None)],
        fast: vec![spec("f1", None), spec("b", None)],
    };
    let fast = takeover_pools(&own, &run, Tier::Fast);
    assert_eq!(keys(&fast.fast), ["a|||", "b|||", "c|||", "f1|||"]);
    assert_eq!(fast.strong, run.strong);
    let strong = takeover_pools(&own, &run, Tier::Strong);
    assert_eq!(keys(&strong.strong), ["a|||", "b|||", "c|||", "s1|||"]);
    assert_eq!(strong.fast, run.fast);
}

#[tokio::test]
async fn multiple_bots_keep_distinct_persistent_homes_migrate_across_agents_and_report_back() {
    use crate::agents::domain::AgentSessionId;
    use crate::tasks::domain::TaskId;
    use crate::tasks::service::Outcome;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let s = state();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude = FakeAgent::new("claude").with_sessions(&[("caller-a", 1), ("caller-b", 2)]);
    let claude_prompts = claude.prompts.clone();
    let claude_mgr = claude.manager();
    s.agent_runtime.attach_for_test(claude_mgr.clone()).await;

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    s.agent_runtime.attach_for_test(codex.manager()).await;

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    s.agent_runtime
        .record_session_route("caller-a", "claude")
        .await;
    s.agent_runtime
        .record_session_route("caller-b", "claude")
        .await;

    // Create TWO named Bots (`Ada` on pi, `Rex` on codex) to verify multi-Bot isolation.
    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Checks tests.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();

    let (st, rex) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Rex","role":"Checks docs.","spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let rex_id = rex["id"].as_str().unwrap().to_owned();

    // Dispatch from `caller-a` to both `Ada` and `Rex` concurrently.
    let (st, ada_d1) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"run unit tests","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_d1}");
    assert_eq!(ada_d1["status"], "started");
    let ada_asid_1 = ada_d1["asid"].as_str().unwrap().to_owned();
    let ada_task_1 = TaskId(ada_d1["task_id"].as_str().unwrap().to_owned());

    let (st, rex_d1) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{rex_id}/dispatch"),
        json!({"goal":"audit README","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rex_d1}");
    assert_eq!(rex_d1["status"], "started");
    let rex_asid_1 = rex_d1["asid"].as_str().unwrap().to_owned();
    let rex_task_1 = TaskId(rex_d1["task_id"].as_str().unwrap().to_owned());
    assert_ne!(ada_asid_1, rex_asid_1);

    // While `Ada` is busy on `caller-a`'s task, `caller-b` dispatches to `Ada` -> queued (#1)!
    let (st, ada_queued) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"check lints for B","source_asid":"caller-b","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_queued}");
    assert_eq!(ada_queued["status"], "queued");
    assert_eq!(ada_queued["queued_position"], 1);
    assert_eq!(ada_queued["asid"], ada_asid_1);

    // Meanwhile `caller-a` sends a follow-up to `Ada` -> steered into the running task!
    let (st, ada_steered) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"focus on adapter tests","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_steered}");
    assert_eq!(ada_steered["status"], "steered");
    assert_eq!(ada_steered["task_id"], ada_task_1.0);

    // Complete `Ada` task 1 and `Rex` task 1 -> `notices::deliver` reports BOTH back to `caller-a`!
    s.tasks
        .complete(&ada_task_1, "all 70 adapter tests passed", Outcome::Done)
        .await
        .unwrap();
    s.tasks
        .complete(&rex_task_1, "README looks clean", Outcome::Done)
        .await
        .unwrap();
    let told = crate::tasks::notices::deliver(&s).await;
    assert_eq!(told, 2);
    let caller_a_msgs = claude_prompts.lock().unwrap().clone();
    assert!(
        caller_a_msgs
            .iter()
            .any(|m| m.contains("@Ada") && m.contains("all 70 adapter tests passed")),
        "expected Ada completion notice in caller-a, got {caller_a_msgs:?}"
    );
    assert!(
        caller_a_msgs
            .iter()
            .any(|m| m.contains("@Rex") && m.contains("README looks clean")),
        "expected Rex completion notice in caller-a, got {caller_a_msgs:?}"
    );

    // `caller-a` timeline also recorded the outgoing Bot assignment notices.
    let snap_a = claude_mgr
        .sessions()
        .get_snapshot(&AgentSessionId("caller-a".into()))
        .await
        .unwrap();
    assert!(snap_a.timeline.iter().any(|item| {
        matches!(&item.part, crate::agents::domain::AgentPart::System { text, .. }
            if text.contains("@Ada") && text.contains(&ada_asid_1))
    }));

    // Wait briefly for `Ada`'s queue drainer to start `caller-b`'s queued task in `ada_asid_1`,
    // or verify a subsequent dispatch after settle reuses the exact same `ada_asid_1`.
    for _ in 0..30 {
        if pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("check lints for B"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("check lints for B")),
        "queued task from caller-b should automatically run in Ada's resident session"
    );
    // Complete `caller-b`'s task on `Ada`.
    let open_ada = s
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(crate::tasks::service::OPEN_STATES.to_vec()),
            asid: Some(ada_asid_1.clone()),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(open_ada.len(), 1);
    s.tasks
        .complete(&open_ada[0].id, "lints clean for B", Outcome::Done)
        .await
        .unwrap();

    // Now switch `Ada`'s underlying agent from `pi` -> `codex`!
    // `Ada` must migrate to a single new `codex` resident session while retaining
    // both `ada_asid_1` and the new `codex` asid in `backing_asids`.
    let (st, updated_ada) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"codex","model":"gpt-5"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{updated_ada}");

    let (st, ada_d3) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"continue after agent switch","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_d3}");
    let ada_asid_2 = ada_d3["asid"].as_str().unwrap().to_owned();
    assert_ne!(ada_asid_2, ada_asid_1);
    assert_eq!(ada_d3["agent_id"], "codex");
    let backing: Vec<String> = ada_d3["bot"]["backing_asids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    assert!(backing.contains(&ada_asid_1));
    assert!(backing.contains(&ada_asid_2));
    assert!(codex_prompts
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.contains("continue after agent switch")));

    // Gateway session listings (`/api/agent-sessions` and `/api/agent-sessions/page`)
    // must deduplicate retired/overflow Named Bot backing sessions so every client
    // (App, Desktop, CLI) sees at most one active session (`ada_asid_2`) for Ada.
    let (st, listed) = call(&s, "token", "GET", "/api/agent-sessions", json!(null)).await;
    assert_eq!(st, StatusCode::OK, "{listed}");
    let listed_asids: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["asid"].as_str())
        .collect();
    assert!(
        !listed_asids.contains(&ada_asid_1.as_str()),
        "retired Bot backing session must be hidden by Gateway: {listed_asids:?}"
    );
    assert!(
        listed_asids.contains(&ada_asid_2.as_str()),
        "current active Bot session remains addressable: {listed_asids:?}"
    );

    let (st, filtered_pi) = call(
        &s,
        "token",
        "GET",
        "/api/agent-sessions?agent_id=pi&limit=20",
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{filtered_pi}");
    let filtered_pi_asids: Vec<&str> = filtered_pi["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["asid"].as_str())
        .collect();
    assert!(
        !filtered_pi_asids.contains(&ada_asid_1.as_str()),
        "agent-scoped pi session list must also omit retired Bot session: {filtered_pi_asids:?}"
    );
}

#[test]
fn bot_capabilities_and_routes_are_announced_and_documented() {
    assert!(crate::API_CAPABILITIES.contains(&super::BOTS_CAPABILITY));
    assert!(crate::API_CAPABILITIES.contains(&super::BOT_SESSIONS_CAPABILITY));
    let spec = crate::platform::openapi::openapi_spec();
    for path in [
        "/api/orchestrations/bots",
        "/api/orchestrations/bots/{id}",
        "/api/orchestrations/bots/{id}/delete",
        "/api/orchestrations/bots/{id}/open",
        "/api/orchestrations/bots/{id}/dispatch",
    ] {
        assert!(
            spec["paths"][path].is_object(),
            "missing OpenAPI path {path}"
        );
    }
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn queued_dispatches_resume_on_startup_and_report_failures_to_caller_session() {
    use crate::agents::domain::{AgentPart, AgentSessionId};
    use crate::tasks::service::Outcome;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-boot-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude =
        FakeAgent::new("claude").with_sessions(&[("caller-resume", 1), ("caller-fail", 2)]);
    let claude_mgr = claude.manager();
    s.agent_runtime.attach_for_test(claude_mgr.clone()).await;
    s.agent_runtime
        .record_session_route("caller-resume", "claude")
        .await;
    s.agent_runtime
        .record_session_route("caller-fail", "claude")
        .await;

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Resumes queued tasks.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();

    // Persist a queued assignment directly in SQLite as if queued before a Gateway restart.
    let valid_payload = json!({
        "clean_goal": "resumed after gateway restart",
        "wire_goal": "resumed after gateway restart",
        "cwd": cwd,
        "attachments": [],
        "computer_ids": [],
        "mentions": [],
        "client_ref": null,
        "auto_approve": false,
        "caller_device_id": "phone",
        "caller_name": "Phone",
        "notice_target": {
            "kind": "session",
            "agent_id": "claude",
            "asid": "caller-resume"
        }
    })
    .to_string();
    store::enqueue_dispatch(&s.db, &ada_id, &valid_payload)
        .await
        .unwrap();

    // Also enqueue an assignment with an invalid non-existent directory so launch fails definitively,
    // plus an assignment for a deleted Bot id, verifying both report failure notices to `caller-fail`.
    let bad_dir_payload = json!({
        "clean_goal": "run in missing folder",
        "wire_goal": "run in missing folder",
        "cwd": "/nonexistent/bot/queue/folder/xyz",
        "attachments": [],
        "computer_ids": [],
        "mentions": [],
        "client_ref": null,
        "auto_approve": false,
        "caller_device_id": "phone",
        "caller_name": "Phone",
        "notice_target": {
            "kind": "session",
            "agent_id": "claude",
            "asid": "caller-fail"
        }
    })
    .to_string();
    let deleted_bot_payload = json!({
        "clean_goal": "assignment for deleted bot",
        "wire_goal": "assignment for deleted bot",
        "cwd": null,
        "attachments": [],
        "computer_ids": [],
        "mentions": [],
        "client_ref": null,
        "auto_approve": false,
        "caller_device_id": "phone",
        "caller_name": "Phone",
        "notice_target": {
            "kind": "session",
            "agent_id": "claude",
            "asid": "caller-fail"
        }
    })
    .to_string();
    store::enqueue_dispatch(&s.db, "b_deleted_before_boot", &deleted_bot_payload)
        .await
        .unwrap();

    // Trigger startup resumption!
    super::runtime::resume_queued_dispatches(s.clone());
    for _ in 0..200 {
        if pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("resumed after gateway restart"))
            && store::peek_dispatch(&s.db, "b_deleted_before_boot")
                .await
                .unwrap()
                .is_none()
            && store::peek_dispatch(&s.db, &ada_id)
                .await
                .unwrap()
                .is_none()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("resumed after gateway restart")),
        "startup drainer should launch persisted queued assignment"
    );
    assert!(
        store::peek_dispatch(&s.db, &ada_id)
            .await
            .unwrap()
            .is_none(),
        "launched queued item should be popped after launch"
    );

    // Complete Ada's resumed task so Ada becomes idle, then enqueue & drain `bad_dir_payload`.
    let ada_bot = store::get(&s.db, &ada_id).await.unwrap().unwrap();
    let open = s
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(crate::tasks::service::OPEN_STATES.to_vec()),
            asid: ada_bot.active_asid.clone(),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    s.tasks
        .complete(&open[0].id, "resumed task done", Outcome::Done)
        .await
        .unwrap();

    store::enqueue_dispatch(&s.db, &ada_id, &bad_dir_payload)
        .await
        .unwrap();
    let empty_after = super::runtime::drain_one(&s, &ada_id).await;
    assert!(!empty_after);
    assert!(
        store::peek_dispatch(&s.db, &ada_id)
            .await
            .unwrap()
            .is_none(),
        "definitively failed queued item should be popped after notifying caller"
    );

    // Verify `caller-fail` received system failure notices for BOTH the deleted Bot and bad cwd!
    let snap_fail = claude_mgr
        .sessions()
        .get_snapshot(&AgentSessionId("caller-fail".into()))
        .await
        .unwrap();
    let sys_notices: Vec<String> = snap_fail
        .timeline
        .iter()
        .filter_map(|item| match &item.part {
            AgentPart::System { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        sys_notices
            .iter()
            .any(|t| t.contains("deleted") && t.contains("assignment for deleted bot")),
        "expected deleted-Bot failure notice in caller-fail, got {sys_notices:?}"
    );
    assert!(
        sys_notices
            .iter()
            .any(|t| t.contains("failed") && t.contains("run in missing folder")),
        "expected bad-directory failure notice in caller-fail, got {sys_notices:?}"
    );
}

#[tokio::test]
async fn mutual_bot_mentions_deliver_each_report_once_without_ping_pong_loop() {
    use crate::agents::domain::{
        AgentDomainEvent, AgentPart, AgentSessionId, AgentSessionStatus, TimelineItem, TimelineRole,
    };
    use crate::tasks::domain::{now_ms, TaskId, TaskState};
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-loop-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    s.agent_runtime.attach_for_test(codex.manager()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Frontend bot.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();
    let (_, ada_open) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    let ada_asid = ada_open["asid"].as_str().unwrap().to_owned();

    let (st, rex) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Rex","role":"Backend bot.","spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let rex_id = rex["id"].as_str().unwrap().to_owned();
    let (_, rex_open) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{rex_id}/open"),
        json!({}),
    )
    .await;
    let rex_asid = rex_open["asid"].as_str().unwrap().to_owned();

    // Inside Ada's session, dispatch `@Rex`; inside Rex's session, dispatch `@Ada` (mutual cycle!).
    let (st, d_rex) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{rex_id}/dispatch"),
        json!({"goal":"check API contract","source_asid":ada_asid,"cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_rex}");
    let rex_task = TaskId(d_rex["task_id"].as_str().unwrap().to_owned());

    let (st, d_ada) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"check UI props","source_asid":rex_asid,"cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_ada}");
    let ada_task = TaskId(d_ada["task_id"].as_str().unwrap().to_owned());

    // Both Bots finish naturally in `IdleUnconfirmed` (without calling `tasks.complete`).
    s.tasks
        .move_for_test(
            &rex_task,
            TaskState::IdleUnconfirmed,
            Some("API contract ok"),
        )
        .await;
    s.tasks
        .move_for_test(&ada_task, TaskState::IdleUnconfirmed, Some("UI props ok"))
        .await;

    let first_pass = crate::tasks::notices::deliver(&s).await;
    assert_eq!(
        first_pass, 2,
        "each Bot should receive the other's report once"
    );

    let ada_notice = pi_prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("notice sent to Ada");
    let rex_notice = codex_prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("notice sent to Rex");
    assert!(ada_notice.contains("API contract ok"), "{ada_notice}");
    assert!(rex_notice.contains("UI props ok"), "{rex_notice}");

    // Simulate the full agent turn triggered by `[Muqun task update]` in BOTH Ada and Rex:
    // User notice item arrives -> session goes Busy -> session goes Idle.
    for (asid, notice_text) in [
        (ada_asid.as_str(), ada_notice.as_str()),
        (rex_asid.as_str(), rex_notice.as_str()),
    ] {
        let sid = AgentSessionId(asid.to_owned());
        let notice_item = TimelineItem {
            id: format!("notice-{asid}"),
            message_id: format!("msg-notice-{asid}"),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: notice_text.to_owned(),
            },
            seq: 10,
            updated_ms: now_ms() + 50,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        s.tasks
            .follow(
                &s,
                &AgentDomainEvent::TimelineUpsert {
                    asid: sid.clone(),
                    items: vec![notice_item],
                    groups: Vec::new(),
                    seq: 10,
                },
            )
            .await;
        s.tasks
            .follow(
                &s,
                &AgentDomainEvent::StatusChanged {
                    asid: sid.clone(),
                    status: AgentSessionStatus::Busy,
                    error: None,
                    seq: 11,
                },
            )
            .await;
        s.tasks
            .follow(
                &s,
                &AgentDomainEvent::StatusChanged {
                    asid: sid,
                    status: AgentSessionStatus::Idle,
                    error: None,
                    seq: 12,
                },
            )
            .await;
    }

    // Neither task may reopen or bounce a second `[Muqun task update]` back!
    let second_pass = crate::tasks::notices::deliver(&s).await;
    assert_eq!(
        second_pass, 0,
        "mutual @Bot notices must terminate after 1 delivery each without ping-pong reopening"
    );
}

#[tokio::test]
async fn idle_unconfirmed_bot_drains_queued_caller_preserves_untold_report_and_detaches_direct_chats(
) {
    use crate::agents::domain::{
        AgentDomainEvent, AgentPart, AgentSessionId, AgentSessionStatus, TimelineItem, TimelineRole,
    };
    use crate::tasks::domain::{now_ms, TaskId, TaskState};
    use crate::tasks::service::Outcome;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-idle-drain-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude = FakeAgent::new("claude").with_sessions(&[
        ("caller-a", 1),
        ("caller-b", 2),
        ("caller-c", 3),
    ]);
    let claude_prompts = claude.prompts.clone();
    s.agent_runtime.attach_for_test(claude.manager()).await;
    for caller in ["caller-a", "caller-b", "caller-c"] {
        s.agent_runtime.record_session_route(caller, "claude").await;
    }

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Answers questions.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();

    // 1. `caller-a` dispatches `@Ada`, and `caller-b` queues behind it while `Ada` is `Working`.
    let (st, d_a) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"inspect auth logs","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_a}");
    assert_eq!(d_a["status"], "started");
    let ada_asid = d_a["asid"].as_str().unwrap().to_owned();
    let task_a = TaskId(d_a["task_id"].as_str().unwrap().to_owned());

    let (st, d_b) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"inspect billing logs","source_asid":"caller-b","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_b}");
    assert_eq!(d_b["status"], "queued");

    // 2. `Ada` finishes `caller-a`'s turn naturally in `IdleUnconfirmed` (without `tasks.complete`),
    //    and BEFORE `notices::deliver` runs, `drain_one` launches `caller-b`'s queued assignment!
    s.tasks
        .move_for_test(
            &task_a,
            TaskState::IdleUnconfirmed,
            Some("auth logs clean: zero 401 errors"),
        )
        .await;
    super::runtime::drain_one(&s, &ada_id).await;

    assert!(
        pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("inspect billing logs")),
        "IdleUnconfirmed task must not deadlock queued @Bot dispatches from other sessions"
    );

    // 3. Even though `caller-b`'s task has already taken over `ada_asid`, `caller-a` must STILL
    //    receive `task_a`'s frozen report once when `notices::deliver` runs!
    let delivered_a = crate::tasks::notices::deliver(&s).await;
    assert_eq!(delivered_a, 1);
    assert!(
        claude_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("auth logs clean: zero 401 errors")),
        "caller-a's untold IdleUnconfirmed report must be preserved across resident session reuse"
    );

    // Complete `caller-b`'s task and deliver its report.
    let active_b = s
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(vec![TaskState::Working]),
            asid: Some(ada_asid.clone()),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(active_b.len(), 1);
    s.tasks
        .complete(&active_b[0].id, "billing logs clean", Outcome::Done)
        .await
        .unwrap();
    assert_eq!(crate::tasks::notices::deliver(&s).await, 1);
    claude_prompts.lock().unwrap().clear();

    // 4. Now the user chats directly inside `Ada`'s room (`/prompt`) AND hands off from `caller-c`
    //    into `Ada` (`/handoff`). Neither turn may reopen `Ada`'s old callback task or spam `caller-b`!
    let (st, direct) = call(
        &s,
        "token",
        "POST",
        &format!("/api/agent-sessions/{ada_asid}/prompt"),
        json!({"text":"format that table nicely"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{direct}");

    let (st, handoff) = call(
        &s,
        "token",
        "POST",
        "/api/agent-sessions/caller-c/handoff",
        json!({"target_asid": ada_asid, "text": "take over this draft"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{handoff}");

    let sid = AgentSessionId(ada_asid.clone());
    s.tasks
        .follow(
            &s,
            &AgentDomainEvent::TimelineUpsert {
                asid: sid.clone(),
                items: vec![TimelineItem {
                    id: "direct-user-1".into(),
                    message_id: "msg-direct-user-1".into(),
                    role: TimelineRole::User,
                    part: AgentPart::Text {
                        text: "format that table nicely".into(),
                    },
                    seq: 20,
                    updated_ms: now_ms() + 100,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                }],
                groups: Vec::new(),
                seq: 20,
            },
        )
        .await;
    s.tasks
        .follow(
            &s,
            &AgentDomainEvent::StatusChanged {
                asid: sid.clone(),
                status: AgentSessionStatus::Busy,
                error: None,
                seq: 21,
            },
        )
        .await;
    s.tasks
        .follow(
            &s,
            &AgentDomainEvent::StatusChanged {
                asid: sid,
                status: AgentSessionStatus::Idle,
                error: None,
                seq: 22,
            },
        )
        .await;

    assert_eq!(
        crate::tasks::notices::deliver(&s).await,
        0,
        "direct prompt or @session handoff into a Bot room must not send stale notices to prior callers"
    );
    assert!(
        claude_prompts.lock().unwrap().is_empty(),
        "prior callers must receive zero unexpected prompts, got {:?}",
        claude_prompts.lock().unwrap()
    );
}

#[tokio::test]
async fn session_notice_chain_rejects_cyclic_and_overdeep_local_delegations() {
    use crate::tasks::domain::{
        ForwardingContext, NoticeTarget, PrincipalKind, Requested, TaskOrigin, TaskPrincipal,
    };
    use crate::tasks::service::{DelegateRequest, Delivery, MAX_LOCAL_DELEGATION_DEPTH};
    use crate::test_support::FakeAgent;

    let s = state();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let session_specs: Vec<(String, u64)> = (0..=10).map(|i| (format!("ses-{i}"), 1)).collect();
    let borrowed: Vec<(&str, u64)> = session_specs
        .iter()
        .map(|(id, n)| (id.as_str(), *n))
        .collect();
    let claude = FakeAgent::new("claude").with_sessions(&borrowed);
    s.agent_runtime.attach_for_test(claude.manager()).await;
    for (id, _) in &session_specs {
        s.agent_runtime.record_session_route(id, "claude").await;
    }

    // Build chain `ses-0 <- ses-1 <- ... <- ses-8` (8 active hops).
    for hop in 0..MAX_LOCAL_DELEGATION_DEPTH {
        let parent_asid = format!("ses-{hop}");
        let child_asid = format!("ses-{}", hop + 1);
        let by = Requested {
            forwarding: ForwardingContext::Runtime,
            by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            origin: TaskOrigin::Agent,
            parent: None,
            name: None,
            server_id: None,
        };
        let req = DelegateRequest {
            delivery: Some(Delivery::Session),
            goal: format!("hop {hop}"),
            cwd: Some(cwd.clone()),
            agent_id: Some("claude".into()),
            ..Default::default()
        };
        let view = s
            .tasks
            .delegate_with(&s, by, req, Some(&child_asid), None, false, None, None)
            .await
            .unwrap();
        s.tasks
            .notify(
                &crate::tasks::domain::TaskId(view.task_id),
                &NoticeTarget::Session {
                    agent_id: "claude".into(),
                    asid: parent_asid,
                },
            )
            .await;
    }

    // `ses-2` trying to delegate back to `ses-0` (or a Bot backed by `ses-0`) forms a cycle.
    assert!(s
        .tasks
        .check_session_notice_chain("ses-2", Some("ses-0"), &[], MAX_LOCAL_DELEGATION_DEPTH)
        .await
        .is_err());
    assert!(s
        .tasks
        .check_session_notice_chain(
            "ses-2",
            None,
            &["ses-0".to_owned()],
            MAX_LOCAL_DELEGATION_DEPTH
        )
        .await
        .is_err());

    // `ses-7` (depth 7 < 8) can still delegate to fresh `ses-10`.
    assert!(s
        .tasks
        .check_session_notice_chain("ses-7", Some("ses-10"), &[], MAX_LOCAL_DELEGATION_DEPTH)
        .await
        .is_ok());

    // `ses-8` (depth 8 == MAX_LOCAL_DELEGATION_DEPTH) is refused from delegating deeper.
    assert!(s
        .tasks
        .check_session_notice_chain("ses-8", Some("ses-10"), &[], MAX_LOCAL_DELEGATION_DEPTH)
        .await
        .is_err());
}

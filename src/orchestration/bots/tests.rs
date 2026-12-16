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
    let response = super::super::routes::mount(axum::Router::new())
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

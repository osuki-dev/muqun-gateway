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

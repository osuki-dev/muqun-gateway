//! Unsent session text shared by paired clients. Revisions fence stale saves
//! and clears; a draft is never a prompt and never enters an agent's inbox.
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::{api_error, require_device, ApiResult, AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "session_drafts",
    steps: &["CREATE TABLE session_drafts(agent TEXT NOT NULL, asid TEXT NOT NULL, rev INTEGER NOT NULL, text TEXT NOT NULL, updated_ms INTEGER NOT NULL, PRIMARY KEY(agent, asid));"],
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDraft {
    pub rev: u64,
    pub text: String,
    pub updated_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DraftWrite {
    pub base_rev: u64,
    pub text: String,
}

fn load(db: &rusqlite::Connection, agent: &str, asid: &str) -> rusqlite::Result<SessionDraft> {
    Ok(db
        .query_row(
            "SELECT rev,text,updated_ms FROM session_drafts WHERE agent=?1 AND asid=?2",
            params![agent, asid],
            |row| {
                Ok(SessionDraft {
                    rev: row.get::<_, i64>(0)? as u64,
                    text: row.get(1)?,
                    updated_ms: row.get::<_, i64>(2)? as u64,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

async fn read(db: &SqliteStore, agent: String, asid: String) -> anyhow::Result<SessionDraft> {
    db.call(move |db| Ok(load(db, &agent, &asid)?)).await
}

/// Returns the current value and whether this write was accepted. Comparing
/// equal content before revision makes retries of an acknowledged save safe.
async fn write(
    db: &SqliteStore,
    agent: String,
    asid: String,
    patch: DraftWrite,
) -> anyhow::Result<(SessionDraft, bool)> {
    db.call(move |db| {
        let tx = db.transaction()?;
        let current = load(&tx, &agent, &asid)?;
        if current.text == patch.text { return Ok((current, true)); }
        if current.rev != patch.base_rev { return Ok((current, false)); }
        anyhow::ensure!(current.rev < i64::MAX as u64, "draft revision exhausted");
        let next = SessionDraft { rev: current.rev + 1, text: patch.text, updated_ms: crate::tasks::domain::now_ms() };
        // Keep an empty tombstone: deleting it would let an old offline client
        // resurrect a draft after another client successfully sent it.
        tx.execute("INSERT INTO session_drafts(agent,asid,rev,text,updated_ms) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(agent,asid) DO UPDATE SET rev=excluded.rev,text=excluded.text,updated_ms=excluded.updated_ms", params![agent, asid, next.rev as i64, next.text, next.updated_ms as i64])?;
        tx.commit()?;
        Ok((next, true))
    }).await
}

fn valid_key(agent: &str, asid: &str) -> bool {
    [agent, asid]
        .iter()
        .all(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
}
fn internal(_: anyhow::Error) -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "draft_store_failed",
        "Could not save or read the draft",
    )
}
async fn get_draft(
    State(state): State<AppState>,
    Path((agent, asid)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    if !valid_key(&agent, &asid) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_draft",
            "A draft requires an agent and session",
        ));
    }
    Ok(Json(json!(read(&state.db, agent, asid)
        .await
        .map_err(internal)?)))
}
async fn put_draft(
    State(state): State<AppState>,
    Path((agent, asid)): Path<(String, String)>,
    headers: HeaderMap,
    Json(patch): Json<DraftWrite>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_device(&state, &headers)?;
    if !valid_key(&agent, &asid)
        || patch.text.len() > 256 * 1024
        || patch.base_rev > i64::MAX as u64
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_draft",
            "Draft text is limited to 256 KiB and requires a valid revision",
        ));
    }
    let (draft, accepted) = write(&state.db, agent, asid, patch)
        .await
        .map_err(internal)?;
    Ok((
        if accepted {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        },
        Json(json!(draft)),
    ))
}

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router.route(
        "/api/agents/{agent_id}/sessions/{asid}/draft",
        get(get_draft).put(put_draft),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stale_devices_cannot_overwrite_or_resurrect_a_sent_draft() {
        let path = crate::test_state_dir().join(format!("draft-{}.sqlite", uuid::Uuid::new_v4()));
        let db = SqliteStore::open_scratch(&path, &[MIGRATION]);
        let save = |rev, text: &str| DraftWrite {
            base_rev: rev,
            text: text.into(),
        };
        let (first, ok) = write(&db, "codex".into(), "session".into(), save(0, "unsent"))
            .await
            .unwrap();
        assert!(ok);
        assert_eq!(
            read(&db, "opencode".into(), "session".into())
                .await
                .unwrap(),
            SessionDraft::default()
        );
        let (retry, ok) = write(&db, "codex".into(), "session".into(), save(0, "unsent"))
            .await
            .unwrap();
        assert!(ok);
        assert_eq!(first, retry);
        let (next, ok) = write(
            &db,
            "codex".into(),
            "session".into(),
            save(first.rev, "edited elsewhere"),
        )
        .await
        .unwrap();
        assert!(ok);
        let (conflict, ok) = write(&db, "codex".into(), "session".into(), save(first.rev, ""))
            .await
            .unwrap();
        assert!(!ok);
        assert_eq!(conflict, next);
        let (sent, ok) = write(&db, "codex".into(), "session".into(), save(next.rev, ""))
            .await
            .unwrap();
        assert!(ok);
        let (conflict, ok) = write(
            &db,
            "codex".into(),
            "session".into(),
            save(0, "old offline text"),
        )
        .await
        .unwrap();
        assert!(!ok);
        assert_eq!(conflict, sent);
    }
    #[tokio::test]
    async fn draft_routes_require_pairing_and_preserve_conflicts_across_reopen() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let state = crate::test_support::test_state(
            "admin",
            vec![crate::test_support::test_device("phone", "paired")],
        );
        let app = mount(Router::new()).with_state(state.clone());
        let path = "/api/agents/codex/sessions/scratch/draft";
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let request = |text: &str, rev| {
            Request::builder()
                .method("PUT")
                .uri(path)
                .header("Authorization", "Bearer paired")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({"base_rev":rev, "text":text}).to_string()))
                .unwrap()
        };
        let response = app.clone().oneshot(request("from phone", 0)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved: SessionDraft =
            serde_json::from_slice(&to_bytes(response.into_body(), 1_000_000).await.unwrap())
                .unwrap();
        let response = app
            .clone()
            .oneshot(request("stale desktop", 0))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let current: SessionDraft =
            serde_json::from_slice(&to_bytes(response.into_body(), 1_000_000).await.unwrap())
                .unwrap();
        assert_eq!(current, saved);
        let response = app
            .oneshot(request(&"x".repeat(256 * 1024 + 1), saved.rev))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            read(&state.db, "codex".into(), "scratch".into())
                .await
                .unwrap(),
            saved
        );

        let db_path =
            crate::test_state_dir().join(format!("draft-reopen-{}.sqlite", uuid::Uuid::new_v4()));
        let db = SqliteStore::open(&db_path, None, &[MIGRATION]).unwrap();
        write(
            &db,
            "codex".into(),
            "scratch".into(),
            DraftWrite {
                base_rev: 0,
                text: "survives restart".into(),
            },
        )
        .await
        .unwrap();
        drop(db);
        let reopened = SqliteStore::open(&db_path, None, &[MIGRATION]).unwrap();
        assert_eq!(
            read(&reopened, "codex".into(), "scratch".into())
                .await
                .unwrap()
                .text,
            "survives restart"
        );
        drop(reopened);
        let _ = std::fs::remove_file(db_path);
    }
}

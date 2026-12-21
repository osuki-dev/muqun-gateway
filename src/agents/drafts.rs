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
    steps: &["CREATE TABLE session_drafts(agent TEXT NOT NULL, asid TEXT NOT NULL, rev INTEGER NOT NULL, text TEXT NOT NULL, updated_ms INTEGER NOT NULL, PRIMARY KEY(agent, asid));", "ALTER TABLE session_drafts ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]';"],
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftAttachment {
    pub path: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDraft {
    pub rev: u64,
    pub text: String,
    pub updated_ms: u64,
    #[serde(default)]
    pub attachments: Vec<DraftAttachment>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DraftWrite {
    pub base_rev: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<DraftAttachment>>,
}

fn load(db: &rusqlite::Connection, agent: &str, asid: &str) -> rusqlite::Result<SessionDraft> {
    Ok(db
        .query_row(
            "SELECT rev,text,updated_ms,attachments FROM session_drafts WHERE agent=?1 AND asid=?2",
            params![agent, asid],
            |row| {
                Ok(SessionDraft {
                    rev: row.get::<_, i64>(0)? as u64,
                    text: row.get(1)?,
                    updated_ms: row.get::<_, i64>(2)? as u64,
                    attachments: serde_json::from_str(&row.get::<_, String>(3)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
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
        let attachments = patch.attachments.unwrap_or_else(|| current.attachments.clone());
        if current.text == patch.text && current.attachments == attachments { return Ok((current, true)); }
        if current.rev != patch.base_rev { return Ok((current, false)); }
        anyhow::ensure!(current.rev < i64::MAX as u64, "draft revision exhausted");
        let next = SessionDraft { rev: current.rev + 1, text: patch.text, updated_ms: crate::tasks::domain::now_ms(), attachments };
        // Keep an empty tombstone: deleting it would let an old offline client
        // resurrect a draft after another client successfully sent it.
        tx.execute("INSERT INTO session_drafts(agent,asid,rev,text,updated_ms,attachments) VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(agent,asid) DO UPDATE SET rev=excluded.rev,text=excluded.text,updated_ms=excluded.updated_ms,attachments=excluded.attachments", params![agent, asid, next.rev as i64, next.text, next.updated_ms as i64, serde_json::to_string(&next.attachments)?])?;
        tx.commit()?;
        Ok((next, true))
    }).await
}

pub(crate) fn pinned_uploads(
    db: &rusqlite::Connection,
) -> rusqlite::Result<std::collections::HashSet<String>> {
    let mut query = db.prepare(
        "SELECT json_extract(value, '$.path') FROM session_drafts, json_each(attachments)",
    )?;
    let rows = query.query_map([], |row| row.get(0))?.collect();
    rows
}

pub(crate) async fn retains_upload(db: &SqliteStore, path: String) -> anyhow::Result<bool> {
    db.call(move |db| Ok(pinned_uploads(db)?.contains(&path)))
        .await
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
    Json(mut patch): Json<DraftWrite>,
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
    if let Some(files) = &mut patch.attachments {
        if files.len() > 32 {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_draft",
                "A draft supports at most 32 attachments",
            ));
        }
        let root = crate::platform::uploads::ensure_uploads_dir()
            .map_err(|_| internal(anyhow::anyhow!("upload directory")))?;
        for file in files {
            let path = std::path::Path::new(&file.path);
            let valid = path.parent() == Some(root.as_path())
                && path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(crate::platform::uploads::safe_upload_component)
                    .is_some()
                && !file.name.is_empty()
                && file.name.len() <= 512
                && !file.name.chars().any(char::is_control);
            if !valid {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_draft_attachment",
                    "Draft attachments must be Gateway uploads",
                ));
            }
            let metadata = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file());
            let Some(metadata) = metadata else {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_draft_attachment",
                    "The uploaded attachment is no longer available",
                ));
            };
            let Some(kind) = crate::platform::uploads::sniff_stored_upload(path, &file.name) else {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_draft_attachment",
                    "Unsupported attachment",
                ));
            };
            file.mime = kind.mime.into();
            file.size = metadata.len();
        }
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
    #[cfg(unix)]
    #[tokio::test]
    async fn draft_attachments_reject_external_paths_and_symlinks() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        let state = crate::test_support::test_state(
            "admin",
            vec![crate::test_support::test_device("phone", "paired")],
        );
        let app = mount(Router::new()).with_state(state);
        let root = crate::platform::uploads::ensure_uploads_dir().unwrap();
        let file = root.join(format!("{}.txt", uuid::Uuid::new_v4()));
        let link = root.join(format!("{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&file, "draft attachment").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        for (candidate, expected) in [
            (root.join("../outside.txt"), StatusCode::BAD_REQUEST),
            (link.clone(), StatusCode::BAD_REQUEST),
            (file.clone(), StatusCode::OK),
        ] {
            let response = app.clone().oneshot(Request::builder()
                .method("PUT")
                .uri("/api/agents/codex/sessions/attachment-boundary/draft")
                .header("Authorization", "Bearer paired")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({
                    "base_rev": 0, "text": "",
                    "attachments": [{"path":candidate,"name":"note.txt","mime":"image/png","size":999}]
                }).to_string())).unwrap()).await.unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let saved: SessionDraft = serde_json::from_slice(
                    &to_bytes(response.into_body(), 1_000_000).await.unwrap(),
                )
                .unwrap();
                assert_eq!(saved.attachments[0].size, 16);
                assert_eq!(saved.attachments[0].mime, "text/plain; charset=utf-8");
            }
        }
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(file).unwrap();
    }
    #[tokio::test]
    async fn attachments_survive_reopen_and_stale_clears() {
        let path =
            crate::test_state_dir().join(format!("draft-files-{}.sqlite", uuid::Uuid::new_v4()));
        let db = SqliteStore::open(&path, None, &[MIGRATION]).unwrap();
        let files = vec![DraftAttachment {
            path: "/uploads/fixture.png".into(),
            name: "photo.png".into(),
            mime: "image/png".into(),
            size: 12,
        }];
        let (saved, accepted) = write(
            &db,
            "codex".into(),
            "scratch".into(),
            DraftWrite {
                base_rev: 0,
                text: "image".into(),
                attachments: Some(files.clone()),
            },
        )
        .await
        .unwrap();
        assert!(accepted);
        drop(db);
        let db = SqliteStore::open(&path, None, &[MIGRATION]).unwrap();
        assert_eq!(
            read(&db, "codex".into(), "scratch".into()).await.unwrap(),
            saved
        );
        assert!(retains_upload(&db, files[0].path.clone()).await.unwrap());
        let (current, accepted) = write(
            &db,
            "codex".into(),
            "scratch".into(),
            DraftWrite {
                base_rev: 0,
                text: "".into(),
                attachments: Some(vec![]),
            },
        )
        .await
        .unwrap();
        assert!(!accepted);
        assert_eq!(current, saved);
        let (_, accepted) = write(
            &db,
            "codex".into(),
            "scratch".into(),
            DraftWrite {
                base_rev: saved.rev,
                text: "".into(),
                attachments: Some(vec![]),
            },
        )
        .await
        .unwrap();
        assert!(accepted);
        assert!(!retains_upload(&db, files[0].path.clone()).await.unwrap());
    }
    #[tokio::test]
    async fn stale_devices_cannot_overwrite_or_resurrect_a_sent_draft() {
        let path = crate::test_state_dir().join(format!("draft-{}.sqlite", uuid::Uuid::new_v4()));
        let db = SqliteStore::open_scratch(&path, &[MIGRATION]);
        let save = |rev, text: &str| DraftWrite {
            base_rev: rev,
            text: text.into(),
            attachments: None,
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
                attachments: None,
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

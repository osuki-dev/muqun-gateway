use rusqlite::{params, OptionalExtension};

use super::{Run, Start};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "orchestration",
    steps: &[
        "CREATE TABLE orchestration_runs (
        id TEXT PRIMARY KEY, owner TEXT NOT NULL, client_ref TEXT NOT NULL,
        request TEXT NOT NULL, created_ms INTEGER NOT NULL, task_id TEXT,
        UNIQUE(owner, client_ref));",
        "ALTER TABLE orchestration_runs ADD COLUMN state_json TEXT;",
        "CREATE TABLE IF NOT EXISTS session_parent_links (
        child_asid TEXT PRIMARY KEY,
        parent_asid TEXT NOT NULL,
        task_id TEXT,
        updated_ms INTEGER NOT NULL);",
        "ALTER TABLE orchestration_runs ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;",
        "CREATE TABLE run_events(run_id TEXT NOT NULL, rev INTEGER NOT NULL, at_ms INTEGER NOT NULL, cause TEXT NOT NULL, PRIMARY KEY(run_id, rev));",
        "CREATE TABLE orchestration_settings(id INTEGER PRIMARY KEY CHECK(id = 1), rev INTEGER NOT NULL, enabled INTEGER NOT NULL, shepherd_pool TEXT NOT NULL, agent_pool TEXT NOT NULL, updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL);",
        // The Lead sessions of paused runs, which hold their wake-ups
        // (`kernel::holds_wakes`, read on every notice delivery).
        "CREATE INDEX orchestration_runs_paused_lead ON orchestration_runs(json_extract(state_json, '$.coder_asid')) WHERE json_extract(state_json, '$.hold.kind') = 'paused';",
    ],
};

/// The columns `row` reads, in its order.
const COLUMNS: &str = "id,owner,request,created_ms,task_id,state_json,rev";

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    let request_str: String = row.get(2)?;
    let request: Start = serde_json::from_str(&request_str).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let state_json: Option<String> = row.get(5)?;
    let state = match state_json {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        _ => super::RunState::for_request(&request, super::Base::default()),
    };
    Ok(Run {
        id: row.get(0)?,
        owner: row.get(1)?,
        request,
        created_ms: row.get::<_, i64>(3)? as u64,
        task_id: row.get(4)?,
        state,
        rev: row.get::<_, i64>(6)? as u64,
    })
}

/// Reserve before launching anything. Only the caller that inserted may dispatch.
/// Repeated requests return the same run, even after a crash during dispatch.
pub(super) async fn reserve(
    db: &SqliteStore,
    owner: String,
    request: Start,
) -> anyhow::Result<(Run, bool)> {
    // Read before the write: the store's one thread never waits on a
    // workspace.
    let base = super::base_of(&request.cwd, &request.goal).await;
    db.call(move |db| {
        let id = format!("o_{}", uuid::Uuid::new_v4());
        let now = crate::tasks::domain::now_ms() as i64;
        let initial_state = super::RunState::for_request(&request, base);
        let state_json = serde_json::to_string(&initial_state)?;
        let fresh = db.execute(
            "INSERT INTO orchestration_runs(id,owner,client_ref,request,created_ms,state_json)
             VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(owner,client_ref) DO NOTHING",
            params![
                id,
                owner,
                request.client_ref,
                serde_json::to_string(&request)?,
                now,
                state_json
            ],
        )? == 1;
        let run = db.query_row(
            &format!("SELECT {COLUMNS} FROM orchestration_runs WHERE owner=?1 AND client_ref=?2"),
            params![owner, request.client_ref],
            row,
        )?;
        Ok((run, fresh))
    })
    .await
}

/// Assign the run's next revision and record why. Call inside the transaction
/// that makes the change.
fn next_revision(db: &rusqlite::Transaction<'_>, id: &str, cause: &str) -> rusqlite::Result<u64> {
    let rev: i64 = db.query_row(
        "UPDATE orchestration_runs SET rev=rev+1 WHERE id=?1 RETURNING rev",
        [id],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,rev,at_ms,cause) VALUES(?1,?2,?3,?4)",
        params![id, rev, crate::tasks::domain::now_ms() as i64, cause],
    )?;
    Ok(rev as u64)
}

/// Store `state` as the run's next revision. Writes nothing and returns `None`
/// when it equals what is stored.
pub(super) async fn commit(
    db: &SqliteStore,
    id: String,
    state: super::RunState,
    cause: &'static str,
) -> anyhow::Result<Option<u64>> {
    db.call(move |db| {
        let json = serde_json::to_string(&state)?;
        let tx = db.transaction()?;
        let stored: Option<String> = tx.query_row(
            "SELECT state_json FROM orchestration_runs WHERE id=?1",
            [&id],
            |row| row.get(0),
        )?;
        if stored.as_deref() == Some(json.as_str()) {
            return Ok(None);
        }
        tx.execute(
            "UPDATE orchestration_runs SET state_json=?2 WHERE id=?1",
            params![id, json],
        )?;
        let rev = next_revision(&tx, &id, cause)?;
        tx.commit()?;
        Ok(Some(rev))
    })
    .await
}

/// Store a new Lead as the run's next revision: the request that names it
/// and the state that runs it, in one transaction.
pub(super) async fn commit_lead(
    db: &SqliteStore,
    id: String,
    request: super::Start,
    state: super::RunState,
    cause: &'static str,
) -> anyhow::Result<u64> {
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE orchestration_runs SET request=?2, state_json=?3 WHERE id=?1",
            params![
                id,
                serde_json::to_string(&request)?,
                serde_json::to_string(&state)?
            ],
        )?;
        let rev = next_revision(&tx, &id, cause)?;
        tx.commit()?;
        Ok(rev)
    })
    .await
}

/// File the root task and every task already under it (delegated before the
/// bind) under the run. A task filed under another run keeps it, and the
/// tasks under it are not entered, the root included. Tasks inserted later inherit the run from
/// their parent.
pub(crate) fn bind_root(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
    task_id: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "WITH RECURSIVE tree(id) AS \
           (SELECT id FROM tasks WHERE id = ?2 AND (run_id IS NULL OR run_id = ?1) \
           UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_task_id = tree.id \
           WHERE t.run_id IS NULL OR t.run_id = ?1) \
         UPDATE tasks SET run_id=?1 WHERE id IN (SELECT id FROM tree) AND run_id IS NULL",
        params![run_id, task_id],
    )?;
    Ok(())
}

/// File run `id`'s root task `task_id`, and the tasks under it, under it.
pub(super) async fn file_root(db: &SqliteStore, id: String, task_id: String) -> anyhow::Result<()> {
    db.call(move |db| {
        let tx = db.transaction()?;
        bind_root(&tx, &id, &task_id)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Bind the run to its root task. Returns the revision this assigned.
pub(super) async fn set_task_id(
    db: &SqliteStore,
    id: String,
    task_id: String,
) -> anyhow::Result<u64> {
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1",
            params![id, task_id],
        )?;
        bind_root(&tx, &id, &task_id)?;
        let rev = next_revision(&tx, &id, "task_bound")?;
        tx.commit()?;
        Ok(rev)
    })
    .await
}

pub(super) async fn read(db: &SqliteStore, id: String) -> anyhow::Result<Option<Run>> {
    db.call(move |db| {
        Ok(db
            .query_row(
                &format!("SELECT {COLUMNS} FROM orchestration_runs WHERE id=?1"),
                [id],
                row,
            )
            .optional()?)
    })
    .await
}

pub(super) async fn session_has_run(db: &SqliteStore, asid: &str) -> anyhow::Result<bool> {
    let asid = asid.to_owned();
    db.call(move |db| {
        let count: i64 = db.query_row(
            "SELECT COUNT(1) FROM orchestration_runs
             WHERE json_extract(state_json, '$.coder_asid') = ?1
                OR json_extract(request, '$.session_id') = ?1
                OR json_extract(request, '$.asid') = ?1",
            params![asid],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    })
    .await
}

pub(crate) async fn latest_for_caller(
    db: &SqliteStore,
    asid: Option<&str>,
    parent_task_id: Option<&str>,
) -> anyhow::Result<Option<Run>> {
    let asid = asid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let task_id = parent_task_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if asid.is_none() && task_id.is_none() {
        return Ok(None);
    }
    db.call(move |db| {
        Ok(db
            .query_row(
                &format!(
                    "SELECT {COLUMNS}
                     FROM orchestration_runs
                     WHERE (?1 IS NOT NULL AND task_id = ?1)
                        OR (?2 IS NOT NULL AND (
                            json_extract(state_json, '$.coder_asid') = ?2
                            OR json_extract(request, '$.session_id') = ?2
                            OR json_extract(request, '$.asid') = ?2
                        ))
                     ORDER BY created_ms DESC, id DESC
                     LIMIT 1"
                ),
                params![task_id, asid],
                row,
            )
            .optional()?)
    })
    .await
}

pub(super) async fn list(db: &SqliteStore) -> anyhow::Result<Vec<Run>> {
    db.call(move |db| {
        let mut query = db.prepare(&format!(
            "SELECT {COLUMNS} FROM orchestration_runs ORDER BY created_ms DESC,id LIMIT 100"
        ))?;
        let rows = query
            .query_map([], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
}

pub(super) async fn by_ref(
    db: &SqliteStore,
    owner: String,
    reference: String,
) -> anyhow::Result<Option<Run>> {
    db.call(move |db| {
        Ok(db
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM orchestration_runs WHERE owner=?1 AND client_ref=?2"
                ),
                params![owner, reference],
                row,
            )
            .optional()?)
    })
    .await
}

/// Recover the binding from the task's durable client reference. Never launch a
/// replacement when a dispatch acknowledgement was lost.
pub(super) async fn recover(db: &SqliteStore, run: Run) -> anyhow::Result<Run> {
    db.call(move |db| {
        let mut run = run;
        if run.task_id.is_none() {
            let owner = serde_json::to_string(&crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: run.owner.clone(),
            })?;
            let exact_ref = run.task_ref();
            let failover_like = format!("{exact_ref}:failover:%");
            run.task_id = db
                .query_row(
                    "SELECT id FROM tasks WHERE (client_ref=?1 OR client_ref LIKE ?2) AND created_by=?3 AND parent_task_id IS NULL ORDER BY created_ms DESC LIMIT 1",
                    params![exact_ref, failover_like, owner],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(task) = &run.task_id {
                let tx = db.transaction()?;
                if tx.execute(
                    "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1 AND task_id IS NULL",
                    params![run.id, task],
                )? == 1
                {
                    bind_root(&tx, &run.id, task)?;
                    run.rev = next_revision(&tx, &run.id, "task_bound")?;
                }
                tx.commit()?;
            }
        }
        Ok(run)
    })
    .await
}

pub(crate) async fn record_session_parent(
    db: &SqliteStore,
    child_asid: String,
    parent_asid: String,
    task_id: Option<String>,
    updated_ms: u64,
) -> anyhow::Result<()> {
    let child = child_asid.trim().to_string();
    let parent = parent_asid.trim().to_string();
    if child.is_empty() || parent.is_empty() || child == parent {
        return Ok(());
    }
    db.call(move |db| {
        db.execute(
            "INSERT INTO session_parent_links(child_asid, parent_asid, task_id, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(child_asid) DO UPDATE SET
               parent_asid = excluded.parent_asid,
               task_id = COALESCE(excluded.task_id, session_parent_links.task_id),
               updated_ms = excluded.updated_ms",
            params![child, parent, task_id, updated_ms as i64],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn all_session_parents(
    db: &SqliteStore,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    db.call(|db| {
        let mut stmt =
            db.prepare("SELECT child_asid, parent_asid FROM session_parent_links LIMIT 2000")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut map = std::collections::HashMap::new();
        for item in rows {
            let (child, parent) = item?;
            if !child.is_empty() && !parent.is_empty() && child != parent {
                map.insert(child, parent);
            }
        }
        Ok(map)
    })
    .await
}

#[cfg(test)]
mod tests {
    use crate::tasks::domain::{
        PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
    };
    use crate::{test_device, test_state, AppState};

    async fn insert(state: &AppState, parent: Option<TaskId>) -> TaskId {
        state
            .tasks
            .insert_for_test(&Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "bounded work".into(),
                cwd: None,
                binding: TaskBinding::None,
                state: TaskState::Working,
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
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await
    }

    /// Children delegated before the run bound its root (a recovered
    /// binding) join the run with it; one already filed elsewhere stays.
    #[tokio::test]
    async fn binding_a_root_files_the_tasks_already_under_it() {
        let state = test_state("admin", vec![test_device("owner", "token")]);
        let start = serde_json::from_value(serde_json::json!({
            "client_ref": "request-1",
            "goal": "bounded work",
            "cwd": "/work",
            "coordinator": "opencode",
        }))
        .unwrap();
        let (run, _) = super::reserve(&state.db, "owner".into(), start)
            .await
            .unwrap();
        let root = insert(&state, None).await;
        let child = insert(&state, Some(root.clone())).await;
        let grandchild = insert(&state, Some(child.clone())).await;
        let filed = insert(&state, Some(root.clone())).await;
        let under_filed = insert(&state, Some(filed.clone())).await;
        state.tasks.assign_run(&filed, "run-other").await.unwrap();

        super::set_task_id(&state.db, run.id.clone(), root.0.clone())
            .await
            .unwrap();

        for task in [&root, &child, &grandchild] {
            assert_eq!(
                state.tasks.run_of(task).await.unwrap().as_deref(),
                Some(run.id.as_str())
            );
        }
        assert_eq!(
            state.tasks.run_of(&filed).await.unwrap().as_deref(),
            Some("run-other")
        );
        // Another run's subtree is not entered.
        assert_eq!(state.tasks.run_of(&under_filed).await.unwrap(), None);

        // Nor through a root that is another run's.
        let start = serde_json::from_value(serde_json::json!({
            "client_ref": "request-2",
            "goal": "bounded work",
            "cwd": "/work",
            "coordinator": "opencode",
        }))
        .unwrap();
        let (second, _) = super::reserve(&state.db, "owner".into(), start)
            .await
            .unwrap();
        super::set_task_id(&state.db, second.id.clone(), filed.0.clone())
            .await
            .unwrap();
        assert_eq!(state.tasks.run_of(&under_filed).await.unwrap(), None);
    }
}

//! The Shepherd settings: whether clients offer orchestration, and the two
//! model pools a start request uses when it names none. One value per
//! gateway, so every paired device sees and edits the same one.

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::ReviewerSpec;
use crate::platform::store::sqlite::{Migration, SqliteStore};

/// The per-session orchestration switch (`/api/orchestrations/sessions/{asid}`),
/// and how the start route took each message (`intake::record`): a hash of
/// the body, never its text, for 24 hours.
pub(crate) const SESSIONS_MIGRATION: Migration = Migration {
    namespace: "orchestration_sessions",
    steps: &[
        SWITCHES_BY_ASID,
        "
CREATE TABLE orchestration_intake_refs(owner TEXT NOT NULL, client_ref TEXT NOT NULL,
  body_hash TEXT NOT NULL, routed TEXT NOT NULL, run_id TEXT, at_ms INTEGER NOT NULL,
  PRIMARY KEY(owner, client_ref));
CREATE INDEX orchestration_intake_refs_by_age ON orchestration_intake_refs(at_ms);
",
        // Rows are not carried over: an old row does not say which agent's session it was.
        "
DROP TABLE orchestration_session_switches;
CREATE TABLE orchestration_session_switches(agent TEXT NOT NULL, asid TEXT NOT NULL,
  enabled INTEGER NOT NULL, updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL,
  PRIMARY KEY(agent, asid));
",
        "CREATE TABLE orchestration_pool_overrides(agent TEXT NOT NULL, asid TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(agent, asid)); CREATE TABLE orchestration_pool_scopes(run_id TEXT PRIMARY KEY, agent TEXT NOT NULL, asid TEXT NOT NULL);",
    ],
};

/// Step 0 as it shipped: the switch keyed by the session id alone, which is
/// only unique within its agent. Replaced by the last step.
const SWITCHES_BY_ASID: &str = "
CREATE TABLE orchestration_session_switches(asid TEXT PRIMARY KEY, enabled INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL);
";

/// Most entries one pool may hold, as on a start request.
pub(crate) const MAX_POOL: usize = 12;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Settings {
    /// Bumped by every change; 0 when never written.
    pub rev: u64,
    pub enabled: bool,
    pub shepherd_pool: Vec<ReviewerSpec>,
    pub agent_pool: Vec<ReviewerSpec>,
}

/// A `PUT`: an absent field is left as stored. With `base_rev` the write
/// applies only to that revision.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Patch {
    pub enabled: Option<bool>,
    pub shepherd_pool: Option<Vec<ReviewerSpec>>,
    pub agent_pool: Option<Vec<ReviewerSpec>>,
    pub base_rev: Option<u64>,
}

impl Patch {
    /// Whether every pool it sets is one a start request would accept.
    pub(crate) fn valid(&self) -> bool {
        use crate::tasks::service::valid_name;
        [&self.shepherd_pool, &self.agent_pool]
            .into_iter()
            .flatten()
            .all(|pool| {
                pool.len() <= MAX_POOL
                    && pool.iter().all(|entry| {
                        valid_name(&entry.agent)
                            && entry.model.as_deref().is_none_or(valid_name)
                            && entry.variant.as_deref().is_none_or(valid_name)
                            && entry.machine.as_deref().is_none_or(valid_name)
                    })
            })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Written {
    /// Stored as a new revision.
    Changed(Settings),
    /// The patch left every field as it was; nothing was stored.
    Unchanged(Settings),
    /// `base_rev` is not the stored revision; nothing was stored.
    Conflict(Settings),
}

fn pool(raw: String) -> rusqlite::Result<Vec<ReviewerSpec>> {
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn load(db: &rusqlite::Connection) -> rusqlite::Result<Settings> {
    let row = db
        .query_row(
            "SELECT rev,enabled,shepherd_pool,agent_pool FROM orchestration_settings WHERE id=1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((rev, enabled, shepherd_pool, agent_pool)) = row else {
        return Ok(Settings::default());
    };
    Ok(Settings {
        rev: rev as u64,
        enabled,
        shepherd_pool: pool(shepherd_pool)?,
        agent_pool: pool(agent_pool)?,
    })
}

/// The stored settings, or the never-written value.
pub(crate) async fn read(db: &SqliteStore) -> anyhow::Result<Settings> {
    db.call(|db| Ok(load(db)?)).await
}

/// A new dispatch follows the current pools. Keep the stored run request and
/// existing attempts as historical facts; only the selection view changes.
/// `None` means settings have never been saved, not that the pools were cleared.
pub(crate) async fn for_dispatch(
    db: &SqliteStore,
    run: &super::Run,
) -> anyhow::Result<Option<super::Run>> {
    let current = super::pools::effective(db, run).await?;
    if current.rev == 0 {
        return Ok(None);
    }
    let mut effective = run.clone();
    effective.state.pool_settings_rev = current.rev;
    effective.request.shepherd_pool = current.shepherd_pool;
    effective.request.agent_pool = current.agent_pool;
    effective.request.reviewer = None;
    // These observations contain the old specs and their ordering. New
    // selection probes health afresh; admission uses the saved pool order.
    effective.state.worker_statuses.clear();
    effective.state.route_decision = None;
    Ok(Some(effective))
}

/// Apply `patch` (already validated) in one transaction: compare with the
/// stored value and store a new revision only when something changed.
pub(crate) async fn write(db: &SqliteStore, patch: Patch, by: &str) -> anyhow::Result<Written> {
    let by = by.to_owned();
    db.call(move |db| {
        let tx = db.transaction()?;
        let stored = load(&tx)?;
        if patch.base_rev.is_some_and(|base| base != stored.rev) {
            return Ok(Written::Conflict(stored));
        }
        let next = Settings {
            rev: stored.rev + 1,
            enabled: patch.enabled.unwrap_or(stored.enabled),
            shepherd_pool: patch
                .shepherd_pool
                .unwrap_or_else(|| stored.shepherd_pool.clone()),
            agent_pool: patch
                .agent_pool
                .unwrap_or_else(|| stored.agent_pool.clone()),
        };
        let same = next.enabled == stored.enabled
            && next.shepherd_pool == stored.shepherd_pool
            && next.agent_pool == stored.agent_pool;
        if same {
            return Ok(Written::Unchanged(stored));
        }
        tx.execute(
            "INSERT INTO orchestration_settings(id,rev,enabled,shepherd_pool,agent_pool,updated_ms,updated_by)
             VALUES(1,?1,?2,?3,?4,?5,?6)
             ON CONFLICT(id) DO UPDATE SET rev=excluded.rev, enabled=excluded.enabled,
               shepherd_pool=excluded.shepherd_pool, agent_pool=excluded.agent_pool,
               updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
            params![
                next.rev as i64,
                next.enabled,
                serde_json::to_string(&next.shepherd_pool)?,
                serde_json::to_string(&next.agent_pool)?,
                crate::tasks::domain::now_ms() as i64,
                by,
            ],
        )?;
        tx.commit()?;
        Ok(Written::Changed(next))
    })
    .await
}

/// The orchestration switch stored for session `asid` of agent `agent` (a
/// session id is only unique within its agent); `None` when no device has
/// set one, so the gateway-wide `enabled` stands for it.
pub(crate) async fn session_switch(
    db: &SqliteStore,
    agent: &str,
    asid: &str,
) -> anyhow::Result<Option<bool>> {
    let (agent, asid) = (agent.to_owned(), asid.to_owned());
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT enabled FROM orchestration_session_switches WHERE agent=?1 AND asid=?2",
                params![agent, asid],
                |row| row.get::<_, bool>(0),
            )
            .optional()?)
    })
    .await
}

/// Forget the switch of session `asid` of agent `agent`, which was deleted.
pub(crate) async fn forget_session_switch(
    db: &SqliteStore,
    agent: &str,
    asid: &str,
) -> anyhow::Result<()> {
    let (agent, asid) = (agent.to_owned(), asid.to_owned());
    db.call(move |db| {
        db.execute(
            "DELETE FROM orchestration_session_switches WHERE agent=?1 AND asid=?2",
            params![agent, asid],
        )?;
        db.execute(
            "DELETE FROM orchestration_pool_overrides WHERE agent=?1 AND asid=?2",
            params![agent, asid],
        )?;
        Ok(())
    })
    .await
}

/// Store the switch of session `asid` of agent `agent`. `true` when that
/// changed what was stored, including a first value for a session that had
/// none.
pub(crate) async fn set_session_switch(
    db: &SqliteStore,
    agent: &str,
    asid: &str,
    enabled: bool,
    by: &str,
) -> anyhow::Result<bool> {
    let (agent, asid, by) = (agent.to_owned(), asid.to_owned(), by.to_owned());
    db.call(move |db| {
        let tx = db.transaction()?;
        let stored: Option<bool> = tx
            .query_row(
                "SELECT enabled FROM orchestration_session_switches WHERE agent=?1 AND asid=?2",
                params![agent, asid],
                |row| row.get(0),
            )
            .optional()?;
        if stored == Some(enabled) {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO orchestration_session_switches(agent,asid,enabled,updated_ms,updated_by)
             VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(agent,asid) DO UPDATE SET enabled=excluded.enabled,
               updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
            params![
                agent,
                asid,
                enabled,
                crate::tasks::domain::now_ms() as i64,
                by
            ],
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

#[cfg(test)]
mod session_switch_tests {
    use super::*;

    /// A store that applied only the first, asid-keyed step and holds a
    /// switch opens with today's steps and then keeps switches per agent.
    #[tokio::test]
    async fn a_store_with_the_asid_keyed_switch_table_moves_to_agent_keyed_switches() {
        let path = crate::test_state_dir()
            .join(format!("switch-migration-{}.sqlite3", uuid::Uuid::new_v4()));
        let first = Migration {
            namespace: SESSIONS_MIGRATION.namespace,
            steps: &[SWITCHES_BY_ASID],
        };
        {
            let old = SqliteStore::open(&path, None, &[first]).unwrap();
            old.call(|db| {
                db.execute(
                    "INSERT INTO orchestration_session_switches(asid,enabled,updated_ms,updated_by)
                     VALUES('s1',0,1,'owner')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        }
        let store = SqliteStore::open_scratch(&path, &[SESSIONS_MIGRATION]);
        assert_eq!(
            session_switch(&store, "opencode", "s1").await.unwrap(),
            None
        );
        assert!(set_session_switch(&store, "opencode", "s1", true, "owner")
            .await
            .unwrap());
        assert_eq!(
            session_switch(&store, "opencode", "s1").await.unwrap(),
            Some(true)
        );
        assert_eq!(session_switch(&store, "codex", "s1").await.unwrap(), None);
    }
}

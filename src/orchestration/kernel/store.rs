//! The kernel's durable queues: planned actions and the inputs already taken
//! by `client_ref`.
#![allow(dead_code)]

use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::types::{Action, ActionOutcome, Decision};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "run_kernel",
    steps: &["
CREATE TABLE run_actions(run_id TEXT NOT NULL, key TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL,
  not_before_ms INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0, created_ms INTEGER NOT NULL,
  done_ms INTEGER, outcome TEXT, PRIMARY KEY(run_id, key));
CREATE INDEX run_actions_due ON run_actions(not_before_ms) WHERE done_ms IS NULL;
CREATE TABLE run_inputs(run_id TEXT NOT NULL, client_ref TEXT NOT NULL, at_ms INTEGER NOT NULL,
  answer TEXT NOT NULL, PRIMARY KEY(run_id, client_ref));
"],
};

/// The `client_ref` under which the executor reports an action's outcome, so
/// an outcome is heard once even when it is reported again after a restart.
pub(crate) fn done_ref(key: &str) -> String {
    format!("action:{key}")
}

/// An action's kind as stored: its serde tag.
pub(crate) fn kind_of(action: &Action) -> String {
    serde_json::to_value(action)
        .ok()
        .and_then(|value| value.get("kind").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

/// The key of action `index` planned by the decision committed as `rev`.
pub(crate) fn action_key(rev: u64, index: usize, action: &Action) -> String {
    format!("{rev}:{index}:{}", kind_of(action))
}

/// The revision and index of an action key, which order a run's actions.
pub(crate) fn key_order(key: &str) -> Option<(u64, u32)> {
    let mut parts = key.splitn(3, ':');
    let rev = parts.next()?.parse().ok()?;
    let index = parts.next()?.parse().ok()?;
    Some((rev, index))
}

/// The answer stored for `client_ref` on run `run_id`, if it was taken.
pub(crate) async fn answer_of(
    db: &SqliteStore,
    run_id: &str,
    client_ref: &str,
) -> anyhow::Result<Option<Value>> {
    let (run_id, client_ref) = (run_id.to_owned(), client_ref.to_owned());
    db.call(move |db| {
        let raw: Option<String> = db
            .query_row(
                "SELECT answer FROM run_inputs WHERE run_id=?1 AND client_ref=?2",
                params![run_id, client_ref],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match raw {
            Some(raw) => Some(serde_json::from_str(&raw)?),
            None => None,
        })
    })
    .await
}

/// Commit `decision` for run `run_id` in one transaction: the new state, its
/// revision and `run_events` row, every planned action (keyed
/// `"{rev}:{index}:{kind}"`) and, with a `client_ref`, the answer to repeat.
/// Any failure rolls all of it back.
///
/// A decision that changes nothing and plans nothing assigns no revision and
/// returns `None`; its `client_ref` is still taken. When `answer` is an object
/// with a `rev` key, that key is stored as the revision this commit assigned.
pub(crate) async fn commit_decision(
    db: &SqliteStore,
    run_id: &str,
    decision: &Decision,
    client_ref: Option<&str>,
    answer: &Value,
) -> anyhow::Result<Option<u64>> {
    let run_id = run_id.to_owned();
    let json = serde_json::to_string(&decision.state)?;
    let actions = decision
        .actions
        .iter()
        .map(|planned| {
            Ok((
                planned.action.clone(),
                serde_json::to_string(&planned.action)?,
                planned.not_before_ms,
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let cause = decision.cause;
    let client_ref = client_ref.map(str::to_owned);
    let mut answer = answer.clone();
    db.call(move |db| {
        let now = crate::tasks::domain::now_ms() as i64;
        let tx = db.transaction()?;
        let stored: Option<String> = tx
            .query_row(
                "SELECT state_json FROM orchestration_runs WHERE id=?1",
                [&run_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("run {run_id} is not stored"))?;
        let rev = if stored.as_deref() != Some(json.as_str()) || !actions.is_empty() {
            tx.execute(
                "UPDATE orchestration_runs SET state_json=?2 WHERE id=?1",
                params![run_id, json],
            )?;
            let rev = next_revision(&tx, &run_id, cause, now)?;
            for (index, (action, body, not_before_ms)) in actions.iter().enumerate() {
                tx.execute(
                    "INSERT INTO run_actions(run_id,key,kind,body,not_before_ms,created_ms)
                     VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        run_id,
                        action_key(rev, index, action),
                        kind_of(action),
                        body,
                        *not_before_ms as i64,
                        now
                    ],
                )?;
            }
            Some(rev)
        } else {
            None
        };
        if let Some(client_ref) = client_ref {
            if let (Some(rev), Some(object)) = (rev, answer.as_object_mut()) {
                if object.contains_key("rev") {
                    object.insert("rev".into(), Value::from(rev));
                }
            }
            tx.execute(
                "INSERT INTO run_inputs(run_id,client_ref,at_ms,answer) VALUES(?1,?2,?3,?4)",
                params![run_id, client_ref, now, serde_json::to_string(&answer)?],
            )?;
        }
        tx.commit()?;
        Ok(rev)
    })
    .await
}

/// The same revision step as the run store's: bump `rev`, record why.
fn next_revision(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    cause: &str,
    now: i64,
) -> rusqlite::Result<u64> {
    let rev: i64 = tx.query_row(
        "UPDATE orchestration_runs SET rev=rev+1 WHERE id=?1 RETURNING rev",
        [id],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO run_events(run_id,rev,at_ms,cause) VALUES(?1,?2,?3,?4)",
        params![id, rev, now, cause],
    )?;
    Ok(rev as u64)
}

/// An action not yet finished.
#[derive(Clone, Debug)]
pub(crate) struct Pending {
    pub run_id: String,
    pub key: String,
    pub body: String,
    pub not_before_ms: u64,
    pub tries: u32,
}

impl Pending {
    /// The decision that planned this action: its run and revision.
    pub(crate) fn group(&self) -> (String, u64) {
        (
            self.run_id.clone(),
            key_order(&self.key).map_or(0, |(rev, _)| rev),
        )
    }

    fn order(&self) -> (u64, u32) {
        key_order(&self.key).unwrap_or((0, 0))
    }
}

/// Every unfinished action, in the order each decision planned them.
pub(crate) async fn pending(db: &SqliteStore) -> anyhow::Result<Vec<Pending>> {
    let mut rows = db
        .call(|db| {
            let mut query = db.prepare(
                "SELECT run_id,key,body,not_before_ms,tries FROM run_actions WHERE done_ms IS NULL",
            )?;
            let rows = query
                .query_map([], |row| {
                    Ok(Pending {
                        run_id: row.get(0)?,
                        key: row.get(1)?,
                        body: row.get(2)?,
                        not_before_ms: row.get::<_, i64>(3)?.max(0) as u64,
                        tries: row.get::<_, i64>(4)?.max(0) as u32,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await?;
    rows.sort_by(|a, b| (&a.run_id, a.order()).cmp(&(&b.run_id, b.order())));
    Ok(rows)
}

/// Put a failed action back for another try at `not_before_ms`.
pub(crate) async fn retry_at(
    db: &SqliteStore,
    run_id: &str,
    key: &str,
    not_before_ms: u64,
) -> anyhow::Result<()> {
    let (run_id, key) = (run_id.to_owned(), key.to_owned());
    db.call(move |db| {
        db.execute(
            "UPDATE run_actions SET tries=tries+1, not_before_ms=?3
             WHERE run_id=?1 AND key=?2 AND done_ms IS NULL",
            params![run_id, key, not_before_ms as i64],
        )?;
        Ok(())
    })
    .await
}

/// Record an action's final outcome. Returns whether this call finished it.
pub(crate) async fn finish(
    db: &SqliteStore,
    run_id: &str,
    key: &str,
    outcome: &ActionOutcome,
) -> anyhow::Result<bool> {
    let (run_id, key) = (run_id.to_owned(), key.to_owned());
    let outcome = serde_json::to_string(outcome)?;
    db.call(move |db| {
        Ok(db.execute(
            "UPDATE run_actions SET tries=tries+1, done_ms=?3, outcome=?4
             WHERE run_id=?1 AND key=?2 AND done_ms IS NULL",
            params![run_id, key, crate::tasks::domain::now_ms() as i64, outcome],
        )? == 1)
    })
    .await
}

/// Finished actions whose outcome the run has not yet taken: the gateway
/// stopped between recording it and reporting it.
pub(crate) async fn unreported(
    db: &SqliteStore,
) -> anyhow::Result<Vec<(String, String, ActionOutcome)>> {
    db.call(|db| {
        let mut query = db.prepare(
            "SELECT a.run_id, a.key, a.outcome FROM run_actions a
             WHERE a.done_ms IS NOT NULL AND a.outcome IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM run_inputs i
                               WHERE i.run_id=a.run_id AND i.client_ref='action:'||a.key)
               AND EXISTS (SELECT 1 FROM orchestration_runs r WHERE r.id=a.run_id)
             ORDER BY a.done_ms",
        )?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(run_id, key, outcome)| {
                Some((run_id, key, serde_json::from_str(&outcome).ok()?))
            })
            .collect())
    })
    .await
}

/// Whether `asid` is the Lead session of a run held by a pause or a freeze.
pub(crate) async fn lead_is_held(db: &SqliteStore, asid: &str) -> anyhow::Result<bool> {
    let asid = asid.trim().to_owned();
    if asid.is_empty() {
        return Ok(false);
    }
    db.call(move |db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_runs
             WHERE json_extract(state_json, '$.coder_asid') = ?1
               AND json_extract(state_json, '$.hold.kind') = 'paused')",
            [asid],
            |row| row.get::<_, bool>(0),
        )?)
    })
    .await
}

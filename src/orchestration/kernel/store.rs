//! The kernel's durable queues: planned actions and the inputs already taken
//! by `client_ref`.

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
", "
CREATE TABLE run_sends(ref TEXT PRIMARY KEY, at_ms INTEGER NOT NULL);
"],
};

/// References that start with this belong to the kernel: a device may not
/// use them.
pub(crate) const RESERVED_REF: &str = "action:";

/// The start route's own references for what it submits to a run.
pub(crate) const START_REF: &str = "start:";

/// Whether a reference a caller gave is one of the gateway's own (the
/// kernel's, or the start route's): every entry that takes a `client_ref`
/// from outside refuses it.
pub(crate) fn is_reserved_ref(value: &str) -> bool {
    let value = value.trim_start();
    value.starts_with(RESERVED_REF)
        || value.starts_with(START_REF)
        || value.starts_with("native-prompt:")
}

/// The reference everything an effect creates for action `key` of run
/// `run_id` carries (as its `client_ref`), so a try repeated after a restart
/// finds the earlier creation. Unique across runs.
pub(crate) fn effect_ref(run_id: &str, key: &str) -> String {
    format!("{RESERVED_REF}{run_id}:{key}")
}

/// The run an action reference (`effect_ref`) names, if it is one.
pub(crate) fn run_of_ref(reference: &str) -> Option<&str> {
    let (run_id, key) = reference.strip_prefix(RESERVED_REF)?.split_once(':')?;
    (run_id != "done" && !run_id.is_empty() && !key.is_empty()).then_some(run_id)
}

/// The `client_ref` under which the executor reports an action's outcome to
/// its run, so the run takes an outcome once even when it is reported again.
pub(crate) fn done_ref(key: &str) -> String {
    format!("{RESERVED_REF}done:{key}")
}

/// An action's kind as stored: its serde tag.
pub(crate) fn kind_of(action: &Action) -> String {
    serde_json::to_value(action)
        .ok()
        .and_then(|value| value.get("kind").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

/// The SQL condition, on `orchestration_runs` columns, of a run that has
/// finished (the phases `attention::finished` reports as finished).
const FINISHED: &str =
    "json_extract(state_json, '$.mao_phase') IN ('approved', 'cancelled', 'failed')";

/// The SQL condition of a run that can never be reopened: approved or
/// cancelled. A failed run can still be reworked.
const CLOSED: &str = "json_extract(state_json, '$.mao_phase') IN ('approved', 'cancelled')";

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

/// Commit `decision` for run `run_id` in one transaction: every planned
/// action under its own `Planned.key`, the new state, its revision and
/// `run_events` row and, with a `client_ref`, the answer to repeat. Any
/// failure rolls all of it back.
///
/// A key the run already has (pending or done) adds no second action; the
/// stored one stays as it is. A decision that changes no state and adds no
/// action assigns no revision and returns `None`; its `client_ref` is still
/// taken. When `answer` is an object with a `rev` key, that key is stored as
/// the run's revision after this commit.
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
                planned.key.clone(),
                kind_of(&planned.action),
                serde_json::to_string(&planned.action)?,
                planned.not_before_ms.min(i64::MAX as u64) as i64,
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let cause = decision.cause;
    let client_ref = client_ref.map(str::to_owned);
    let mut answer = answer.clone();
    db.call(move |db| {
        let now = crate::tasks::domain::now_ms() as i64;
        let tx = db.transaction()?;
        let (stored, stored_rev): (Option<String>, i64) = tx
            .query_row(
                "SELECT state_json, rev FROM orchestration_runs WHERE id=?1",
                [&run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("run {run_id} is not stored"))?;
        let mut added = 0;
        for (key, kind, body, not_before_ms) in &actions {
            let inserted = tx.execute(
                "INSERT INTO run_actions(run_id,key,kind,body,not_before_ms,created_ms)
                 VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(run_id,key) DO NOTHING",
                params![run_id, key, kind, body, not_before_ms, now],
            )?;
            if inserted == 0 {
                let held: String = tx.query_row(
                    "SELECT body FROM run_actions WHERE run_id=?1 AND key=?2",
                    params![run_id, key],
                    |row| row.get(0),
                )?;
                if &held != body {
                    tracing::warn!(
                        %run_id,
                        %key,
                        "a planned action was dropped: its key belongs to a different action"
                    );
                }
            }
            added += inserted;
        }
        let rev = if stored.as_deref() != Some(json.as_str()) || added > 0 {
            tx.execute(
                "UPDATE orchestration_runs SET state_json=?2 WHERE id=?1",
                params![run_id, json],
            )?;
            Some(next_revision(&tx, &run_id, cause, now)?)
        } else {
            None
        };
        if let Some(client_ref) = client_ref {
            if let Some(object) = answer.as_object_mut() {
                if object.contains_key("rev") {
                    let rev = rev.unwrap_or(stored_rev as u64);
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
    /// Tries started so far; a try is counted when it starts.
    pub tries: u32,
    /// The commit order over all runs.
    pub seq: i64,
    /// The run has been stopped (cancelled).
    pub stopped: bool,
}

/// Every unfinished action, grouped by run, each run's in commit order.
pub(crate) async fn pending(db: &SqliteStore) -> anyhow::Result<Vec<Pending>> {
    db.call(|db| {
        // `rowid` grows with every insert, so it is the commit order.
        let mut query = db.prepare(
            "SELECT a.run_id, a.key, a.body, a.not_before_ms, a.tries, a.rowid,
                    COALESCE(json_extract(r.state_json, '$.mao_phase') = 'cancelled', 0)
             FROM run_actions a LEFT JOIN orchestration_runs r ON r.id = a.run_id
             WHERE a.done_ms IS NULL ORDER BY a.run_id, a.rowid",
        )?;
        let rows = query
            .query_map([], |row| {
                Ok(Pending {
                    run_id: row.get(0)?,
                    key: row.get(1)?,
                    body: row.get(2)?,
                    not_before_ms: row.get::<_, i64>(3)?.max(0) as u64,
                    tries: row.get::<_, i64>(4)?.max(0) as u32,
                    seq: row.get(5)?,
                    stopped: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
}

/// Claim the next try of an action, as read in `pending`: it is still
/// unfinished, its try count is still `tries`, and it is due at `now_ms`.
/// Returns whether this call claimed it; only then may the try run. The try
/// is counted before it runs, so a try cut off by a restart counts.
///
/// A try that is not `urgent` is not claimed once its run is stopped
/// (cancelled), in the same statement, so it can never start after the stop
/// was committed.
pub(crate) async fn begin_try(
    db: &SqliteStore,
    pending: &Pending,
    now_ms: u64,
    urgent: bool,
) -> anyhow::Result<bool> {
    let (run_id, key, tries) = (pending.run_id.clone(), pending.key.clone(), pending.tries);
    db.call(move |db| {
        Ok(db.execute(
            "UPDATE run_actions SET tries=tries+1
             WHERE run_id=?1 AND key=?2 AND done_ms IS NULL AND tries=?3 AND not_before_ms<=?4
               AND (?5 OR NOT EXISTS (SELECT 1 FROM orchestration_runs r WHERE r.id=?1
                    AND json_extract(r.state_json, '$.mao_phase') = 'cancelled'))",
            params![
                run_id,
                key,
                tries as i64,
                now_ms.min(i64::MAX as u64) as i64,
                urgent
            ],
        )? == 1)
    })
    .await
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
            "UPDATE run_actions SET not_before_ms=?3
             WHERE run_id=?1 AND key=?2 AND done_ms IS NULL",
            params![run_id, key, not_before_ms.min(i64::MAX as u64) as i64],
        )?;
        Ok(())
    })
    .await
}

/// Expedite delayed `pick_candidate` actions waiting on quota backoff when the
/// user edits model pools (`run_id == None` for global settings, `Some(id)` for
/// a scoped run pool override) so newly added healthy models take over at once.
pub(crate) async fn expedite_delayed_picks(
    db: &SqliteStore,
    run_id: Option<&str>,
) -> anyhow::Result<usize> {
    let run_id = run_id.map(str::to_owned);
    let now = crate::tasks::domain::now_ms().min(i64::MAX as u64) as i64;
    db.call(move |db| match run_id {
        Some(id) => Ok(db.execute(
            "UPDATE run_actions SET not_before_ms=?2
             WHERE run_id=?1 AND done_ms IS NULL AND kind='pick_candidate' AND not_before_ms>?2",
            params![id, now],
        )?),
        None => Ok(db.execute(
            "UPDATE run_actions SET not_before_ms=?1
             WHERE done_ms IS NULL AND kind='pick_candidate' AND not_before_ms>?1",
            params![now],
        )?),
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
            "UPDATE run_actions SET done_ms=?3, outcome=?4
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
        let mut query = db.prepare(&format!(
            "SELECT a.run_id, a.key, a.outcome FROM run_actions a
             JOIN orchestration_runs r ON r.id=a.run_id
             WHERE a.done_ms IS NOT NULL AND a.outcome IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM run_inputs i
                               WHERE i.run_id=a.run_id AND i.client_ref='{RESERVED_REF}done:'||a.key)
             ORDER BY a.done_ms, a.rowid"
        ))?;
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

/// Forget the taken references and finished actions of runs that can never
/// be reopened (approved or cancelled) and last changed more than `age_ms`
/// ago.
pub(crate) async fn prune(db: &SqliteStore, age_ms: u64) -> anyhow::Result<()> {
    let before = crate::tasks::domain::now_ms().saturating_sub(age_ms) as i64;
    db.call(move |db| {
        let old = format!(
            "SELECT r.id FROM orchestration_runs r WHERE {CLOSED}
               AND COALESCE((SELECT MAX(e.at_ms) FROM run_events e WHERE e.run_id=r.id),
                            r.created_ms) < ?1"
        );
        let tx = db.transaction()?;
        tx.execute(
            &format!("DELETE FROM run_inputs WHERE run_id IN ({old})"),
            [before],
        )?;
        tx.execute(
            &format!("DELETE FROM run_actions WHERE done_ms IS NOT NULL AND run_id IN ({old})"),
            [before],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Whether `asid` is the Lead session of an unfinished run held by a pause
/// or a freeze.
pub(crate) async fn lead_is_held(db: &SqliteStore, asid: &str) -> anyhow::Result<bool> {
    let asid = asid.trim().to_owned();
    if asid.is_empty() {
        return Ok(false);
    }
    db.call(move |db| {
        Ok(db.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM orchestration_runs
                 WHERE json_extract(state_json, '$.hold.kind') = 'paused'
                   AND json_extract(state_json, '$.coder_asid') = ?1
                   AND NOT ({FINISHED}))"
            ),
            [asid],
            |row| row.get::<_, bool>(0),
        )?)
    })
    .await
}

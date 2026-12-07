//! Outcome rows per project, agent and model: one row per finished item,
//! written once, read back as a windowed track record.
#![allow(dead_code)]

use rusqlite::{params, Connection};

use super::{Outcome, TrackRow, TRACK_RECORD_MAX_AGE_MS, TRACK_RECORD_WINDOW};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "scheduling_record",
    steps: &["CREATE TABLE model_outcomes(project TEXT NOT NULL, agent TEXT NOT NULL, model TEXT NOT NULL DEFAULT '',
  run_id TEXT NOT NULL, task_id TEXT NOT NULL, role TEXT NOT NULL, first_pass INTEGER NOT NULL,
  rework_rounds INTEGER NOT NULL, handed_over INTEGER NOT NULL, at_ms INTEGER NOT NULL,
  PRIMARY KEY(run_id, task_id));
CREATE INDEX model_outcomes_by_project ON model_outcomes(project, agent, model, at_ms);"],
};

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Write one outcome. A repeat of the same (run, task) is ignored; answers
/// whether a row was inserted.
pub(crate) async fn record(db: &SqliteStore, o: &Outcome) -> anyhow::Result<bool> {
    let o = o.clone();
    db.call(move |c| {
        let n = c.execute(
            "INSERT OR IGNORE INTO model_outcomes(project, agent, model, run_id, task_id, role, \
             first_pass, rework_rounds, handed_over, at_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                o.project,
                o.agent,
                o.model.as_deref().unwrap_or(""),
                o.run_id,
                o.task_id,
                o.role,
                o.first_pass,
                i64::from(o.rework_rounds),
                o.handed_over,
                to_i64(o.at_ms),
            ],
        )?;
        Ok(n == 1)
    })
    .await
}

/// The oldest `at_ms` still counted at `now_ms`.
fn cutoff(now_ms: u64) -> i64 {
    to_i64(now_ms.saturating_sub(TRACK_RECORD_MAX_AGE_MS))
}

/// The track record of one project: per (agent, model), the newest
/// `TRACK_RECORD_WINDOW` outcomes that were not handed over and are not older
/// than `TRACK_RECORD_MAX_AGE_MS`. Ordered by agent, then model.
///
/// The pairs come from one covering-index pass over the project's entries;
/// then each window walks `(project, agent, model, at_ms)` backwards and stops
/// after `TRACK_RECORD_WINDOW` counted rows, so no table row is read beyond
/// the window.
fn rows_sync(c: &Connection, project: &str, from_ms: i64) -> rusqlite::Result<Vec<TrackRow>> {
    let pairs: Vec<(String, String)> = c
        .prepare_cached(
            "SELECT DISTINCT agent, model FROM model_outcomes WHERE project = ?1 ORDER BY agent, model",
        )?
        .query_map(params![project], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut window = c.prepare_cached(
        "SELECT first_pass, rework_rounds, at_ms FROM model_outcomes \
         WHERE project = ?1 AND agent = ?2 AND model = ?3 AND handed_over = 0 AND at_ms >= ?4 \
         ORDER BY at_ms DESC, rowid DESC LIMIT ?5",
    )?;
    let mut out = Vec::new();
    for (agent, model) in pairs {
        let mut row = TrackRow {
            agent,
            model: (!model.is_empty()).then(|| model.clone()),
            samples: 0,
            first_pass: 0,
            rework_rounds: 0,
            last_ms: 0,
        };
        let mut q = window.query(params![
            project,
            row.agent,
            model,
            from_ms,
            i64::from(TRACK_RECORD_WINDOW)
        ])?;
        while let Some(r) = q.next()? {
            let first_pass: bool = r.get(0)?;
            let rework: i64 = r.get(1)?;
            row.samples += 1;
            row.first_pass += u32::from(first_pass);
            row.rework_rounds = row
                .rework_rounds
                .saturating_add(u32::try_from(rework).unwrap_or(0));
            row.last_ms = row
                .last_ms
                .max(u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0));
        }
        if row.samples > 0 {
            out.push(row);
        }
    }
    Ok(out)
}

pub(crate) async fn rows(
    db: &SqliteStore,
    project: &str,
    now_ms: u64,
) -> anyhow::Result<Vec<TrackRow>> {
    let project = project.to_string();
    let from_ms = cutoff(now_ms);
    db.call(move |c| Ok(rows_sync(c, &project, from_ms)?)).await
}

/// The `limit` projects with the most recent counted outcome, most recent
/// first (ties by project), each with its track record.
pub(crate) async fn projects(
    db: &SqliteStore,
    now_ms: u64,
    limit: usize,
) -> anyhow::Result<Vec<(String, Vec<TrackRow>)>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let from_ms = cutoff(now_ms);
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    db.call(move |c| {
        let names: Vec<String> = c
            .prepare_cached(
                "SELECT project FROM model_outcomes WHERE handed_over = 0 AND at_ms >= ?1 \
                 GROUP BY project ORDER BY max(at_ms) DESC, project LIMIT ?2",
            )?
            .query_map(params![from_ms, limit], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let rows = rows_sync(c, &name, from_ms)?;
            out.push((name, rows));
        }
        Ok(out)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const DAY: u64 = 86_400_000;
    const NOW: u64 = 1_000 * DAY;

    fn store() -> Arc<SqliteStore> {
        let dir =
            crate::test_state_dir().join(format!("scheduling-record-{}", uuid::Uuid::new_v4()));
        SqliteStore::open(&dir.join("gateway.sqlite3"), None, &[MIGRATION]).unwrap()
    }

    fn outcome(project: &str, agent: &str, task: &str, at_ms: u64) -> Outcome {
        Outcome {
            project: project.into(),
            agent: agent.into(),
            model: None,
            run_id: "r1".into(),
            task_id: task.into(),
            role: "bot".into(),
            first_pass: true,
            rework_rounds: 0,
            handed_over: false,
            at_ms,
        }
    }

    #[tokio::test]
    async fn recording_an_outcome_twice_counts_once() {
        let db = store();
        let o = outcome("P", "a", "t1", NOW);
        assert!(record(&db, &o).await.unwrap());
        assert!(!record(&db, &o).await.unwrap());
        let r = rows(&db, "P", NOW).await.unwrap();
        assert_eq!((r.len(), r[0].samples, r[0].first_pass), (1, 1, 1));
    }

    #[tokio::test]
    async fn rows_ignore_handed_over_old_and_other_projects_and_keep_the_window() {
        let db = store();
        // 31 fresh outcomes; only the oldest failed review, so dropping it
        // shows the window keeps the newest 30.
        for i in 0..31u64 {
            let mut o = outcome("P", "a", &format!("t{i}"), NOW - DAY + i * 1_000);
            o.first_pass = i != 0;
            o.rework_rounds = if i == 0 { 9 } else { 1 };
            record(&db, &o).await.unwrap();
        }
        // The newest row is handed over: it must be filtered before the window.
        let mut handed = outcome("P", "a", "handed", NOW);
        handed.handed_over = true;
        handed.first_pass = false;
        record(&db, &handed).await.unwrap();
        let mut old = outcome("P", "a", "old", NOW - 61 * DAY);
        old.first_pass = false;
        record(&db, &old).await.unwrap();
        record(&db, &outcome("Q", "a", "elsewhere", NOW))
            .await
            .unwrap();

        let r = rows(&db, "P", NOW).await.unwrap();
        assert_eq!((r.len(), r[0].agent.as_str(), r[0].samples), (1, "a", 30));
        assert_eq!((r[0].first_pass, r[0].rework_rounds), (30, 30));
        assert_eq!(r[0].last_ms, NOW - DAY + 30_000);
        assert_eq!(r[0].model, None);
    }

    #[tokio::test]
    async fn models_are_kept_apart_and_a_small_clock_reads_everything() {
        let db = store();
        let mut with_model = outcome("P", "a", "t1", 5);
        with_model.model = Some("m1".into());
        record(&db, &with_model).await.unwrap();
        record(&db, &outcome("P", "a", "t2", 0)).await.unwrap();
        // now_ms far below the age limit must not underflow.
        let r = rows(&db, "P", 10).await.unwrap();
        let got: Vec<_> = r
            .iter()
            .map(|t| (t.model.as_deref(), t.samples, t.last_ms))
            .collect();
        assert_eq!(got, [(None, 1, 0), (Some("m1"), 1, 5)]);
    }

    #[tokio::test]
    async fn projects_lists_the_most_recent_first_up_to_the_limit() {
        let db = store();
        record(&db, &outcome("old", "a", "t1", NOW - 3 * DAY))
            .await
            .unwrap();
        record(&db, &outcome("new", "a", "t2", NOW - DAY))
            .await
            .unwrap();
        record(&db, &outcome("mid", "a", "t3", NOW - 2 * DAY))
            .await
            .unwrap();
        // A project whose only outcome was handed over does not take a slot.
        let mut handed = outcome("handed", "a", "t4", NOW);
        handed.handed_over = true;
        record(&db, &handed).await.unwrap();

        let got = projects(&db, NOW, 2).await.unwrap();
        let names: Vec<_> = got.iter().map(|(p, r)| (p.as_str(), r.len())).collect();
        assert_eq!(names, [("new", 1), ("mid", 1)]);
        assert!(projects(&db, NOW, 0).await.unwrap().is_empty());
    }
}

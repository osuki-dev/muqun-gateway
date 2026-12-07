//! Outcome rows per project, agent and model (stub; the `record` track fills it in).
#![allow(dead_code)]

use super::{Outcome, TrackRow};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "scheduling_record",
    steps: &["CREATE TABLE model_outcomes(project TEXT NOT NULL, agent TEXT NOT NULL, model TEXT NOT NULL DEFAULT '',
  run_id TEXT NOT NULL, task_id TEXT NOT NULL, role TEXT NOT NULL, first_pass INTEGER NOT NULL,
  rework_rounds INTEGER NOT NULL, handed_over INTEGER NOT NULL, at_ms INTEGER NOT NULL,
  PRIMARY KEY(run_id, task_id));
CREATE INDEX model_outcomes_by_project ON model_outcomes(project, agent, model, at_ms);"],
};

pub(crate) async fn record(_db: &SqliteStore, _o: &Outcome) -> anyhow::Result<bool> {
    Ok(false)
}

pub(crate) async fn rows(
    _db: &SqliteStore,
    _project: &str,
    _now_ms: u64,
) -> anyhow::Result<Vec<TrackRow>> {
    Ok(vec![])
}

pub(crate) async fn projects(
    _db: &SqliteStore,
    _now_ms: u64,
    _limit: usize,
) -> anyhow::Result<Vec<(String, Vec<TrackRow>)>> {
    Ok(vec![])
}

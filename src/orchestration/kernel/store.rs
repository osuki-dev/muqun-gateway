//! The kernel's durable queues: planned actions and the inputs already taken
//! by `client_ref`.
#![allow(dead_code)]

use crate::platform::store::sqlite::Migration;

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

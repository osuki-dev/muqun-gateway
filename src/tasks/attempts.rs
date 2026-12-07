//! A task's run, its work spec and result (the `tasks` columns `run_id`,
//! `spec_json`, `result_json`), and the attempts made at it: each agent
//! session that worked on it, in order. The attempt functions are stubs
//! until the `attempts` track.
#![allow(dead_code)]

use std::sync::Arc;

use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::domain::{NoticeTarget, TaskId};
use super::service::{TaskError, TaskService, TaskView};
use crate::orchestration::kernel::types::{AttemptEnd, WorkResult, WorkSpec};
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::AppState;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "task_attempts",
    steps: &["
CREATE TABLE task_attempts(task_id TEXT NOT NULL, n INTEGER NOT NULL, agent TEXT NOT NULL, model TEXT,
  variant TEXT, machine TEXT, asid TEXT, cwd TEXT, started_ms INTEGER NOT NULL, ended_ms INTEGER,
  end_reason TEXT, end_requested TEXT, PRIMARY KEY(task_id, n));
"],
};

/// One attempt at a task: a `task_attempts` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttemptRow {
    pub task_id: String,
    pub n: u32,
    pub agent: String,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub machine: Option<String>,
    pub asid: Option<String>,
    pub cwd: Option<String>,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    pub end_reason: Option<String>,
    pub end_requested: Option<String>,
}

/// What a new attempt runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AttemptSpec {
    pub agent: String,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub machine: Option<String>,
    pub cwd: Option<String>,
    pub prompt: String,
    pub mcp_servers: Option<Value>,
}

/// Which column of a task holds a JSON value.
#[derive(Clone, Copy)]
enum JsonColumn {
    Spec,
    Result,
}

impl JsonColumn {
    fn name(self) -> &'static str {
        match self {
            Self::Spec => "spec_json",
            Self::Result => "result_json",
        }
    }
}

impl TaskService {
    fn sql(&self) -> Result<Arc<SqliteStore>, TaskError> {
        self.store
            .sqlite()
            .ok_or_else(|| TaskError::Store(anyhow::anyhow!("the task store keeps no runs")))
    }

    /// File `task` under run `run_id`.
    pub(crate) async fn assign_run(&self, task: &TaskId, run_id: &str) -> Result<(), TaskError> {
        let (task, run_id) = (task.0.clone(), run_id.to_owned());
        let changed = self
            .sql()?
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE tasks SET run_id = ?2 WHERE id = ?1",
                    params![task, run_id],
                )?)
            })
            .await?;
        if changed == 0 {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }

    /// The run `task` is filed under, if any.
    pub(crate) async fn run_of(&self, task: &TaskId) -> Result<Option<String>, TaskError> {
        let task = task.0.clone();
        let row: Option<Option<String>> = self
            .sql()?
            .call(move |c| {
                Ok(
                    c.query_row("SELECT run_id FROM tasks WHERE id = ?1", [task], |row| {
                        row.get(0)
                    })
                    .optional()?,
                )
            })
            .await?;
        row.ok_or(TaskError::NotFound)
    }

    /// Every task of run `run_id`, in all states, oldest first.
    pub(crate) async fn tasks_of_run(&self, run_id: &str) -> Result<Vec<TaskView>, TaskError> {
        let run_id = run_id.to_owned();
        let ids: Vec<String> = self
            .sql()?
            .call(move |c| {
                let mut query = c.prepare(
                    "SELECT id FROM tasks WHERE run_id = ?1 ORDER BY created_ms ASC, rowid ASC",
                )?;
                let ids = query
                    .query_map([run_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await?;
        let mut tasks = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(task) = self.store.get(&TaskId(id)).await? {
                tasks.push(task);
            }
        }
        Ok(self.present_all(&tasks).await?)
    }

    pub(crate) async fn set_spec(&self, task: &TaskId, spec: &WorkSpec) -> Result<(), TaskError> {
        self.set_json(task, JsonColumn::Spec, serde_json::to_string(spec))
            .await
    }

    pub(crate) async fn spec_of(&self, task: &TaskId) -> Result<Option<WorkSpec>, TaskError> {
        self.json_of(task, JsonColumn::Spec).await
    }

    pub(crate) async fn set_result(
        &self,
        task: &TaskId,
        result: &WorkResult,
    ) -> Result<(), TaskError> {
        self.set_json(task, JsonColumn::Result, serde_json::to_string(result))
            .await
    }

    pub(crate) async fn result_of(&self, task: &TaskId) -> Result<Option<WorkResult>, TaskError> {
        self.json_of(task, JsonColumn::Result).await
    }

    async fn set_json(
        &self,
        task: &TaskId,
        column: JsonColumn,
        json: serde_json::Result<String>,
    ) -> Result<(), TaskError> {
        let json = json.map_err(|error| TaskError::Store(error.into()))?;
        let task = task.0.clone();
        let changed = self
            .sql()?
            .call(move |c| {
                Ok(c.execute(
                    &format!("UPDATE tasks SET {} = ?2 WHERE id = ?1", column.name()),
                    params![task, json],
                )?)
            })
            .await?;
        if changed == 0 {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }

    async fn json_of<T: serde::de::DeserializeOwned>(
        &self,
        task: &TaskId,
        column: JsonColumn,
    ) -> Result<Option<T>, TaskError> {
        let task = task.0.clone();
        let row: Option<Option<String>> = self
            .sql()?
            .call(move |c| {
                Ok(c.query_row(
                    &format!("SELECT {} FROM tasks WHERE id = ?1", column.name()),
                    [task],
                    |row| row.get(0),
                )
                .optional()?)
            })
            .await?;
        match row.ok_or(TaskError::NotFound)? {
            None => Ok(None),
            Some(json) => serde_json::from_str(&json)
                .map(Some)
                .map_err(|error| TaskError::Store(error.into())),
        }
    }

    /// Start a new attempt at `task`. Stub until the `attempts` track.
    pub(crate) async fn begin_attempt(
        &self,
        _state: &AppState,
        _task: &TaskId,
        _spec: AttemptSpec,
    ) -> Result<AttemptRow, TaskError> {
        Err(TaskError::InvalidRequest("not available".into()))
    }

    /// Ask the live attempt at `task` to end as `end`; `None` suspends it
    /// (freeze). Whether one was live. Stub until the `attempts` track.
    pub(crate) async fn request_interrupt(
        &self,
        _state: &AppState,
        _task: &TaskId,
        _end: Option<&AttemptEnd>,
    ) -> Result<bool, TaskError> {
        Err(TaskError::InvalidRequest("not available".into()))
    }

    /// The attempts at `task`, in order. Stub until the `attempts` track.
    pub(crate) async fn attempts(&self, _task: &TaskId) -> Result<Vec<AttemptRow>, TaskError> {
        Ok(Vec::new())
    }

    /// Point the notices told to `from` at `to`; how many moved. Stub until
    /// the `attempts` track.
    pub(crate) async fn retarget_notices(
        &self,
        _from: &NoticeTarget,
        _to: &NoticeTarget,
    ) -> Result<usize, TaskError> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::super::domain::{
        PrincipalKind, Task, TaskBinding, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
    };
    use super::*;
    use crate::{test_device, test_state};

    async fn insert(state: &AppState, parent: Option<TaskId>) -> TaskId {
        let task = Task {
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
        };
        state.tasks.store.insert(&task).await.unwrap().id
    }

    #[tokio::test]
    async fn a_child_inherits_its_parents_run() {
        let state = test_state("admin", vec![test_device("owner", "token")]);
        let root = insert(&state, None).await;
        state.tasks.assign_run(&root, "run-1").await.unwrap();

        let child = insert(&state, Some(root.clone())).await;
        let grandchild = insert(&state, Some(child.clone())).await;
        let stranger = insert(&state, None).await;

        assert_eq!(
            state.tasks.run_of(&child).await.unwrap().as_deref(),
            Some("run-1")
        );
        assert_eq!(
            state.tasks.run_of(&grandchild).await.unwrap().as_deref(),
            Some("run-1")
        );
        assert_eq!(state.tasks.run_of(&stranger).await.unwrap(), None);
        let ids: Vec<String> = state
            .tasks
            .tasks_of_run("run-1")
            .await
            .unwrap()
            .into_iter()
            .map(|task| task.task_id)
            .collect();
        assert_eq!(ids, vec![root.0, child.0, grandchild.0]);
    }
}

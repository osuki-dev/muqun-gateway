use futures::future::{BoxFuture, FutureExt};
use tokio::sync::OwnedMutexGuard;

use super::tasks_view::load_orchestration_tasks;
use super::{internal, run_not_found};
use crate::orchestration::locks::reconcile_lock;
use crate::orchestration::{store, Run};
use crate::tasks::service::TaskView;
use crate::{ApiResult, AppState};

/// A `write_run` body: runs once on the run as stored, under its lock. It owns
/// what it captures, because it runs on a task of its own.
type Body<T> = dyn for<'a> FnOnce(&'a mut Run) -> BoxFuture<'a, ApiResult<T>> + Send;

type Written<T> = ApiResult<(Run, ApiResult<T>)>;

/// The only way to change a run once it is reserved. Under the run's lock it
/// re-reads the run, runs `body` on it once and commits what the body changed,
/// also when the body fails: a pass may already have delegated work before an
/// error exit. Returns the run as committed with the body's result.
///
/// The write runs on a spawned task, so it completes even when the request
/// that asked for it goes away. The lock is not reentrant: a body must never
/// call `write_run` or `view`; use `render` instead.
pub(super) async fn write_run<T: Send + 'static>(
    state: &AppState,
    id: &str,
    cause: &'static str,
    body: Box<Body<T>>,
) -> Written<T> {
    spawn_write(state, id, None, cause, body)
        .await
        .map_err(internal)?
}

/// Start a write on its own task. `held` is the run's lock when the caller
/// already holds it; otherwise the task waits for it.
pub(super) fn spawn_write<T: Send + 'static>(
    state: &AppState,
    id: &str,
    held: Option<OwnedMutexGuard<()>>,
    cause: &'static str,
    body: Box<Body<T>>,
) -> tokio::task::JoinHandle<Written<T>> {
    let (state, id) = (state.clone(), id.to_owned());
    tokio::spawn(async move {
        let guard = match held {
            Some(guard) => guard,
            None => reconcile_lock(&id).lock_owned().await,
        };
        let read = store::read(&state.db, id.clone())
            .await
            .map_err(internal)?
            .ok_or_else(run_not_found)?;
        let mut run = read.clone();
        let result = body(&mut run).await;
        // A body that changed the run without recording its attention (any
        // writer but a reconcile pass, which records from the tree it
        // observed) records it here, so the stored value never lags a commit.
        if run.state != read.state && run.state.attention == read.state.attention {
            let tasks = observed(&state, &run).await.unwrap_or_default();
            super::attention::record(&mut run, &tasks);
        }
        // `set_task_id` and `recover` assign revisions of their own and leave
        // them in `run.rev`.
        let committed = if run.state != read.state {
            store::commit(&state.db, run.id.clone(), run.state.clone(), cause).await
        } else {
            Ok(None)
        };
        let committed = match committed {
            Ok(rev) => {
                if let Some(rev) = rev {
                    run.rev = rev;
                }
                Ok(run)
            }
            // A revision the body assigned is still announced, as stored.
            Err(error) => Err((error, store::read(&state.db, id).await)),
        };
        drop(guard);
        match committed {
            Ok(run) => {
                if run.rev != read.rev {
                    super::changed(&state, &run).await;
                }
                Ok((run, result))
            }
            Err((error, stored)) => {
                if let Ok(Some(stored)) = stored {
                    if stored.rev != read.rev {
                        super::changed(&state, &stored).await;
                    }
                }
                Err(internal(error))
            }
        }
    })
}

/// `run`'s tasks as they stand: none before it has a Lead task.
async fn tree(state: &AppState, run: &Run) -> ApiResult<Vec<TaskView>> {
    match run.task_id.as_deref() {
        Some(root) => load_orchestration_tasks(state, run, root)
            .await
            .map_err(internal),
        None => Ok(Vec::new()),
    }
}

/// The task tree `run`'s attention reads, as observed now: none when its
/// state alone decides it.
async fn observed(state: &AppState, run: &Run) -> ApiResult<Vec<TaskView>> {
    if super::attention::reads_tasks(run) {
        tree(state, run).await
    } else {
        Ok(Vec::new())
    }
}

/// Whether what `tasks` say of `run`'s attention is not what it recorded.
fn moved(run: &Run, tasks: &[TaskView]) -> bool {
    let now = super::attention::attention(run, tasks);
    run.state
        .attention
        .as_ref()
        .is_none_or(|mark| mark.state != now.state || mark.line != now.line)
}

/// One pass over a run held by `write_run`: bind a dispatch whose
/// acknowledgement was lost, and record the attention its task tree gives
/// (a commit, so subscribers hear of a task that moved it). Returns the tree
/// it observed.
pub(super) async fn reconcile(state: &AppState, run: &mut Run) -> ApiResult<Vec<TaskView>> {
    *run = store::recover(&state.db, run.clone())
        .await
        .map_err(internal)?;
    // A dispatch whose acknowledgement was lost named no Lead session.
    if run.state.coder_asid.is_none() {
        if let Some(root) = run.task_id.clone() {
            if let Ok(Some(task)) = state.tasks.task(&crate::tasks::domain::TaskId(root)).await {
                if let crate::tasks::domain::TaskBinding::AgentSession { asid, .. } = task.binding {
                    run.state.coder_asid = Some(asid);
                }
            }
        }
    }
    let tasks = observed(state, run).await?;
    super::attention::record(run, &tasks);
    Ok(tasks)
}

/// `run` as it stands, with its tasks. The run is written only when there
/// is something to write (a dispatch to bind, or an attention the tree
/// moved) and its lock is free: a view never waits for a writer, and what
/// it leaves is the background pass's to write.
pub(super) async fn refreshed(state: &AppState, run: Run) -> ApiResult<(Run, Vec<TaskView>)> {
    let tasks = tree(state, &run).await?;
    let unbound = run.task_id.is_none() && !super::attention::finished(&run);
    if !unbound && !moved(&run, &tasks) {
        return Ok((run, tasks));
    }
    let Ok(guard) = reconcile_lock(&run.id).try_lock_owned() else {
        return Ok((run, tasks));
    };
    let body_state = state.clone();
    let (run, observed) = spawn_write(
        state,
        &run.id,
        Some(guard),
        "reconcile",
        Box::new(move |run: &mut Run| async move { reconcile(&body_state, run).await }.boxed()),
    )
    .await
    .map_err(internal)??;
    let observed = observed?;
    // The pass reads no tree for a run its state alone decides.
    let tasks = if super::attention::reads_tasks(&run) {
        observed
    } else {
        tree(state, &run).await?
    };
    Ok((run, tasks))
}

/// Record what the task tree moved of each unfinished run's attention. A
/// run whose lock is held is left for the next pass.
async fn record_moved(state: &AppState) {
    let Ok(runs) = store::list(&state.db).await else {
        return;
    };
    for run in runs
        .into_iter()
        .filter(|run| !super::attention::finished(run))
    {
        let Ok(tasks) = observed(state, &run).await else {
            continue;
        };
        if !moved(&run, &tasks) {
            continue;
        }
        let Ok(guard) = reconcile_lock(&run.id).try_lock_owned() else {
            continue;
        };
        let body_state = state.clone();
        let _ = spawn_write(
            state,
            &run.id,
            Some(guard),
            "reconcile",
            Box::new(move |run: &mut Run| {
                async move { reconcile(&body_state, run).await.map(|_| ()) }.boxed()
            }),
        )
        .await;
    }
}

/// Keep each unfinished run's recorded attention current as its tasks
/// move, even when no client is connected: on every task change that can
/// move it, and every 4 s.
pub(crate) fn spawn_reconciler(state: AppState) {
    crate::orchestration::bots::runtime::resume_queued_dispatches(state.clone());
    let mut events = state.task_events.subscribe();
    tokio::spawn(async move {
        use crate::tasks::events::TaskDomainEvent;
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(4));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let should_check = tokio::select! {
                _ = interval.tick() => true,
                ev = events.recv() => match ev {
                    Ok(TaskDomainEvent::Updated { .. }) | Err(RecvError::Lagged(_)) => true,
                    Ok(_) => false,
                    Err(RecvError::Closed) => return,
                },
            };
            if !should_check {
                continue;
            }
            // Coalesce burst task transitions before reading the store.
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            while let Ok(_) | Err(TryRecvError::Lagged(_)) = events.try_recv() {}
            record_moved(&state).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_change_made_before_a_body_fails_is_still_committed() {
        let state = crate::orchestration::tests::state();
        let request = crate::orchestration::tests::request();
        let (run, _) = store::reserve(&state.db, "owner".into(), request)
            .await
            .unwrap();
        let written = write_run::<()>(
            &state,
            &run.id,
            "test",
            Box::new(|run: &mut Run| {
                Box::pin(async move {
                    run.state.coder_summary = Some("Dispatched".into());
                    Err(super::super::run_not_found())
                })
            }),
        )
        .await;
        let (_, result) = written.unwrap();
        assert!(result.is_err());
        let stored = store::read(&state.db, run.id).await.unwrap().unwrap();
        assert_eq!(stored.state.coder_summary.as_deref(), Some("Dispatched"));
    }
}

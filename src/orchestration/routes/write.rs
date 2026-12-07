use futures::future::{BoxFuture, FutureExt};
use tokio::sync::OwnedMutexGuard;

use super::pipeline::reconcile_pipeline;
use super::tasks_view::load_orchestration_tasks;
use super::{internal, run_not_found};
use crate::orchestration::locks::reconcile_lock;
use crate::orchestration::{store, Run};
use crate::tasks::{domain::TaskState, service::TaskView};
use crate::{ApiResult, AppState};

fn run_needs_reconcile(run: &Run) -> bool {
    matches!(run.state.mao_phase.as_str(), "coding" | "reviewing")
        || run.state.advisor_task_id.is_some()
}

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
        let guard = Held {
            guard: Some(match held {
                Some(guard) => guard,
                None => reconcile_lock(&id).lock_owned().await,
            }),
            id: id.clone(),
            state: state.clone(),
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
            let tasks = match run.task_id.as_deref() {
                Some(root) if super::attention::reads_tasks(&run) => {
                    load_orchestration_tasks(&state, &run, root)
                        .await
                        .unwrap_or_default()
                }
                _ => Vec::new(),
            };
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

/// Runs the background loop skipped because their lock was held.
fn skipped() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SKIPPED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SKIPPED.get_or_init(Default::default)
}

/// Record (`true`) or clear (`false`) that the background loop skipped `id`;
/// returns whether it was recorded before.
fn mark_skipped(id: &str, skipped_now: bool) -> bool {
    let mut set = skipped().lock().unwrap_or_else(|e| e.into_inner());
    if skipped_now {
        !set.insert(id.to_owned())
    } else {
        set.remove(id)
    }
}

#[cfg(test)]
pub(in crate::orchestration) fn is_marked_skipped(id: &str) -> bool {
    skipped()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(id)
}

/// A run's lock held by a write. Releasing it runs one more pass if the
/// background loop skipped the run meanwhile: the holder may have looked at a
/// task before it finished, and nothing else would look again.
struct Held {
    guard: Option<OwnedMutexGuard<()>>,
    id: String,
    state: AppState,
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.guard.take());
        if mark_skipped(&self.id, false) {
            let (state, id) = (self.state.clone(), self.id.clone());
            tokio::spawn(async move {
                let _ = write_run(&state, &id, "reconcile", reconcile_if_moving(&state)).await;
            });
        }
    }
}

/// A pass for the background loop: only a run that is still moving.
fn reconcile_if_moving(state: &AppState) -> Box<Body<()>> {
    let state = state.clone();
    Box::new(move |run: &mut Run| {
        async move {
            if run_needs_reconcile(run) {
                reconcile(&state, run).await?;
            }
            Ok(())
        }
        .boxed()
    })
}

/// One pass over a run held by `write_run`: bind a dispatch whose
/// acknowledgement was lost, then advance the pipeline from the task tree.
/// Returns the tree it observed.
pub(super) async fn reconcile(state: &AppState, run: &mut Run) -> ApiResult<Vec<TaskView>> {
    *run = store::recover(&state.db, run.clone())
        .await
        .map_err(internal)?;
    let Some(root) = run.task_id.clone() else {
        super::attention::record(run, &[]);
        return Ok(Vec::new());
    };
    let mut tasks = load_orchestration_tasks(state, run, &root)
        .await
        .map_err(internal)?;
    reconcile_pipeline(state, run, &mut tasks, &root).await?;
    // A task changing alone moves no other state; recording what it does
    // to `attention` commits a revision, so subscribers hear of it.
    super::attention::record(run, &tasks);
    Ok(tasks)
}

/// Reconcile each run that is still moving. A run whose lock is held is
/// skipped and marked; the write holding it runs one more pass on release.
pub(super) async fn reconcile_active_runs(state: &AppState, runs: &mut [Run]) {
    for run in runs {
        if !run_needs_reconcile(run) {
            continue;
        }
        // Mark before trying, so a holder releasing in between still sees it.
        mark_skipped(&run.id, true);
        let Ok(guard) = reconcile_lock(&run.id).try_lock_owned() else {
            continue;
        };
        mark_skipped(&run.id, false);
        let pass = spawn_write(
            state,
            &run.id,
            Some(guard),
            "reconcile",
            reconcile_if_moving(state),
        )
        .await;
        if let Ok(Ok((fresh, _))) = pass {
            *run = fresh;
        }
    }
}

/// Event-driven + periodic background reconciler so Gateway-managed Coder ⇄ Reviewer
/// runs advance immediately when tasks settle, even when Desktop/Apps are disconnected.
pub(crate) fn spawn_reconciler(state: AppState) {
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
                    Ok(TaskDomainEvent::Updated { task, .. }) => matches!(
                        task.state,
                        TaskState::Done
                            | TaskState::IdleUnconfirmed
                            | TaskState::Failed
                            | TaskState::Cancelled
                            // A session asking the user moves `attention`.
                            | TaskState::Waiting
                    ),
                    Ok(_) => false,
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => return,
                },
            };
            if !should_check {
                continue;
            }
            // Coalesce burst task transitions before reading the store.
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            while let Ok(_) | Err(TryRecvError::Lagged(_)) = events.try_recv() {}
            let Ok(mut runs) = store::list(&state.db).await else {
                continue;
            };
            if runs.iter().any(run_needs_reconcile) {
                reconcile_active_runs(&state, &mut runs).await;
            }
        }
    });
}

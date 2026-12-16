//! Optional model pools scoped to a Lead conversation. Unset scopes follow
//! the gateway's latest settings; an override replaces both pools completely.
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{settings, store, ReviewerSpec, Run};
use crate::platform::store::sqlite::SqliteStore;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Pools {
    pub rev: u64,
    pub independent: bool,
    pub shepherd_pool: Vec<ReviewerSpec>,
    pub agent_pool: Vec<ReviewerSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Patch {
    pub base_rev: u64,
    pub independent: bool,
    pub shepherd_pool: Vec<ReviewerSpec>,
    pub agent_pool: Vec<ReviewerSpec>,
}

impl Patch {
    pub fn valid(&self) -> bool {
        settings::Patch {
            shepherd_pool: Some(self.shepherd_pool.clone()),
            agent_pool: Some(self.agent_pool.clone()),
            ..Default::default()
        }
        .valid()
    }
}

fn initial_scope(run: &Run) -> (String, String) {
    (
        run.request.coordinator.clone(),
        run.request
            .asid
            .as_ref()
            .or_else(|| {
                run.state
                    .steps
                    .iter()
                    .find(|step| step.kind == "coding" && step.asid.is_some())
                    .and_then(|step| step.asid.as_ref())
            })
            .or(run.state.coder_asid.as_ref())
            .unwrap_or(&run.id)
            .clone(),
    )
}

async fn scope(db: &SqliteStore, run: &Run) -> anyhow::Result<(String, String)> {
    let id = run.id.clone();
    let initial = initial_scope(run);
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT agent,asid FROM orchestration_pool_scopes WHERE run_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or(initial))
    })
    .await
}

pub(crate) async fn read(db: &SqliteStore, run: &Run) -> anyhow::Result<Pools> {
    let (agent, asid) = scope(db, run).await?;
    let mut value = db
        .call(move |db| {
            let raw: Option<String> = db
                .query_row(
                    "SELECT body FROM orchestration_pool_overrides WHERE agent=?1 AND asid=?2",
                    params![agent, asid],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(raw
                .map(|raw| serde_json::from_str::<Pools>(&raw))
                .transpose()?
                .unwrap_or_default())
        })
        .await?;
    if !value.independent {
        let global = settings::read(db).await?;
        value.shepherd_pool = global.shepherd_pool;
        value.agent_pool = global.agent_pool;
    }
    Ok(value)
}

/// Compare-and-set; a stale device never overwrites a newer scope choice.
pub(crate) async fn write(db: &SqliteStore, run: &Run, patch: Patch) -> anyhow::Result<bool> {
    let (agent, asid) = scope(db, run).await?;
    let run_id = run.id.clone();
    db.call(move |db| {
        let tx = db.transaction()?;
        let (agent, asid) = tx.query_row(
            "SELECT agent,asid FROM orchestration_pool_scopes WHERE run_id=?1", [&run_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ).optional()?.unwrap_or((agent, asid));
        let raw: Option<String> = tx
            .query_row(
                "SELECT body FROM orchestration_pool_overrides WHERE agent=?1 AND asid=?2",
                params![agent, asid],
                |r| r.get(0),
            )
            .optional()?;
        let rev = raw
            .map(|raw| serde_json::from_str::<Pools>(&raw))
            .transpose()?
            .unwrap_or_default()
            .rev;
        if rev != patch.base_rev {
            return Ok(false);
        }
        tx.execute("INSERT INTO orchestration_pool_scopes(run_id,agent,asid) VALUES(?1,?2,?3) ON CONFLICT(run_id) DO NOTHING", params![run_id, agent, asid])?;
        let value = Pools {
            rev: rev + 1,
            independent: patch.independent,
            shepherd_pool: if patch.independent {
                patch.shepherd_pool
            } else {
                Vec::new()
            },
            agent_pool: if patch.independent {
                patch.agent_pool
            } else {
                Vec::new()
            },
        };
        tx.execute(
            "INSERT INTO orchestration_pool_overrides(agent,asid,body) VALUES(?1,?2,?3)
            ON CONFLICT(agent,asid) DO UPDATE SET body=excluded.body",
            params![agent, asid, serde_json::to_string(&value)?],
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub(crate) async fn effective(db: &SqliteStore, run: &Run) -> anyhow::Result<settings::Settings> {
    let local = read(db, run).await?;
    if local.independent {
        Ok(settings::Settings {
            rev: local.rev | (1 << 63),
            enabled: true,
            shepherd_pool: local.shepherd_pool,
            agent_pool: local.agent_pool,
        })
    } else {
        let mut global = settings::read(db).await?;
        // A reset is itself a selection change, even on a Gateway whose
        // global pools have never been saved. Do not resurrect start snapshots.
        global.rev |= (local.rev & 0x7fff_ffff) << 32;
        Ok(global)
    }
}

/// Ordinary continuations after a run ended still use that conversation's
/// scope. Durable parent links also cover warm Bots without an active run.
pub(crate) async fn for_caller(
    db: &SqliteStore,
    asid: Option<&str>,
    task: Option<&str>,
) -> anyhow::Result<settings::Settings> {
    if let Some(run) = store::latest_for_caller(db, asid, task).await? {
        return effective(db, &run).await;
    }
    if let Some(asid) = asid {
        let parents = store::all_session_parents(db).await?;
        let mut current = asid;
        let mut seen = std::collections::HashSet::new();
        while seen.insert(current.to_owned()) {
            let Some(parent) = parents.get(current) else {
                break;
            };
            if let Some(run) = store::latest_for_caller(db, Some(parent), None).await? {
                return effective(db, &run).await;
            }
            current = parent;
        }
    }
    settings::read(db).await
}

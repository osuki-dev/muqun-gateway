//! Orchestration start intake idempotency and Lead takeover persistence.

use rusqlite::{params, OptionalExtension};
use sha2::{Digest as _, Sha256};

use crate::platform::store::sqlite::SqliteStore;

/// How the start route took a message (`POST /api/orchestrations`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Routed {
    Plain,
    /// A requirement for this run.
    Requirement(String),
    Run,
}

/// A message's routing as first recorded under its `client_ref`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Recorded {
    pub body_hash: String,
    pub routed: Routed,
}

/// How long a routing stays answerable by its `client_ref`.
const KEEP_MS: u64 = 24 * 60 * 60 * 1000;

/// The hash a repeat is compared by. Object keys serialise in order, so the
/// same body always hashes the same.
pub(crate) fn body_hash(body: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(body.to_string().as_bytes()))
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Recorded> {
    let (body_hash, routed, run_id): (String, String, Option<String>) =
        (row.get(0)?, row.get(1)?, row.get(2)?);
    let routed = match (routed.as_str(), run_id) {
        ("plain", _) => Routed::Plain,
        ("requirement", Some(run_id)) => Routed::Requirement(run_id),
        _ => Routed::Run,
    };
    Ok(Recorded { body_hash, routed })
}

/// The routing recorded for `client_ref` of `owner` in the last 24 hours.
pub(crate) async fn recorded(
    db: &SqliteStore,
    owner: &str,
    client_ref: &str,
) -> anyhow::Result<Option<Recorded>> {
    let (owner, client_ref) = (owner.to_owned(), client_ref.to_owned());
    let since = crate::tasks::domain::now_ms().saturating_sub(KEEP_MS) as i64;
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT body_hash,routed,run_id FROM orchestration_intake_refs
                 WHERE owner=?1 AND client_ref=?2 AND at_ms>=?3",
                params![owner, client_ref, since],
                row,
            )
            .optional()?)
    })
    .await
}

/// Record `routed` for `client_ref` before acting on it, and answer what is
/// recorded: the first routing wins, so of two racing requests both act on
/// the same one. Rows older than 24 hours are dropped first.
pub(crate) async fn record(
    db: &SqliteStore,
    owner: &str,
    client_ref: &str,
    body_hash: &str,
    routed: &Routed,
) -> anyhow::Result<Recorded> {
    let (owner, client_ref, body_hash) = (
        owner.to_owned(),
        client_ref.to_owned(),
        body_hash.to_owned(),
    );
    let (kind, run_id) = match routed {
        Routed::Plain => ("plain", None),
        Routed::Requirement(run_id) => ("requirement", Some(run_id.clone())),
        Routed::Run => ("run", None),
    };
    let now = crate::tasks::domain::now_ms();
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM orchestration_intake_refs WHERE at_ms<?1",
            params![now.saturating_sub(KEEP_MS) as i64],
        )?;
        tx.execute(
            "INSERT INTO orchestration_intake_refs(owner,client_ref,body_hash,routed,run_id,at_ms)
             VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(owner,client_ref) DO NOTHING",
            params![owner, client_ref, body_hash, kind, run_id, now as i64],
        )?;
        let stored = tx.query_row(
            "SELECT body_hash,routed,run_id FROM orchestration_intake_refs
             WHERE owner=?1 AND client_ref=?2",
            params![owner, client_ref],
            row,
        )?;
        tx.commit()?;
        Ok(stored)
    })
    .await
}

/// Drop a recorded `run` for `client_ref` whose run was never reserved.
pub(crate) async fn drop_unreserved(
    db: &SqliteStore,
    owner: &str,
    client_ref: &str,
) -> anyhow::Result<()> {
    let (owner, client_ref) = (owner.to_owned(), client_ref.to_owned());
    db.call(move |db| {
        db.execute(
            "DELETE FROM orchestration_intake_refs
             WHERE owner=?1 AND client_ref=?2 AND routed='run'",
            params![owner, client_ref],
        )?;
        Ok(())
    })
    .await
}

/// Hand the Lead of `run` over to `to` at dispatch. The new state, and when
/// the gateway named the Lead (`names_lead`) the request naming `to`, are
/// stored together as the run's next revision before `run` changes, so the
/// store never holds one without the other.
pub(crate) async fn take_over(
    db: &SqliteStore,
    run: &mut super::Run,
    to: &super::ReviewerSpec,
    names_lead: bool,
) -> anyhow::Result<()> {
    let mut state = run.state.clone();
    state.active_coder = Some(to.clone());
    state.coder_asid = None;
    let mut request = run.request.clone();
    if names_lead {
        request.coordinator = to.agent.clone();
        request.model = to.model.clone();
        request.variant = to.variant.clone();
        request.machine = to.machine.clone().or(request.machine.take());
    }
    // Its attention as of this revision, as every commit records it: the
    // run has no task tree before its dispatch.
    let mut next = super::Run {
        state,
        request,
        ..run.clone()
    };
    super::attention::record(&mut next, &[]);
    let rev = super::store::commit_lead(
        db,
        run.id.clone(),
        next.request.clone(),
        next.state.clone(),
        "lead_taken_over",
    )
    .await?;
    *run = super::Run { rev, ..next };
    Ok(())
}

#![allow(dead_code)]
//! The `bots`, `bot_homes`, `bot_sessions`, and `bot_dispatch_queue` tables.
//! Every function is one transaction; the bodies it takes were validated
//! (`normalize_new`, `normalize_patch`) before.

use rusqlite::{params, OptionalExtension};

use super::{distinct_fallback, name_key, Bot, BotPatch, NewBot, MAX_BOTS};
use crate::orchestration::ReviewerSpec;
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "orchestration_bots",
    steps: &[
        "CREATE TABLE bots(id TEXT PRIMARY KEY, name TEXT NOT NULL, name_key TEXT NOT NULL UNIQUE,
     role TEXT NOT NULL DEFAULT '', spec TEXT NOT NULL, fallback TEXT NOT NULL DEFAULT '[]',
     rev INTEGER NOT NULL, updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL);
CREATE TABLE bot_sessions(agent_id TEXT NOT NULL, asid TEXT NOT NULL, bot_id TEXT NOT NULL,
     bot_name TEXT NOT NULL, role_rev INTEGER NOT NULL DEFAULT 0, updated_ms INTEGER NOT NULL,
     PRIMARY KEY(agent_id, asid));
CREATE TABLE bot_plain_starts(owner TEXT NOT NULL, client_ref TEXT NOT NULL, answer TEXT NOT NULL,
     at_ms INTEGER NOT NULL, PRIMARY KEY(owner, client_ref));",
        "CREATE TABLE bot_homes(
     bot_id TEXT PRIMARY KEY,
     agent_id TEXT NOT NULL,
     asid TEXT NOT NULL,
     cwd TEXT NOT NULL DEFAULT '',
     role_rev INTEGER NOT NULL DEFAULT 0,
     updated_ms INTEGER NOT NULL);
CREATE TABLE bot_dispatch_queue(
     seq INTEGER PRIMARY KEY AUTOINCREMENT,
     bot_id TEXT NOT NULL,
     payload TEXT NOT NULL,
     created_ms INTEGER NOT NULL);
CREATE INDEX bot_dispatch_queue_by_bot ON bot_dispatch_queue(bot_id, seq);",
    ],
};

/// The persistent resident session currently assigned to one named Bot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotHome {
    pub bot_id: String,
    pub agent_id: String,
    pub asid: String,
    pub cwd: String,
    pub role_rev: u64,
    pub updated_ms: u64,
}

/// What a write did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Wrote {
    Created(Bot),
    Changed(Bot),
    /// Every field the patch set equals the stored value; nothing was stored.
    Unchanged(Bot),
    /// Removed; `rev` is the stored revision plus one.
    Deleted(Bot),
    /// `base_rev` is not the stored revision; the stored Bot, unchanged.
    Conflict(Bot),
    /// Another Bot holds the name (ignoring case and spaces): that Bot.
    NameTaken(Bot),
    NotFound,
    /// [`MAX_BOTS`] are stored already.
    TooMany,
}

const COLUMNS: &str = "id,name,role,spec,fallback,rev,updated_ms";

fn json_column<T: serde::de::DeserializeOwned>(at: usize, raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Bot> {
    Ok(Bot {
        id: row.get(0)?,
        name: row.get(1)?,
        role: row.get(2)?,
        spec: json_column(3, row.get(3)?)?,
        fallback: json_column(4, row.get(4)?)?,
        rev: row.get::<_, i64>(5)? as u64,
        updated_ms: row.get::<_, i64>(6)? as u64,
        active_asid: None,
        active_agent: None,
        backing_asids: Vec::new(),
    })
}

fn legacy_bot_task_sessions(db: &rusqlite::Connection, bot_name: &str) -> Vec<(String, String)> {
    let wanted_prefix = format!("@{}:", name_key(bot_name));
    let Ok(mut stmt) = db.prepare(
        "SELECT label,
                json_extract(binding, '$.agent_id'),
                json_extract(binding, '$.asid')
         FROM tasks
         WHERE label LIKE '@%'
           AND json_extract(binding, '$.kind') = 'agent_session'
         ORDER BY updated_ms DESC, id ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (label, agent_id, asid) in rows.flatten() {
        if let (Some(agent_id), Some(asid)) = (agent_id, asid) {
            if !asid.is_empty() && name_key(&label).starts_with(&wanted_prefix) {
                let pair = (agent_id, asid);
                if !out.contains(&pair) {
                    out.push(pair);
                }
            }
        }
    }
    out
}

fn collect_bot_session_pairs(
    db: &rusqlite::Connection,
    bot_id: &str,
    bot_name: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut stmt = db.prepare(
        "SELECT agent_id, asid FROM bot_sessions WHERE bot_id=?1 ORDER BY updated_ms DESC, asid ASC",
    )?;
    for item in stmt.query_map([bot_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let pair = item?;
        if !pairs.contains(&pair) {
            pairs.push(pair);
        }
    }
    for pair in legacy_bot_task_sessions(db, bot_name) {
        if !pairs.iter().any(|(_, asid)| asid == &pair.1) {
            pairs.push(pair);
        }
    }
    Ok(pairs)
}

fn hydrate(db: &rusqlite::Connection, mut bot: Bot) -> rusqlite::Result<Bot> {
    if let Some((agent_id, asid)) = db
        .query_row(
            "SELECT agent_id, asid FROM bot_homes WHERE bot_id=?1",
            [&bot.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        bot.active_agent = Some(agent_id);
        bot.active_asid = Some(asid);
    }
    let pairs = collect_bot_session_pairs(db, &bot.id, &bot.name)?;
    if bot.active_asid.is_none() {
        if let Some((agent_id, asid)) = pairs.first() {
            bot.active_agent = Some(agent_id.clone());
            bot.active_asid = Some(asid.clone());
        }
    }
    let mut backing: Vec<String> = Vec::new();
    if let Some(active) = bot.active_asid.as_ref() {
        backing.push(active.clone());
    }
    for (_, asid) in pairs {
        if !backing.contains(&asid) {
            backing.push(asid);
        }
    }
    bot.backing_asids = backing;
    Ok(bot)
}

fn by(db: &rusqlite::Connection, column: &str, value: &str) -> rusqlite::Result<Option<Bot>> {
    match db
        .query_row(
            &format!("SELECT {COLUMNS} FROM bots WHERE {column}=?1"),
            [value],
            row,
        )
        .optional()?
    {
        Some(bot) => Ok(Some(hydrate(db, bot)?)),
        None => Ok(None),
    }
}

fn save(db: &rusqlite::Connection, bot: &Bot, key: &str, by: &str) -> anyhow::Result<()> {
    db.execute(
        "INSERT INTO bots(id,name,name_key,role,spec,fallback,rev,updated_ms,updated_by)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT(id) DO UPDATE SET name=excluded.name, name_key=excluded.name_key,
           role=excluded.role, spec=excluded.spec, fallback=excluded.fallback, rev=excluded.rev,
           updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
        params![
            bot.id,
            bot.name,
            key,
            bot.role,
            serde_json::to_string(&bot.spec)?,
            serde_json::to_string(&bot.fallback)?,
            bot.rev as i64,
            bot.updated_ms as i64,
            by,
        ],
    )?;
    Ok(())
}

/// Every Bot, ordered by its name key.
pub(crate) async fn list(db: &SqliteStore) -> anyhow::Result<Vec<Bot>> {
    db.call(|db| {
        let mut statement = db.prepare(&format!("SELECT {COLUMNS} FROM bots ORDER BY name_key"))?;
        let raw: Vec<Bot> = statement.query_map([], row)?.collect::<Result<_, _>>()?;
        let mut out = Vec::with_capacity(raw.len());
        for bot in raw {
            out.push(hydrate(db, bot)?);
        }
        Ok(out)
    })
    .await
}

pub(crate) async fn get(db: &SqliteStore, id: &str) -> anyhow::Result<Option<Bot>> {
    let id = id.to_owned();
    db.call(move |db| Ok(by(db, "id", &id)?)).await
}

/// The Bot with this id, else the Bot with this name (ignoring case and
/// spaces).
pub(crate) async fn resolve(db: &SqliteStore, id_or_name: &str) -> anyhow::Result<Option<Bot>> {
    let wanted = id_or_name.to_owned();
    db.call(move |db| {
        if let Some(bot) = by(db, "id", wanted.trim())? {
            return Ok(Some(bot));
        }
        Ok(by(db, "name_key", &name_key(&wanted))?)
    })
    .await
}

pub(crate) async fn create(
    db: &SqliteStore,
    new: NewBot,
    by_device: &str,
) -> anyhow::Result<Wrote> {
    let by_device = by_device.to_owned();
    db.call(move |db| {
        let tx = db.transaction()?;
        let key = name_key(&new.name);
        if let Some(holder) = by(&tx, "name_key", &key)? {
            return Ok(Wrote::NameTaken(holder));
        }
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM bots", [], |row| row.get(0))?;
        if count as usize >= MAX_BOTS {
            return Ok(Wrote::TooMany);
        }
        let bot = Bot {
            id: format!("b_{}", uuid::Uuid::new_v4().simple()),
            fallback: distinct_fallback(&new.spec, new.fallback),
            name: new.name,
            role: new.role,
            spec: new.spec,
            rev: 1,
            updated_ms: crate::tasks::domain::now_ms(),
            active_asid: None,
            active_agent: None,
            backing_asids: Vec::new(),
        };
        save(&tx, &bot, &key, &by_device)?;
        tx.commit()?;
        Ok(Wrote::Created(bot))
    })
    .await
}

pub(crate) async fn update(
    db: &SqliteStore,
    id: &str,
    patch: BotPatch,
    by_device: &str,
) -> anyhow::Result<Wrote> {
    let (id, by_device) = (id.to_owned(), by_device.to_owned());
    db.call(move |db| {
        let tx = db.transaction()?;
        let Some(stored) = by(&tx, "id", &id)? else {
            return Ok(Wrote::NotFound);
        };
        if patch.base_rev.is_some_and(|base| base != stored.rev) {
            return Ok(Wrote::Conflict(stored));
        }
        let spec: ReviewerSpec = patch.spec.unwrap_or_else(|| stored.spec.clone());
        let fallback = patch.fallback.unwrap_or_else(|| stored.fallback.clone());
        let next = Bot {
            id: stored.id.clone(),
            name: patch.name.unwrap_or_else(|| stored.name.clone()),
            role: patch.role.unwrap_or_else(|| stored.role.clone()),
            fallback: distinct_fallback(&spec, fallback),
            spec,
            rev: stored.rev + 1,
            updated_ms: crate::tasks::domain::now_ms(),
            active_asid: stored.active_asid.clone(),
            active_agent: stored.active_agent.clone(),
            backing_asids: stored.backing_asids.clone(),
        };
        let same = next.name == stored.name
            && next.role == stored.role
            && next.spec == stored.spec
            && next.fallback == stored.fallback;
        if same {
            return Ok(Wrote::Unchanged(stored));
        }
        let key = name_key(&next.name);
        if let Some(holder) = by(&tx, "name_key", &key)?.filter(|holder| holder.id != stored.id) {
            return Ok(Wrote::NameTaken(holder));
        }
        save(&tx, &next, &key, &by_device)?;
        if next.name != stored.name {
            tx.execute(
                "UPDATE bot_sessions SET bot_name=?1 WHERE bot_id=?2",
                params![next.name, next.id],
            )?;
        }
        let hydrated = hydrate(&tx, next)?;
        tx.commit()?;
        Ok(Wrote::Changed(hydrated))
    })
    .await
}

pub(crate) async fn delete(
    db: &SqliteStore,
    id: &str,
    base_rev: Option<u64>,
) -> anyhow::Result<Wrote> {
    let id = id.to_owned();
    db.call(move |db| {
        let tx = db.transaction()?;
        let Some(stored) = by(&tx, "id", &id)? else {
            return Ok(Wrote::NotFound);
        };
        if base_rev.is_some_and(|base| base != stored.rev) {
            return Ok(Wrote::Conflict(stored));
        }
        tx.execute("DELETE FROM bots WHERE id=?1", [&id])?;
        tx.execute("DELETE FROM bot_homes WHERE bot_id=?1", [&id])?;
        tx.execute("DELETE FROM bot_dispatch_queue WHERE bot_id=?1", [&id])?;
        tx.commit()?;
        Ok(Wrote::Deleted(Bot {
            rev: stored.rev + 1,
            ..stored
        }))
    })
    .await
}

pub(crate) async fn bot_home(db: &SqliteStore, bot_id: &str) -> anyhow::Result<Option<BotHome>> {
    let bot_id = bot_id.to_owned();
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT bot_id, agent_id, asid, cwd, role_rev, updated_ms
                 FROM bot_homes WHERE bot_id=?1",
                [&bot_id],
                |r| {
                    Ok(BotHome {
                        bot_id: r.get(0)?,
                        agent_id: r.get(1)?,
                        asid: r.get(2)?,
                        cwd: r.get(3)?,
                        role_rev: r.get::<_, i64>(4)? as u64,
                        updated_ms: r.get::<_, i64>(5)? as u64,
                    })
                },
            )
            .optional()?)
    })
    .await
}

/// Bind `bot_id`'s single active resident session to `(agent_id, asid)` and
/// retain `(agent_id, asid)` in `bot_sessions` so even retired backing
/// sessions remain attributed to this Bot and hidden from ordinary session trees.
pub(crate) async fn set_bot_home(
    db: &SqliteStore,
    bot_id: &str,
    agent_id: &str,
    asid: &str,
    cwd: &str,
    role_rev: u64,
) -> anyhow::Result<Option<Bot>> {
    let (bot_id, agent_id, asid, cwd) = (
        bot_id.to_owned(),
        agent_id.to_owned(),
        asid.to_owned(),
        cwd.to_owned(),
    );
    let now = crate::tasks::domain::now_ms() as i64;
    db.call(move |db| {
        let tx = db.transaction()?;
        let Some(stored) = by(&tx, "id", &bot_id)? else {
            return Ok(None);
        };
        tx.execute(
            "INSERT INTO bot_homes(bot_id, agent_id, asid, cwd, role_rev, updated_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(bot_id) DO UPDATE SET
               agent_id=excluded.agent_id,
               asid=excluded.asid,
               cwd=excluded.cwd,
               role_rev=excluded.role_rev,
               updated_ms=excluded.updated_ms",
            params![bot_id, agent_id, asid, cwd, role_rev as i64, now],
        )?;
        tx.execute(
            "INSERT INTO bot_sessions(agent_id, asid, bot_id, bot_name, role_rev, updated_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(agent_id, asid) DO UPDATE SET
               bot_id=excluded.bot_id,
               bot_name=excluded.bot_name,
               role_rev=excluded.role_rev,
               updated_ms=excluded.updated_ms",
            params![agent_id, asid, bot_id, stored.name, role_rev as i64, now],
        )?;
        let hydrated = by(&tx, "id", &bot_id)?;
        tx.commit()?;
        Ok(hydrated)
    })
    .await
}

/// Record a secondary/overflow session `(agent_id, asid)` created for `bot_id`
/// (for instance when `tasks.delegate(bot=...)` fans out while the Bot's
/// resident session is already busy). Preserves an existing `bot_homes` row so
/// the Bot keeps one primary resident session while Gateway deduplicates all
/// secondary sessions from session listings.
pub(crate) async fn record_bot_session(
    db: &SqliteStore,
    bot_id: &str,
    agent_id: &str,
    asid: &str,
    cwd: &str,
    role_rev: u64,
) -> anyhow::Result<Option<Bot>> {
    let (bot_id, agent_id, asid, cwd) = (
        bot_id.to_owned(),
        agent_id.to_owned(),
        asid.to_owned(),
        cwd.to_owned(),
    );
    let now = crate::tasks::domain::now_ms() as i64;
    db.call(move |db| {
        let tx = db.transaction()?;
        let Some(stored) = by(&tx, "id", &bot_id)? else {
            return Ok(None);
        };
        tx.execute(
            "INSERT OR IGNORE INTO bot_homes(bot_id, agent_id, asid, cwd, role_rev, updated_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![bot_id, agent_id, asid, cwd, role_rev as i64, now],
        )?;
        tx.execute(
            "INSERT INTO bot_sessions(agent_id, asid, bot_id, bot_name, role_rev, updated_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(agent_id, asid) DO UPDATE SET
               bot_id=excluded.bot_id,
               bot_name=excluded.bot_name,
               role_rev=excluded.role_rev,
               updated_ms=excluded.updated_ms",
            params![agent_id, asid, bot_id, stored.name, role_rev as i64, now],
        )?;
        let hydrated = by(&tx, "id", &bot_id)?;
        tx.commit()?;
        Ok(hydrated)
    })
    .await
}

/// Every `(agent_id_lowercase, asid)` belonging to a Named Bot that has been
/// superseded by that Bot's single active resident session. Session listing
/// routes drop these at the Gateway boundary so App, Desktop, and CLI never
/// see multiple sessions for one Named Bot.
pub(crate) async fn superseded_bot_sessions(
    db: &SqliteStore,
) -> anyhow::Result<std::collections::HashSet<(String, String)>> {
    db.call(|db| {
        let mut stmt = db.prepare(&format!("SELECT {COLUMNS} FROM bots"))?;
        let raw: Vec<Bot> = stmt.query_map([], row)?.collect::<Result<_, _>>()?;
        let mut superseded = std::collections::HashSet::new();
        for bot in raw {
            let active_home = db
                .query_row(
                    "SELECT agent_id, asid FROM bot_homes WHERE bot_id=?1",
                    [&bot.id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?;
            let pairs = collect_bot_session_pairs(db, &bot.id, &bot.name)?;
            let keep = active_home
                .or_else(|| pairs.first().cloned())
                .map(|(agent_id, asid)| (agent_id.to_ascii_lowercase(), asid));
            for (agent_id, asid) in pairs {
                let candidate = (agent_id.to_ascii_lowercase(), asid);
                if keep.as_ref() != Some(&candidate) {
                    superseded.insert(candidate);
                }
            }
        }
        Ok(superseded)
    })
    .await
}

pub(crate) async fn mark_role_delivered(
    db: &SqliteStore,
    bot_id: &str,
    agent_id: &str,
    asid: &str,
    role_rev: u64,
) -> anyhow::Result<()> {
    let (bot_id, agent_id, asid) = (bot_id.to_owned(), agent_id.to_owned(), asid.to_owned());
    let now = crate::tasks::domain::now_ms() as i64;
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE bot_homes SET role_rev=?1, updated_ms=?2 WHERE bot_id=?3 AND asid=?4",
            params![role_rev as i64, now, bot_id, asid],
        )?;
        tx.execute(
            "UPDATE bot_sessions SET role_rev=?1, updated_ms=?2 WHERE agent_id=?3 AND asid=?4",
            params![role_rev as i64, now, agent_id, asid],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub(crate) async fn enqueue_dispatch(
    db: &SqliteStore,
    bot_id: &str,
    payload: &str,
) -> anyhow::Result<usize> {
    let (bot_id, payload) = (bot_id.to_owned(), payload.to_owned());
    let now = crate::tasks::domain::now_ms() as i64;
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO bot_dispatch_queue(bot_id, payload, created_ms) VALUES(?1, ?2, ?3)",
            params![bot_id, payload, now],
        )?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM bot_dispatch_queue WHERE bot_id=?1",
            [&bot_id],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(count.max(1) as usize)
    })
    .await
}

pub(crate) async fn peek_dispatch(
    db: &SqliteStore,
    bot_id: &str,
) -> anyhow::Result<Option<(i64, String)>> {
    let bot_id = bot_id.to_owned();
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT seq, payload FROM bot_dispatch_queue
                 WHERE bot_id=?1 ORDER BY seq ASC LIMIT 1",
                [&bot_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?)
    })
    .await
}

pub(crate) async fn pop_dispatch(db: &SqliteStore, seq: i64) -> anyhow::Result<()> {
    db.call(move |db| {
        db.execute("DELETE FROM bot_dispatch_queue WHERE seq=?1", [seq])?;
        Ok(())
    })
    .await
}

pub(crate) async fn queued_bot_ids(db: &SqliteStore) -> anyhow::Result<Vec<String>> {
    db.call(|db| {
        let mut stmt = db.prepare(
            "SELECT bot_id FROM bot_dispatch_queue GROUP BY bot_id ORDER BY MIN(seq) ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .await
}

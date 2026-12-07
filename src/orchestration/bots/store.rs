#![allow(dead_code)]
//! The `bots` table. Every function is one transaction; the bodies it takes
//! were validated (`normalize_new`, `normalize_patch`) before.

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
    ],
};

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
    })
}

fn by(db: &rusqlite::Connection, column: &str, value: &str) -> rusqlite::Result<Option<Bot>> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM bots WHERE {column}=?1"),
        [value],
        row,
    )
    .optional()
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
        let bots = statement.query_map([], row)?.collect::<Result<_, _>>()?;
        Ok(bots)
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
        tx.commit()?;
        Ok(Wrote::Changed(next))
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
        tx.commit()?;
        Ok(Wrote::Deleted(Bot {
            rev: stored.rev + 1,
            ..stored
        }))
    })
    .await
}

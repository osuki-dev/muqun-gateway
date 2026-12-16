//! Explicit file handoffs survive a Gateway restart. Entries are lookup hints;
//! every open still authenticates and rechecks the recorded directory boundary.

use super::ServedImage;
use crate::platform::store::sqlite::{Migration, SqliteStore};
use rusqlite::OptionalExtension;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "presented_files",
    steps: &["CREATE TABLE presented_files (
        id TEXT PRIMARY KEY,
        path TEXT NOT NULL,
        root TEXT NOT NULL,
        updated_ms INTEGER NOT NULL
    );"],
};

pub(super) async fn remember(
    db: &SqliteStore,
    id: &str,
    image: &ServedImage,
) -> anyhow::Result<()> {
    let id = id.to_owned();
    let path = image.path.to_string_lossy().into_owned();
    let root = image.root.to_string_lossy().into_owned();
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO presented_files(id, path, root, updated_ms) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET path=excluded.path, root=excluded.root,
             updated_ms=excluded.updated_ms",
            rusqlite::params![id, path, root, crate::tasks::domain::now_ms() as i64],
        )?;
        tx.execute(
            "DELETE FROM presented_files WHERE id NOT IN
             (SELECT id FROM presented_files ORDER BY updated_ms DESC, id LIMIT ?1)",
            [super::MAX_SERVED_IMAGES as i64],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub(super) async fn lookup(db: &SqliteStore, id: &str) -> anyhow::Result<Option<ServedImage>> {
    let id = id.to_owned();
    db.call(move |db| {
        let image = db
            .query_row(
                "SELECT path, root FROM presented_files WHERE id=?1",
                [&id],
                |row| {
                    Ok(ServedImage {
                        path: row.get::<_, String>(0)?.into(),
                        root: row.get::<_, String>(1)?.into(),
                    })
                },
            )
            .optional()?;
        Ok(image.filter(|image| {
            image.path.is_absolute()
                && image.root.is_absolute()
                && crate::asset_id(&image.path) == id
        }))
    })
    .await
}

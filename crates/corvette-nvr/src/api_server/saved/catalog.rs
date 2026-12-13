//! The catalog of saved entries: one connection behind a mutex, one row per entry.

use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS saved (
    id INTEGER PRIMARY KEY,
    camera TEXT NOT NULL,
    start_ms INTEGER NOT NULL,
    end_ms INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    bytes INTEGER NOT NULL,
    parts INTEGER NOT NULL,
    event INTEGER,
    title TEXT,
    note TEXT,
    saved_by TEXT NOT NULL,
    saved_at REAL NOT NULL,
    ready INTEGER NOT NULL,
    UNIQUE(camera, start_ms, end_ms)
);";

const ENTRY_SQL: &str = "SELECT id, camera, start_ms, end_ms, duration_s, bytes, parts, \
    event, title, note, saved_by, saved_at FROM saved";

pub(super) struct Entry {
    pub(crate) id: i64,
    pub(crate) camera: String,
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
    pub(crate) duration_s: f64,
    pub(crate) bytes: i64,
    pub(crate) parts: i64,
    pub(crate) event: Option<i64>,
    pub(crate) title: Option<String>,
    pub(crate) note: Option<String>,
    pub(crate) saved_by: String,
    pub(crate) saved_at: f64,
}

pub(super) struct NewSave {
    pub(crate) camera: String,
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
    pub(crate) event: Option<i64>,
    pub(crate) title: Option<String>,
    pub(crate) note: Option<String>,
    pub(crate) saved_by: String,
    pub(crate) saved_at: f64,
}

pub(super) struct Catalog {
    pub(crate) dir: PathBuf,
    connection: Mutex<Connection>,
}

/// Catalog and filesystem failures answer alike at the route, so both arrive as one I/O error.
pub(super) fn through_io(err: &rusqlite::Error) -> std::io::Error {
    std::io::Error::other(err.to_string())
}

fn entry_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        camera: row.get(1)?,
        start_ms: row.get(2)?,
        end_ms: row.get(3)?,
        duration_s: row.get(4)?,
        bytes: row.get(5)?,
        parts: row.get(6)?,
        event: row.get(7)?,
        title: row.get(8)?,
        note: row.get(9)?,
        saved_by: row.get(10)?,
        saved_at: row.get(11)?,
    })
}

impl Catalog {
    /// Opens the catalog under `dir`, WAL off and `synchronous=FULL`: a lost commit must not
    /// erase a ready row a later sweep could not tell from an unfinished copy.
    pub(crate) fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let connection =
            Connection::open(dir.join("catalog.sqlite")).map_err(|err| through_io(&err))?;
        connection
            .pragma_update(None, "journal_mode", "DELETE")
            .map_err(|err| through_io(&err))?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|err| through_io(&err))?;
        connection
            .execute_batch(SCHEMA)
            .map_err(|err| through_io(&err))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            connection: Mutex::new(connection),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn find_range(
        &self,
        camera: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> rusqlite::Result<Option<Entry>> {
        self.conn()
            .query_row(
                &format!("{ENTRY_SQL} WHERE camera = ?1 AND start_ms = ?2 AND end_ms = ?3"),
                params![camera, start_ms, end_ms],
                entry_from,
            )
            .optional()
    }

    pub(crate) fn ready_entry(&self, id: i64) -> rusqlite::Result<Option<Entry>> {
        self.conn()
            .query_row(
                &format!("{ENTRY_SQL} WHERE id = ?1 AND ready = 1"),
                params![id],
                entry_from,
            )
            .optional()
    }

    pub(crate) fn list_ready(&self) -> rusqlite::Result<Vec<Entry>> {
        let sql = format!("{ENTRY_SQL} WHERE ready = 1 ORDER BY saved_at DESC, id DESC");
        let connection = self.conn();
        let rows = {
            let mut statement = connection.prepare(&sql)?;
            statement
                .query_map([], entry_from)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        drop(connection);
        Ok(rows)
    }

    pub(crate) fn sum_ready_bytes(&self) -> rusqlite::Result<i64> {
        self.conn().query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM saved WHERE ready = 1",
            [],
            |row| row.get(0),
        )
    }

    pub(crate) fn has_row(&self, id: i64) -> rusqlite::Result<bool> {
        let count: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM saved WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub(crate) fn next_id(&self) -> rusqlite::Result<i64> {
        self.conn()
            .query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM saved", [], |row| {
                row.get(0)
            })
    }

    /// Records the entry as not ready before any byte of the copy exists.
    pub(crate) fn begin(&self, id: i64, new: &NewSave) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT INTO saved (id, camera, start_ms, end_ms, duration_s, bytes, parts, event, \
             title, note, saved_by, saved_at, ready) \
             VALUES (?1, ?2, ?3, ?4, 0, 0, 0, ?5, ?6, ?7, ?8, ?9, 0)",
            params![
                id,
                new.camera,
                new.start_ms,
                new.end_ms,
                new.event,
                new.title,
                new.note,
                new.saved_by,
                new.saved_at
            ],
        )?;
        Ok(())
    }

    pub(crate) fn finish(
        &self,
        id: i64,
        duration_s: f64,
        bytes: u64,
        parts: u64,
    ) -> rusqlite::Result<()> {
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        let parts = i64::try_from(parts).unwrap_or(i64::MAX);
        self.conn().execute(
            "UPDATE saved SET duration_s = ?2, bytes = ?3, parts = ?4, ready = 1 WHERE id = ?1",
            params![id, duration_s, bytes, parts],
        )?;
        Ok(())
    }

    pub(crate) fn set_text(
        &self,
        id: i64,
        title: Option<&str>,
        note: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE saved SET title = COALESCE(?2, title), note = COALESCE(?3, note) WHERE id = ?1",
            params![id, title, note],
        )?;
        Ok(())
    }

    pub(crate) fn forget(&self, id: i64) -> rusqlite::Result<()> {
        self.conn()
            .execute("DELETE FROM saved WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub(crate) fn not_ready_ids(&self) -> rusqlite::Result<Vec<i64>> {
        let connection = self.conn();
        let ids = {
            let mut statement = connection.prepare("SELECT id FROM saved WHERE ready = 0")?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?
        };
        drop(connection);
        Ok(ids)
    }

    pub(crate) fn forget_not_ready(&self) -> rusqlite::Result<usize> {
        self.conn().execute("DELETE FROM saved WHERE ready = 0", [])
    }
}

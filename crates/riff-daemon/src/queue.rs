use std::collections::HashSet;
use std::path::{Path, PathBuf};

use riff_core::source::TrackRef;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueEntry {
    pub id: i64,
    pub track_id: String,
    pub track: Option<TrackRef>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    #[default]
    Off,
    One,
    All,
}

#[derive(Default)]
pub(crate) struct Queue {
    connection: Option<Connection>,
    pub(crate) active: Option<QueueEntry>,
    /// Entries that failed to play. `candidate` skips them; not stored, so a restart retries them.
    pub(crate) failed: HashSet<i64>,
    pub(crate) repeat: Repeat,
    pub(crate) shuffle: bool,
}

impl Queue {
    pub(crate) fn open(path: &Path) -> Result<Self, crate::DaemonError> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            crate::private::create_dir(parent)?;
        }
        // Created here so the database starts owner-only, as do the journal files SQLite
        // makes beside it.
        crate::private::create_file(path)?;
        let connection = Connection::open(path)?;
        configure(&connection)?;
        Ok(Self {
            connection: Some(connection),
            ..Self::default()
        })
    }

    pub(crate) fn connection(&mut self) -> rusqlite::Result<&Connection> {
        if self.connection.is_none() {
            let connection = Connection::open_in_memory()?;
            configure(&connection)?;
            self.connection = Some(connection);
        }
        self.connection
            .as_ref()
            .ok_or(rusqlite::Error::InvalidQuery)
    }

    pub(crate) fn list(&mut self) -> rusqlite::Result<Vec<QueueEntry>> {
        let mut query = self
            .connection()?
            .prepare("SELECT id, track_id, track_json FROM queue ORDER BY position, id")?;
        let entries = query.query_map([], read_entry)?;
        entries.collect()
    }

    pub(crate) fn add(
        &mut self,
        track_id: &str,
        track: Option<&TrackRef>,
        first: bool,
    ) -> rusqlite::Result<()> {
        let json = entry_json(track)?;
        let sql = if first {
            "INSERT INTO queue (track_id, track_json, position)
             SELECT ?1, ?2, min(coalesce(min(position), 0), 0) - 1 FROM queue"
        } else {
            "INSERT INTO queue (track_id, track_json, position)
             SELECT ?1, ?2, coalesce(max(position), 0) + 1 FROM queue"
        };
        self.connection()?.execute(sql, params![track_id, json])?;
        Ok(())
    }

    /// Removes one row. Returns `false` when no such row exists.
    pub(crate) fn remove(&mut self, entry_id: i64) -> rusqlite::Result<bool> {
        let removed = self
            .connection()?
            .execute("DELETE FROM queue WHERE id = ?1", [entry_id])?;
        Ok(removed > 0)
    }

    /// Moves one row to `to` (clamped) in list order. The set of stored positions is reused, so
    /// play-next priority slots stay in front. Returns `false` when no such row exists.
    pub(crate) fn move_to(&mut self, entry_id: i64, to: usize) -> rusqlite::Result<bool> {
        let connection = self.connection()?;
        let mut rows: Vec<(i64, i64)> = connection
            .prepare("SELECT id, position FROM queue ORDER BY position, id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(from) = rows.iter().position(|(id, _)| *id == entry_id) else {
            return Ok(false);
        };
        let positions: Vec<i64> = rows.iter().map(|(_, position)| *position).collect();
        let row = rows.remove(from);
        rows.insert(to.min(rows.len()), row);
        let transaction = connection.unchecked_transaction()?;
        for ((id, _), position) in rows.iter().zip(positions) {
            transaction.execute(
                "UPDATE queue SET position = ?1 WHERE id = ?2",
                params![position, id],
            )?;
        }
        transaction.commit()?;
        Ok(true)
    }

    pub(crate) fn clear(&mut self) -> rusqlite::Result<()> {
        self.connection()?.execute("DELETE FROM queue", [])?;
        self.active = None;
        self.failed.clear();
        Ok(())
    }

    pub(crate) fn candidate(&mut self) -> rusqlite::Result<Option<QueueEntry>> {
        let previous = self.active.as_ref().map(|entry| entry.id);
        // Row ids are integers from SQLite, so listing them in the statement is safe.
        let failed = self
            .failed
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        if self.shuffle {
            self.connection()?
                .query_row(
                    &format!(
                        "SELECT id, track_id, track_json FROM queue WHERE id NOT IN ({failed})
                 ORDER BY position >= 0, CASE WHEN position < 0 THEN position END,
                          id IS ?1, random() LIMIT 1"
                    ),
                    [previous],
                    read_entry,
                )
                .optional()
        } else {
            self.connection()?
                .query_row(
                    &format!(
                        "SELECT id, track_id, track_json FROM queue WHERE id NOT IN ({failed})
                 ORDER BY position, id LIMIT 1"
                    ),
                    [],
                    read_entry,
                )
                .optional()
        }
    }

    pub(crate) fn started(&mut self, entry: QueueEntry) -> rusqlite::Result<()> {
        let sql = if self.repeat == Repeat::All {
            "UPDATE queue SET position = (SELECT max(position) + 1 FROM queue) WHERE id = ?1"
        } else {
            "DELETE FROM queue WHERE id = ?1"
        };
        self.connection()?.execute(sql, [entry.id])?;
        self.active = Some(entry);
        Ok(())
    }
}

fn configure(connection: &Connection) -> rusqlite::Result<()> {
    connection.busy_timeout(std::time::Duration::from_millis(250))?;
    // The write-ahead log with synchronous=NORMAL commits without waiting for the disk. A
    // process crash loses nothing; a power cut or OS crash can lose the last few commits
    // (the newest queue changes) but never corrupts the database. The default rollback
    // journal syncs the disk about three times per write.
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            track_id TEXT NOT NULL,
            track_json TEXT,
            position INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS queue_position ON queue (position, id);
        CREATE TABLE IF NOT EXISTS saved_playlists (
            name TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS saved_playlist_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL REFERENCES saved_playlists(name) ON DELETE CASCADE,
            track_id TEXT NOT NULL,
            track_json TEXT
        );
        CREATE INDEX IF NOT EXISTS saved_playlist_order ON saved_playlist_entries (name, id);",
    )
}

pub(crate) fn entry_json(track: Option<&TrackRef>) -> rusqlite::Result<Option<String>> {
    track
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(crate) fn read_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueueEntry> {
    let json: Option<String> = row.get(2)?;
    let track = json
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(QueueEntry {
        id: row.get(0)?,
        track_id: row.get(1)?,
        track,
    })
}

pub(crate) fn default_path() -> Option<PathBuf> {
    let path = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    path("RIFF_DB").or_else(|| {
        let root = if cfg!(windows) {
            path("LOCALAPPDATA")
        } else {
            path("XDG_STATE_HOME").or_else(|| path("HOME").map(|home| home.join(".local/state")))
        }?;
        Some(root.join("riff").join("riff.sqlite3"))
    })
}

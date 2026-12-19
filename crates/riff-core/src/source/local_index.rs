use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::tag::Accessor;
use rusqlite::{params, Connection, OptionalExtension};

use super::{guess_audio_mime, CoverArt, LocalSource, SourceProvider, StreamSpec, TrackRef};
use crate::{audio::TrackMetadata, CoreError};

pub(super) struct IndexedLocalSource {
    db: Arc<Mutex<Connection>>,
    scanner: Arc<Mutex<()>>,
}

impl IndexedLocalSource {
    pub(super) fn open(path: Option<&Path>) -> Result<Self, CoreError> {
        let db = if let Some(path) = path {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent)?;
            }
            Connection::open(path)
        } else {
            Connection::open_in_memory()
        }
        .map_err(std::io::Error::other)?;
        db.busy_timeout(Duration::from_millis(250))
            .map_err(std::io::Error::other)?;
        // Shares its file with the daemon's queue: the same journal mode (it is stored in the
        // file) and the same commit rule, so a rescan does not wait on the disk either. The
        // index can always be rebuilt by scanning again.
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS local_library (
                root TEXT NOT NULL,
                id TEXT NOT NULL,
                title TEXT NOT NULL,
                artist TEXT,
                album TEXT,
                duration_ms INTEGER,
                searchable TEXT NOT NULL,
                PRIMARY KEY (root, id)
            );
            CREATE INDEX IF NOT EXISTS local_library_id ON local_library(id);",
        )
        .map_err(std::io::Error::other)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            scanner: Arc::new(Mutex::new(())),
        })
    }

    pub(super) async fn list(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<TrackRef>, usize), CoreError> {
        let db = Arc::clone(&self.db);
        let tokens = serde_json::to_string(
            &query
                .unwrap_or("")
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>(),
        )
        .map_err(std::io::Error::other)?;
        let limit = i64::try_from(limit.min(100)).unwrap_or(100);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        tokio::task::spawn_blocking(move || {
            let db = db.lock().unwrap_or_else(|error| error.into_inner());
            let matches =
                "NOT EXISTS (SELECT 1 FROM json_each(?1) WHERE instr(searchable, value) = 0)";
            let total: i64 = db
                .query_row(
                    &format!("SELECT COUNT(DISTINCT id) FROM local_library WHERE {matches}"),
                    [&tokens],
                    |row| row.get(0),
                )
                .map_err(std::io::Error::other)?;
            let mut statement = db
                .prepare(&format!(
                    "SELECT id,title,artist,album,duration_ms FROM local_library
                     WHERE {matches} GROUP BY id
                     ORDER BY lower(coalesce(artist,'')), lower(coalesce(album,'')),
                              lower(title), id
                     LIMIT ?2 OFFSET ?3"
                ))
                .map_err(std::io::Error::other)?;
            let tracks = statement
                .query_map(params![tokens, limit, offset], read_track)
                .map_err(std::io::Error::other)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(std::io::Error::other)?;
            Ok((tracks, usize::try_from(total).unwrap_or(0)))
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub(super) async fn scan(&self, root: &Path) -> Result<usize, CoreError> {
        let root = root.to_owned();
        let db = Arc::clone(&self.db);
        let scanner = Arc::clone(&self.scanner);
        tokio::task::spawn_blocking(move || {
            let _scan = scanner.lock().unwrap_or_else(|error| error.into_inner());
            let root = root.canonicalize()?;
            let key = root
                .to_str()
                .ok_or_else(|| CoreError::InvalidTarget("library path must be UTF-8".into()))?;
            let mut directories = vec![root.clone()];
            let mut tracks = Vec::new();
            while let Some(directory) = directories.pop() {
                for entry in std::fs::read_dir(directory)? {
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    if kind.is_dir() {
                        directories.push(entry.path());
                    } else if kind.is_file() {
                        if let Some(track) = catalog_track(&entry.path()) {
                            tracks.push(track);
                        }
                    }
                }
            }
            let mut db = db.lock().unwrap_or_else(|error| error.into_inner());
            let transaction = db.transaction().map_err(std::io::Error::other)?;
            transaction
                .execute("DELETE FROM local_library WHERE root = ?1", [key])
                .map_err(std::io::Error::other)?;
            {
                let mut insert = transaction.prepare(
                    "INSERT INTO local_library (root,id,title,artist,album,duration_ms,searchable)
                     VALUES (?1,?2,?3,?4,?5,?6,?7)",
                ).map_err(std::io::Error::other)?;
                for track in &tracks {
                    let search = format!(
                        "{} {} {}",
                        track.title,
                        track.artist.as_deref().unwrap_or(""),
                        track.album.as_deref().unwrap_or("")
                    )
                    .to_lowercase();
                    insert
                        .execute(params![
                            key,
                            track.id,
                            track.title,
                            track.artist,
                            track.album,
                            track
                                .duration_ms
                                .and_then(|duration| i64::try_from(duration).ok()),
                            search
                        ])
                        .map_err(std::io::Error::other)?;
                }
            }
            transaction.commit().map_err(std::io::Error::other)?;
            Ok(tracks.len())
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

#[async_trait]
impl SourceProvider for IndexedLocalSource {
    fn name(&self) -> &str {
        "local"
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        let db = Arc::clone(&self.db);
        let query = query.trim().to_lowercase();
        let tokens = serde_json::to_string(&query.split_whitespace().collect::<Vec<_>>())
            .map_err(std::io::Error::other)?;
        let limit = limit.min(100) as i64;
        tokio::task::spawn_blocking(move || {
            let db = db.lock().unwrap_or_else(|error| error.into_inner());
            let mut statement = db
                .prepare(
                    "SELECT DISTINCT id,title,artist,album,duration_ms FROM local_library
                 WHERE NOT EXISTS (SELECT 1 FROM json_each(?2) WHERE instr(searchable, value) = 0)
                 ORDER BY instr(lower(title), ?1) = 0, title, id LIMIT ?3",
                )
                .map_err(std::io::Error::other)?;
            let tracks = statement
                .query_map(params![query, tokens, limit], read_track)
                .map_err(std::io::Error::other)?;
            Ok(tracks
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(std::io::Error::other)?)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        let db = Arc::clone(&self.db);
        let track_id = track_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut spec = LocalSource::new().resolve_local(&track_id)?;
            let db = db.lock().unwrap_or_else(|error| error.into_inner());
            let indexed = db.query_row(
                "SELECT id,title,artist,album,duration_ms FROM local_library WHERE id = ?1 LIMIT 1",
                [format!("local:{}", spec.url)], read_track,
            ).optional().map_err(std::io::Error::other)?;
            if let Some(track) = indexed {
                spec.metadata = Some(TrackMetadata {
                    title: Some(track.title),
                    artist: track.artist,
                    album: track.album,
                });
                spec.duration_ms = track.duration_ms;
            }
            Ok(spec)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    async fn cover_art(&self, track_id: &str) -> Result<CoverArt, CoreError> {
        let track_id = track_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let path = super::local::parse_local_target(
                track_id.strip_prefix("local:").unwrap_or(&track_id),
            )?;
            let audio = lofty::read_from_path(path)
                .map_err(|error| CoreError::Decode(error.to_string()))?;
            let pictures = || audio.tags().iter().flat_map(|tag| tag.pictures());
            let picture = pictures()
                .find(|picture| picture.pic_type() == PictureType::CoverFront)
                .or_else(|| pictures().next())
                .ok_or_else(|| CoreError::NotFound("embedded cover art".into()))?;
            let mime = picture
                .mime_type()
                .map(|mime| mime.as_str())
                .filter(|mime| mime.starts_with("image/"))
                .ok_or_else(|| {
                    CoreError::InvalidTarget("unsupported embedded cover art type".into())
                })?;
            Ok(CoverArt {
                content_type: mime.into(),
                data: picture.data().to_vec(),
            })
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

fn catalog_track(path: &Path) -> Option<TrackRef> {
    guess_audio_mime(path.extension()?.to_str()?)?;
    let spec = LocalSource::new().resolve_local(path.to_str()?).ok()?;
    let audio = lofty::read_from_path(path).ok()?;
    let tag = audio.primary_tag().or_else(|| audio.first_tag());
    let title = tag
        .and_then(Accessor::title)
        .filter(|value| !value.trim().is_empty())
        .map_or_else(
            || {
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            },
            |value| value.into_owned(),
        );
    Some(TrackRef {
        id: format!("local:{}", spec.url),
        title,
        artist: tag
            .and_then(Accessor::artist)
            .map(|value| value.into_owned()),
        album: tag
            .and_then(Accessor::album)
            .map(|value| value.into_owned()),
        duration_ms: u64::try_from(audio.properties().duration().as_millis())
            .ok()
            .filter(|&duration| duration > 0),
        source: "local".into(),
        license: None,
    })
}

fn read_track(row: &rusqlite::Row<'_>) -> rusqlite::Result<TrackRef> {
    Ok(TrackRef {
        id: row.get(0)?,
        title: row.get(1)?,
        artist: row.get(2)?,
        album: row.get(3)?,
        duration_ms: row
            .get::<_, Option<i64>>(4)?
            .and_then(|duration| u64::try_from(duration).ok()),
        source: "local".into(),
        license: None,
    })
}

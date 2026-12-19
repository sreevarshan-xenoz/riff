use rusqlite::{params, Connection};

use crate::api::{database_error, valid_track_id, Request, Response, INVALID_TRACK_ID};
use crate::queue::{entry_json, read_entry, QueueEntry};
use crate::DaemonState;

pub(crate) async fn handle(state: &DaemonState, req: Request) -> Response {
    let mut queue = state.queue.lock().await;
    let result = queue.connection().and_then(|db| dispatch(db, state, req));
    result.unwrap_or_else(database_error)
}

fn dispatch(db: &Connection, state: &DaemonState, req: Request) -> rusqlite::Result<Response> {
    let action = req.action.as_deref().unwrap_or("list");
    if action == "list" {
        return Ok(Response::SavedPlaylists {
            ok: true,
            names: names(db)?,
        });
    }
    let Some(name) = req.playlist_id.as_deref().map(str::trim).filter(|name| {
        !name.is_empty() && name.len() <= 200 && !name.chars().any(riff_core::text::is_unsafe_char)
    }) else {
        return Ok(Response::error(
            "invalid_request",
            "a playlist_id of 1 to 200 bytes is required",
        ));
    };
    if action == "create" {
        db.execute(
            "INSERT OR IGNORE INTO saved_playlists (name) VALUES (?1)",
            [name],
        )?;
    } else if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM saved_playlists WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )? {
        return Ok(Response::error(
            "not_found",
            "saved playlist does not exist",
        ));
    }

    match action {
        "create" | "show" => {}
        "add" => {
            let Some(track_id) = req.track_id.as_deref().and_then(valid_track_id) else {
                return Ok(Response::error("invalid_request", INVALID_TRACK_ID));
            };
            let track = entry_json(state.cached_track(track_id).as_ref())?;
            db.execute(
                "INSERT INTO saved_playlist_entries (name, track_id, track_json) VALUES (?1, ?2, ?3)",
                params![name, track_id, track],
            )?;
        }
        "remove" => {
            let Some(id) = req.entry_id else {
                return Ok(Response::error(
                    "invalid_request",
                    "playlist removal requires an entry_id",
                ));
            };
            let removed = db.execute(
                "DELETE FROM saved_playlist_entries WHERE name = ?1 AND id = ?2",
                params![name, id],
            )?;
            if removed == 0 {
                return Ok(Response::error(
                    "not_found",
                    "saved playlist entry does not exist",
                ));
            }
        }
        "delete" => {
            db.execute("DELETE FROM saved_playlists WHERE name = ?1", [name])?;
            return Ok(Response::SavedPlaylists {
                ok: true,
                names: names(db)?,
            });
        }
        "enqueue" => {
            db.execute(
                "INSERT INTO queue (track_id, track_json, position)
                 SELECT track_id, track_json, (SELECT coalesce(max(position), 0) FROM queue)
                     + row_number() OVER (ORDER BY id)
                 FROM saved_playlist_entries WHERE name = ?1 ORDER BY id",
                [name],
            )?;
        }
        "export" => {
            let entries = entries(db, name)?;
            return Ok(match req.format.as_deref() {
                Some("m3u") => Response::PlaylistExport {
                    ok: true,
                    format: "m3u".into(),
                    text: m3u(&entries),
                },
                Some("csv") => match csv(&entries) {
                    Ok(text) => Response::PlaylistExport {
                        ok: true,
                        format: "csv".into(),
                        text,
                    },
                    Err(error) => {
                        Response::error("internal", format!("could not export CSV: {error}"))
                    }
                },
                _ => Response::error("invalid_request", "export format must be csv or m3u"),
            });
        }
        _ => {
            return Ok(Response::error(
                "invalid_request",
                "unknown saved-playlist action",
            ))
        }
    }
    Ok(Response::SavedPlaylist {
        ok: true,
        name: name.into(),
        entries: entries(db, name)?,
    })
}

fn names(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut query =
        db.prepare("SELECT name FROM saved_playlists ORDER BY name COLLATE NOCASE, name")?;
    let rows = query.query_map([], |row| row.get(0))?;
    rows.collect()
}

fn entries(db: &Connection, name: &str) -> rusqlite::Result<Vec<QueueEntry>> {
    let mut query = db.prepare(
        "SELECT id, track_id, track_json FROM saved_playlist_entries WHERE name = ?1 ORDER BY id",
    )?;
    let rows = query.query_map([name], read_entry)?;
    rows.collect()
}

fn description(entry: &QueueEntry) -> (&str, &str) {
    entry.track.as_ref().map_or((&entry.track_id, ""), |track| {
        (&track.title, track.artist.as_deref().unwrap_or(""))
    })
}

fn csv(entries: &[QueueEntry]) -> std::io::Result<String> {
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(["title", "artist", "track_id"])?;
    for entry in entries {
        let (title, artist) = description(entry);
        writer.write_record([title, artist, &entry.track_id])?;
    }
    let bytes = writer.into_inner().map_err(|error| error.into_error())?;
    String::from_utf8(bytes).map_err(std::io::Error::other)
}

fn m3u(entries: &[QueueEntry]) -> String {
    let mut output = String::from("#EXTM3U\n");
    for entry in entries {
        let (title, artist) = description(entry);
        output.push_str("#EXTINF:-1,");
        if !artist.is_empty() {
            output.push_str(&artist.replace(['\r', '\n'], " "));
            output.push_str(" - ");
        }
        output.push_str(&title.replace(['\r', '\n'], " "));
        output.push('\n');
        output.push_str(
            entry
                .track_id
                .strip_prefix("local:")
                .unwrap_or(&entry.track_id),
        );
        output.push('\n');
    }
    output
}

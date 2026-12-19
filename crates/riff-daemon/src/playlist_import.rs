use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use riff_core::source::{local::LocalSource, SourceRegistry, TrackRef};
use riff_core::text::clean_text;
use riff_core::CoreError;
use serde::{Deserialize, Serialize};

/// Playlist rows and tags come from files anyone could have written: clean them like catalog text.
fn clean_track(track: &mut TrackRef) {
    track.title = clean_text(&track.title);
    track.artist = track
        .artist
        .as_deref()
        .map(clean_text)
        .filter(|artist| !artist.is_empty());
    track.album = track
        .album
        .as_deref()
        .map(clean_text)
        .filter(|album| !album.is_empty());
}

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 500;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Confidence {
    Matched,
    Uncertain,
    NotFound,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Match {
    title: String,
    artist: Option<String>,
    confidence: Confidence,
    pub(crate) track: Option<TrackRef>,
}

struct Entry {
    title: String,
    artist: Option<String>,
    local_track: Option<TrackRef>,
}

pub(crate) async fn import(
    sources: &SourceRegistry,
    path: PathBuf,
    source: Option<&str>,
) -> Result<Vec<Match>, CoreError> {
    if let Some(name) = source {
        sources.enabled_provider(name)?;
    }
    let entries = tokio::task::spawn_blocking(move || read(&path))
        .await
        .map_err(std::io::Error::other)??;
    let mut report = Vec::with_capacity(entries.len());
    for entry in entries {
        let result = if let Some(track) = entry
            .local_track
            .filter(|_| source.is_none_or(|source| source == "local"))
        {
            (Confidence::Matched, Some(track))
        } else {
            find_track(sources, &entry.title, entry.artist.as_deref(), source).await?
        };
        let mut track = result.1;
        if let Some(track) = &mut track {
            clean_track(track);
        }
        report.push(Match {
            title: clean_text(&entry.title),
            artist: entry
                .artist
                .as_deref()
                .map(clean_text)
                .filter(|artist| !artist.is_empty()),
            confidence: result.0,
            track,
        });
    }
    Ok(report)
}

fn read(path: &Path) -> Result<Vec<Entry>, CoreError> {
    // Judge the file a link leads to, not the link: a `.txt` link to some other file is not a
    // playlist, and its lines must not come back as track titles.
    let path = path.canonicalize()?;
    let path = path.as_path();
    let format = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(format.as_deref(), Some("csv" | "m3u" | "m3u8" | "txt")) {
        return Err(CoreError::InvalidTarget(
            "expected a CSV, M3U, M3U8, or TXT playlist file".into(),
        ));
    }
    // Open first, then judge and read that same handle: the path could be swapped for a link or
    // a pipe between a check on the path and the open.
    let file = open_regular(path)?;
    if !file.metadata()?.is_file() {
        return Err(CoreError::InvalidTarget(
            "playlist path must be a regular file".into(),
        ));
    }
    // Bytes first, text after: the limit can fall inside a multi-byte character.
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(CoreError::InvalidTarget(
            "playlist file exceeds 1 MiB".into(),
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| CoreError::InvalidTarget("playlist file is not valid UTF-8".into()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let entries = match format.as_deref() {
        Some("csv") => read_csv(text)?,
        Some("m3u" | "m3u8") => read_m3u(text, path.parent().unwrap_or_else(|| Path::new(""))),
        _ => text
            .lines()
            .filter_map(parse_title)
            .take(MAX_ENTRIES + 1)
            .collect(),
    };
    if entries.len() > MAX_ENTRIES {
        return Err(CoreError::InvalidTarget(
            "playlist contains more than 500 entries".into(),
        ));
    }
    Ok(entries)
}

/// Opens for reading without following a final link and without waiting on a pipe.
#[cfg(unix)]
fn open_regular(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_regular(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

fn read_csv(text: &str) -> Result<Vec<Entry>, CoreError> {
    let csv_error =
        |error: csv::Error| CoreError::InvalidTarget(format!("invalid playlist CSV: {error}"));
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let headers = reader.headers().map_err(csv_error)?;
    let title = headers
        .iter()
        .position(|field| field.eq_ignore_ascii_case("title"))
        .ok_or_else(|| CoreError::InvalidTarget("playlist CSV requires a title column".into()))?;
    let artist = headers
        .iter()
        .position(|field| field.eq_ignore_ascii_case("artist"));
    reader
        .records()
        .take(MAX_ENTRIES + 1)
        .map(|row| {
            let row = row.map_err(csv_error)?;
            let title = row
                .get(title)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    CoreError::InvalidTarget("playlist CSV contains an empty title".into())
                })?;
            Ok(Entry {
                title: title.into(),
                artist: artist
                    .and_then(|index| row.get(index))
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                local_track: None,
            })
        })
        .collect()
}

fn read_m3u(text: &str, directory: &Path) -> Vec<Entry> {
    let mut label = None;
    let mut entries = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            label = info
                .split_once(',')
                .and_then(|(_, title)| parse_title(title));
        } else if !line.starts_with('#') {
            let mut entry = label.take().unwrap_or_else(|| Entry {
                title: Path::new(line)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or(line)
                    .into(),
                artist: None,
                local_track: None,
            });
            let path = if line.contains("://") {
                PathBuf::from(line)
            } else {
                directory.join(line)
            };
            if let Some(spec) = path
                .to_str()
                .and_then(|path| LocalSource::new().resolve_local(path).ok())
                .filter(|spec| spec.content_type.is_some())
            {
                entry.local_track = Some(TrackRef {
                    id: spec.url,
                    title: entry.title.clone(),
                    artist: entry.artist.clone(),
                    album: None,
                    duration_ms: None,
                    source: spec.source,
                    license: None,
                });
            }
            entries.push(entry);
            if entries.len() > MAX_ENTRIES {
                break;
            }
        }
    }
    entries
}

fn parse_title(line: &str) -> Option<Entry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (artist, title) = line
        .split_once(" - ")
        .map(|(artist, title)| (Some(artist.trim().to_string()), title.trim()))
        .filter(|(_, title)| !title.is_empty())
        .unwrap_or((None, line));
    Some(Entry {
        title: title.into(),
        artist,
        local_track: None,
    })
}

async fn find_track(
    sources: &SourceRegistry,
    title: &str,
    artist: Option<&str>,
    source: Option<&str>,
) -> Result<(Confidence, Option<TrackRef>), CoreError> {
    let query = artist.map_or_else(|| title.to_string(), |artist| format!("{artist} {title}"));
    let title = normalize(title);
    let title_prefix = format!("{title} ");
    let artist = artist.map(normalize).filter(|artist| !artist.is_empty());
    let mut candidates: Vec<_> = sources
        .search(&query, 15, source)
        .await?
        .into_iter()
        .filter(|track| !matches!(track.source.as_str(), "radio" | "podcast"))
        .filter_map(|track| {
            let candidate_title = normalize(&track.title);
            let exact_title = title == candidate_title;
            let close_title = candidate_title.starts_with(&title_prefix);
            let exact_artist = artist.as_ref().is_some_and(|artist| {
                track
                    .artist
                    .as_deref()
                    .is_some_and(|value| normalize(value) == *artist)
            });
            (!title.is_empty() && (exact_title || close_title))
                .then_some((u8::from(exact_title) * 2 + u8::from(exact_artist), track))
        })
        .collect();
    candidates.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.id.cmp(&right.id))
    });
    for (score, track) in candidates {
        if sources.resolve(&track.id).await.is_ok() {
            let confidence = if score == 3 {
                Confidence::Matched
            } else {
                Confidence::Uncertain
            };
            return Ok((confidence, Some(track)));
        }
    }
    Ok((Confidence::NotFound, None))
}

fn normalize(value: &str) -> String {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(all(test, unix))]
mod tests {
    use super::open_regular;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn a_pipe_does_not_block_the_open_and_is_not_a_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("list.txt");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let file = open_regular(&fifo).unwrap();
        assert!(!file.metadata().unwrap().is_file());
    }

    #[test]
    fn a_link_is_not_followed_by_the_open() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("other.conf");
        std::fs::write(&target, "x").unwrap();
        let link = directory.path().join("list.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_regular(&link).is_err());
        assert!(open_regular(&target).is_ok());
    }
}

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::audio::TrackMetadata;
use crate::source::{
    build_http_client, check_http_status, ensure_enabled, guess_audio_mime, parse_base_url,
    parse_prefixed_id, ArchiveConfig, SourceProvider, StreamSpec, TrackRef,
};
use crate::source::{read_json, MAX_CATALOG_BYTES};
use crate::CoreError;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Source provider for the Internet Archive (`advancedsearch.php` + `/metadata/{id}`).
pub struct ArchiveSource {
    config: ArchiveConfig,
    client: reqwest::Client,
}

impl ArchiveSource {
    /// Creates a new [`ArchiveSource`] with its own HTTP client.
    pub fn new(config: ArchiveConfig) -> Result<Self, CoreError> {
        let client = build_http_client(DEFAULT_TIMEOUT)?;
        Ok(Self::with_client(config, client))
    }

    /// Creates a new [`ArchiveSource`] sharing an existing [`reqwest::Client`].
    pub fn with_client(config: ArchiveConfig, client: reqwest::Client) -> Self {
        Self { config, client }
    }
}

#[async_trait]
impl SourceProvider for ArchiveSource {
    fn name(&self) -> &str {
        "archive"
    }

    fn disabled_reason(&self) -> Option<String> {
        if self.config.enabled {
            None
        } else {
            Some("disabled in config".to_string())
        }
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        ensure_enabled(self)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut url = parse_base_url(&self.config.base_url, "archive base_url")?;
        url.path_segments_mut()
            .map_err(|()| CoreError::InvalidTarget("invalid archive base URL".to_string()))?
            .push("advancedsearch.php");

        let rows_str = limit.clamp(1, 100).to_string();
        let ia_query = format!("({}) AND mediatype:audio", sanitize_query(query));
        url.query_pairs_mut()
            .append_pair("q", &ia_query)
            .append_pair("fl[]", "identifier")
            .append_pair("fl[]", "title")
            .append_pair("fl[]", "creator")
            .append_pair("rows", &rows_str)
            .append_pair("output", "json");

        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| CoreError::Network(format!("archive search failed: {err}")))?;
        let resp = check_http_status(resp, "archive search")?;
        let payload: ArchiveSearchResponse = read_json(resp, MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid archive search JSON: {err}")))?;

        let tracks = payload
            .response
            .docs
            .into_iter()
            .filter(|doc| !doc.identifier.is_empty())
            .take(limit)
            .map(|doc| {
                let title = doc
                    .title
                    .and_then(StringOrVec::into_joined)
                    .unwrap_or_else(|| doc.identifier.clone());
                let artist = doc.creator.and_then(StringOrVec::into_joined);
                TrackRef {
                    id: format!("archive:{}", doc.identifier),
                    title,
                    artist,
                    album: None,
                    license: None,
                    duration_ms: None,
                    source: self.name().to_string(),
                }
            })
            .collect();

        Ok(tracks)
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let identifier = parse_prefixed_id(self.name(), track_id, false)?;

        let mut meta_url = parse_base_url(&self.config.base_url, "archive base_url")?;
        meta_url
            .path_segments_mut()
            .map_err(|()| CoreError::InvalidTarget("invalid archive base URL".to_string()))?
            .extend(["metadata", identifier]);

        let resp = self
            .client
            .get(meta_url)
            .send()
            .await
            .map_err(|err| CoreError::Network(format!("archive metadata failed: {err}")))?;
        let resp = check_http_status(resp, track_id)?;
        let payload: ArchiveMetadataResponse = read_json(resp, 2 * MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid archive metadata JSON: {err}")))?;

        let chosen = pick_best_audio_file(&payload.files)
            .ok_or_else(|| CoreError::NotFound(format!("no playable audio file for {track_id}")))?;

        let mut download_url = parse_base_url(&self.config.base_url, "archive base_url")?;
        {
            let mut segments = download_url
                .path_segments_mut()
                .map_err(|()| CoreError::InvalidTarget("invalid archive base URL".to_string()))?;
            segments.push("download");
            segments.push(identifier);
            for segment in chosen.name.split('/').filter(|s| !s.is_empty()) {
                segments.push(segment);
            }
        }

        let item_meta = payload.metadata.as_ref();
        let metadata = TrackMetadata {
            title: chosen
                .title
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    item_meta
                        .and_then(|m| m.title.clone())
                        .and_then(StringOrVec::into_joined)
                }),
            artist: chosen
                .creator
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    item_meta
                        .and_then(|m| m.creator.clone())
                        .and_then(StringOrVec::into_joined)
                }),
            album: chosen
                .album
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    item_meta
                        .and_then(|m| m.album.clone())
                        .and_then(StringOrVec::into_joined)
                }),
        };

        let content_type = guess_audio_mime(&chosen.name)
            .or_else(|| chosen.format.as_deref().and_then(mime_from_ia_format))
            .map(ToString::to_string);

        let duration_ms = chosen.length.as_deref().and_then(parse_ia_duration_ms);

        Ok(StreamSpec {
            source: self.name().to_string(),
            url: download_url.to_string(),
            headers: BTreeMap::new(),
            server_auth: None,
            expiry: None,
            content_type,
            metadata: Some(metadata),
            duration_ms,
        })
    }
}

/// Picks the highest-priority playable audio file from an Internet Archive item's `files` list.
///
/// Prefers original lossless/playable audio or VBR MP3 over lower-bitrate derivatives,
/// and skips non-audio or unsupported formats (e.g. Shorten `.shn`, metadata XML, images).
pub fn pick_best_audio_file(files: &[ArchiveFile]) -> Option<&ArchiveFile> {
    files
        .iter()
        .filter_map(|file| audio_file_priority(file).map(|score| (score, file)))
        .max_by_key(|(score, _)| *score)
        .map(|(_, file)| file)
}

fn audio_file_priority(file: &ArchiveFile) -> Option<u32> {
    if file.name.trim().is_empty() || file.name.contains("..") {
        return None;
    }

    let ext = file
        .name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let format = file.format.as_deref().unwrap_or("").to_ascii_lowercase();
    let is_original = file.source.as_deref() == Some("original");

    // Reject unsupported formats explicitly (e.g. Shorten `.shn` originals or non-audio files).
    let supported_ext = matches!(
        ext.as_str(),
        "flac" | "wav" | "mp3" | "ogg" | "oga" | "m4a" | "aac"
    );
    if !supported_ext {
        return None;
    }

    let format_score = if format.contains("flac") || ext == "flac" {
        if is_original {
            100
        } else {
            78
        }
    } else if format.contains("wave") || ext == "wav" {
        if is_original {
            95
        } else {
            70
        }
    } else if format == "vbr mp3" {
        if is_original {
            92
        } else {
            85
        }
    } else if format.contains("mp3") || ext == "mp3" {
        if is_original {
            88
        } else if format.contains("64kbps") {
            55
        } else {
            68
        }
    } else if format.contains("ogg") || ext == "ogg" || ext == "oga" {
        if is_original {
            86
        } else {
            72
        }
    } else if format.contains("alac") || format.contains("aac") || ext == "m4a" || ext == "aac" {
        if is_original {
            90
        } else {
            65
        }
    } else {
        return None;
    };

    Some(format_score)
}

fn mime_from_ia_format(format: &str) -> Option<&'static str> {
    let lower = format.to_ascii_lowercase();
    if lower.contains("mp3") {
        Some("audio/mpeg")
    } else if lower.contains("flac") {
        Some("audio/flac")
    } else if lower.contains("wave") {
        Some("audio/wav")
    } else if lower.contains("ogg") {
        Some("audio/ogg")
    } else if lower.contains("aac") || lower.contains("alac") || lower.contains("mpeg4") {
        Some("audio/mp4")
    } else {
        None
    }
}

fn sanitize_query(query: &str) -> String {
    query
        .chars()
        .map(|c| match c {
            '(' | ')' | '[' | ']' | '{' | '}' | '"' => ' ',
            _ => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_ia_duration_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some((secs * 1000.0).round() as u64);
        }
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() == 2 {
        let mins = parts[0].parse::<u64>().ok()?;
        let secs = parts[1].parse::<f64>().ok()?;
        if secs.is_finite() && secs >= 0.0 {
            return Some((mins * 60_000) + (secs * 1000.0).round() as u64);
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct ArchiveSearchResponse {
    #[serde(default)]
    response: ArchiveSearchBody,
}

#[derive(Debug, Default, Deserialize)]
struct ArchiveSearchBody {
    #[serde(default)]
    docs: Vec<ArchiveDoc>,
}

#[derive(Debug, Deserialize)]
struct ArchiveDoc {
    #[serde(default)]
    identifier: String,
    title: Option<StringOrVec>,
    creator: Option<StringOrVec>,
}

#[derive(Debug, Deserialize)]
struct ArchiveMetadataResponse {
    metadata: Option<ArchiveItemMetadata>,
    #[serde(default)]
    files: Vec<ArchiveFile>,
}

#[derive(Debug, Deserialize)]
struct ArchiveItemMetadata {
    title: Option<StringOrVec>,
    creator: Option<StringOrVec>,
    album: Option<StringOrVec>,
}

/// File entry from Internet Archive's `/metadata/{identifier}` response.
#[derive(Debug, Clone, Deserialize)]
pub struct ArchiveFile {
    #[serde(default)]
    pub name: String,
    pub source: Option<String>,
    pub format: Option<String>,
    pub length: Option<String>,
    pub title: Option<String>,
    pub creator: Option<String>,
    pub album: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_joined(self) -> Option<String> {
        let joined = match self {
            Self::One(s) => s.trim().to_string(),
            Self::Many(list) => list
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
        };
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }
}

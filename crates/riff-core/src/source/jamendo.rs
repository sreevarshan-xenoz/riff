use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::audio::TrackMetadata;
use crate::source::{
    build_http_client, check_http_status, ensure_enabled, parse_base_url, parse_prefixed_id,
    JamendoConfig, SourceProvider, StreamSpec, TrackRef,
};
use crate::source::{read_json, MAX_CATALOG_BYTES};
use crate::CoreError;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Source provider for the Jamendo v3.0 public API.
///
/// Requires a user-supplied `client_id` (via config or `RIFF_JAMENDO_CLIENT_ID`).
/// Never bundles a built-in key.
pub struct JamendoSource {
    config: JamendoConfig,
    client: reqwest::Client,
}

impl JamendoSource {
    /// Creates a new [`JamendoSource`] with its own HTTP client.
    pub fn new(config: JamendoConfig) -> Result<Self, CoreError> {
        let client = build_http_client(DEFAULT_TIMEOUT)?;
        Ok(Self::with_client(config, client))
    }

    /// Creates a new [`JamendoSource`] sharing an existing [`reqwest::Client`].
    pub fn with_client(config: JamendoConfig, client: reqwest::Client) -> Self {
        Self { config, client }
    }

    fn client_id(&self) -> Option<&str> {
        self.config
            .client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[async_trait]
impl SourceProvider for JamendoSource {
    fn name(&self) -> &str {
        "jamendo"
    }

    fn disabled_reason(&self) -> Option<String> {
        if !self.config.enabled {
            return Some("disabled in config".to_string());
        }
        if self.client_id().is_none() {
            return Some("no client id".to_string());
        }
        None
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        ensure_enabled(self)?;
        let client_id = self.client_id().ok_or_else(|| CoreError::SourceDisabled {
            provider: self.name().to_string(),
            reason: "no client id".to_string(),
        })?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut url = parse_base_url(&self.config.base_url, "jamendo base_url")?;
        url.path_segments_mut()
            .map_err(|()| CoreError::InvalidTarget("invalid jamendo base URL".to_string()))?
            .extend(["v3.0", "tracks", ""]);

        let limit_str = limit.clamp(1, 200).to_string();
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("format", "json")
            .append_pair("search", query)
            .append_pair("limit", &limit_str)
            .append_pair("audioformat", &self.config.audio_format);

        let resp = self.client.get(url).send().await.map_err(|err| {
            CoreError::Network(format!("jamendo search failed: {}", err.without_url()))
        })?;
        let resp = check_http_status(resp, "jamendo search")?;
        let payload: JamendoTracksResponse = read_json(resp, MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid jamendo search JSON: {err}")))?;

        check_jamendo_headers(&payload.headers)?;

        let tracks = payload
            .results
            .into_iter()
            .filter(|item| !item.id.is_empty())
            .take(limit)
            .map(|item| TrackRef {
                id: format!("jamendo:{}", item.id),
                title: non_empty(item.name).unwrap_or_else(|| item.id.clone()),
                artist: non_empty(item.artist_name),
                album: non_empty(item.album_name),
                license: None,
                duration_ms: item.duration.map(|secs| secs * 1000),
                source: self.name().to_string(),
            })
            .collect();

        Ok(tracks)
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let client_id = self.client_id().ok_or_else(|| CoreError::SourceDisabled {
            provider: self.name().to_string(),
            reason: "no client id".to_string(),
        })?;
        let raw_id = parse_prefixed_id(self.name(), track_id, false)?;

        let mut url = parse_base_url(&self.config.base_url, "jamendo base_url")?;
        url.path_segments_mut()
            .map_err(|()| CoreError::InvalidTarget("invalid jamendo base URL".to_string()))?
            .extend(["v3.0", "tracks", ""]);
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("format", "json")
            .append_pair("id", raw_id)
            .append_pair("audioformat", &self.config.audio_format);

        let resp = self.client.get(url).send().await.map_err(|err| {
            CoreError::Network(format!("jamendo resolve failed: {}", err.without_url()))
        })?;
        let resp = check_http_status(resp, track_id)?;
        let payload: JamendoTracksResponse = read_json(resp, MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid jamendo track JSON: {err}")))?;

        check_jamendo_headers(&payload.headers)?;

        let item = payload
            .results
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::NotFound(track_id.to_string()))?;

        let stream_url = non_empty(item.audio)
            .ok_or_else(|| CoreError::NotFound(format!("no stream URL for {track_id}")))?;

        let metadata = TrackMetadata {
            title: non_empty(item.name),
            artist: non_empty(item.artist_name),
            album: non_empty(item.album_name),
        };

        Ok(StreamSpec {
            source: self.name().to_string(),
            url: stream_url,
            headers: BTreeMap::new(),
            server_auth: None,
            expiry: None,
            content_type: infer_content_type(&self.config.audio_format),
            metadata: Some(metadata),
            duration_ms: item.duration.map(|secs| secs * 1000),
        })
    }
}

fn check_jamendo_headers(headers: &Option<JamendoHeaders>) -> Result<(), CoreError> {
    if let Some(h) = headers {
        let failed = h.status.as_deref() == Some("failed") || h.code.unwrap_or(0) != 0;
        if failed {
            let msg = h
                .error_message
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("jamendo API returned error");
            return Err(CoreError::Network(crate::text::clean_text(msg)));
        }
    }
    Ok(())
}

fn infer_content_type(audio_format: &str) -> Option<String> {
    let lower = audio_format.to_ascii_lowercase();
    if lower.starts_with("mp3") {
        Some("audio/mpeg".to_string())
    } else if lower == "flac" {
        Some("audio/flac".to_string())
    } else if lower == "ogg" {
        Some("audio/ogg".to_string())
    } else {
        None
    }
}

fn non_empty(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[derive(Debug, Deserialize)]
struct JamendoTracksResponse {
    headers: Option<JamendoHeaders>,
    #[serde(default)]
    results: Vec<JamendoTrack>,
}

#[derive(Debug, Deserialize)]
struct JamendoHeaders {
    status: Option<String>,
    code: Option<i64>,
    error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JamendoTrack {
    #[serde(default)]
    id: String,
    name: Option<String>,
    duration: Option<u64>,
    artist_name: Option<String>,
    album_name: Option<String>,
    audio: Option<String>,
}

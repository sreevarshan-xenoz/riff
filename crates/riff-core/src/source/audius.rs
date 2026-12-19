use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::sync::RwLock;
use url::Url;

use crate::source::{
    build_http_client, check_http_status, ensure_enabled, parse_base_url, parse_prefixed_id,
    AudiusConfig, SourceProvider, StreamSpec, TrackRef,
};
use crate::source::{read_json, MAX_CATALOG_BYTES};
use crate::CoreError;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Source provider for the public Audius API.
pub struct AudiusSource {
    config: AudiusConfig,
    client: reqwest::Client,
    /// Addresses the discovery answer may still point at (tests only).
    allow: Vec<std::net::SocketAddr>,
    discovered_host: RwLock<Option<String>>,
}

impl AudiusSource {
    /// Creates a new [`AudiusSource`] with its own HTTP client.
    pub fn new(config: AudiusConfig) -> Result<Self, CoreError> {
        let client = build_http_client(DEFAULT_TIMEOUT)?;
        Ok(Self::with_client(config, client))
    }

    /// Creates a new [`AudiusSource`] sharing an existing [`reqwest::Client`].
    pub fn with_client(config: AudiusConfig, client: reqwest::Client) -> Self {
        Self {
            config,
            client,
            allow: Vec::new(),
            discovered_host: RwLock::new(None),
        }
    }

    /// Lets discovery answer with these addresses (with port) although they are internal. Empty
    /// outside tests that serve a fake node.
    pub fn allowing(mut self, allow: Vec<std::net::SocketAddr>) -> Self {
        self.allow = allow;
        self
    }

    async fn resolve_base_url(&self) -> Result<Url, CoreError> {
        if let Some(ref explicit) = self.config.base_url {
            return parse_base_url(explicit, "audius base_url");
        }

        if let Some(ref cached) = *self.discovered_host.read().await {
            return parse_base_url(cached, "audius discovery host");
        }

        let mut guard = self.discovered_host.write().await;
        if let Some(ref cached) = *guard {
            return parse_base_url(cached, "audius discovery host");
        }

        let discovery_url = parse_base_url(&self.config.discovery_url, "audius discovery_url")?;
        let resp = self
            .client
            .get(discovery_url)
            .send()
            .await
            .map_err(|err| CoreError::Network(format!("audius discovery failed: {err}")))?;
        let resp = check_http_status(resp, "audius discovery")?;
        let payload: AudiusDiscoveryResponse = read_json(resp, MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid audius discovery JSON: {err}")))?;

        let mut chosen = None;
        for candidate in payload.data {
            // The node list comes from the network: never one inside ours.
            if let Ok(parsed) = parse_base_url(&candidate, "audius discovery host") {
                if crate::netrule::check_url(&parsed, &self.allow).is_ok() {
                    chosen = Some(parsed);
                    break;
                }
            }
        }

        let url = chosen.ok_or_else(|| {
            CoreError::Network(
                "audius host discovery returned no valid discovery nodes".to_string(),
            )
        })?;
        *guard = Some(url.to_string().trim_end_matches('/').to_string());
        Ok(url)
    }
}

#[async_trait]
impl SourceProvider for AudiusSource {
    fn name(&self) -> &str {
        "audius"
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

        let base = self.resolve_base_url().await?;
        let mut url = base;
        url.path_segments_mut()
            .map_err(|()| CoreError::InvalidTarget("invalid audius base URL".to_string()))?
            .extend(["v1", "tracks", "search"]);
        url.query_pairs_mut()
            .append_pair("query", query)
            .append_pair("app_name", &self.config.app_name);

        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| CoreError::Network(format!("audius search failed: {err}")))?;
        let resp = check_http_status(resp, "audius search")?;
        let payload: AudiusSearchResponse = read_json(resp, MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid audius search JSON: {err}")))?;

        let tracks = payload
            .data
            .into_iter()
            .filter(|t| !t.id.is_empty())
            .take(limit)
            .map(|track| {
                let artist = track.user.and_then(|u| {
                    u.name
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| u.handle.filter(|s| !s.trim().is_empty()))
                });
                let title = track
                    .title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| track.id.clone());
                let duration_ms = track
                    .duration
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .map(|secs| (secs * 1000.0).round() as u64);

                TrackRef {
                    id: format!("audius:{}", track.id),
                    title,
                    artist,
                    album: None,
                    license: None,
                    duration_ms,
                    source: self.name().to_string(),
                }
            })
            .collect();

        Ok(tracks)
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let raw_id = parse_prefixed_id(self.name(), track_id, false)?;

        let mut url = self.resolve_base_url().await?;
        url.path_segments_mut()
            .map_err(|()| CoreError::InvalidTarget("invalid audius base URL".to_string()))?
            .extend(["v1", "tracks", raw_id, "stream"]);
        url.query_pairs_mut()
            .append_pair("app_name", &self.config.app_name);

        Ok(StreamSpec {
            source: self.name().to_string(),
            url: url.to_string(),
            headers: BTreeMap::new(),
            server_auth: None,
            expiry: None,
            content_type: None,
            metadata: None,
            duration_ms: None,
        })
    }
}

#[derive(Debug, Deserialize)]
struct AudiusDiscoveryResponse {
    #[serde(default)]
    data: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct AudiusSearchResponse {
    #[serde(default)]
    data: Vec<AudiusTrack>,
}

#[derive(Debug, Deserialize)]
struct AudiusTrack {
    #[serde(default)]
    id: String,
    title: Option<String>,
    duration: Option<f64>,
    user: Option<AudiusUser>,
}

#[derive(Debug, Deserialize)]
struct AudiusUser {
    name: Option<String>,
    handle: Option<String>,
}

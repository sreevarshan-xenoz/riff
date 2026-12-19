#[cfg(feature = "source-archive")]
pub mod archive;
#[cfg(feature = "source-audius")]
pub mod audius;
#[cfg(feature = "source-ccmixter")]
pub mod ccmixter;
#[cfg(feature = "source-jamendo")]
pub mod jamendo;
#[cfg(feature = "source-jellyfin")]
mod jellyfin;
pub mod local;
mod local_index;
#[cfg(feature = "source-podcast")]
pub mod podcast;
#[cfg(feature = "source-radio")]
pub mod radio;
#[cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]
mod server;
#[cfg(feature = "source-subsonic")]
mod subsonic;
#[cfg(feature = "source-ytdlp")]
mod ytdlp;

use std::collections::BTreeMap;
#[cfg(feature = "source-jamendo")]
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::audio::TrackMetadata;
use crate::CoreError;

#[cfg(feature = "source-archive")]
pub use archive::ArchiveSource;
#[cfg(feature = "source-audius")]
pub use audius::AudiusSource;
#[cfg(feature = "source-jamendo")]
pub use jamendo::JamendoSource;
pub use local::LocalSource;
#[cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]
pub use server::{JellyfinConfig, ServerConfig, SubsonicConfig};
#[cfg(feature = "source-ytdlp")]
pub use ytdlp::YtDlpConfig;

const BANDCAMP_SOURCE: &str = "bandcamp";
const YOUTUBE_MUSIC_SOURCE: &str = "youtube-music";
const SOUNDCLOUD_SOURCE: &str = "soundcloud";
const SUBSONIC_SOURCE: &str = "subsonic";
const JELLYFIN_SOURCE: &str = "jellyfin";
pub(crate) const RADIO_SOURCE: &str = "radio";
/// Provider name for explicit playback of other supported track or video links.
pub const YTDLP_LINK_SOURCE: &str = "ytdlp";

/// Default HTTP timeout for metadata/search requests.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Search hit returned by [`SourceProvider::search`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRef {
    /// Canonical track identifier with source prefix (e.g. `"audius:123"`).
    pub id: String,
    /// Track title.
    pub title: String,
    /// Artist name, if known.
    pub artist: Option<String>,
    /// Album name, if known.
    pub album: Option<String>,
    /// Track duration in milliseconds, if known.
    pub duration_ms: Option<u64>,
    /// Source provider name (e.g. `"audius"`, `"jamendo"`, `"archive"`, `"local"`).
    pub source: String,
    /// The catalog-provided license, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<TrackLicense>,
}

/// License and source page for a catalog track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackLicense {
    pub name: String,
    pub url: String,
    pub track_url: String,
}
/// Resolved playable stream specification returned by [`SourceProvider::resolve`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSpec {
    /// Source provider name (e.g. `"audius"`, `"jamendo"`, `"archive"`, `"local"`).
    pub source: String,
    /// Playable URL (`http://`, `https://`, or `file://`).
    pub url: String,
    /// Optional HTTP headers required when requesting the stream.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// In-memory authentication for a configured server. Excluded from serialized stream specs.
    #[serde(skip)]
    pub server_auth: Option<ServerStreamAuth>,
    /// Optional stream expiration timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<SystemTime>,
    /// Optional MIME content type (e.g. `"audio/mpeg"`, `"audio/wav"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Optional fallback metadata discovered during resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<TrackMetadata>,
    /// Optional fallback duration in milliseconds discovered during resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Credentials for one resolved stream, restricted to its configured server origin.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerStreamAuth {
    origin: url::Origin,
    query: Vec<(&'static str, String)>,
    authorization: Option<reqwest::header::HeaderValue>,
}

impl std::fmt::Debug for ServerStreamAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerStreamAuth").finish_non_exhaustive()
    }
}

impl ServerStreamAuth {
    #[cfg(feature = "source-subsonic")]
    fn for_query(url: &Url, query: Vec<(&'static str, String)>) -> Self {
        Self {
            origin: url.origin(),
            query,
            authorization: None,
        }
    }

    #[cfg(feature = "source-jellyfin")]
    fn for_authorization(url: &Url, authorization: reqwest::header::HeaderValue) -> Self {
        Self {
            origin: url.origin(),
            query: Vec::new(),
            authorization: Some(authorization),
        }
    }

    pub fn apply(&self, url: &mut Url) -> Result<(), CoreError> {
        if url.origin() != self.origin {
            return Err(CoreError::InvalidTarget(
                "authenticated stream origin does not match its server".to_string(),
            ));
        }
        if !self.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&self.query);
        }
        Ok(())
    }

    pub fn authorization(&self) -> Option<&reqwest::header::HeaderValue> {
        self.authorization.as_ref()
    }
}

/// Playlist exposed by a configured server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistRef {
    pub id: String,
    pub name: String,
    pub track_count: Option<usize>,
}

/// Image returned from a server without exposing its authenticated URL.
pub struct CoverArt {
    pub content_type: String,
    pub data: Vec<u8>,
}

/// Runtime availability entry for a registered source provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInfo {
    /// Source identifier (e.g. `"local"`, `"audius"`, `"jamendo"`, `"archive"`).
    pub name: String,
    /// Whether the source is currently enabled.
    pub enabled: bool,
    /// Human-readable reason when `enabled` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What a search found, when part of the places it asks may not have answered.
#[derive(Debug, Default)]
pub struct Partial {
    pub tracks: Vec<TrackRef>,
    /// How many of the places asked (a show's feed, say) failed or didn't answer in time.
    pub missed: usize,
}

/// Async source provider trait for searching tracks and resolving playable streams.
#[async_trait]
pub trait SourceProvider: Send + Sync {
    /// Identifier of this source provider (e.g. `"local"`, `"audius"`).
    fn name(&self) -> &str;

    /// Returns `true` when this source is enabled at runtime.
    fn is_enabled(&self) -> bool {
        self.disabled_reason().is_none()
    }

    /// Returns the reason this source is disabled, or `None` if enabled.
    fn disabled_reason(&self) -> Option<String> {
        None
    }

    /// Returns a notice once when a client first plays from this provider.
    fn take_first_use_notice(&self) -> Option<&'static str> {
        None
    }

    /// Returns `true` if this provider handles the given track ID or target string.
    fn supports(&self, target: &str) -> bool {
        target
            .split_once(':')
            .is_some_and(|(prefix, rest)| prefix == self.name() && !rest.is_empty())
    }

    /// Searches this source for tracks matching `query`, returning up to `limit` hits.
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError>;

    /// Like [`search`](Self::search), also saying how many of the places it asked had
    /// nothing to give. A source that asks only one place has the default: none.
    async fn search_partial(&self, query: &str, limit: usize) -> Result<Partial, CoreError> {
        Ok(Partial {
            tracks: self.search(query, limit).await?,
            missed: 0,
        })
    }

    /// Resolves a track ID (or target) into a [`StreamSpec`].
    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError>;

    /// Loads the cover image for one track.
    async fn cover_art(&self, _track_id: &str) -> Result<CoverArt, CoreError> {
        Err(CoreError::InvalidTarget(format!(
            "source '{}' does not provide cover art",
            self.name()
        )))
    }

    /// Lists the server's available playlists.
    async fn playlists(&self) -> Result<Vec<PlaylistRef>, CoreError> {
        Err(CoreError::InvalidTarget(format!(
            "source '{}' does not provide playlists",
            self.name()
        )))
    }

    /// Lists tracks in one server playlist, preserving server order.
    async fn playlist_tracks(
        &self,
        _playlist_id: &str,
        _offset: usize,
        _limit: usize,
    ) -> Result<Vec<TrackRef>, CoreError> {
        Err(CoreError::InvalidTarget(format!(
            "source '{}' does not provide playlists",
            self.name()
        )))
    }
}

/// Runtime configuration for Audius provider.
#[cfg(feature = "source-audius")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudiusConfig {
    /// Runtime enable toggle (default `true`).
    pub enabled: bool,
    /// Optional explicit Audius discovery node base URL (skips host discovery when set).
    pub base_url: Option<String>,
    /// Host discovery endpoint URL (defaults to `"https://api.audius.co"`).
    pub discovery_url: String,
    /// Application identifier passed as `app_name` query parameter (defaults to `"riff"`).
    pub app_name: String,
}

#[cfg(feature = "source-audius")]
impl Default for AudiusConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: None,
            discovery_url: "https://api.audius.co".to_string(),
            app_name: "riff".to_string(),
        }
    }
}

/// Runtime configuration for Jamendo provider.
#[cfg(feature = "source-jamendo")]
#[derive(Clone, Serialize, Deserialize)]
pub struct JamendoConfig {
    /// Runtime enable toggle (default `true`).
    pub enabled: bool,
    /// User-supplied Jamendo API `client_id` (never bundled).
    pub client_id: Option<String>,
    /// Base URL for Jamendo API (defaults to `"https://api.jamendo.com"`).
    pub base_url: String,
    /// Preferred `audioformat` query parameter (defaults to `"mp32"`).
    pub audio_format: String,
}

#[cfg(feature = "source-jamendo")]
impl fmt::Debug for JamendoConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JamendoConfig")
            .field("enabled", &self.enabled)
            .field("client_id", &self.client_id.as_ref().map(|_| "[REDACTED]"))
            .field("base_url", &self.base_url)
            .field("audio_format", &self.audio_format)
            .finish()
    }
}

#[cfg(feature = "source-jamendo")]
impl Default for JamendoConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            client_id: None,
            base_url: "https://api.jamendo.com".to_string(),
            audio_format: "mp32".to_string(),
        }
    }
}

#[cfg(feature = "source-jamendo")]
impl JamendoConfig {
    /// Loads [`JamendoConfig`] reading `RIFF_JAMENDO_CLIENT_ID` from the process environment.
    pub fn from_env() -> Self {
        Self::from_env_lookup(|key| std::env::var(key).ok())
    }

    /// Loads [`JamendoConfig`] using a custom environment variable lookup (useful in tests).
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let client_id = lookup("RIFF_JAMENDO_CLIENT_ID")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Self {
            client_id,
            ..Self::default()
        }
    }
}

/// Runtime configuration for Internet Archive provider.
#[cfg(feature = "source-archive")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveConfig {
    /// Runtime enable toggle (default `true`).
    pub enabled: bool,
    /// Base URL for Internet Archive (defaults to `"https://archive.org"`).
    pub base_url: String,
}

#[cfg(feature = "source-archive")]
impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "https://archive.org".to_string(),
        }
    }
}

/// Top-level runtime configuration for all compiled-in source providers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourcesConfig {
    /// Database storing indexed local music. The default index is in memory.
    #[serde(default)]
    pub local_database: Option<PathBuf>,
    #[cfg(feature = "source-audius")]
    pub audius: AudiusConfig,
    #[cfg(feature = "source-jamendo")]
    pub jamendo: JamendoConfig,
    #[cfg(feature = "source-archive")]
    pub archive: ArchiveConfig,
    /// Configuration for providers that use the external yt-dlp executable.
    #[cfg(feature = "source-ytdlp")]
    #[serde(default)]
    pub ytdlp: YtDlpConfig,
    /// Local configuration for personal music servers. Never serialized.
    #[cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]
    #[serde(default, skip_serializing)]
    pub servers: ServerConfig,
    #[cfg(feature = "source-radio")]
    #[serde(default)]
    pub radio: radio::RadioConfig,
    #[cfg(feature = "source-podcast")]
    #[serde(default)]
    pub podcast: podcast::PodcastConfig,
    #[cfg(feature = "source-ccmixter")]
    #[serde(default)]
    pub ccmixter: ccmixter::CcMixterConfig,
    /// Timeout applied to provider HTTP requests and extractor runs.
    pub request_timeout: Duration,
    /// Loopback, private or link-local addresses (with port) that streams, and the feed or node
    /// URLs a catalog hands out, may still reach. Empty everywhere except tests that serve from a
    /// local fake; never read from a file.
    #[serde(skip)]
    pub allowed_stream_addrs: Vec<std::net::SocketAddr>,
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            local_database: None,
            #[cfg(feature = "source-audius")]
            audius: AudiusConfig::default(),
            #[cfg(feature = "source-jamendo")]
            jamendo: JamendoConfig::default(),
            #[cfg(feature = "source-archive")]
            archive: ArchiveConfig::default(),
            #[cfg(feature = "source-ytdlp")]
            ytdlp: YtDlpConfig::default(),
            #[cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]
            servers: ServerConfig::default(),
            #[cfg(feature = "source-radio")]
            radio: radio::RadioConfig::default(),
            #[cfg(feature = "source-podcast")]
            podcast: podcast::PodcastConfig::default(),
            #[cfg(feature = "source-ccmixter")]
            ccmixter: ccmixter::CcMixterConfig::default(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            allowed_stream_addrs: Vec::new(),
        }
    }
}

impl SourcesConfig {
    /// Builds [`SourcesConfig`] with defaults and environment overrides for compiled providers.
    pub fn from_env() -> Self {
        Self {
            #[cfg(feature = "source-jamendo")]
            jamendo: JamendoConfig::from_env(),
            #[cfg(feature = "source-ytdlp")]
            ytdlp: YtDlpConfig::from_env(),
            #[cfg(feature = "source-radio")]
            radio: radio::RadioConfig::from_env(),
            #[cfg(feature = "source-podcast")]
            podcast: podcast::PodcastConfig::from_env(),
            #[cfg(feature = "source-ccmixter")]
            ccmixter: ccmixter::CcMixterConfig::from_env(),
            ..Self::default()
        }
    }
}

/// Registry coordinating multiple [`SourceProvider`] implementations.
pub struct SourceRegistry {
    providers: Vec<Arc<dyn SourceProvider>>,
    local_index: Option<Arc<local_index::IndexedLocalSource>>,
}

impl Default for SourceRegistry {
    fn default() -> Self {
        Self::with_providers(vec![Arc::new(LocalSource::new())])
    }
}

impl SourceRegistry {
    /// Builds a [`SourceRegistry`] from [`SourcesConfig`], including [`LocalSource`] and all compiled-in providers.
    pub fn from_config(config: &SourcesConfig) -> Result<Self, CoreError> {
        let client = build_http_client(config.request_timeout)?;
        let local_index = Arc::new(local_index::IndexedLocalSource::open(
            config.local_database.as_deref(),
        )?);
        #[allow(unused_mut)]
        let mut providers: Vec<Arc<dyn SourceProvider>> = vec![local_index.clone()];

        #[cfg(feature = "source-audius")]
        providers.push(Arc::new(
            AudiusSource::with_client(config.audius.clone(), client.clone())
                .allowing(config.allowed_stream_addrs.clone()),
        ));

        #[cfg(feature = "source-jamendo")]
        providers.push(Arc::new(JamendoSource::with_client(
            config.jamendo.clone(),
            client.clone(),
        )));

        #[cfg(feature = "source-archive")]
        providers.push(Arc::new(ArchiveSource::with_client(
            config.archive.clone(),
            client.clone(),
        )));

        #[cfg(feature = "source-ytdlp")]
        providers.extend(ytdlp::providers(&config.ytdlp, config.request_timeout));

        #[cfg(feature = "source-subsonic")]
        providers.push(Arc::new(subsonic::SubsonicSource::new(
            config.servers.subsonic.as_ref(),
            config.request_timeout,
        )));

        #[cfg(feature = "source-jellyfin")]
        providers.push(Arc::new(jellyfin::JellyfinSource::new(
            config.servers.jellyfin.as_ref(),
            config.request_timeout,
        )));

        #[cfg(feature = "source-ccmixter")]
        providers.push(Arc::new(ccmixter::CcMixterSource::new(
            &config.ccmixter,
            config.request_timeout,
        )?));

        #[cfg(feature = "source-podcast")]
        providers.push(Arc::new(podcast::PodcastSource::new(
            &config.podcast,
            client.clone(),
            config.allowed_stream_addrs.clone(),
        )));
        let _ = client;
        #[cfg(feature = "source-radio")]
        providers.push(Arc::new(radio::RadioSource::new(
            &config.radio,
            config.request_timeout,
        )?));
        Ok(Self {
            providers,
            local_index: Some(local_index),
        })
    }

    /// Creates a [`SourceRegistry`] with an explicit list of providers.
    pub fn with_providers(providers: Vec<Arc<dyn SourceProvider>>) -> Self {
        Self {
            providers,
            local_index: None,
        }
    }

    /// Replaces the indexed tracks for a directory with a fresh recursive scan.
    pub async fn scan_local(&self, root: &Path) -> Result<usize, CoreError> {
        let index = self
            .local_index
            .as_ref()
            .ok_or_else(|| CoreError::SourceDisabled {
                provider: "local".into(),
                reason: "the local index has not been configured".into(),
            })?;
        index.scan(root).await
    }

    /// Lists indexed local tracks in a stable artist/album/title order with the matching total.
    pub async fn list_local(
        &self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<TrackRef>, usize), CoreError> {
        let index = self
            .local_index
            .as_ref()
            .ok_or_else(|| CoreError::SourceDisabled {
                provider: "local".into(),
                reason: "the local index has not been configured".into(),
            })?;
        let (mut tracks, total) = index.list(query, offset, limit).await?;
        // `total` counts what can be returned: tracks left out for an unsafe id are not in it.
        let dropped = clean_tracks(&mut tracks);
        Ok((tracks, total.saturating_sub(dropped)))
    }

    /// Lists all registered sources and their runtime enabled status.
    pub fn sources(&self) -> Vec<SourceInfo> {
        self.providers
            .iter()
            .map(|provider| {
                let reason = provider.disabled_reason();
                SourceInfo {
                    name: provider.name().to_string(),
                    enabled: reason.is_none(),
                    reason,
                }
            })
            .collect()
    }

    /// Finds a provider by exact name.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn SourceProvider>> {
        self.providers.iter().find(|p| p.name() == name)
    }

    /// Resolves a recognized provider's web page. Other URIs use the normal playback path.
    pub async fn resolve_webpage(&self, uri: &str) -> Option<Result<StreamSpec, CoreError>> {
        let url = Url::parse(uri.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }

        let name = named_link_source(&url)?;
        Some(match self.enabled_provider(name) {
            Ok(provider) => provider.resolve(url.as_str()).await,
            Err(err) => Err(err),
        })
    }

    /// Resolves a supported site link, giving named providers precedence over generic extraction.
    pub async fn resolve_link(&self, uri: &str) -> Result<StreamSpec, CoreError> {
        if let Some(resolved) = self.resolve_webpage(uri).await {
            return resolved;
        }
        self.enabled_provider(YTDLP_LINK_SOURCE)?
            .resolve(uri.trim())
            .await
    }

    /// Returns a provider or explains why it cannot be used.
    pub fn enabled_provider(&self, name: &str) -> Result<&dyn SourceProvider, CoreError> {
        let provider = self.get(name).ok_or_else(|| match name {
            BANDCAMP_SOURCE | YOUTUBE_MUSIC_SOURCE | SOUNDCLOUD_SOURCE | YTDLP_LINK_SOURCE
            | SUBSONIC_SOURCE | JELLYFIN_SOURCE | "ccmixter" => CoreError::SourceDisabled {
                provider: name.to_string(),
                reason: "provider is unavailable in this build or registry".to_string(),
            },
            "mixcloud" => CoreError::SourceDisabled {
                provider: name.into(),
                reason: "Mixcloud's public API does not provide audio streams".into(),
            },
            "free-music-archive" | "fma" => CoreError::SourceDisabled {
                provider: name.into(),
                reason: "Free Music Archive retired its developer API".into(),
            },
            "musopen" => CoreError::SourceDisabled {
                provider: name.into(),
                reason: "no supported track-level public API is configured for Musopen".into(),
            },
            _ => CoreError::UnknownSource(name.to_string()),
        })?;
        ensure_enabled(provider.as_ref())?;
        Ok(provider.as_ref())
    }

    /// Loads a track's cover art through its configured provider.
    pub async fn cover_art(&self, track_id: &str) -> Result<CoverArt, CoreError> {
        if track_id.starts_with("file://") || track_id.starts_with('/') {
            return self.enabled_provider("local")?.cover_art(track_id).await;
        }
        self.provider_for_id(track_id)?.cover_art(track_id).await
    }

    /// Lists available playlists from a named provider.
    pub async fn playlists(&self, source: &str) -> Result<Vec<PlaylistRef>, CoreError> {
        let mut playlists = self.enabled_provider(source)?.playlists().await?;
        playlists.retain_mut(|playlist| {
            playlist.name = crate::text::clean_text(&playlist.name);
            crate::text::is_valid_id(&playlist.id)
        });
        Ok(playlists)
    }

    /// Pages through a provider playlist in server order.
    pub async fn playlist_tracks(
        &self,
        playlist_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<TrackRef>, CoreError> {
        let mut tracks = self
            .provider_for_id(playlist_id)?
            .playlist_tracks(playlist_id, offset, limit)
            .await?;
        clean_tracks(&mut tracks);
        Ok(tracks)
    }

    fn provider_for_id(&self, id: &str) -> Result<&dyn SourceProvider, CoreError> {
        let (source, _) = id
            .split_once(':')
            .filter(|(source, value)| !source.is_empty() && !value.is_empty())
            .ok_or_else(|| {
                CoreError::InvalidTarget("expected a provider-prefixed ID".to_string())
            })?;
        self.enabled_provider(source)
    }

    /// Searches enabled sources (or a single named source) and returns ranked results.
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        source: Option<&str>,
    ) -> Result<Vec<TrackRef>, CoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidTarget(
                "search query cannot be empty".to_string(),
            ));
        }

        if limit == 0 {
            return Ok(Vec::new());
        }

        if let Some(source_name) = source {
            let provider = self.enabled_provider(source_name)?;
            let mut hits = provider.search(trimmed, limit).await?;
            clean_tracks(&mut hits);
            rank_tracks(trimmed, &mut hits);
            hits.truncate(limit);
            return Ok(hits);
        }

        let enabled: Vec<&Arc<dyn SourceProvider>> =
            self.providers.iter().filter(|p| p.is_enabled()).collect();

        let mut all_hits = Vec::new();
        let mut first_err: Option<CoreError> = None;
        let mut any_ok = false;

        let mut set = tokio::task::JoinSet::new();
        for provider in enabled {
            let provider = Arc::clone(provider);
            let q = trimmed.to_string();
            set.spawn(async move { provider.search(&q, limit).await });
        }

        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(mut hits)) => {
                    any_ok = true;
                    all_hits.append(&mut hits);
                }
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(join_err) => {
                    if first_err.is_none() {
                        first_err = Some(CoreError::Network(format!(
                            "search task failed: {join_err}"
                        )));
                    }
                }
            }
        }

        if !any_ok {
            if let Some(err) = first_err {
                return Err(err);
            }
        }

        clean_tracks(&mut all_hits);
        rank_tracks(trimmed, &mut all_hits);
        all_hits.truncate(limit);
        Ok(all_hits)
    }

    /// Resolves a `track_id` (e.g. `"audius:123"`) through the matching source provider.
    pub async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        let trimmed = track_id.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidTarget("empty track_id".to_string()));
        }

        if trimmed.starts_with("file://")
            || trimmed.starts_with('/')
            || trimmed.starts_with("local:file://")
        {
            let local = self
                .get("local")
                .ok_or_else(|| CoreError::UnknownSource("local".to_string()))?;
            ensure_enabled(local.as_ref())?;
            return local.resolve(trimmed).await;
        }

        let (prefix, rest) = trimmed.split_once(':').ok_or_else(|| {
            CoreError::InvalidTarget(format!("track_id must include a source prefix: {trimmed}"))
        })?;
        if prefix.is_empty() || rest.is_empty() || trimmed.contains("://") {
            return Err(CoreError::InvalidTarget(format!(
                "invalid track_id format: {trimmed}"
            )));
        }

        self.enabled_provider(prefix)?.resolve(trimmed).await
    }
}

fn named_link_source(url: &Url) -> Option<&'static str> {
    let host = url.domain()?.trim_end_matches('.');
    let under = |domain| {
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|left| left.ends_with('.'))
    };
    if under("youtube.com") || under("youtube-nocookie.com") || under("youtu.be") {
        Some(YOUTUBE_MUSIC_SOURCE)
    } else if under("soundcloud.com") || under("snd.sc") {
        Some(SOUNDCLOUD_SOURCE)
    } else if under("bandcamp.com") {
        Some(BANDCAMP_SOURCE)
    } else {
        None
    }
}

/// Ensures a provider is enabled, returning [`CoreError::SourceDisabled`] without network calls.
pub fn ensure_enabled(provider: &dyn SourceProvider) -> Result<(), CoreError> {
    if let Some(reason) = provider.disabled_reason() {
        return Err(CoreError::SourceDisabled {
            provider: provider.name().to_string(),
            reason,
        });
    }
    Ok(())
}

/// Builds a shared [`reqwest::Client`] with riff's User-Agent and timeout.
pub fn build_http_client(timeout: Duration) -> Result<reqwest::Client, CoreError> {
    crate::netrule::guard(
        reqwest::Client::builder()
            .user_agent("riff/0.1")
            .connect_timeout(timeout)
            .timeout(timeout),
        Vec::new(),
    )
    .build()
    .map_err(|err| CoreError::Network(format!("failed to build HTTP client: {err}")))
}

/// Largest JSON body read from a catalog; `read_json` stops at the first byte over the limit.
pub(crate) const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;

/// Reads a JSON response body of at most `limit` bytes. A longer body (by its declared length, or
/// as it streams in) is refused without reading the rest.
pub(crate) async fn read_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<T, String> {
    let too_large = || format!("the response is larger than {} MiB", limit / (1024 * 1024));
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| err.without_url().to_string())?
    {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|err| err.to_string())
}

/// Cleans every track from outside and drops the ones whose id is not safe to pass on.
/// Returns how many were dropped.
pub(crate) fn clean_tracks(tracks: &mut Vec<TrackRef>) -> usize {
    let before = tracks.len();
    tracks.retain_mut(|track| {
        let keep = crate::text::is_valid_id(&track.id);
        if keep {
            clean_track(track);
        }
        keep
    });
    before - tracks.len()
}

/// Makes the text of a track from outside safe to show: see [`crate::text::clean_text`].
fn clean_track(track: &mut TrackRef) {
    track.title = crate::text::clean_text(&track.title);
    if let Some(license) = &mut track.license {
        license.name = crate::text::clean_text(&license.name);
        license.url = crate::text::clean_text(&license.url);
        license.track_url = crate::text::clean_text(&license.track_url);
    }
    // Text that cleans to nothing is absent, not an empty string.
    for field in [&mut track.artist, &mut track.album] {
        if let Some(text) = field {
            let cleaned = crate::text::clean_text(text);
            *field = (!cleaned.is_empty()).then_some(cleaned);
        }
    }
}

/// Parses and validates a `<source>:<id>` identifier, returning the raw `<id>`.
#[cfg(any(
    feature = "source-audius",
    feature = "source-jamendo",
    feature = "source-archive"
))]
pub(crate) fn parse_prefixed_id<'a>(
    expected_source: &str,
    track_id: &'a str,
    allow_slash: bool,
) -> Result<&'a str, CoreError> {
    let raw = track_id
        .strip_prefix(expected_source)
        .and_then(|s| s.strip_prefix(':'))
        .ok_or_else(|| {
            CoreError::InvalidTarget(format!(
                "expected '{expected_source}:<id>' track_id, got: {track_id}"
            ))
        })?;

    if raw.is_empty()
        || raw.contains('?')
        || raw.contains('#')
        || raw.contains('\\')
        || raw.contains("..")
        || (!allow_slash && raw.contains('/'))
    {
        return Err(CoreError::InvalidTarget(format!(
            "invalid {expected_source} track id: {track_id}"
        )));
    }

    Ok(raw)
}

/// Parses a base URL and trims trailing slashes.
#[cfg(any(
    feature = "source-audius",
    feature = "source-jamendo",
    feature = "source-archive"
))]
pub(crate) fn parse_base_url(raw: &str, context: &str) -> Result<Url, CoreError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = Url::parse(trimmed)
        .map_err(|err| CoreError::InvalidTarget(format!("invalid {context} URL '{raw}': {err}")))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(CoreError::InvalidTarget(format!(
            "unsupported {context} URL scheme '{other}'"
        ))),
    }
}

/// Checks an HTTP response status, mapping 404 to [`CoreError::NotFound`].
#[cfg(any(
    feature = "source-audius",
    feature = "source-jamendo",
    feature = "source-archive"
))]
pub(crate) fn check_http_status(
    resp: reqwest::Response,
    target_label: &str,
) -> Result<reqwest::Response, CoreError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(CoreError::NotFound(target_label.to_string()));
    }
    Err(CoreError::Network(format!(
        "HTTP {status} from upstream ({target_label})"
    )))
}

/// Ranks search results against `query` in place (higher relevance first, stable tie-break).
pub fn rank_tracks(query: &str, tracks: &mut [TrackRef]) {
    let query_lower = query.trim().to_lowercase();
    let tokens: Vec<&str> = query_lower
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .collect();

    tracks.sort_by(|a, b| {
        let sa = score_track(&query_lower, &tokens, a);
        let sb = score_track(&query_lower, &tokens, b);
        sb.cmp(&sa)
    });
}

fn score_track(query_lower: &str, tokens: &[&str], track: &TrackRef) -> i64 {
    let title = track.title.to_lowercase();
    let artist = track.artist.as_deref().unwrap_or("").to_lowercase();
    let album = track.album.as_deref().unwrap_or("").to_lowercase();

    let mut score: i64 = 0;

    if title == query_lower {
        score += 120;
    } else if title.starts_with(query_lower) {
        score += 90;
    } else if title.contains(query_lower) {
        score += 65;
    }

    if !artist.is_empty() {
        if artist == query_lower {
            score += 80;
        } else if artist.starts_with(query_lower) {
            score += 55;
        } else if artist.contains(query_lower) {
            score += 40;
        }
    }

    if !album.is_empty() && album.contains(query_lower) {
        score += 20;
    }

    for token in tokens {
        if title.contains(token) {
            score += 15;
        }
        if artist.contains(token) {
            score += 10;
        }
        if album.contains(token) {
            score += 5;
        }
    }

    if track.duration_ms.is_some() {
        score += 1;
    }

    score
}

/// Guesses MIME audio content-type from a file extension or filename.
pub(crate) fn guess_audio_mime(name_or_ext: &str) -> Option<&'static str> {
    let ext = name_or_ext
        .rsplit('.')
        .next()
        .unwrap_or(name_or_ext)
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "ogg" | "oga" => Some("audio/ogg"),
        "m4a" | "mp4" => Some("audio/mp4"),
        "aac" => Some("audio/aac"),
        "opus" => Some("audio/opus"),
        _ => None,
    }
}

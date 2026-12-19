use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::Response;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use url::Url;

use super::server::{
    image_content_type, prefixed_id, JellyfinConfig, ServerClient, MAX_IMAGE_BYTES, MAX_JSON_BYTES,
};
use super::{
    guess_audio_mime, CoverArt, PlaylistRef, ServerStreamAuth, SourceProvider, StreamSpec,
    TrackRef, JELLYFIN_SOURCE,
};
use crate::audio::TrackMetadata;
use crate::CoreError;

pub(super) struct JellyfinSource {
    connection: Result<Connection, &'static str>,
}

struct Connection {
    server: ServerClient,
    authorization: HeaderValue,
    user_id: Option<String>,
}

impl JellyfinSource {
    pub(super) fn new(config: Option<&JellyfinConfig>, timeout: Duration) -> Self {
        let connection = config.ok_or("configure a Jellyfin server in RIFF_SERVER_CONFIG").and_then(|config| {
            if !config.enabled {
                return Err("disabled by configuration");
            }
            let token = config.token.trim();
            if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\' | b',')) {
                return Err("configure a valid Jellyfin token");
            }
            let mut authorization = HeaderValue::from_str(&format!(
                r#"MediaBrowser Client="riff", Device="riff daemon", DeviceId="riff", Version="0.1", Token="{token}""#
            )).map_err(|_| "configure a valid Jellyfin token")?;
            authorization.set_sensitive(true);
            let user_id = config.user_id.as_deref().map(|id| {
                normalize_id(id.trim()).ok_or("configure a valid Jellyfin user ID")
            }).transpose()?;
            Ok(Connection {
                server: ServerClient::new(JELLYFIN_SOURCE, &config.url, timeout)?,
                authorization,
                user_id,
            })
        });
        Self { connection }
    }

    fn connection(&self) -> Result<&Connection, CoreError> {
        self.connection
            .as_ref()
            .map_err(|reason| CoreError::SourceDisabled {
                provider: JELLYFIN_SOURCE.to_string(),
                reason: (*reason).to_string(),
            })
    }
}

#[async_trait]
impl SourceProvider for JellyfinSource {
    fn name(&self) -> &str {
        JELLYFIN_SOURCE
    }

    fn disabled_reason(&self) -> Option<String> {
        self.connection
            .as_ref()
            .err()
            .map(|reason| (*reason).to_string())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        let connection = self.connection()?;
        let limit = limit.min(100);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let result: Items = connection
            .json(
                &["Items"],
                &[
                    ("SearchTerm", query),
                    ("IncludeItemTypes", "Audio"),
                    ("Recursive", "true"),
                    ("Limit", &limit.to_string()),
                    ("EnableTotalRecordCount", "false"),
                ],
            )
            .await?;
        Ok(result
            .items
            .into_iter()
            .filter_map(Item::into_track)
            .take(limit)
            .collect())
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        let connection = self.connection()?;
        let id = item_id(track_id)?;
        let item = connection.item(&id).await?;
        let content_type = item
            .container
            .as_deref()
            .and_then(guess_audio_mime)
            .map(str::to_string);
        let track = item.into_track().ok_or_else(|| {
            CoreError::InvalidTarget("Jellyfin item is not an audio track".to_string())
        })?;
        let mut url = connection.server.endpoint(&["Audio", &id, "stream"])?;
        url.query_pairs_mut().append_pair("Static", "true");
        let auth = ServerStreamAuth::for_authorization(&url, connection.authorization.clone());
        Ok(StreamSpec {
            source: self.name().to_string(),
            url: url.into(),
            headers: BTreeMap::new(),
            server_auth: Some(auth),
            expiry: None,
            content_type,
            metadata: Some(TrackMetadata {
                title: Some(track.title),
                artist: track.artist,
                album: track.album,
            }),
            duration_ms: track.duration_ms,
        })
    }

    async fn cover_art(&self, track_id: &str) -> Result<CoverArt, CoreError> {
        let connection = self.connection()?;
        let id = item_id(track_id)?;
        let track = connection.item(&id).await?;
        if !track.is_audio() {
            return Err(CoreError::InvalidTarget(
                "Jellyfin item is not an audio track".to_string(),
            ));
        }
        match connection.cover(&id).await {
            Err(CoreError::NotFound(_)) => {
                let album_id = track
                    .album_id
                    .as_deref()
                    .and_then(normalize_id)
                    .filter(|album| album != &id)
                    .ok_or_else(|| CoreError::NotFound("Jellyfin cover art".to_string()))?;
                connection.cover(&album_id).await
            }
            result => result,
        }
    }

    async fn playlists(&self) -> Result<Vec<PlaylistRef>, CoreError> {
        let result: Items = self
            .connection()?
            .json(
                &["Items"],
                &[
                    ("IncludeItemTypes", "Playlist"),
                    ("Recursive", "true"),
                    ("Fields", "ChildCount"),
                ],
            )
            .await?;
        Ok(result
            .items
            .into_iter()
            .filter_map(|item| {
                Some(PlaylistRef {
                    id: format!("{JELLYFIN_SOURCE}:{}", normalize_id(&item.id)?),
                    name: item.name,
                    track_count: item.child_count,
                })
            })
            .collect())
    }

    async fn playlist_tracks(
        &self,
        playlist_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<TrackRef>, CoreError> {
        let connection = self.connection()?;
        let id = item_id(playlist_id)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let offset = i32::try_from(offset)
            .map_err(|_| CoreError::InvalidTarget("playlist offset is too large".to_string()))?;
        let limit = limit.min(100);
        let result: Items = connection
            .json(
                &["Playlists", &id, "Items"],
                &[
                    ("StartIndex", &offset.to_string()),
                    ("Limit", &limit.to_string()),
                ],
            )
            .await?;
        Ok(result
            .items
            .into_iter()
            .filter_map(Item::into_track)
            .take(limit)
            .collect())
    }
}

impl Connection {
    async fn get(&self, segments: &[&str], params: &[(&str, &str)]) -> Result<Response, CoreError> {
        let mut url: Url = self.server.endpoint(segments)?;
        if let Some(id) = &self.user_id {
            url.query_pairs_mut().append_pair("UserId", id);
        }
        if !params.is_empty() {
            url.query_pairs_mut().extend_pairs(params);
        }
        self.server
            .send(
                self.server
                    .get(url)
                    .header(AUTHORIZATION, self.authorization.clone()),
            )
            .await
    }

    async fn json<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        params: &[(&str, &str)],
    ) -> Result<T, CoreError> {
        let response = self.get(segments, params).await?;
        let bytes = self.server.read(response, MAX_JSON_BYTES).await?;
        self.server.json(&bytes)
    }

    async fn item(&self, id: &str) -> Result<Item, CoreError> {
        self.json(&["Items", id], &[]).await
    }

    async fn cover(&self, id: &str) -> Result<CoverArt, CoreError> {
        let response = self
            .get(&["Items", id, "Images", "Primary"], &[("MaxWidth", "512")])
            .await?;
        let content_type = image_content_type(&response)
            .ok_or_else(|| self.server.error("server returned no readable cover image"))?;
        let data = self.server.read(response, MAX_IMAGE_BYTES).await?;
        if data.is_empty() {
            return Err(self.server.error("server returned an empty cover image"));
        }
        Ok(CoverArt { content_type, data })
    }
}

fn item_id(target: &str) -> Result<String, CoreError> {
    normalize_id(prefixed_id(JELLYFIN_SOURCE, target)?)
        .ok_or_else(|| CoreError::InvalidTarget("expected a Jellyfin item UUID".to_string()))
}

fn normalize_id(id: &str) -> Option<String> {
    let id = match id.len() {
        32 => id.to_string(),
        36 if [8, 13, 18, 23]
            .iter()
            .all(|index| id.as_bytes()[*index] == b'-') =>
        {
            id.replace('-', "")
        }
        _ => return None,
    };
    (id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| id.to_ascii_lowercase())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Items {
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    id: String,
    name: String,
    #[serde(rename = "Type")]
    kind: Option<String>,
    media_type: Option<String>,
    artists: Option<Vec<String>>,
    album: Option<String>,
    album_id: Option<String>,
    container: Option<String>,
    run_time_ticks: Option<u64>,
    child_count: Option<usize>,
}

impl Item {
    fn is_audio(&self) -> bool {
        self.media_type.as_deref() == Some("Audio")
            || matches!(self.kind.as_deref(), Some("Audio" | "AudioBook"))
    }

    fn into_track(self) -> Option<TrackRef> {
        if !self.is_audio() {
            return None;
        }
        Some(TrackRef {
            id: format!("{JELLYFIN_SOURCE}:{}", normalize_id(&self.id)?),
            source: JELLYFIN_SOURCE.to_string(),
            title: self.name,
            artist: self
                .artists
                .filter(|artists| !artists.is_empty())
                .map(|artists| artists.join(", ")),
            album: self.album,
            license: None,
            duration_ms: self.run_time_ticks.map(|ticks| ticks / 10_000),
        })
    }
}

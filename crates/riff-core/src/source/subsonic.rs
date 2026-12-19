use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::RequestBuilder;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::server::{
    image_content_type, prefixed_id, ServerClient, SubsonicConfig, MAX_IMAGE_BYTES, MAX_JSON_BYTES,
};
use super::{
    guess_audio_mime, CoverArt, PlaylistRef, ServerStreamAuth, SourceProvider, StreamSpec,
    TrackRef, SUBSONIC_SOURCE,
};
use crate::audio::TrackMetadata;
use crate::CoreError;

pub(super) struct SubsonicSource {
    connection: Result<Connection, &'static str>,
}

struct Connection {
    server: ServerClient,
    username: String,
    password: String,
}

impl SubsonicSource {
    pub(super) fn new(config: Option<&SubsonicConfig>, timeout: Duration) -> Self {
        let connection = config
            .ok_or("configure a Subsonic server in RIFF_SERVER_CONFIG")
            .and_then(|config| {
                if !config.enabled {
                    return Err("disabled by configuration");
                }
                if config.username.trim().is_empty() || config.password.is_empty() {
                    return Err("configure a username and password");
                }
                Ok(Connection {
                    server: ServerClient::new(SUBSONIC_SOURCE, &config.url, timeout)?,
                    username: config.username.clone(),
                    password: config.password.clone(),
                })
            });
        Self { connection }
    }

    fn connection(&self) -> Result<&Connection, CoreError> {
        self.connection
            .as_ref()
            .map_err(|reason| CoreError::SourceDisabled {
                provider: SUBSONIC_SOURCE.to_string(),
                reason: (*reason).to_string(),
            })
    }
}

#[async_trait]
impl SourceProvider for SubsonicSource {
    fn name(&self) -> &str {
        SUBSONIC_SOURCE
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
        let result: SearchResult = connection
            .fetch(
                "search3.view",
                "searchResult3",
                &[
                    ("query", query),
                    ("artistCount", "0"),
                    ("albumCount", "0"),
                    ("songCount", &limit.to_string()),
                ],
            )
            .await?
            .unwrap_or_default();
        Ok(result
            .songs
            .into_iter()
            .take(limit)
            .filter(|song| song.is_video != Some(true))
            .map(Song::into_track)
            .collect())
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        let connection = self.connection()?;
        let id = prefixed_id(self.name(), track_id)?;
        let song = connection.song(id).await?;
        let url = connection.endpoint("stream.view", &[("id", id), ("format", "raw")])?;
        let auth = connection.auth(&url)?;
        let content_type = song.content_type.clone().or_else(|| {
            song.suffix
                .as_deref()
                .and_then(guess_audio_mime)
                .map(str::to_string)
        });
        let track = song.into_track();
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
        let id = prefixed_id(self.name(), track_id)?;
        let art_id = connection
            .song(id)
            .await?
            .cover_art
            .ok_or_else(|| CoreError::NotFound("Subsonic cover art".to_string()))?;
        let request =
            connection.request("getCoverArt.view", &[("id", &art_id), ("size", "512")])?;
        let response = connection.server.send(request).await?;
        let content_type = image_content_type(&response);
        let bytes = connection.server.read(response, MAX_IMAGE_BYTES).await?;
        if let Some(content_type) = content_type.filter(|_| !bytes.is_empty()) {
            return Ok(CoverArt {
                content_type,
                data: bytes,
            });
        }
        connection.decode(&bytes)?;
        Err(connection
            .server
            .error("server returned no readable cover image"))
    }

    async fn playlists(&self) -> Result<Vec<PlaylistRef>, CoreError> {
        let result: Playlists = self
            .connection()?
            .fetch("getPlaylists.view", "playlists", &[])
            .await?
            .unwrap_or_default();
        Ok(result
            .playlist
            .into_iter()
            .map(|playlist| PlaylistRef {
                id: format!("{SUBSONIC_SOURCE}:{}", playlist.id),
                name: playlist.name,
                track_count: playlist.song_count,
            })
            .collect())
    }

    async fn playlist_tracks(
        &self,
        playlist_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<TrackRef>, CoreError> {
        let id = prefixed_id(self.name(), playlist_id)?;
        let result: Playlist = self
            .connection()?
            .fetch("getPlaylist.view", "playlist", &[("id", id)])
            .await?
            .ok_or_else(|| CoreError::NotFound("Subsonic playlist".to_string()))?;
        Ok(result
            .entry
            .into_iter()
            .skip(offset)
            .take(limit)
            .filter(|song| song.is_video != Some(true))
            .map(Song::into_track)
            .collect())
    }
}

impl Connection {
    fn endpoint(&self, method: &str, params: &[(&str, &str)]) -> Result<Url, CoreError> {
        let mut url = self.server.endpoint(&["rest", method])?;
        url.query_pairs_mut().extend_pairs(params);
        Ok(url)
    }

    fn auth(&self, url: &Url) -> Result<ServerStreamAuth, CoreError> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| {
            self.server
                .error("could not generate an authentication salt")
        })?;
        let salt = u128::from_ne_bytes(random);
        let salt = format!("{salt:032x}");
        let mut digest = md5::Context::new();
        digest.consume(self.password.as_bytes());
        digest.consume(salt.as_bytes());
        let token = format!("{:x}", digest.finalize());
        Ok(ServerStreamAuth::for_query(
            url,
            vec![
                ("u", self.username.clone()),
                ("t", token),
                ("s", salt),
                ("v", "1.16.1".to_string()),
                ("c", "riff".to_string()),
                ("f", "json".to_string()),
            ],
        ))
    }

    fn request(&self, method: &str, params: &[(&str, &str)]) -> Result<RequestBuilder, CoreError> {
        let mut url = self.endpoint(method, params)?;
        self.auth(&url)?.apply(&mut url)?;
        Ok(self.server.get(url))
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        method: &str,
        field: &str,
        params: &[(&str, &str)],
    ) -> Result<Option<T>, CoreError> {
        let response = self.server.send(self.request(method, params)?).await?;
        let body = self.server.read(response, MAX_JSON_BYTES).await?;
        let mut response = self.decode(&body)?;
        response
            .fields
            .remove(field)
            .map(|value| {
                serde_json::from_value(value)
                    .map_err(|_| self.server.error("server returned invalid media metadata"))
            })
            .transpose()
    }

    fn decode(&self, data: &[u8]) -> Result<SubsonicResponse, CoreError> {
        let envelope: Envelope = self.server.json(data)?;
        let response = envelope.response;
        if response.status == "ok" {
            return Ok(response);
        }
        match response.error.map(|error| error.code) {
            Some(40 | 41 | 42 | 43 | 44 | 50) => Err(self.server.auth_error()),
            Some(70) => Err(CoreError::NotFound("Subsonic item".to_string())),
            _ => Err(self.server.error("server rejected the request")),
        }
    }

    async fn song(&self, id: &str) -> Result<Song, CoreError> {
        let song: Song = self
            .fetch("getSong.view", "song", &[("id", id)])
            .await?
            .ok_or_else(|| CoreError::NotFound("Subsonic track".to_string()))?;
        if song.is_video == Some(true) {
            return Err(CoreError::InvalidTarget(
                "Subsonic item is not an audio track".to_string(),
            ));
        }
        Ok(song)
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "subsonic-response")]
    response: SubsonicResponse,
}

#[derive(Deserialize)]
struct SubsonicResponse {
    status: String,
    error: Option<SubsonicError>,
    #[serde(flatten)]
    fields: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct SubsonicError {
    code: u64,
}

#[derive(Default, Deserialize)]
struct SearchResult {
    #[serde(default, rename = "song")]
    songs: Vec<Song>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Song {
    id: String,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    duration: Option<u64>,
    cover_art: Option<String>,
    content_type: Option<String>,
    suffix: Option<String>,
    is_video: Option<bool>,
}

impl Song {
    fn into_track(self) -> TrackRef {
        TrackRef {
            id: format!("{SUBSONIC_SOURCE}:{}", self.id),
            source: SUBSONIC_SOURCE.to_string(),
            title: self.title,
            artist: self.artist,
            album: self.album,
            license: None,
            duration_ms: self
                .duration
                .and_then(|duration| duration.checked_mul(1000)),
        }
    }
}

#[derive(Default, Deserialize)]
struct Playlists {
    #[serde(default)]
    playlist: Vec<PlaylistEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistEntry {
    id: String,
    name: String,
    song_count: Option<usize>,
}

#[derive(Deserialize)]
struct Playlist {
    #[serde(default)]
    entry: Vec<Song>,
}

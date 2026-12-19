use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde::{Deserialize, Serialize};

use super::TrackMetadata;
use crate::CoreError;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListenMetadata {
    pub track_name: String,
    pub artist_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct HistoryListen {
    pub listened_at: u64,
    pub track_metadata: ListenMetadata,
}

/// A playback notification or a completed listen ready for submission.
#[derive(Debug)]
pub enum ListenEvent {
    PlayingNow(ListenMetadata),
    Listened(HistoryListen),
}

#[derive(Default)]
pub(super) struct ListenTracker {
    events: VecDeque<ListenEvent>,
    track: Option<MeasuredTrack>,
}

struct MeasuredTrack {
    listen: HistoryListen,
    threshold: Duration,
    elapsed: Duration,
    last_checked: Duration,
}

impl ListenTracker {
    pub(super) fn start(
        &mut self,
        now: Duration,
        metadata: &TrackMetadata,
        source: &str,
        duration_ms: Option<u64>,
    ) {
        self.track = None;
        if matches!(source, "radio" | "podcast") {
            return;
        }
        let (Some(title), Some(artist), Some(duration_ms)) = (
            metadata
                .title
                .as_ref()
                .filter(|name| !name.trim().is_empty()),
            metadata
                .artist
                .as_ref()
                .filter(|name| !name.trim().is_empty()),
            duration_ms.filter(|&duration| duration > 0),
        ) else {
            return;
        };
        let listened_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let metadata = ListenMetadata {
            track_name: title.clone(),
            artist_name: artist.clone(),
            release_name: metadata.album.clone(),
        };
        self.push(ListenEvent::PlayingNow(metadata.clone()));
        self.track = Some(MeasuredTrack {
            listen: HistoryListen {
                listened_at,
                track_metadata: metadata,
            },
            threshold: Duration::from_millis(duration_ms.div_ceil(2).min(240_000)),
            elapsed: Duration::ZERO,
            last_checked: now,
        });
    }

    pub(super) fn checkpoint(&mut self, now: Duration, playing: bool) {
        let Some(track) = &mut self.track else { return };
        if playing {
            track.elapsed += now.saturating_sub(track.last_checked);
        }
        track.last_checked = now;
        if track.elapsed >= track.threshold {
            if let Some(track) = self.track.take() {
                self.push(ListenEvent::Listened(track.listen));
            }
        }
    }

    pub(super) fn drain(&mut self) -> Vec<ListenEvent> {
        self.events.drain(..).collect()
    }

    fn push(&mut self, event: ListenEvent) {
        if self.events.len() >= 128 {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

/// ListenBrainz client configured with the user's submission token.
pub struct ListenBrainz {
    client: reqwest::Client,
    endpoint: url::Url,
    authorization: HeaderValue,
}

impl ListenBrainz {
    /// Creates a client without retaining a printable token.
    pub fn new(base: &str, token: &str) -> Result<Self, CoreError> {
        let endpoint = url::Url::parse(base)
            .ok()
            .filter(|url| {
                (url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))))
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| CoreError::InvalidTarget("invalid ListenBrainz API URL".into()))?;
        let token = token.trim();
        if token.is_empty() || token.chars().any(char::is_whitespace) {
            return Err(CoreError::InvalidTarget(
                "invalid ListenBrainz token".into(),
            ));
        }
        let mut authorization = HeaderValue::from_str(&format!("Token {token}"))
            .map_err(|_| CoreError::InvalidTarget("invalid ListenBrainz token".into()))?;
        authorization.set_sensitive(true);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("riff/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| CoreError::Network("could not initialize ListenBrainz client".into()))?;
        Ok(Self {
            client,
            endpoint,
            authorization,
        })
    }

    /// Submits a playback event exactly once per call.
    pub async fn submit(&self, event: ListenEvent) -> Result<(), CoreError> {
        let (listen_type, listened_at, metadata) = match event {
            ListenEvent::PlayingNow(metadata) => ("playing_now", None, metadata),
            ListenEvent::Listened(listen) => {
                ("single", Some(listen.listened_at), listen.track_metadata)
            }
        };
        #[derive(Serialize)]
        struct Payload {
            #[serde(skip_serializing_if = "Option::is_none")]
            listened_at: Option<u64>,
            track_metadata: ListenMetadata,
        }
        let response = self
            .client
            .post(self.url(&["1", "submit-listens"])?)
            .header(AUTHORIZATION, self.authorization.clone())
            .json(&serde_json::json!({
                "listen_type": listen_type,
                "payload": [Payload { listened_at, track_metadata: metadata }]
            }))
            .send()
            .await
            .map_err(|_| CoreError::Network("ListenBrainz submission failed".into()))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(CoreError::Network(format!(
                "ListenBrainz submission returned {}",
                response.status()
            )))
        }
    }

    /// Returns the most recent public listens for a MusicBrainz username.
    pub async fn history(&self, user: &str, limit: usize) -> Result<Vec<HistoryListen>, CoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        #[derive(Deserialize)]
        struct Listens {
            listens: Vec<HistoryListen>,
        }
        #[derive(Deserialize)]
        struct Reply {
            payload: Listens,
        }
        let response = self
            .client
            .get(self.url(&["1", "user", user, "listens"])?)
            .query(&[("count", limit.min(100))])
            .send()
            .await
            .map_err(|_| CoreError::Network("ListenBrainz history request failed".into()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CoreError::NotFound("ListenBrainz user".into()));
        }
        if !response.status().is_success() {
            return Err(CoreError::Network(format!(
                "ListenBrainz history returned {}",
                response.status()
            )));
        }
        let reply: Reply = crate::source::read_json(response, crate::source::MAX_CATALOG_BYTES)
            .await
            .map_err(|_| CoreError::Network("invalid ListenBrainz history response".into()))?;
        let mut listens = reply.payload.listens;
        for listen in &mut listens {
            let metadata = &mut listen.track_metadata;
            metadata.track_name = crate::text::clean_text(&metadata.track_name);
            metadata.artist_name = crate::text::clean_text(&metadata.artist_name);
            if let Some(release) = &mut metadata.release_name {
                *release = crate::text::clean_text(release);
            }
        }
        Ok(listens)
    }

    fn url(&self, path: &[&str]) -> Result<url::Url, CoreError> {
        let mut endpoint = self.endpoint.clone();
        endpoint
            .path_segments_mut()
            .map_err(|_| CoreError::InvalidTarget("invalid ListenBrainz API URL".into()))?
            .pop_if_empty()
            .extend(path);
        Ok(endpoint)
    }
}

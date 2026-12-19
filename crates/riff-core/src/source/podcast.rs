use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

use super::{ensure_enabled, guess_audio_mime, Partial, SourceProvider, StreamSpec, TrackRef};
use crate::{audio::TrackMetadata, CoreError};

const SOURCE: &str = "podcast";
const MAX_BODY: usize = 8 * 1024 * 1024;
/// How long, from the start of a search, the shows' feeds get. A feed still out after this
/// is left behind, so the ones that answered are shown before the app's own time limit.
const FEEDS_WITHIN: Duration = Duration::from_secs(4);

/// Settings for Apple's podcast directory and public RSS feeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodcastConfig {
    pub enabled: bool,
    pub directory_url: String,
}

impl Default for PodcastConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directory_url: "https://itunes.apple.com/".into(),
        }
    }
}

impl PodcastConfig {
    pub(super) fn from_env() -> Self {
        Self {
            enabled: std::env::var("RIFF_PODCAST_ENABLED").is_ok_and(|value| value == "1"),
            ..Self::default()
        }
    }
}

pub(super) struct PodcastSource {
    config: PodcastConfig,
    client: reqwest::Client,
    /// Addresses a feed may still be on (tests only).
    allow: Vec<std::net::SocketAddr>,
}

impl PodcastSource {
    pub(super) fn new(
        config: &PodcastConfig,
        client: reqwest::Client,
        allow: Vec<std::net::SocketAddr>,
    ) -> Self {
        Self {
            config: config.clone(),
            client,
            allow,
        }
    }

    async fn directory(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
    ) -> Result<Vec<Show>, CoreError> {
        let mut url = http_url(&self.config.directory_url)
            .ok_or_else(|| CoreError::InvalidTarget("invalid podcast directory URL".into()))?;
        url.path_segments_mut()
            .map_err(|_| CoreError::InvalidTarget("invalid podcast directory URL".into()))?
            .pop_if_empty()
            .push(endpoint);
        url.query_pairs_mut().extend_pairs(params);
        let (_, body) = self.get(url).await?;
        let result: Directory = serde_json::from_slice(&body)
            .map_err(|_| CoreError::Network("invalid podcast directory response".into()))?;
        Ok(result.results)
    }

    async fn episodes(&self, show: Show) -> Result<Vec<(TrackRef, Url, String)>, CoreError> {
        let feed = show
            .feed_url
            .as_deref()
            .and_then(http_url)
            .ok_or_else(|| CoreError::InvalidTarget("podcast has no public RSS feed".into()))?;
        // The feed URL is whatever the directory answered: never one inside our network.
        crate::netrule::check_url(&feed, &self.allow)?;
        let (feed, body) = self.get(feed).await?;
        let rss: Rss = quick_xml::de::from_reader(body.as_slice())
            .map_err(|_| CoreError::Network("invalid podcast RSS feed".into()))?;
        let mut episodes = Vec::new();
        for item in rss.channel.items {
            let Some(enclosure) = item.enclosure else {
                continue;
            };
            let Some(url) = feed
                .join(&enclosure.url)
                .ok()
                .and_then(|url| http_url(url.as_str()))
            else {
                continue;
            };
            let Some(mime) = enclosure
                .mime
                .as_deref()
                .filter(|mime| {
                    matches!(
                        *mime,
                        "audio/mpeg"
                            | "audio/mp4"
                            | "audio/aac"
                            | "audio/ogg"
                            | "audio/flac"
                            | "audio/wav"
                            | "audio/x-wav"
                    )
                })
                .or_else(|| guess_audio_mime(url.path()).filter(|mime| *mime != "audio/opus"))
            else {
                continue;
            };
            let Some(title) = item.title.filter(|title| !title.trim().is_empty()) else {
                continue;
            };
            let identity = item
                .guid
                .as_deref()
                .filter(|guid| !guid.trim().is_empty())
                .unwrap_or(url.as_str());
            // The digest is an opaque identifier, independent of enclosure URLs when a GUID exists.
            let digest = md5::compute(identity.as_bytes());
            let track = TrackRef {
                id: format!("{SOURCE}:{}:{digest:x}", show.id),
                title,
                artist: Some(rss.channel.title.clone()),
                album: None,
                license: None,
                duration_ms: None,
                source: SOURCE.into(),
            };
            episodes.push((track, url, mime.to_string()));
        }
        Ok(episodes)
    }

    async fn get(&self, url: Url) -> Result<(Url, Vec<u8>), CoreError> {
        let failure = |_| CoreError::Network("podcast request failed".into());
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(failure)?;
        let final_url = response.url().clone();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failure)? {
            if chunk.len() > MAX_BODY - body.len() {
                return Err(CoreError::Network(
                    "podcast response exceeds the size limit".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((final_url, body))
    }
}

#[async_trait]
impl SourceProvider for PodcastSource {
    fn name(&self) -> &str {
        SOURCE
    }

    fn disabled_reason(&self) -> Option<String> {
        (!self.config.enabled).then(|| "set RIFF_PODCAST_ENABLED=1 to enable podcasts".into())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        Ok(self.search_partial(query, limit).await?.tracks)
    }

    async fn search_partial(&self, query: &str, limit: usize) -> Result<Partial, CoreError> {
        ensure_enabled(self)?;
        if limit == 0 {
            return Ok(Partial::default());
        }
        let deadline = tokio::time::Instant::now() + FEEDS_WITHIN;
        let shows = self
            .directory(
                "search",
                &[
                    ("term", query),
                    ("media", "podcast"),
                    ("entity", "podcast"),
                    ("limit", "3"),
                ],
            )
            .await?;
        let mut feeds = tokio::task::JoinSet::new();
        for show in shows
            .into_iter()
            .filter(|show| show.feed_url.is_some())
            .take(3)
        {
            let source = Self::new(&self.config, self.client.clone(), self.allow.clone());
            feeds.spawn(async move { source.episodes(show).await });
        }
        let mut answers = Vec::new();
        loop {
            match tokio::time::timeout_at(deadline, feeds.join_next()).await {
                Ok(Some(result)) => answers.push(
                    result
                        .map_err(|_| CoreError::Network("podcast feed task failed".into()))
                        .and_then(|result| result)
                        .map(|episodes| episodes.into_iter().map(|(track, _, _)| track).collect()),
                ),
                Ok(None) => break,
                Err(_) => {
                    answers.extend((0..feeds.len()).map(|_| {
                        Err(CoreError::Network(
                            "podcast feed did not answer in time".into(),
                        ))
                    }));
                    break;
                }
            }
        }
        merge_feeds(query, limit, answers)
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let (id, key) = track_id
            .strip_prefix("podcast:")
            .and_then(|value| value.split_once(':'))
            .and_then(|(id, key)| Some((id.parse::<u64>().ok()?, key)))
            .filter(|(_, key)| key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| CoreError::InvalidTarget("invalid podcast episode ID".into()))?;
        let show = self
            .directory("lookup", &[("id", &id.to_string())])
            .await?
            .into_iter()
            .find(|show| show.id == id)
            .ok_or_else(|| CoreError::NotFound("podcast show".into()))?;
        let (track, url, mime) = self
            .episodes(show)
            .await?
            .into_iter()
            .find(|(track, _, _)| track.id.rsplit(':').next() == Some(key))
            .ok_or_else(|| CoreError::NotFound("podcast episode".into()))?;
        Ok(StreamSpec {
            source: SOURCE.into(),
            url: url.into(),
            headers: Default::default(),
            server_auth: None,
            expiry: None,
            content_type: Some(mime),
            metadata: Some(TrackMetadata {
                title: Some(track.title),
                artist: track.artist,
                album: None,
            }),
            duration_ms: None,
        })
    }
}

/// What the shows' feeds gave, put together: the episodes of those that answered, ranked,
/// and how many didn't. Only when none answered is that a failure (the first one's).
fn merge_feeds(
    query: &str,
    limit: usize,
    answers: Vec<Result<Vec<TrackRef>, CoreError>>,
) -> Result<Partial, CoreError> {
    let mut tracks = Vec::new();
    let mut missed = 0;
    let mut failure = None;
    let mut succeeded = false;
    for answer in answers {
        match answer {
            Ok(episodes) => {
                succeeded = true;
                tracks.extend(episodes.into_iter().take(limit.min(10)));
            }
            Err(err) => {
                missed += 1;
                failure.get_or_insert(err);
            }
        }
    }
    if let Some(err) = failure.filter(|_| !succeeded) {
        return Err(err);
    }
    super::rank_tracks(query, &mut tracks);
    tracks.truncate(limit);
    Ok(Partial { tracks, missed })
}

fn http_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

#[derive(Deserialize)]
struct Directory {
    results: Vec<Show>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Show {
    #[serde(rename = "collectionId")]
    id: u64,
    feed_url: Option<String>,
}

#[derive(Deserialize)]
struct Rss {
    channel: Channel,
}

#[derive(Deserialize)]
struct Channel {
    title: String,
    #[serde(default, rename = "item")]
    items: Vec<Episode>,
}

#[derive(Deserialize)]
struct Episode {
    title: Option<String>,
    guid: Option<String>,
    enclosure: Option<Enclosure>,
}

#[derive(Deserialize)]
struct Enclosure {
    #[serde(rename = "@url")]
    url: String,
    #[serde(rename = "@type")]
    mime: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn track(show: u64, title: &str) -> TrackRef {
        TrackRef {
            id: format!("{SOURCE}:{show}:{:032x}", title.len()),
            title: title.into(),
            artist: Some("Show".into()),
            album: None,
            license: None,
            duration_ms: None,
            source: SOURCE.into(),
        }
    }

    fn down() -> CoreError {
        CoreError::Network("podcast request failed".into())
    }

    #[test]
    fn episodes_that_arrived_are_kept_and_the_failed_feeds_are_counted() {
        let found = merge_feeds(
            "episode",
            10,
            vec![
                Ok(vec![track(1, "Episode A")]),
                Err(down()),
                Ok(vec![track(3, "Episode B")]),
                Err(down()),
            ],
        )
        .unwrap();
        assert_eq!((found.tracks.len(), found.missed), (2, 2));
    }

    #[test]
    fn every_feed_arriving_misses_none() {
        let found = merge_feeds("a", 10, vec![Ok(vec![track(1, "A")]), Ok(Vec::new())]).unwrap();
        assert_eq!((found.tracks.len(), found.missed), (1, 0));
    }

    #[test]
    fn a_search_where_no_feed_answered_is_the_failure_and_one_with_no_shows_is_empty() {
        assert!(merge_feeds("a", 10, vec![Err(down()), Err(down())]).is_err());
        let none = merge_feeds("a", 10, Vec::new()).unwrap();
        assert_eq!((none.tracks.len(), none.missed), (0, 0));
    }

    #[test]
    fn the_limit_holds_across_the_feeds_that_answered() {
        let many = (0..5).map(|i| track(1, &"x".repeat(i + 1))).collect();
        let found = merge_feeds("x", 2, vec![Ok(many), Err(down())]).unwrap();
        assert_eq!((found.tracks.len(), found.missed), (2, 1));
    }

    #[tokio::test]
    async fn a_feed_that_fails_leaves_the_others_episodes_and_a_miss_count() {
        let server = MockServer::start().await;
        let show = |id: u64, feed: &str| serde_json::json!({"collectionId": id, "feedUrl": format!("{}/{feed}", server.uri())});
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [show(1, "good.xml"), show(2, "bad.xml")]}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/good.xml"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<rss><channel><title>Good Show</title><item><title>Episode One</title><guid>one</guid><enclosure url="http://example.com/one.mp3" type="audio/mpeg"/></item></channel></rss>"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bad.xml"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let config = PodcastConfig {
            enabled: true,
            directory_url: server.uri(),
        };
        let source = PodcastSource::new(&config, reqwest::Client::new(), vec![*server.address()]);
        let found = source.search_partial("episode", 5).await.unwrap();
        assert_eq!((found.tracks.len(), found.missed), (1, 1));
        assert_eq!(found.tracks[0].title, "Episode One");
        // The plain search gives the same episodes.
        assert_eq!(source.search("episode", 5).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_feed_url_inside_the_network_is_refused_without_a_request() {
        let server = MockServer::start().await;
        let inside = MockServer::start().await;
        let feed = format!("{}/feed.xml", inside.uri());
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"collectionId": 1, "feedUrl": feed}]}),
            ))
            .mount(&server)
            .await;
        let config = PodcastConfig {
            enabled: true,
            directory_url: server.uri(),
        };
        let source = PodcastSource::new(&config, reqwest::Client::new(), Vec::new());
        // The only feed is refused, so the search fails with the refusal.
        let error = source.search_partial("episode", 5).await.unwrap_err();
        assert!(error.to_string().contains("loopback, private"), "{error}");
        assert!(inside.received_requests().await.unwrap().is_empty());
    }
}

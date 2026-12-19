use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use url::Url;

use super::{
    build_http_client, ensure_enabled, guess_audio_mime, SourceProvider, StreamSpec, TrackRef,
    RADIO_SOURCE,
};
use crate::{audio::TrackMetadata, CoreError};

const DEFAULT_BASE: &str = "https://de1.api.radio-browser.info";

/// The public mirrors of the Radio Browser API, in the order they are tried when the
/// address is left at its default. Any of them serves the same data.
const MIRRORS: [&str; 5] = [
    "https://de1.api.radio-browser.info",
    "https://de2.api.radio-browser.info",
    "https://fi1.api.radio-browser.info",
    "https://at1.api.radio-browser.info",
    "https://nl1.api.radio-browser.info",
];

/// How long one mirror gets to answer before the next is tried.
const PER_MIRROR: Duration = Duration::from_secs(3);

/// No mirror has worked yet this session.
const NONE: usize = usize::MAX;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadioConfig {
    pub enabled: bool,
    pub base_url: String,
}

impl Default for RadioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: DEFAULT_BASE.into(),
        }
    }
}

impl RadioConfig {
    pub(super) fn from_env() -> Self {
        Self {
            enabled: std::env::var("RIFF_RADIO_ENABLED").is_ok_and(|value| value == "1"),
            base_url: std::env::var("RIFF_RADIO_URL").unwrap_or_else(|_| Self::default().base_url),
        }
    }
}

pub(super) struct RadioSource {
    config: RadioConfig,
    client: reqwest::Client,
    /// The addresses to ask: the mirrors, or the one address a client set.
    mirrors: Vec<String>,
    /// The mirror that answered last, used first until it fails.
    last_good: AtomicUsize,
}

/// Why one mirror gave no answer: `Next` tries the following mirror, `Stop` is the
/// request's own fault and the same anywhere.
enum Failure {
    Next(CoreError),
    Stop(CoreError),
}

/// The mirrors to ask: all the known ones while the address is the default, else only
/// the address that was set.
fn mirrors(base_url: &str) -> Vec<String> {
    if base_url == DEFAULT_BASE {
        MIRRORS.iter().map(|mirror| (*mirror).into()).collect()
    } else {
        vec![base_url.into()]
    }
}

/// Indexes of `count` mirrors in the order to try them: the one that worked last, if
/// there is one, then the others as listed.
fn order(count: usize, last_good: Option<usize>) -> Vec<usize> {
    let first = last_good.filter(|&i| i < count);
    first
        .into_iter()
        .chain((0..count).filter(|&i| Some(i) != first))
        .collect()
}

/// Asks the mirrors in `order` until one answers, and says which. Only a failure that
/// the next mirror might not have moves on; the last mirror's failure is the answer when
/// all of them failed.
async fn first_working<T, F, Fut>(order: &[usize], mut ask: F) -> Result<(usize, T), CoreError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T, Failure>>,
{
    let mut last = None;
    for &mirror in order {
        match ask(mirror).await {
            Ok(answer) => return Ok((mirror, answer)),
            Err(Failure::Stop(err)) => return Err(err),
            Err(Failure::Next(err)) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| CoreError::InvalidTarget("no Radio Browser address".into())))
}

impl RadioSource {
    pub(super) fn new(config: &RadioConfig, timeout: Duration) -> Result<Self, CoreError> {
        Ok(Self {
            config: config.clone(),
            client: build_http_client(timeout)?,
            mirrors: mirrors(&config.base_url),
            last_good: AtomicUsize::new(NONE),
        })
    }

    /// One mirror's answer to a station request.
    async fn stations_from(
        &self,
        base: &str,
        field: &str,
        term: &str,
        limit: usize,
    ) -> Result<Vec<Station>, Failure> {
        let bad_base = || {
            Failure::Stop(CoreError::InvalidTarget(
                "invalid Radio Browser base URL".into(),
            ))
        };
        let mut url = http_url(base)
            .filter(|url| url.query().is_none() && url.fragment().is_none())
            .ok_or_else(bad_base)?;
        url.path_segments_mut()
            .map_err(|_| bad_base())?
            .pop_if_empty()
            .extend(["json", "stations", field, term]);
        let failed = |err: reqwest::Error| {
            CoreError::Network(format!(
                "Radio Browser request failed: {}",
                err.without_url()
            ))
        };
        let timed_out =
            || Failure::Next(CoreError::Network("Radio Browser request timed out".into()));
        let request = self
            .client
            .get(url)
            .query(&[("hidebroken", "true"), ("limit", &limit.to_string())])
            .send();
        let response = tokio::time::timeout(PER_MIRROR, request)
            .await
            .map_err(|_| timed_out())?
            .map_err(|err| Failure::Next(failed(err)))?;
        let status = response.status();
        let response = match response.error_for_status() {
            Ok(response) => response,
            // A mirror in trouble: another may be fine. Other refusals are the request's own.
            Err(err) if status.is_server_error() || status.as_u16() == 429 => {
                return Err(Failure::Next(failed(err)))
            }
            Err(err) => return Err(Failure::Stop(failed(err))),
        };
        tokio::time::timeout(
            PER_MIRROR,
            super::read_json(response, super::MAX_CATALOG_BYTES),
        )
        .await
        .map_err(|_| timed_out())?
        .map_err(|err| {
            Failure::Next(CoreError::Network(format!(
                "invalid Radio Browser station response: {err}"
            )))
        })
    }

    /// Stations from the first mirror that answers; that mirror is asked first next time.
    async fn stations(
        &self,
        field: &str,
        term: &str,
        limit: usize,
    ) -> Result<Vec<Station>, CoreError> {
        let last = self.last_good.load(Ordering::Relaxed);
        let order = order(self.mirrors.len(), (last != NONE).then_some(last));
        let (mirror, stations) = first_working(&order, |i| {
            self.stations_from(&self.mirrors[i], field, term, limit)
        })
        .await?;
        self.last_good.store(mirror, Ordering::Relaxed);
        Ok(stations)
    }
}

#[async_trait]
impl SourceProvider for RadioSource {
    fn name(&self) -> &str {
        RADIO_SOURCE
    }

    fn disabled_reason(&self) -> Option<String> {
        (!self.config.enabled).then(|| "set RIFF_RADIO_ENABLED=1 to enable radio".into())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        ensure_enabled(self)?;
        let limit = limit.min(100);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (field, term) = if let Some(tag) = query.strip_prefix("genre:") {
            ("bytag", tag)
        } else if let Some(country) = query.strip_prefix("country:") {
            ("bycountrycodeexact", country)
        } else {
            ("byname", query)
        };
        let term = term.trim();
        if term.is_empty()
            || (field == "bycountrycodeexact"
                && (term.len() != 2 || !term.bytes().all(|b| b.is_ascii_alphabetic())))
        {
            return Err(CoreError::InvalidTarget(
                "provide a station name, genre, or two-letter country code".into(),
            ));
        }
        let country;
        let term = if field == "bycountrycodeexact" {
            country = term.to_ascii_uppercase();
            &country
        } else {
            term
        };
        Ok(self
            .stations(field, term, limit)
            .await?
            .into_iter()
            .filter(|station| station.stream().is_some() && valid_id(&station.stationuuid))
            .take(limit)
            .map(|station| TrackRef {
                id: format!("{RADIO_SOURCE}:{}", station.stationuuid),
                source: RADIO_SOURCE.into(),
                title: station.name,
                artist: None,
                album: None,
                license: None,
                duration_ms: None,
            })
            .collect())
    }

    async fn resolve(&self, id: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let id = id
            .strip_prefix("radio:")
            .filter(|id| valid_id(id))
            .ok_or_else(|| {
                CoreError::InvalidTarget("expected a Radio Browser station UUID".into())
            })?;
        let station = self
            .stations("byuuid", id, 1)
            .await?
            .into_iter()
            .find(|station| station.stationuuid.eq_ignore_ascii_case(id))
            .ok_or_else(|| CoreError::NotFound("radio station".into()))?;
        let url = station.stream().ok_or_else(|| {
            CoreError::InvalidTarget("station has no supported audio stream".into())
        })?;
        Ok(StreamSpec {
            source: RADIO_SOURCE.into(),
            url: url.into(),
            headers: if station.hls == 0 {
                [("icy-metadata".into(), "1".into())].into()
            } else {
                Default::default()
            },
            server_auth: None,
            expiry: None,
            content_type: station.mime().map(str::to_string),
            metadata: Some(TrackMetadata {
                title: Some(station.name),
                artist: None,
                album: None,
            }),
            duration_ms: None,
        })
    }
}

#[derive(Deserialize)]
struct Station {
    stationuuid: String,
    name: String,
    url_resolved: String,
    codec: String,
    hls: u8,
}

impl Station {
    fn mime(&self) -> Option<&'static str> {
        if self.hls != 0 {
            return Some(crate::audio::HLS_CONTENT_TYPE);
        }
        match self.codec.to_ascii_lowercase().as_str() {
            "aac+" | "aacp" => Some("audio/aac"),
            "vorbis" => Some("audio/ogg"),
            "opus" => None,
            codec => guess_audio_mime(codec),
        }
    }

    fn stream(&self) -> Option<Url> {
        self.mime()?;
        http_url(&self.url_resolved)
    }
}

fn http_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const STATION: &str = "2f7b8c1e-0000-4000-8000-000000000001";

    fn down() -> Failure {
        Failure::Next(CoreError::Network("down".into()))
    }

    #[test]
    fn the_default_address_means_every_mirror_and_a_set_one_means_only_it() {
        let all = mirrors(DEFAULT_BASE);
        assert_eq!(all.len(), MIRRORS.len());
        assert_eq!(all[0], DEFAULT_BASE);
        assert!(all
            .iter()
            .all(|m| m.starts_with("https://") && m.ends_with(".api.radio-browser.info")));
        assert_eq!(
            mirrors("http://example.com:8080"),
            ["http://example.com:8080"]
        );
    }

    #[test]
    fn the_mirror_that_worked_last_goes_first_and_the_rest_keep_their_order() {
        assert_eq!(order(4, None), [0, 1, 2, 3]);
        assert_eq!(order(4, Some(2)), [2, 0, 1, 3]);
        assert_eq!(order(4, Some(0)), [0, 1, 2, 3]);
        assert_eq!(order(1, Some(7)), [0]);
    }

    #[tokio::test]
    async fn a_failed_mirror_hands_over_to_the_next_in_order() {
        let asked = Mutex::new(Vec::new());
        let (mirror, answer) = first_working(&[0, 1, 2], |i| {
            asked.lock().unwrap().push(i);
            async move {
                if i == 2 {
                    Ok("stations")
                } else {
                    Err(down())
                }
            }
        })
        .await
        .unwrap();
        assert_eq!((mirror, answer), (2, "stations"));
        assert_eq!(*asked.lock().unwrap(), [0, 1, 2]);
    }

    #[tokio::test]
    async fn a_mirror_that_answers_ends_the_asking() {
        let asked = Mutex::new(Vec::new());
        let (mirror, _) = first_working(&[1, 0, 2], |i| {
            asked.lock().unwrap().push(i);
            async { Ok::<_, Failure>(()) }
        })
        .await
        .unwrap();
        assert_eq!((mirror, asked.lock().unwrap().len()), (1, 1));
    }

    #[tokio::test]
    async fn a_refusal_that_any_mirror_would_give_is_not_retried() {
        let asked = Mutex::new(0);
        let err = first_working(&[0, 1], |_| {
            *asked.lock().unwrap() += 1;
            async { Err::<(), _>(Failure::Stop(CoreError::NotFound("radio station".into()))) }
        })
        .await
        .unwrap_err();
        assert!(matches!(err, CoreError::NotFound(_)));
        assert_eq!(*asked.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn when_every_mirror_fails_the_last_failure_is_the_answer() {
        let err = first_working(&[0, 1], |i| async move {
            Err::<(), _>(Failure::Next(CoreError::Network(format!("mirror {i}"))))
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("mirror 1"), "{err}");
    }

    async fn station_server(status: u16) -> MockServer {
        let server = MockServer::start().await;
        let body = serde_json::json!([{"stationuuid": STATION, "name": "Test FM", "url_resolved": "http://example.com/stream", "codec": "MP3", "hls": 0}]);
        let reply = if status == 200 {
            ResponseTemplate::new(200).set_body_json(body)
        } else {
            ResponseTemplate::new(status)
        };
        Mock::given(method("GET"))
            .and(path_regex(r"^/json/stations/.*"))
            .respond_with(reply)
            .mount(&server)
            .await;
        server
    }

    fn source(mirrors: Vec<String>) -> RadioSource {
        let config = RadioConfig {
            enabled: true,
            base_url: mirrors[0].clone(),
        };
        RadioSource {
            mirrors,
            ..RadioSource::new(&config, Duration::from_secs(5)).unwrap()
        }
    }

    #[tokio::test]
    async fn a_server_error_moves_on_and_the_mirror_that_answered_is_asked_first_next_time() {
        let broken = station_server(503).await;
        let good = station_server(200).await;
        let radio = source(vec![broken.uri(), good.uri()]);
        assert_eq!(radio.search("test", 5).await.unwrap().len(), 1);
        assert_eq!(radio.last_good.load(Ordering::Relaxed), 1);
        assert_eq!(radio.search("test", 5).await.unwrap().len(), 1);
        // The broken one was asked once, the first time only.
        assert_eq!(broken.received_requests().await.unwrap().len(), 1);
        assert_eq!(good.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_mirror_nobody_is_listening_on_moves_on_too() {
        // A local port that was free a moment ago: the connection is refused at once.
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
        };
        let good = station_server(200).await;
        let radio = source(vec![closed, good.uri()]);
        assert_eq!(radio.search("test", 5).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_client_error_is_the_answer_and_no_other_mirror_is_asked() {
        let refused = station_server(400).await;
        let good = station_server(200).await;
        let radio = source(vec![refused.uri(), good.uri()]);
        assert!(radio.search("test", 5).await.is_err());
        assert!(good.received_requests().await.unwrap().is_empty());
    }
}

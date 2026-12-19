use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use url::Url;

use crate::CoreError;

pub(super) const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

/// Personal-server configuration loaded from a local JSON file by the daemon.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Subsonic-compatible server, including Navidrome.
    pub subsonic: Option<SubsonicConfig>,
    /// Jellyfin server and token.
    pub jellyfin: Option<JellyfinConfig>,
}

/// Local settings for a Subsonic-compatible server such as Navidrome.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubsonicConfig {
    pub url: String,
    pub username: String,
    pub password: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

impl std::fmt::Debug for SubsonicConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubsonicConfig")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// Local settings for a Jellyfin server. The user ID can select a library context.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JellyfinConfig {
    pub url: String,
    pub token: String,
    pub user_id: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

impl std::fmt::Debug for JellyfinConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JellyfinConfig")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

pub(super) struct ServerClient {
    client: Client,
    base: Url,
    source: &'static str,
}

impl ServerClient {
    pub(super) fn new(
        source: &'static str,
        raw_url: &str,
        timeout: Duration,
    ) -> Result<Self, &'static str> {
        let invalid =
            "configure an HTTP or HTTPS server URL without credentials, a query, or a fragment";
        let base = Url::parse(raw_url.trim()).map_err(|_| invalid)?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(invalid);
        }
        let client = Client::builder()
            .user_agent("riff/0.1")
            .connect_timeout(timeout)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| "could not initialize the HTTP client")?;
        Ok(Self {
            client,
            base,
            source,
        })
    }

    pub(super) fn endpoint(&self, segments: &[&str]) -> Result<Url, CoreError> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| self.error("invalid server URL"))?
            .pop_if_empty()
            .extend(segments.iter().copied());
        Ok(url)
    }

    pub(super) fn get(&self, url: Url) -> RequestBuilder {
        self.client.get(url)
    }

    pub(super) async fn send(&self, request: RequestBuilder) -> Result<Response, CoreError> {
        let response = request.send().await.map_err(|err| {
            self.error(if err.is_timeout() {
                "server request timed out"
            } else {
                "server request failed"
            })
        })?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(self.auth_error()),
            StatusCode::NOT_FOUND => Err(CoreError::NotFound(format!("{} item", self.source))),
            status if status.is_success() => Ok(response),
            status => Err(self.error(&format!("server returned HTTP {}", status.as_u16()))),
        }
    }

    pub(super) async fn read(
        &self,
        mut response: Response,
        limit: usize,
    ) -> Result<Vec<u8>, CoreError> {
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(self.error("server response exceeds the size limit"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| self.error("could not read the server response"))?
        {
            if chunk.len() > limit - bytes.len() {
                return Err(self.error("server response exceeds the size limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub(super) fn json<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, CoreError> {
        serde_json::from_slice(bytes).map_err(|_| self.error("server returned invalid JSON"))
    }

    pub(super) fn auth_error(&self) -> CoreError {
        CoreError::SourceAuth {
            provider: self.source.to_string(),
        }
    }

    pub(super) fn error(&self, message: &str) -> CoreError {
        CoreError::Network(format!("{}: {message}", self.source))
    }
}

pub(super) fn image_content_type(response: &Response) -> Option<String> {
    let value = response
        .headers()
        .get(CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase();
    matches!(
        value.as_str(),
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    )
    .then_some(value)
}

pub(super) fn prefixed_id<'a>(source: &str, target: &'a str) -> Result<&'a str, CoreError> {
    target
        .split_once(':')
        .filter(|(prefix, id)| {
            *prefix == source
                && !id.is_empty()
                && id.len() <= 512
                && !id.chars().any(char::is_control)
        })
        .map(|(_, id)| id)
        .ok_or_else(|| CoreError::InvalidTarget(format!("expected a '{source}:<id>' identifier")))
}

fn enabled_by_default() -> bool {
    true
}

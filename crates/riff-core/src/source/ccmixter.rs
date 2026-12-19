use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use url::Url;

use super::{
    build_http_client, ensure_enabled, SourceProvider, StreamSpec, TrackLicense, TrackRef,
};
use crate::{audio::TrackMetadata, CoreError};

const SOURCE: &str = "ccmixter";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CcMixterConfig {
    pub enabled: bool,
    pub query_url: String,
}

impl Default for CcMixterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            query_url: "https://ccmixter.org/api/query".into(),
        }
    }
}

impl CcMixterConfig {
    pub(super) fn from_env() -> Self {
        Self {
            enabled: std::env::var("RIFF_CCMIXTER_ENABLED").is_ok_and(|value| value == "1"),
            query_url: std::env::var("RIFF_CCMIXTER_URL")
                .unwrap_or_else(|_| Self::default().query_url),
        }
    }
}

pub(super) struct CcMixterSource {
    config: CcMixterConfig,
    client: reqwest::Client,
}

impl CcMixterSource {
    pub(super) fn new(config: &CcMixterConfig, timeout: Duration) -> Result<Self, CoreError> {
        Ok(Self {
            config: config.clone(),
            client: build_http_client(timeout)?,
        })
    }

    async fn query(&self, field: &str, term: &str, limit: usize) -> Result<Vec<Upload>, CoreError> {
        let endpoint = http_url(&self.config.query_url)
            .filter(|url| url.query().is_none() && url.fragment().is_none())
            .ok_or_else(|| CoreError::InvalidTarget("invalid ccMixter API URL".into()))?;
        let response = self
            .client
            .get(endpoint)
            .query(&[("f", "json"), ("limit", &limit.to_string()), (field, term)])
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|err| {
                CoreError::Network(format!("ccMixter query failed: {}", err.without_url()))
            })?;
        super::read_json(response, super::MAX_CATALOG_BYTES)
            .await
            .map_err(|err| CoreError::Network(format!("invalid ccMixter response: {err}")))
    }
}

#[async_trait]
impl SourceProvider for CcMixterSource {
    fn name(&self) -> &str {
        SOURCE
    }

    fn disabled_reason(&self) -> Option<String> {
        (!self.config.enabled).then(|| "set RIFF_CCMIXTER_ENABLED=1 to enable ccMixter".into())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        ensure_enabled(self)?;
        let limit = limit.min(100);
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        Ok(self
            .query("search", query.trim(), limit)
            .await?
            .into_iter()
            .filter_map(|upload| {
                let (_, _, duration_ms) = upload.audio()?;
                let license = upload.license()?;
                Some(TrackRef {
                    id: format!("{SOURCE}:{}", upload.upload_id),
                    artist: upload.artist(),
                    title: upload.upload_name,
                    album: None,
                    duration_ms,
                    source: SOURCE.into(),
                    license: Some(license),
                })
            })
            .take(limit)
            .collect())
    }

    async fn resolve(&self, id: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let number = id
            .strip_prefix("ccmixter:")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|&value| value != 0)
            .ok_or_else(|| CoreError::InvalidTarget("expected a ccMixter upload ID".into()))?;
        let upload = self
            .query("ids", &number.to_string(), 1)
            .await?
            .into_iter()
            .find(|upload| upload.upload_id == number && upload.license().is_some())
            .ok_or_else(|| CoreError::NotFound("licensed ccMixter track".into()))?;
        let (url, mime, duration_ms) = upload.audio().ok_or_else(|| {
            CoreError::InvalidTarget("ccMixter upload has no supported audio".into())
        })?;
        let artist = upload.artist();
        Ok(StreamSpec {
            source: SOURCE.into(),
            url: url.into(),
            headers: Default::default(),
            server_auth: None,
            expiry: None,
            content_type: Some(mime.to_string()),
            metadata: Some(TrackMetadata {
                title: Some(upload.upload_name),
                artist,
                album: None,
            }),
            duration_ms,
        })
    }
}

#[derive(Deserialize)]
struct Upload {
    upload_id: u64,
    upload_name: String,
    user_real_name: Option<String>,
    user_name: Option<String>,
    license_name: Option<String>,
    license_url: Option<String>,
    file_page_url: Option<String>,
    #[serde(default)]
    files: Vec<UploadFile>,
}

impl Upload {
    fn artist(&self) -> Option<String> {
        self.user_real_name
            .as_ref()
            .filter(|name| !name.trim().is_empty())
            .or(self.user_name.as_ref())
            .cloned()
    }

    fn license(&self) -> Option<TrackLicense> {
        let name = self
            .license_name
            .as_ref()
            .filter(|name| !name.trim().is_empty())?;
        let url = http_url(self.license_url.as_deref()?)?;
        let track_url = http_url(self.file_page_url.as_deref()?)?;
        Some(TrackLicense {
            name: name.clone(),
            url: url.into(),
            track_url: track_url.into(),
        })
    }

    fn audio(&self) -> Option<(Url, &'static str, Option<u64>)> {
        self.files.iter().find_map(|file| {
            if file.file_is_remote != 0 {
                return None;
            }
            let format = file.file_format_info.as_ref()?;
            let mime = match format.extension.as_deref()? {
                "mp3" => "audio/mpeg",
                "flac" => "audio/flac",
                "ogg" => "audio/ogg",
                "wav" => "audio/wav",
                _ => return None,
            };
            let duration_ms = format.duration.as_deref().and_then(|clock| {
                let (minutes, seconds) = clock.split_once(':')?;
                let seconds: u64 = seconds.parse().ok()?;
                let minutes: u64 = minutes.parse().ok()?;
                (seconds < 60)
                    .then(|| {
                        minutes
                            .checked_mul(60)?
                            .checked_add(seconds)?
                            .checked_mul(1000)
                    })
                    .flatten()
            });
            let url = http_url(file.download_url.as_deref()?)?;
            Some((url, mime, duration_ms))
        })
    }
}

#[derive(Deserialize)]
struct UploadFile {
    download_url: Option<String>,
    file_is_remote: u8,
    file_format_info: Option<FileFormat>,
}

#[derive(Deserialize)]
struct FileFormat {
    #[serde(rename = "default-ext")]
    extension: Option<String>,
    #[serde(rename = "ps")]
    duration: Option<String>,
}

fn http_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use url::Url;

use super::{
    ensure_enabled, guess_audio_mime, named_link_source, SourceProvider, StreamSpec, TrackRef,
    BANDCAMP_SOURCE, SOUNDCLOUD_SOURCE, YOUTUBE_MUSIC_SOURCE, YTDLP_LINK_SOURCE,
};
use crate::audio::TrackMetadata;
use crate::external::{find_executable, is_executable};
use crate::CoreError;

const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
const MAX_SEARCH_RESULTS: usize = 100;
const MISSING_YTDLP: &str = "install yt-dlp on PATH or set RIFF_YTDLP_PATH";

/// Settings for the optional external yt-dlp executable and its providers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct YtDlpConfig {
    /// Enable Bandcamp track links when yt-dlp is installed.
    pub bandcamp_enabled: bool,
    /// Enable YouTube Music search and playback when yt-dlp is installed.
    pub youtube_music_enabled: bool,
    /// Enable SoundCloud search and playback when yt-dlp is installed.
    pub soundcloud_enabled: bool,
    /// Enable explicit link playback from other yt-dlp extractors.
    pub links_enabled: bool,
    /// Explicit executable path. Without one, look for yt-dlp on PATH.
    pub executable: Option<PathBuf>,
}

impl Default for YtDlpConfig {
    fn default() -> Self {
        Self {
            bandcamp_enabled: true,
            youtube_music_enabled: true,
            soundcloud_enabled: true,
            links_enabled: true,
            executable: None,
        }
    }
}

impl YtDlpConfig {
    /// Reads the per-site enable switches and `RIFF_YTDLP_PATH` from the daemon environment.
    pub fn from_env() -> Self {
        Self {
            bandcamp_enabled: enabled_by_env("RIFF_BANDCAMP_ENABLED"),
            youtube_music_enabled: enabled_by_env("RIFF_YOUTUBE_MUSIC_ENABLED"),
            soundcloud_enabled: enabled_by_env("RIFF_SOUNDCLOUD_ENABLED"),
            links_enabled: enabled_by_env("RIFF_YTDLP_LINKS_ENABLED"),
            executable: std::env::var_os("RIFF_YTDLP_PATH")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        }
    }
}

fn enabled_by_env(name: &str) -> bool {
    !std::env::var(name).is_ok_and(|value| {
        ["0", "false", "off", "no"]
            .iter()
            .any(|disabled| value.trim().eq_ignore_ascii_case(disabled))
    })
}

pub(super) fn providers(config: &YtDlpConfig, timeout: Duration) -> [Arc<dyn SourceProvider>; 4] {
    let extractor = Arc::new(Extractor {
        executable: find_executable("yt-dlp", config.executable.as_deref()),
        timeout,
        processes: Semaphore::new(4),
    });
    [
        (Site::Bandcamp, config.bandcamp_enabled),
        (Site::YoutubeMusic, config.youtube_music_enabled),
        (Site::Soundcloud, config.soundcloud_enabled),
        (Site::Link, config.links_enabled),
    ]
    .map(|(site, enabled)| {
        Arc::new(YtDlpSource {
            site,
            enabled,
            extractor: Arc::clone(&extractor),
            notice_shown: AtomicBool::new(false),
        }) as Arc<dyn SourceProvider>
    })
}

struct Extractor {
    executable: Option<PathBuf>,
    timeout: Duration,
    processes: Semaphore,
}

impl Extractor {
    async fn run<T: DeserializeOwned>(
        &self,
        site: Site,
        extractors: &str,
        options: &[&str],
        target: &str,
    ) -> Result<T, CoreError> {
        let executable = self
            .executable
            .as_ref()
            .ok_or_else(|| site.disabled(MISSING_YTDLP))?;
        let _permit = self
            .processes
            .try_acquire()
            .map_err(|_| CoreError::Network("yt-dlp is busy; retry in a moment".to_string()))?;
        let mut command = Command::new(executable);
        command
            .args([
                "--ignore-config",
                "--no-plugin-dirs",
                "--use-extractors",
                extractors,
                "--skip-download",
                "--dump-single-json",
            ])
            .args(options)
            .args(["--", target]);

        let output = tokio::time::timeout(self.timeout, extractor_output(command, site))
            .await
            .map_err(|_| CoreError::Network(format!("{} extraction timed out", site.name())))??;
        serde_json::from_slice(&output).map_err(|_| {
            CoreError::Network(format!("yt-dlp returned invalid {} metadata", site.name()))
        })
    }
}

struct YtDlpSource {
    site: Site,
    enabled: bool,
    extractor: Arc<Extractor>,
    notice_shown: AtomicBool,
}

#[async_trait]
impl SourceProvider for YtDlpSource {
    fn name(&self) -> &str {
        self.site.name()
    }

    fn disabled_reason(&self) -> Option<String> {
        if !self.enabled {
            return Some("disabled by configuration".to_string());
        }
        if !self
            .extractor
            .executable
            .as_deref()
            .is_some_and(is_executable)
        {
            return Some(MISSING_YTDLP.to_string());
        }
        None
    }

    fn take_first_use_notice(&self) -> Option<&'static str> {
        (!self.notice_shown.swap(true, Ordering::Relaxed)).then_some(self.site.notice())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        ensure_enabled(self)?;
        let limit = limit.min(MAX_SEARCH_RESULTS);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some((extractors, target)) = self.site.search_target(query, limit) else {
            return Ok(Vec::new());
        };
        let response: SearchOutput = self
            .extractor
            .run(
                self.site,
                extractors,
                &["--flat-playlist", "--playlist-end", &limit.to_string()],
                &target,
            )
            .await?;
        Ok(response
            .entries
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.into_track(self.site))
            .take(limit)
            .collect())
    }

    async fn resolve(&self, target: &str) -> Result<StreamSpec, CoreError> {
        ensure_enabled(self)?;
        let url = self.site.track_url(target)?;
        let (extractor, format) = self.site.playback_options();
        let track: ExtractedTrack = self
            .extractor
            .run(
                self.site,
                extractor,
                &["--no-playlist", "--format", format],
                url.as_str(),
            )
            .await?;
        track.into_stream(self.site)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Site {
    Bandcamp,
    YoutubeMusic,
    Soundcloud,
    Link,
}

impl Site {
    fn name(self) -> &'static str {
        match self {
            Self::Bandcamp => BANDCAMP_SOURCE,
            Self::YoutubeMusic => YOUTUBE_MUSIC_SOURCE,
            Self::Soundcloud => SOUNDCLOUD_SOURCE,
            Self::Link => YTDLP_LINK_SOURCE,
        }
    }

    fn notice(self) -> &'static str {
        match self {
            Self::Bandcamp => "Bandcamp playback through yt-dlp may conflict with the site's terms and can break when the site changes. Set RIFF_BANDCAMP_ENABLED=0 to disable it.",
            Self::YoutubeMusic => "YouTube Music through yt-dlp may conflict with the site's terms and can break when the site changes. Set RIFF_YOUTUBE_MUSIC_ENABLED=0 to disable it.",
            Self::Soundcloud => "SoundCloud through yt-dlp may conflict with the site's terms and can break when the site changes. Set RIFF_SOUNDCLOUD_ENABLED=0 to disable it.",
            Self::Link => "Playing third-party links through yt-dlp may conflict with a site's terms and can break when a site changes. Set RIFF_YTDLP_LINKS_ENABLED=0 to disable it.",
        }
    }

    fn disabled(self, reason: &str) -> CoreError {
        CoreError::SourceDisabled {
            provider: self.name().to_string(),
            reason: reason.to_string(),
        }
    }

    fn search_target(self, query: &str, limit: usize) -> Option<(&'static str, String)> {
        match self {
            Self::Bandcamp | Self::Link => None,
            Self::YoutubeMusic => {
                let mut url = Url::parse("https://music.youtube.com/search#songs").ok()?;
                url.query_pairs_mut().append_pair("q", query);
                Some(("youtube:music:search_url,youtube", url.into()))
            }
            Self::Soundcloud => Some((
                "soundcloud:search,soundcloud",
                format!("scsearch{limit}:{query}"),
            )),
        }
    }

    fn playback_options(self) -> (&'static str, &'static str) {
        match self {
            Self::Bandcamp => (
                "Bandcamp",
                "bestaudio[protocol=https]/bestaudio[protocol=http]",
            ),
            Self::YoutubeMusic => ("youtube", "bestaudio[protocol=https][ext=m4a]"),
            Self::Soundcloud => (
                "soundcloud",
                concat!(
                    "bestaudio[format_id^=hls_][format_id!*=_preview][format_note!=?Premium]/",
                    "bestaudio[format_id^=http_][format_id!*=_preview][format_note!=?Premium]",
                ),
            ),
            Self::Link => (
                "default,-generic,-(?i:youtube.*|soundcloud.*|bandcamp.*)",
                concat!(
                    "bestaudio[protocol=https][ext~='^(m4a|mp3|aac|flac|ogg|wav)$']/",
                    "bestaudio[protocol=http][ext~='^(m4a|mp3|aac|flac|ogg|wav)$']/",
                    "bestaudio[protocol^=m3u8]/best[protocol^=m3u8]",
                ),
            ),
        }
    }

    fn valid_id(self, id: &str) -> bool {
        match self {
            Self::Bandcamp | Self::Link => false,
            Self::YoutubeMusic => {
                id.len() == 11
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            }
            Self::Soundcloud => {
                id.len() <= 20 && !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit())
            }
        }
    }

    fn id_url(self, id: &str) -> Option<Url> {
        if !self.valid_id(id) {
            return None;
        }
        match self {
            Self::Bandcamp | Self::Link => None,
            Self::YoutubeMusic => {
                Url::parse(&format!("https://music.youtube.com/watch?v={id}")).ok()
            }
            Self::Soundcloud => Url::parse(&format!("https://api.soundcloud.com/tracks/{id}")).ok(),
        }
    }

    fn track_url(self, target: &str) -> Result<Url, CoreError> {
        if self == Self::Bandcamp {
            return bandcamp_track_url(target);
        }
        if self == Self::Link {
            return public_link_url(target);
        }

        let invalid = || {
            CoreError::InvalidTarget(format!(
                "expected a {} track ID or HTTPS track link",
                self.name()
            ))
        };
        if let Some((prefix, id)) = target.split_once(':') {
            if prefix == self.name() {
                return self.id_url(id).ok_or_else(invalid);
            }
        }
        let mut url = Url::parse(target).map_err(|_| invalid())?;
        if !is_https_page(&url) {
            return Err(invalid());
        }
        let host = url.domain().map(|host| host.trim_end_matches('.'));
        match (self, host) {
            (Self::YoutubeMusic, Some("youtu.be")) => self
                .id_url(url.path().trim_matches('/'))
                .ok_or_else(invalid),
            (Self::YoutubeMusic, _) if named_link_source(&url) == Some(YOUTUBE_MUSIC_SOURCE) => {
                if url.path() == "/watch" {
                    return url
                        .query_pairs()
                        .find(|(key, _)| key == "v")
                        .and_then(|(_, id)| self.id_url(&id))
                        .ok_or_else(invalid);
                }
                url.path()
                    .strip_prefix("/embed/")
                    .or_else(|| url.path().strip_prefix("/shorts/"))
                    .and_then(|id| self.id_url(id.trim_end_matches('/')))
                    .ok_or_else(invalid)
            }
            (Self::Soundcloud, Some("api.soundcloud.com" | "api-v2.soundcloud.com")) => url
                .path()
                .strip_prefix("/tracks/")
                .and_then(|id| self.id_url(id))
                .ok_or_else(invalid),
            (
                Self::Soundcloud,
                Some("soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"),
            ) if url
                .path()
                .trim_matches('/')
                .split_once('/')
                .is_some_and(|(artist, track)| {
                    !artist.is_empty() && !track.is_empty() && !track.contains('/')
                }) =>
            {
                url.set_query(None);
                url.set_fragment(None);
                Ok(url)
            }
            _ => Err(invalid()),
        }
    }
}

fn is_https_page(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn public_link_url(target: &str) -> Result<Url, CoreError> {
    let invalid =
        || CoreError::InvalidTarget("yt-dlp link playback requires a public HTTPS URL".to_string());
    let url = Url::parse(target).map_err(|_| invalid())?;
    let public_domain = url.domain().is_some_and(|host| {
        let host = host.trim_end_matches('.');
        host.contains('.')
            && ![".localhost", ".local", ".internal"]
                .iter()
                .any(|suffix| host.ends_with(suffix))
    });
    if !public_domain || !is_https_page(&url) || named_link_source(&url).is_some() {
        return Err(invalid());
    }
    Ok(url)
}

fn bandcamp_track_url(target: &str) -> Result<Url, CoreError> {
    let invalid =
        || CoreError::InvalidTarget("Bandcamp playback requires an HTTPS track link".to_string());
    let mut url = Url::parse(target).map_err(|_| invalid())?;
    let is_track = url
        .path()
        .trim_end_matches('/')
        .strip_prefix("/track/")
        .is_some_and(|slug| !slug.is_empty() && !slug.contains('/'));
    let is_artist_host = url
        .domain()
        .is_some_and(|host| host.trim_end_matches('.').ends_with(".bandcamp.com"));
    if !is_artist_host || !is_https_page(&url) || !is_track {
        return Err(invalid());
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Kills the extractor's whole process group unless disarmed. yt-dlp starts helpers of its own
/// (ffmpeg, a JavaScript runtime); `kill_on_drop` only reaches the child, so a timed-out or
/// dropped extraction would leave them running.
#[cfg(unix)]
struct KillGroup(Option<u32>);

/// Windows has no process groups to signal here: a timed-out extraction ends the child only.
#[cfg(not(unix))]
struct KillGroup;

impl KillGroup {
    #[cfg(unix)]
    fn new(pid: Option<u32>) -> Self {
        Self(pid)
    }

    #[cfg(not(unix))]
    fn new(_pid: Option<u32>) -> Self {
        Self
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.0 = None;
        }
    }
}

#[cfg(unix)]
impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
            // The child leads its own group (`process_group(0)`), so its pid is the group id.
            // SAFETY: kill has no memory-safety requirements.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

async fn extractor_output(mut command: Command, site: Site) -> Result<Vec<u8>, CoreError> {
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound => site.disabled(MISSING_YTDLP),
            _ => CoreError::Network("could not start yt-dlp".to_string()),
        })?;
    let mut group = KillGroup::new(child.id());
    let process_error = |_| CoreError::Network("could not read yt-dlp output".to_string());
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Network("could not open yt-dlp stdout".to_string()))?;
    let mut output = Vec::new();
    stdout
        .take(MAX_OUTPUT_BYTES + 1)
        .read_to_end(&mut output)
        .await
        .map_err(process_error)?;
    if output.len() as u64 > MAX_OUTPUT_BYTES {
        return Err(CoreError::Network(
            "yt-dlp output exceeded the size limit".to_string(),
        ));
    }
    let status = child.wait().await.map_err(process_error)?;
    group.disarm();
    if !status.success() {
        return Err(CoreError::Network(format!(
            "yt-dlp could not open the requested {} content",
            site.name()
        )));
    }
    Ok(output)
}

#[derive(Deserialize)]
struct SearchOutput {
    entries: Vec<Option<SearchEntry>>,
}

#[derive(Deserialize)]
struct SearchEntry {
    #[serde(default)]
    id: serde_json::Value,
    #[serde(flatten)]
    info: TrackInfo,
}

impl SearchEntry {
    fn into_track(self, site: Site) -> Option<TrackRef> {
        let id = match self.id {
            serde_json::Value::String(id) => id,
            serde_json::Value::Number(id) if id.is_u64() => id.to_string(),
            _ => return None,
        };
        let id = id
            .strip_prefix("soundcloud:tracks:")
            .filter(|_| site == Site::Soundcloud)
            .unwrap_or(&id);
        if !site.valid_id(id) || !self.info.is_public() {
            return None;
        }
        let (metadata, duration_ms) = self.info.into_metadata();
        Some(TrackRef {
            id: format!("{}:{id}", site.name()),
            source: site.name().to_string(),
            title: metadata.title.filter(|title| !title.trim().is_empty())?,
            artist: metadata.artist,
            album: metadata.album,
            license: None,
            duration_ms,
        })
    }
}

#[derive(Deserialize)]
struct ExtractedTrack {
    #[serde(rename = "_type")]
    kind: Option<String>,
    url: String,
    protocol: String,
    ext: Option<String>,
    format_id: Option<String>,
    format_note: Option<String>,
    has_drm: Option<bool>,
    extractor: Option<String>,
    webpage_url: Option<String>,
    http_headers: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    info: TrackInfo,
}

#[derive(Deserialize)]
struct TrackInfo {
    track: Option<String>,
    title: Option<String>,
    artist: Option<String>,
    artists: Option<Vec<String>>,
    uploader: Option<String>,
    album: Option<String>,
    duration: Option<f64>,
    availability: Option<String>,
}

impl TrackInfo {
    fn is_public(&self) -> bool {
        matches!(
            self.availability.as_deref(),
            None | Some("public" | "unlisted")
        )
    }

    fn into_metadata(self) -> (TrackMetadata, Option<u64>) {
        let duration_ms = self
            .duration
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .and_then(|duration| u64::try_from(duration.as_millis()).ok());
        (
            TrackMetadata {
                title: self.track.or(self.title),
                artist: self
                    .artist
                    .or_else(|| self.artists.and_then(|artists| artists.into_iter().next()))
                    .or(self.uploader),
                album: self.album,
            },
            duration_ms,
        )
    }
}

impl ExtractedTrack {
    fn is_generic_link(&self) -> bool {
        let Some(extractor) = self.extractor.as_deref() else {
            return false;
        };
        let extractor = extractor.to_ascii_lowercase();
        !extractor.is_empty()
            && !["generic", "youtube", "soundcloud", "bandcamp"]
                .iter()
                .any(|site| extractor.starts_with(site))
            && self
                .webpage_url
                .as_deref()
                .and_then(|url| public_link_url(url).ok())
                .is_some()
    }

    fn into_stream(self, site: Site) -> Result<StreamSpec, CoreError> {
        let invalid =
            || CoreError::Network("yt-dlp did not return a single HTTP audio stream".to_string());
        let url = Url::parse(&self.url).map_err(|_| invalid())?;
        let format = self.format_id.as_deref().unwrap_or_default();
        let hls = matches!(self.protocol.as_str(), "m3u8" | "m3u8_native")
            && match site {
                Site::Soundcloud => format.starts_with("hls_"),
                Site::Link => true,
                _ => false,
            };
        if (!hls && !matches!(self.protocol.as_str(), "http" | "https"))
            || !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || self.kind.as_deref().is_some_and(|kind| kind != "video")
            || !self.info.is_public()
            || self.has_drm == Some(true)
            || (matches!(site, Site::Soundcloud | Site::Link)
                && (format.to_ascii_lowercase().contains("preview")
                    || format.starts_with("hls-aes")
                    || self.format_note.as_deref() == Some("Premium")))
            || (site == Site::Link && !self.is_generic_link())
        {
            return Err(invalid());
        }

        let headers = self
            .http_headers
            .unwrap_or_default()
            .into_iter()
            .filter(|(key, _)| {
                ["user-agent", "referer", "origin"]
                    .iter()
                    .any(|header| key.eq_ignore_ascii_case(header))
            })
            .collect();
        let content_type = if hls {
            Some(crate::audio::HLS_CONTENT_TYPE)
        } else {
            self.ext.as_deref().and_then(guess_audio_mime)
        };
        let (metadata, duration_ms) = self.info.into_metadata();

        Ok(StreamSpec {
            source: site.name().to_string(),
            url: url.into(),
            headers,
            server_auth: None,
            expiry: None,
            content_type: content_type.map(str::to_string),
            metadata: Some(metadata),
            duration_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{bandcamp_track_url, ExtractedTrack, Site};

    #[test]
    fn restricts_and_normalizes_bandcamp_track_links() {
        let track = bandcamp_track_url("https://artist.bandcamp.com/track/song?from=artist#player")
            .unwrap();
        assert_eq!(track.as_str(), "https://artist.bandcamp.com/track/song");
        for invalid in [
            "https://artist.bandcamp.com/album/title",
            "https://artist.bandcamp.com.evil.example/track/song",
            "https://name:password@artist.bandcamp.com/track/song",
            "https://artist.bandcamp.com:8080/track/song",
            "http://artist.bandcamp.com/track/song",
        ] {
            assert!(bandcamp_track_url(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn accepts_progressive_audio_and_filters_extractor_headers() {
        let track: ExtractedTrack = serde_json::from_str(
            r#"{
                "_type": "video", "url": "https://t4.bcbits.com/stream/song?token=signature",
                "protocol": "https", "track": "Song", "title": "Artist - Song",
                "artists": ["Artist"], "album": "Album", "duration": 1.25, "ext": "mp3",
                "http_headers": {"User-Agent": "test agent", "Cookie": "secret", "Range": "bytes=2-"}
            }"#,
        )
        .unwrap();
        let spec = track.into_stream(Site::Bandcamp).unwrap();
        let metadata = spec.metadata.unwrap();
        assert_eq!(spec.source, "bandcamp");
        assert_eq!(spec.duration_ms, Some(1250));
        assert_eq!(spec.content_type.as_deref(), Some("audio/mpeg"));
        assert_eq!(metadata.title.as_deref(), Some("Song"));
        assert_eq!(metadata.artist.as_deref(), Some("Artist"));
        assert_eq!(metadata.album.as_deref(), Some("Album"));
        assert_eq!(
            spec.headers,
            [("User-Agent".into(), "test agent".into())].into()
        );
    }

    #[test]
    fn rejects_playlists_manifests_and_non_http_streams() {
        for (kind, url, protocol) in [
            ("playlist", "https://example.com/list", "https"),
            ("video", "https://example.com/stream.m3u8", "m3u8_native"),
            ("video", "file:///music/song.wav", "file"),
            ("video", "https://user:secret@example.com/song.mp3", "https"),
        ] {
            let track: ExtractedTrack = serde_json::from_value(serde_json::json!({
                "_type": kind, "url": url, "protocol": protocol
            }))
            .unwrap();
            let err = track.into_stream(Site::Bandcamp).unwrap_err().to_string();
            assert!(!err.contains(url));
        }
    }

    #[test]
    fn only_accepts_public_full_length_soundcloud_hls() {
        for (format, availability, drm, accepted) in [
            ("hls_aac_160k", "public", false, true),
            ("hls_aac_160k_preview", "public", false, false),
            ("hls-aes_aac_160k", "public", false, false),
            ("hls_aac_160k", "subscriber_only", false, false),
            ("hls_aac_160k", "public", true, false),
        ] {
            let track: ExtractedTrack = serde_json::from_value(serde_json::json!({
                "url":"https://example.com/playlist.m3u8", "protocol":"m3u8_native",
                "format_id":format, "availability":availability, "has_drm":drm,
            }))
            .unwrap();
            let stream = track.into_stream(Site::Soundcloud);
            assert_eq!(stream.is_ok(), accepted, "{format} {availability} {drm}");
            if let Ok(stream) = stream {
                assert_eq!(
                    stream.content_type.as_deref(),
                    Some(crate::audio::HLS_CONTENT_TYPE)
                );
            }
        }
    }
}

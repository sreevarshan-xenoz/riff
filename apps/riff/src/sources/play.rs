//! From what a source resolved a song to, to how the player gets its audio.

use std::path::PathBuf;

use riff_core::source::StreamSpec;
use url::Url;

use super::hub::Error;
use super::{LOCAL, RADIO};

/// How a song's audio is fetched.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// A file at an address: fetched in ranges when the server serves them, whole when not.
    Http { url: String, duration_ms: u64 },
    /// A station: a stream with no end and no length.
    Live { url: String, headers: Vec<(String, String)> },
    /// A file on this computer.
    File { path: PathBuf, duration_ms: u64 },
}

/// How `spec`'s audio is fetched, or why it can't be played.
pub fn plan(spec: &StreamSpec) -> Result<Plan, Error> {
    let mut url = Url::parse(&spec.url).map_err(|_| Error::new("invalid_target", "the source gave no playable address"))?;
    let duration_ms = spec.duration_ms.unwrap_or(0);
    match url.scheme() {
        "file" if spec.source == LOCAL => {
            let path = url.to_file_path().map_err(|()| Error::new("invalid_target", "not a file on this computer"))?;
            return Ok(Plan::File { path, duration_ms });
        }
        "http" | "https" => {}
        _ => return Err(Error::new("invalid_target", "the source gave no playable address")),
    }
    let content_type = spec.content_type.as_deref().unwrap_or("").to_ascii_lowercase();
    if content_type.contains("mpegurl") || url.path().to_ascii_lowercase().ends_with(".m3u8") {
        return Err(Error::new("decode_error", "this is an HLS stream (.m3u8), which Riff can't play from these sources yet"));
    }
    if let Some(auth) = &spec.server_auth {
        auth.apply(&mut url).map_err(|e| Error::from_core(&e))?;
        // Jellyfin takes its token as `api_key` in the address, where the player has no
        // header to put it in.
        if let Some(token) = auth.authorization().and_then(|v| v.to_str().ok()).and_then(token_of) {
            url.query_pairs_mut().append_pair("api_key", token);
        }
    }
    if spec.source == RADIO {
        let headers = spec.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        return Ok(Plan::Live { url: url.into(), headers });
    }
    Ok(Plan::Http { url: url.into(), duration_ms })
}

/// The token in a Jellyfin authorization header: `MediaBrowser Token="…", Client="…"`.
fn token_of(header: &str) -> Option<&str> {
    let rest = header.split_once("Token=\"")?.1;
    let token = rest.split_once('"')?.0;
    (!token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn spec(source: &str, url: &str) -> StreamSpec {
        StreamSpec { source: source.into(), url: url.into(), headers: BTreeMap::new(), server_auth: None, expiry: None, content_type: None, metadata: None, duration_ms: Some(1500) }
    }

    #[test]
    fn a_file_over_http_is_fetched_by_range_with_the_length_the_source_gave() {
        assert_eq!(plan(&spec("audius", "https://cdn.example.com/a.mp3")).unwrap(), Plan::Http { url: "https://cdn.example.com/a.mp3".into(), duration_ms: 1500 });
    }

    #[test]
    fn a_station_is_live_and_carries_the_headers_it_asked_for() {
        let mut s = spec("radio", "http://radio.example.com/stream");
        s.headers.insert("icy-metadata".into(), "1".into());
        assert_eq!(plan(&s).unwrap(), Plan::Live { url: "http://radio.example.com/stream".into(), headers: vec![("icy-metadata".into(), "1".into())] });
    }

    #[test]
    fn hls_is_refused_with_a_reason_not_played_as_noise() {
        let mut s = spec("radio", "https://radio.example.com/live.m3u8");
        assert_eq!(plan(&s).unwrap_err().code, "decode_error");
        s.url = "https://radio.example.com/live".into();
        s.content_type = Some("application/vnd.apple.mpegurl".into());
        assert_eq!(plan(&s).unwrap_err().code, "decode_error");
    }

    #[test]
    fn only_a_local_song_may_be_a_file_and_nothing_else_is_an_address() {
        // `file:///music/..` has no drive letter, so it isn't a path on Windows.
        let file = Url::from_file_path(std::env::temp_dir().join("a.flac")).unwrap();
        assert!(matches!(plan(&spec("local", file.as_str())), Ok(Plan::File { .. })));
        assert_eq!(plan(&spec("audius", "file:///etc/passwd")).unwrap_err().code, "invalid_target");
        assert_eq!(plan(&spec("audius", "ftp://x.example.com/a")).unwrap_err().code, "invalid_target");
        assert_eq!(plan(&spec("audius", "not a url")).unwrap_err().code, "invalid_target");
    }

    #[test]
    fn a_jellyfin_token_is_read_from_its_header() {
        assert_eq!(token_of(r#"MediaBrowser Client="Riff", Token="abc123", Version="1""#), Some("abc123"));
        assert_eq!(token_of("Basic abc"), None);
        assert_eq!(token_of(r#"MediaBrowser Token="""#), None);
    }
}

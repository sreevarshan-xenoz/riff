use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use symphonia::core::io::MediaSource;
use url::Url;

use crate::audio::http_source::Cancel;
use crate::external::find_executable;
use crate::netrule::Lookup;
use crate::source::StreamSpec;
use crate::CoreError;

const CHUNK_SIZE: usize = 16 * 1024;
const BUFFER_CHUNKS: usize = 4;
const MAX_PLAYLIST_BYTES: usize = 1024 * 1024;
/// Playlists listed inside playlists are followed this many levels deep, and no further.
const MAX_DEPTH: usize = 3;
/// At most this many playlists are read for one stream.
const MAX_PLAYLISTS: usize = 16;
/// How often a wait looks at the deadline and the cancel check.
const POLL: Duration = Duration::from_millis(50);

/// Streams public, unencrypted HLS audio from FFmpeg as forward-only FLAC.
pub(super) struct HlsMediaSource {
    child: Child,
    reader: Option<JoinHandle<()>>,
    chunks: Mutex<Option<mpsc::Receiver<io::Result<Vec<u8>>>>>,
    pending: Cursor<Vec<u8>>,
    timeout: Duration,
    /// While set, a wait for the first audio gives up when it says so (deadline, cancelled play).
    limit: Arc<Mutex<Option<Cancel>>>,
}

impl HlsMediaSource {
    pub(super) fn open(
        spec: &StreamSpec,
        timeout: Duration,
        allow: &[SocketAddr],
        cancel: &Cancel,
    ) -> Result<Self, CoreError> {
        let url = url::Url::parse(&spec.url)
            .map_err(|_| CoreError::InvalidTarget("invalid HLS stream URL".to_string()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(CoreError::InvalidTarget(
                "HLS streams require an HTTP or HTTPS URL without credentials".to_string(),
            ));
        }

        // The headers FFmpeg will send, so the playlist is fetched as it will fetch it.
        let sent: Vec<(String, String)> = spec
            .headers
            .iter()
            .filter(|(name, value)| {
                ["user-agent", "referer", "origin"]
                    .iter()
                    .any(|allowed| name.eq_ignore_ascii_case(allowed))
                    && reqwest::header::HeaderValue::from_str(value).is_ok()
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();

        // FFmpeg follows redirects and playlist-internal URLs on its own, so look first: fetch the
        // playlist through the guarded client and refuse unless every URL in it (and in the
        // playlists it lists, a few levels deep) is public. FFmpeg is then given the final URL.
        let lookup = crate::netrule::system_lookup();
        let fetch = |url: &url::Url| fetch_playlist(url, allow, timeout, &lookup, &sent, cancel);
        let (url, text) = fetch(&url)?;
        check_playlist(&url, &text, allow, &lookup, &fetch)?;
        if cancel.is_cancelled() {
            return Err(CoreError::Network(
                "opening the HLS stream was cancelled".into(),
            ));
        }

        let configured = std::env::var_os("RIFF_FFMPEG_PATH")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let executable = find_executable("ffmpeg", configured.as_deref()).ok_or_else(|| {
            CoreError::SourceDisabled {
                provider: spec.source.clone(),
                reason: "HLS playback requires FFmpeg on PATH or RIFF_FFMPEG_PATH".to_string(),
            }
        })?;

        let mut command = Command::new(executable);
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-f",
            "hls",
            "-protocol_whitelist",
            "http,https,tcp,tls",
            "-rw_timeout",
            &timeout.as_micros().to_string(),
        ]);
        if url.scheme() == "https" {
            command.args(["-tls_verify", "1"]);
        }
        let mut headers = String::new();
        for (name, value) in &sent {
            headers.push_str(name);
            headers.push_str(": ");
            headers.push_str(value);
            headers.push_str("\r\n");
        }
        if !headers.is_empty() {
            command.args(["-headers", &headers]);
        }
        let mut child = command
            .args([
                "-i",
                url.as_str(),
                "-map",
                "0:a:0",
                "-c:a",
                "flac",
                "-f",
                "flac",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                CoreError::Network("could not start FFmpeg for HLS playback".to_string())
            })?;

        let (send, receive) = mpsc::sync_channel(BUFFER_CHUNKS);
        let Some(mut stdout) = child.stdout.take() else {
            stop(&mut child);
            return Err(CoreError::Network(
                "could not open FFmpeg stdout".to_string(),
            ));
        };
        let reader = thread::Builder::new()
            .name("riff-hls-stream".to_string())
            .spawn(move || loop {
                let mut chunk = vec![0; CHUNK_SIZE];
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(size) => {
                        chunk.truncate(size);
                        if send.send(Ok(chunk)).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = send.send(Err(err));
                        break;
                    }
                }
            });
        let reader = reader.inspect_err(|_| stop(&mut child))?;
        Ok(Self {
            child,
            reader: Some(reader),
            chunks: Mutex::new(Some(receive)),
            pending: Cursor::new(Vec::new()),
            limit: Arc::new(Mutex::new(Some(cancel.clone()))),
            timeout,
        })
    }
}

impl Read for HlsMediaSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.pending.read(buffer)?;
        if count != 0 || buffer.is_empty() {
            return Ok(count);
        }
        let channels = self.chunks.get_mut().unwrap_or_else(|err| err.into_inner());
        let Some(chunks) = channels else { return Ok(0) };
        let mut waited = Duration::ZERO;
        let result = loop {
            match chunks.recv_timeout(POLL) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    waited += POLL;
                    let ended = self
                        .limit
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .as_ref()
                        .is_some_and(Cancel::is_cancelled);
                    if ended || waited >= self.timeout {
                        stop(&mut self.child);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            if ended {
                                "opening the HLS stream took too long or was cancelled"
                            } else {
                                "HLS audio timed out"
                            },
                        ));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if self.child.wait()?.success() {
                        return Ok(0);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "FFmpeg could not play the HLS stream",
                    ));
                }
            }
        };
        self.pending = Cursor::new(result?);
        self.pending.read(buffer)
    }
}

impl HlsMediaSource {
    /// Lets the caller lift the open limit once the stream has been probed.
    pub(super) fn limit_handle(&self) -> Arc<Mutex<Option<Cancel>>> {
        Arc::clone(&self.limit)
    }
}

impl Seek for HlsMediaSource {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "HLS stream is forward-only",
        ))
    }
}

impl MediaSource for HlsMediaSource {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

impl Drop for HlsMediaSource {
    fn drop(&mut self) {
        self.chunks
            .get_mut()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        stop(&mut self.child);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Reads another playlist: its final URL and text.
type Fetch<'a> = dyn Fn(&Url) -> Result<(Url, String), CoreError> + 'a;

/// One URL a playlist points at.
struct Reference {
    url: Url,
    /// Another playlist (a variant or a rendition), worth reading in turn.
    playlist: bool,
}

fn unparsable() -> CoreError {
    CoreError::InvalidTarget("the HLS playlist has a URL that cannot be read".into())
}

fn is_uri_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("URI") || name.to_ascii_uppercase().ends_with("-URI")
}

/// The URL-carrying attributes (`URI`, `SERVER-URI`) of a tag's attribute list. The list is
/// parsed as `NAME=VALUE` pairs with quotes honoured (a comma inside quotes does not split, and a
/// `URI=` inside a quoted value is not an attribute). Tolerates spaces around `=`, single quotes
/// and unquoted values, and a valueless token between pairs does not hide the pairs after it. A
/// list that cannot be parsed (an unbalanced quote, text after a closing quote) or a URL
/// attribute with no value is an error, never skipped.
fn tag_uris(tag: &str) -> Result<Vec<String>, CoreError> {
    let Some((_, list)) = tag.split_once(':') else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let mut rest = list;
    loop {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        if rest.is_empty() {
            break;
        }
        let end = rest.find(['=', ',']).unwrap_or(rest.len());
        let uri_like = is_uri_name(rest[..end].trim());
        if !rest[end..].starts_with('=') {
            // A token with no value: harmless, unless it names a URL.
            if uri_like {
                return Err(unparsable());
            }
            rest = &rest[end..];
            continue;
        }
        let after = rest[end + 1..].trim_start();
        let (value, next) = match after.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let inner = &after[1..];
                let close = inner.find(quote).ok_or_else(unparsable)?;
                let tail = inner[close + 1..].trim_start();
                if !(tail.is_empty() || tail.starts_with(',')) {
                    return Err(unparsable());
                }
                (&inner[..close], tail)
            }
            _ => after.split_once(',').unwrap_or((after, "")),
        };
        if uri_like {
            if value.trim().is_empty() {
                return Err(unparsable());
            }
            found.push(value.trim().to_string());
        }
        rest = next;
    }
    Ok(found)
}

/// Every URL in an HLS playlist: the non-comment lines, and the URL attributes of every
/// `#EXT-X-` tag (keys, maps, renditions, hints, date ranges, steering). Anything that does not
/// parse is an error: fail closed.
fn playlist_references(base: &Url, text: &str) -> Result<Vec<Reference>, CoreError> {
    if !text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U")
    {
        return Err(CoreError::InvalidTarget("not an HLS playlist".into()));
    }
    let mut found = Vec::new();
    // Set by a stream tag and kept across comments and other tags until its URL line.
    let mut variant_next = false;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(tag) = line.strip_prefix('#') {
            if !tag.starts_with("EXT-X-") {
                continue;
            }
            if tag.starts_with("EXT-X-STREAM-INF") {
                variant_next = true;
            }
            let playlist = tag.starts_with("EXT-X-MEDIA")
                || tag.starts_with("EXT-X-I-FRAME-STREAM-INF")
                || tag.starts_with("EXT-X-RENDITION-REPORT");
            for value in tag_uris(tag)? {
                found.push(Reference {
                    url: base.join(&value).map_err(|_| unparsable())?,
                    playlist,
                });
            }
        } else {
            let url = base.join(line).map_err(|_| unparsable())?;
            let playlist = variant_next || url.path().to_ascii_lowercase().ends_with(".m3u8");
            variant_next = false;
            found.push(Reference { url, playlist });
        }
    }
    Ok(found)
}

/// Refuses a URL that is internal, by its address or by the addresses its name resolves to.
fn check_reference(url: &Url, allow: &[SocketAddr], lookup: &Lookup) -> Result<(), CoreError> {
    crate::netrule::check_url(url, allow)?;
    if let Some(url::Host::Domain(name)) = url.host() {
        // A name that does not resolve is refused too: FFmpeg would resolve it itself later.
        let addrs = lookup(name).map_err(|_| crate::netrule::Refused)?;
        if addrs.is_empty()
            || addrs
                .iter()
                .any(|addr| crate::netrule::is_internal(addr.ip()))
        {
            return Err(crate::netrule::Refused.into());
        }
    }
    Ok(())
}

/// Checks every URL in `text`, then in the playlists it lists (fetched with `fetch`), down to
/// [`MAX_DEPTH`] levels and [`MAX_PLAYLISTS`] playlists. Beyond those limits it refuses.
fn check_playlist(
    base: &Url,
    text: &str,
    allow: &[SocketAddr],
    lookup: &Lookup,
    fetch: &Fetch,
) -> Result<(), CoreError> {
    check_reference(base, allow, lookup)?;
    let mut pending = std::collections::VecDeque::from([(base.clone(), text.to_string(), 0)]);
    // Playlists already read: siblings that report each other (LL-HLS) or themselves must not
    // count as nesting.
    let mut visited = std::collections::HashSet::from([base.to_string()]);
    let mut fetched = 0;
    while let Some((url, text, depth)) = pending.pop_front() {
        for reference in playlist_references(&url, &text)? {
            check_reference(&reference.url, allow, lookup)?;
            if !reference.playlist || !visited.insert(reference.url.to_string()) {
                continue;
            }
            fetched += 1;
            if depth >= MAX_DEPTH || fetched > MAX_PLAYLISTS {
                return Err(CoreError::InvalidTarget(
                    "the HLS playlist nests or lists too many playlists".into(),
                ));
            }
            let (nested, body) = fetch(&reference.url)?;
            check_reference(&nested, allow, lookup)?;
            visited.insert(nested.to_string());
            pending.push_back((nested, body, depth + 1));
        }
    }
    Ok(())
}

/// Reads a playlist (at most 1 MiB) through the guarded client, following redirects under the
/// address rule and sending the headers FFmpeg will send. Gives up when `stop` says so.
fn fetch_playlist(
    url: &Url,
    allow: &[SocketAddr],
    timeout: Duration,
    lookup: &Lookup,
    headers: &[(String, String)],
    stop: &Cancel,
) -> Result<(Url, String), CoreError> {
    let (url, allow, lookup) = (url.clone(), allow.to_vec(), lookup.clone());
    let (headers, stop) = (headers.to_vec(), stop.clone());
    // Its own thread and runtime: the caller may already be inside one.
    thread::Builder::new()
        .name("riff-hls-playlist".to_string())
        .spawn(move || {
            let network = |what: &str| CoreError::Network(format!("HLS playlist {what}"));
            let mut sent = reqwest::header::HeaderMap::new();
            for (name, value) in &headers {
                if let (Ok(name), Ok(value)) = (
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                    reqwest::header::HeaderValue::from_str(value),
                ) {
                    sent.insert(name, value);
                }
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .map_err(|_| network("could not be requested"))?;
            let fetch = async {
                let client = crate::netrule::guard_with(
                    reqwest::Client::builder()
                        .user_agent("riff/0.1")
                        .default_headers(sent)
                        .connect_timeout(timeout)
                        .timeout(timeout),
                    allow.clone(),
                    lookup,
                )
                .build()
                .map_err(|_| network("could not be requested"))?;
                crate::netrule::check_url(&url, &allow)?;
                let mut response = client.get(url).send().await.map_err(|err| {
                    if crate::netrule::was_refused(&err) {
                        crate::netrule::Refused.into()
                    } else {
                        network("request failed")
                    }
                })?;
                if !response.status().is_success() {
                    return Err(network("request was refused"));
                }
                let final_url = response.url().clone();
                let mut body = Vec::new();
                while let Some(chunk) =
                    response.chunk().await.map_err(|_| network("read failed"))?
                {
                    if chunk.len() > MAX_PLAYLIST_BYTES - body.len() {
                        return Err(network("is too large"));
                    }
                    body.extend_from_slice(&chunk);
                }
                let text = String::from_utf8(body).map_err(|_| network("is not text"))?;
                Ok((final_url, text))
            };
            let stopped = async {
                while !stop.is_cancelled() {
                    tokio::time::sleep(POLL).await;
                }
            };
            runtime.block_on(async {
                tokio::select! {
                    done = fetch => done,
                    () = stopped => Err(network("request was cancelled or took too long")),
                }
            })
        })
        .map_err(|_| CoreError::Network("could not start the HLS playlist request".into()))?
        .join()
        .map_err(|_| CoreError::Network("the HLS playlist request failed".into()))?
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn lookup(map: &'static [(&'static str, [u8; 4])]) -> Lookup {
        Arc::new(move |host| {
            map.iter()
                .find(|(name, _)| *name == host)
                .map(|(_, ip)| vec![SocketAddr::from((*ip, 0))])
                .ok_or_else(|| io::Error::other("no such host"))
        })
    }

    const HOSTS: &[(&str, [u8; 4])] = &[
        ("cdn.example", [93, 184, 216, 34]),
        ("inside.example", [10, 0, 0, 7]),
        ("meta.example", [169, 254, 169, 254]),
        ("tailnet.example", [100, 100, 100, 200]),
    ];

    /// `playlists` maps the end of a URL to the playlist text served there.
    fn check(text: &str, playlists: &[(&str, &str)]) -> Result<(), CoreError> {
        let base = Url::parse("https://cdn.example/live/master.m3u8").unwrap();
        let fetch = |url: &Url| {
            playlists
                .iter()
                .find(|(path, _)| url.as_str().ends_with(path))
                .map(|(_, body)| (url.clone(), (*body).to_string()))
                .ok_or_else(|| CoreError::Network("unexpected fetch".into()))
        };
        check_playlist(&base, text, &[], &lookup(HOSTS), &fetch)
    }

    const BAD_SEGMENT: &str = "#EXTM3U\n#EXTINF:4,\nhttp://10.1.1.1/seg.ts\n";
    const GOOD: &str = "#EXTM3U\n#EXTINF:4,\nseg.ts\n";

    #[test]
    fn a_public_playlist_passes() {
        let media = "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\nseg1.ts\n#EXTINF:4,\nhttps://cdn.example/seg2.ts\n";
        assert!(check(media, &[]).is_ok());
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n";
        assert!(check(master, &[("low.m3u8", media)]).is_ok());
    }

    #[test]
    fn every_kind_of_inside_reference_is_refused() {
        for (what, text) in [
            ("segment by address", "#EXTM3U\n#EXTINF:4,\nhttp://169.254.169.254/latest/meta-data/\n"),
            ("segment by tailnet address", "#EXTM3U\n#EXTINF:4,\nhttp://100.100.100.200/x.ts\n"),
            ("segment by name", "#EXTM3U\n#EXTINF:4,\nhttps://inside.example/seg.ts\n"),
            ("segment by metadata name", "#EXTM3U\n#EXTINF:4,\nhttps://meta.example/seg.ts\n"),
            ("name that does not resolve", "#EXTM3U\n#EXTINF:4,\nhttps://nowhere.example/seg.ts\n"),
            ("key", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://10.0.0.1/key\"\n#EXTINF:4,\na.ts\n"),
            ("session key", "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"http://10.0.0.1/key\"\n"),
            ("map", "#EXTM3U\n#EXT-X-MAP:URI=\"https://inside.example/init.mp4\"\n#EXTINF:4,\na.ts\n"),
            ("preload hint", "#EXTM3U\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"http://10.0.0.9/part.ts\"\n"),
            ("date range", "#EXTM3U\n#EXT-X-DATERANGE:ID=\"a\",START-DATE=\"x\",URI=\"http://10.0.0.9/ad\"\n"),
            ("content steering", "#EXTM3U\n#EXT-X-CONTENT-STEERING:SERVER-URI=\"http://10.0.0.9/steer\"\n"),
            ("spaces around the equals sign", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI = \"http://10.0.0.1/key\"\n"),
            ("single quotes", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI='http://10.0.0.1/key'\n"),
            ("unquoted", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=http://10.0.0.1/key\n"),
            ("file scheme", "#EXTM3U\n#EXTINF:4,\nfile:///etc/passwd\n"),
            ("URI without a URL", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI\n"),
            ("empty URI", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"\"\n"),
            ("unterminated attribute", "#EXTM3U\n#EXT-X-KEY:URI=\"http://cdn.example/key\n"),
            ("unparsable line", "#EXTM3U\n#EXTINF:4,\nhttp://[::1\n"),
            ("not a playlist", "hello\nhttps://cdn.example/a.ts\n"),
        ] {
            assert!(check(text, &[]).is_err(), "{what} was accepted");
        }
    }

    #[test]
    fn a_title_that_mentions_uri_is_not_an_attribute() {
        assert!(check("#EXTM3U\n#EXTINF:4,A song about a URI\nseg.ts\n", &[]).is_ok());
        assert!(check(
            "#EXTM3U\n# a comment with URI=\"http://10.0.0.1/\"\nseg.ts\n",
            &[]
        )
        .is_ok());
    }

    #[test]
    fn variant_and_rendition_playlists_are_read_and_their_urls_checked() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"audio.m3u8\"\n";
        assert!(check(master, &[("low.m3u8", GOOD), ("audio.m3u8", BAD_SEGMENT)]).is_err());
        assert!(check(master, &[("low.m3u8", GOOD), ("audio.m3u8", GOOD)]).is_ok());
        // A variant that cannot be read is a refusal too.
        assert!(check(master, &[("low.m3u8", GOOD)]).is_err());
        let report = "#EXTM3U\n#EXT-X-RENDITION-REPORT:URI=\"https://cdn.example/other\"\n";
        assert!(check(report, &[("/other", BAD_SEGMENT)]).is_err());
    }

    #[test]
    fn a_variant_url_is_a_playlist_even_after_comments_and_other_tags() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n# audio\n\n#EXT-X-FOO:BAR\nhttps://cdn.example/stream?variant=low\n";
        assert!(check(master, &[("variant=low", BAD_SEGMENT)]).is_err());
        assert!(check(master, &[("variant=low", GOOD)]).is_ok());
    }

    #[test]
    fn nested_playlists_are_followed_to_a_limit_and_refused_beyond_it() {
        let link = |to: &str| format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n{to}\n");
        let (one, two, three) = (link("two.m3u8"), link("three.m3u8"), link("four.m3u8"));
        // master (0) -> one (1) -> two (2) -> three (3), whose segment is inside.
        let deep = [
            ("one.m3u8", one.as_str()),
            ("two.m3u8", two.as_str()),
            ("three.m3u8", BAD_SEGMENT),
        ];
        let master = link("one.m3u8");
        assert!(
            check(&master, &deep).is_err(),
            "the inside segment was not found"
        );
        let fine = [
            ("one.m3u8", one.as_str()),
            ("two.m3u8", two.as_str()),
            ("three.m3u8", GOOD),
        ];
        assert!(check(&master, &fine).is_ok());
        // One level more than the limit is refused, not skipped.
        let too_deep = [
            ("one.m3u8", one.as_str()),
            ("two.m3u8", two.as_str()),
            ("three.m3u8", three.as_str()),
            ("four.m3u8", GOOD),
        ];
        assert!(check(&master, &too_deep).is_err());
    }

    #[test]
    fn a_master_playlist_with_too_many_playlists_is_refused() {
        let mut master = String::from("#EXTM3U\n");
        let mut table = Vec::new();
        for index in 0..=MAX_PLAYLISTS {
            master.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH=1\nv{index}.m3u8\n"));
            table.push((format!("v{index}.m3u8"), GOOD));
        }
        let table: Vec<_> = table
            .iter()
            .map(|(path, body)| (path.as_str(), *body))
            .collect();
        assert!(check(&master, &table).is_err());
    }

    #[test]
    fn values_that_merely_contain_the_letters_uri_are_not_urls() {
        for line in [
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Zurich\",DEFAULT=YES",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"g\",NAME=\"Curiosity\"",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"x\"",
            "#EXT-X-DATERANGE:ID=\"ad-1\",START-DATE=\"2026-01-01T00:00:00Z\",X-TITLE=\"During the break\"",
            "#EXT-X-SESSION-DATA:DATA-ID=\"com.example.title\",VALUE=\"Furious\"",
            "#EXT-X-DATERANGE:ID=\"1\",START-DATE=\"x\",X-NOTE=\"see URI=none, or URI='http://10.0.0.1/'\"",
            "#EXT-X-KEY:METHOD=NONE",
            "#EXT-X-DATERANGE:ID=\"1\",BOGUS,START-DATE=\"x\"",
        ] {
            let text = format!("#EXTM3U\n{line}\n#EXTINF:4,\nseg.ts\n");
            assert!(check(&text, &[]).is_ok(), "{line} was refused");
        }
    }

    #[test]
    fn a_url_attribute_after_a_valueless_token_is_still_found() {
        let first_fine = "#EXTM3U\n#EXT-X-DATERANGE:ID=\"1\",URI=\"https://cdn.example/ok\",BOGUS,URI=\"http://169.254.169.254/latest/meta-data/\"\n";
        assert!(check(first_fine, &[]).is_err());
        let only_later =
            "#EXTM3U\n#EXT-X-DATERANGE:ID=\"1\",BOGUS,URI=\"http://169.254.169.254/x\"\n";
        assert!(check(only_later, &[]).is_err());
        // A comma inside quotes does not split, so the URL is the whole quoted value.
        let comma = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://10.0.0.1/a,b\"\n";
        assert!(check(comma, &[]).is_err());
    }

    #[test]
    fn an_attribute_list_that_cannot_be_parsed_is_refused() {
        for line in [
            "#EXT-X-MEDIA:TYPE=AUDIO,NAME=\"unbalanced",
            "#EXT-X-MEDIA:TYPE=AUDIO,NAME=\"x\"junk",
            "#EXT-X-KEY:METHOD=AES-128,URI",
            "#EXT-X-KEY:METHOD=AES-128,SERVER-URI=",
        ] {
            let text = format!("#EXTM3U\n{line}\n");
            assert!(check(&text, &[]).is_err(), "{line} was accepted");
        }
    }

    #[test]
    fn playlists_that_report_each_other_or_themselves_are_not_nesting() {
        let low = "#EXTM3U\n#EXT-X-RENDITION-REPORT:URI=\"high.m3u8\"\n#EXT-X-RENDITION-REPORT:URI=\"low.m3u8\"\n#EXTINF:4,\nseg.ts\n";
        let high = "#EXTM3U\n#EXT-X-RENDITION-REPORT:URI=\"low.m3u8\"\n#EXTINF:4,\nseg.ts\n";
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nhigh.m3u8\n";
        assert!(check(master, &[("low.m3u8", low), ("high.m3u8", high)]).is_ok());
        // A report that leads somewhere inside is still found.
        let bad_high = "#EXTM3U\n#EXT-X-RENDITION-REPORT:URI=\"low.m3u8\"\n#EXTINF:4,\nhttp://10.2.2.2/seg.ts\n";
        assert!(check(master, &[("low.m3u8", low), ("high.m3u8", bad_high)]).is_err());
    }

    #[test]
    fn the_playlist_request_sends_the_headers_ffmpeg_will_send() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n#EXTM3U\n");
            String::from_utf8_lossy(&request[..read]).to_ascii_lowercase()
        });
        let url = Url::parse(&format!("http://{addr}/a.m3u8")).unwrap();
        let headers = vec![
            ("User-Agent".to_string(), "Some Player/1".to_string()),
            ("Referer".to_string(), "https://site.example/".to_string()),
        ];
        let (_, text) = fetch_playlist(
            &url,
            &[addr],
            Duration::from_secs(5),
            &crate::netrule::system_lookup(),
            &headers,
            &Cancel::never(),
        )
        .unwrap();
        assert!(text.starts_with("#EXTM3U"));
        let seen = server.join().unwrap();
        assert!(seen.contains("user-agent: some player/1"), "{seen}");
        assert!(seen.contains("referer: https://site.example/"), "{seen}");
    }
}

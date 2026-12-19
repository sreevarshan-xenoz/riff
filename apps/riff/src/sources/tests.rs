//! Tests of the other sources: no live network. The services are Wiremock servers, and
//! audio is a WAV the tests make and serve from this machine.

use std::sync::Arc;
use std::time::Duration;

use rodio::Source as _;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::hub::{Endpoints, Env, EnvFn, Hub};
use super::play::{Plan, plan};
use super::settings::Memory;
use super::*;

// ------------------------------------------------------------------ fixtures

fn wav(seconds: u32) -> Vec<u8> {
    let (rate, channels, bits): (u32, u16, u16) = (8000, 1, 16);
    let data_len = rate * seconds * u32::from(bits / 8) * u32::from(channels);
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(channels) * u32::from(bits / 8)).to_le_bytes());
    out.extend_from_slice(&(channels * bits / 8).to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    // A tone, so it isn't all zeros.
    for i in 0..rate * seconds {
        let v = (f64::from(i) * 0.15).sin() * 8000.0;
        out.extend_from_slice(&(v as i16).to_le_bytes());
    }
    out
}

/// A file served in ranges, as most servers do.
struct Ranges(Vec<u8>);

impl Respond for Ranges {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let total = self.0.len();
        let Some(range) = request.headers.get("range").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes=")) else {
            return ResponseTemplate::new(200).set_body_bytes(self.0.clone());
        };
        let (a, b) = range.split_once('-').unwrap();
        let start: usize = a.parse().unwrap_or(0);
        let end = b.parse::<usize>().unwrap_or(total - 1).min(total - 1);
        if start > end {
            return ResponseTemplate::new(416);
        }
        ResponseTemplate::new(206).insert_header("Content-Range", format!("bytes {start}-{end}/{total}")).insert_header("Content-Type", "audio/wav").set_body_bytes(self.0[start..=end].to_vec())
    }
}

fn env(proxied: bool, ytdlp: Option<&str>) -> EnvFn {
    let env = Env { proxied, ytdlp: ytdlp.map(Into::into) };
    Arc::new(move || env.clone())
}

fn rig(endpoints: Endpoints, env: EnvFn, change: impl FnOnce(&mut Settings)) -> (Arc<Hub>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let hub = Arc::new(Hub::with_endpoints(dir.path().to_owned(), Arc::new(Memory::default()), env, Arc::new(|f| drop(tokio::spawn(f))), Arc::new(|| {}), endpoints));
    let mut settings = hub.settings();
    change(&mut settings);
    hub.apply(settings, SecretsEdit::default()).unwrap();
    (hub, dir)
}

/// The yt-dlp that isn't there, so the sites it serves are not ready the same way on any machine.
fn no_ytdlp() -> EnvFn {
    env(false, Some("/definitely/not/here/yt-dlp"))
}

fn found(shelf: &hub::Shelf) -> &[riff_core::source::TrackRef] {
    match &shelf.state {
        ShelfState::Found(tracks) => tracks,
        other => panic!("{}: {other:?}", shelf.source),
    }
}

// ------------------------------------------------------------------ ids

#[test]
fn only_an_id_with_one_of_the_sources_in_front_is_one_of_theirs() {
    for id in ["audius:1", "archive:item/file.mp3", "radio:2f7b8c1e-0000-4000-8000-000000000001", "local:file:///music/a.flac", "podcast:7:00112233445566778899aabbccddeeff", "bandcamp:https://a.bandcamp.com/track/b"] {
        assert!(is_external(id), "{id}");
        assert!(valid_id(id), "{id}");
    }
    // A YouTube video id, and what only looks like one.
    for id in ["dQw4w9WgXcQ", "youtube-music:dQw4w9WgXcQ", "audius", "audius:", "audiusx:1", ":1", "AUDIUS:1", ""] {
        assert!(!is_external(id), "{id}");
    }
    assert!(!valid_id("audius:a\nb"));
    assert!(!valid_id(&format!("audius:{}", "x".repeat(3000))));
    assert!(is_live("radio:abc") && !is_live("audius:1"));
}

#[test]
fn a_page_of_bandcamp_or_soundcloud_has_an_id_and_no_other_address_does() {
    assert_eq!(link_id("https://artist.bandcamp.com/track/song").as_deref(), Some("bandcamp:https://artist.bandcamp.com/track/song"));
    assert_eq!(link_id(" https://soundcloud.com/artist/song ").as_deref(), Some("soundcloud:https://soundcloud.com/artist/song"));
    for no in ["https://example.com/a.mp3", "https://notbandcamp.com/x", "https://bandcamp.com.example.com/x", "file:///music/a.mp3", "ftp://a.bandcamp.com/x", "not a link", "bandcamp.com/x"] {
        assert_eq!(link_id(no), None, "{no}");
    }
}

// ------------------------------------------------------------------ which are ready

#[tokio::test]
async fn an_unconfigured_source_is_not_ready_with_a_reason_and_asking_it_is_refused_not_failed() {
    let (hub, _dir) = rig(Endpoints::default(), no_ytdlp(), |_| {});
    let why = |name: &str| hub.why_not(name);
    assert_eq!(why(LOCAL), Some(Why::NoFolders));
    assert_eq!(why(SUBSONIC), Some(Why::NoServer));
    assert_eq!(why(JELLYFIN), Some(Why::NoServer));
    assert_eq!(why(JAMENDO), Some(Why::NoClientId));
    for name in [SOUNDCLOUD, BANDCAMP, YTDLP] {
        assert_eq!(why(name), Some(Why::NoYtDlp), "{name}");
    }
    // The ones that need nothing are ready.
    for name in [AUDIUS, ARCHIVE, CCMIXTER, PODCAST, RADIO] {
        assert_eq!(why(name), None, "{name}");
    }
    for status in hub.statuses() {
        if let Some(why) = &status.why {
            assert!(!why.english().is_empty(), "{}", status.name);
        }
    }
    assert_eq!(hub.statuses().len(), ALL.len());
    // Asking one that isn't ready is a refusal with its reason, in the control API's words.
    let e = hub.search(LOCAL, "anything", 5).await.unwrap_err();
    assert_eq!(e.code, "source_disabled");
    assert!(e.message.contains("no music folder"), "{}", e.message);
    let e = hub.resolve("jamendo:12").await.unwrap_err();
    assert_eq!(e.code, "source_disabled");
    assert!(e.message.contains("client id"), "{}", e.message);
}

#[tokio::test]
async fn a_server_is_ready_once_it_has_an_address_and_a_login_and_its_password_is_not_in_the_file() {
    let (hub, dir) = rig(Endpoints::default(), no_ytdlp(), |_| {});
    assert_eq!(hub.has_secrets(), (false, false));
    let mut s = hub.settings();
    s.subsonic_url = "https://music.example.com".into();
    s.subsonic_user = "someone".into();
    hub.apply(s.clone(), SecretsEdit::default()).unwrap();
    // No password yet.
    assert_eq!(hub.why_not(SUBSONIC), Some(Why::NoServer));
    hub.apply(s, SecretsEdit { subsonic_password: Some("a secret".into()), ..SecretsEdit::default() }).unwrap();
    assert_eq!(hub.why_not(SUBSONIC), None);
    assert_eq!(hub.has_secrets(), (true, false));
    let file = std::fs::read_to_string(dir.path().join("sources.json")).unwrap();
    assert!(file.contains("music.example.com") && !file.contains("a secret"), "{file}");
    // Cleared, it is not ready again.
    let s = hub.settings();
    hub.apply(s, SecretsEdit { subsonic_password: Some(String::new()), ..SecretsEdit::default() }).unwrap();
    assert_eq!((hub.why_not(SUBSONIC), hub.has_secrets()), (Some(Why::NoServer), (false, false)));
}

#[tokio::test]
async fn jamendo_is_ready_with_a_client_id() {
    let (hub, _dir) = rig(Endpoints::default(), no_ytdlp(), |s| s.jamendo_client_id = "  made-up-id ".into());
    assert_eq!(hub.why_not(JAMENDO), None);
    assert_eq!(hub.settings().jamendo_client_id, "made-up-id");
}

#[test]
fn riff_ytdlp_path_names_the_yt_dlp_to_run_before_the_one_in_the_data_folder() {
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" });
    let named = dir.path().join("elsewhere");
    let os = |p: &std::path::Path| Some(p.as_os_str().to_owned());
    // Nothing named, nothing kept: the PATH is tried.
    assert_eq!(hub::ytdlp_path(dir.path(), None), None);
    std::fs::write(&kept, "").unwrap();
    assert_eq!(hub::ytdlp_path(dir.path(), None), Some(kept.clone()));
    // A name that is empty or isn't a file changes nothing.
    assert_eq!(hub::ytdlp_path(dir.path(), Some("".into())), Some(kept.clone()));
    assert_eq!(hub::ytdlp_path(dir.path(), os(&named)), Some(kept));
    // A file it names comes first.
    std::fs::write(&named, "").unwrap();
    assert_eq!(hub::ytdlp_path(dir.path(), os(&named)), Some(named));
}

#[tokio::test]
async fn a_source_turned_off_is_not_ready_and_is_never_asked() {
    let audius = MockServer::start().await;
    let (hub, _dir) = rig(Endpoints { audius: Some(audius.uri()), ..Endpoints::default() }, no_ytdlp(), |s| {
        s.off.insert(AUDIUS.into());
    });
    assert_eq!(hub.why_not(AUDIUS), Some(Why::Off));
    let shelves = hub.search_each("nebula", 4, Duration::from_secs(2)).await;
    assert!(matches!(shelves.iter().find(|s| s.source == AUDIUS).unwrap().state, ShelfState::Off));
    assert!(audius.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_proxy_of_the_apps_own_leaves_the_network_sources_not_ready_so_nothing_goes_around_it() {
    let audius = MockServer::start().await;
    let music = tempfile::tempdir().unwrap();
    std::fs::write(music.path().join("a.wav"), wav(1)).unwrap();
    let folder = music.path().display().to_string();
    let (hub, _dir) = rig(Endpoints { audius: Some(audius.uri()), ..Endpoints::default() }, env(true, None), |s| s.folders = vec![folder]);
    assert_eq!(hub.why_not(AUDIUS), Some(Why::Proxy));
    assert_eq!(hub.why_not(RADIO), Some(Why::Proxy));
    // Files on this computer need no network.
    assert_eq!(hub.why_not(LOCAL), None);
    assert!(hub.search(AUDIUS, "x", 3).await.is_err());
    assert!(hub.resolve_link("https://artist.bandcamp.com/track/x").await.is_err());
    assert!(audius.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn yt_dlp_turning_up_makes_its_sources_ready_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join(if cfg!(windows) { "fake-yt-dlp.exe" } else { "fake-yt-dlp" });
    let shown = bin.clone();
    let env: EnvFn = Arc::new(move || Env { proxied: false, ytdlp: shown.is_file().then(|| shown.clone()) });
    let (hub, _dir) = rig(Endpoints::default(), env, |_| {});
    assert_eq!(hub.why_not(SOUNDCLOUD), Some(Why::NoYtDlp));
    std::fs::write(&bin, b"not really a program").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(hub.why_not(SOUNDCLOUD), None);
    assert_eq!(hub.why_not(BANDCAMP), None);
    // Never YouTube Music's own, which is the app's.
    assert!(hub.statuses().iter().all(|s| s.name != "youtube-music"));
}

// ------------------------------------------------------------------ what each finds and plays

#[tokio::test]
async fn audius_songs_are_listed_and_resolve_to_a_file() {
    let audius = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/tracks/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": [{"id": "abc99", "title": "Nebula Drift", "duration": 185, "user": {"name": "Starlight", "handle": "starlight"}}]})))
        .mount(&audius)
        .await;
    let (hub, _dir) = rig(Endpoints { audius: Some(audius.uri()), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let found = hub.search(AUDIUS, "nebula", 5).await.unwrap();
    assert_eq!((found[0].id.as_str(), found[0].title.as_str(), found[0].artist.as_deref(), found[0].duration_ms), ("audius:abc99", "Nebula Drift", Some("Starlight"), Some(185_000)));
    let track = track_from(&found[0]);
    assert_eq!((track.id.as_str(), track.artist_line().as_str(), track.duration), ("audius:abc99", "Starlight", Some(185)));
    assert!(track.album.is_none() && track.thumbs.is_empty());
    let spec = hub.resolve("audius:abc99").await.unwrap();
    assert!(matches!(plan(&spec), Ok(Plan::Http { ref url, .. }) if url.ends_with("/v1/tracks/abc99/stream?app_name=riff")));
}

#[tokio::test]
async fn internet_archive_items_are_listed_and_resolve_to_their_best_audio_file() {
    let archive = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"response": {"docs": [{"identifier": "folk-session-01", "title": "Evening Folk Session", "creator": ["Alice", "Bob"]}]}})))
        .mount(&archive)
        .await;
    Mock::given(method("GET"))
        .and(path("/metadata/folk-session-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"title": "Evening Folk Session", "creator": "Alice, Bob", "album": "Live 1999"},
            "files": [
                {"name": "track01.shn", "source": "original", "format": "Shorten"},
                {"name": "track01_vbr.mp3", "source": "derivative", "format": "VBR MP3", "length": "95.5"}
            ]
        })))
        .mount(&archive)
        .await;
    let (hub, _dir) = rig(Endpoints { archive: Some(archive.uri()), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let found = hub.search(ARCHIVE, "folk", 20).await.unwrap();
    assert_eq!((found[0].id.as_str(), found[0].artist.as_deref()), ("archive:folk-session-01", Some("Alice, Bob")));
    let spec = hub.resolve("archive:folk-session-01").await.unwrap();
    assert_eq!(spec.duration_ms, Some(95_500));
    assert!(matches!(plan(&spec), Ok(Plan::Http { ref url, duration_ms: 95_500 }) if url.ends_with("/download/folk-session-01/track01_vbr.mp3")));
}

#[tokio::test]
async fn ccmixter_uploads_are_listed_with_their_licence_and_resolve() {
    let mixter = MockServer::start().await;
    let upload = serde_json::json!([{
        "upload_id": 42, "upload_name": "A Remix", "user_real_name": "Remixer",
        "license_name": "CC BY", "license_url": "https://creativecommons.org/licenses/by/4.0/",
        "file_page_url": "https://ccmixter.example.com/files/x/42",
        "files": [{"download_url": format!("{}/a.mp3", mixter.uri()), "file_is_remote": 0, "file_format_info": {"default-ext": "mp3", "ps": "3:05"}}]
    }]);
    Mock::given(method("GET")).and(path("/api/query")).respond_with(ResponseTemplate::new(200).set_body_json(upload)).mount(&mixter).await;
    let (hub, _dir) = rig(Endpoints { ccmixter: Some(format!("{}/api/query", mixter.uri())), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let found = hub.search(CCMIXTER, "remix", 5).await.unwrap();
    assert_eq!((found[0].id.as_str(), found[0].title.as_str(), found[0].artist.as_deref(), found[0].duration_ms), ("ccmixter:42", "A Remix", Some("Remixer"), Some(185_000)));
    assert_eq!(found[0].license.as_ref().map(|l| l.name.as_str()), Some("CC BY"));
    let spec = hub.resolve("ccmixter:42").await.unwrap();
    assert!(matches!(plan(&spec), Ok(Plan::Http { duration_ms: 185_000, .. })));
}

#[tokio::test]
async fn podcast_episodes_come_from_the_directory_and_the_shows_feed() {
    let pods = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": [{"collectionId": 7, "feedUrl": format!("{}/feed.xml", pods.uri())}]})))
        .mount(&pods)
        .await;
    Mock::given(method("GET")).and(path("/lookup")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": [{"collectionId": 7, "feedUrl": format!("{}/feed.xml", pods.uri())}]}))).mount(&pods).await;
    let feed = format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Some Show</title><item><title>Episode One</title><guid>ep-1</guid><enclosure url="{}/ep1.mp3" type="audio/mpeg" length="1"/></item><item><title>No Audio</title></item></channel></rss>"#,
        pods.uri()
    );
    Mock::given(method("GET")).and(path("/feed.xml")).respond_with(ResponseTemplate::new(200).set_body_string(feed)).mount(&pods).await;
    let (hub, _dir) = rig(Endpoints { podcast: Some(format!("{}/", pods.uri())), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let found = hub.search(PODCAST, "episode", 5).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].title.as_str(), found[0].artist.as_deref()), ("Episode One", Some("Some Show")));
    assert!(found[0].id.starts_with("podcast:7:"));
    let spec = hub.resolve(&found[0].id).await.unwrap();
    assert!(matches!(plan(&spec), Ok(Plan::Http { ref url, .. }) if url.ends_with("/ep1.mp3")));
}

#[tokio::test]
async fn a_podcast_search_with_a_failed_feed_keeps_the_episodes_that_arrived() {
    let pods = MockServer::start().await;
    let show = |id: u64, feed: &str| serde_json::json!({"collectionId": id, "feedUrl": format!("{}/{feed}", pods.uri())});
    Mock::given(method("GET")).and(path("/search")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": [show(7, "feed.xml"), show(8, "gone.xml")]}))).mount(&pods).await;
    let feed = format!(r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Some Show</title><item><title>Episode One</title><guid>ep-1</guid><enclosure url="{}/ep1.mp3" type="audio/mpeg" length="1"/></item></channel></rss>"#, pods.uri());
    Mock::given(method("GET")).and(path("/feed.xml")).respond_with(ResponseTemplate::new(200).set_body_string(feed)).mount(&pods).await;
    Mock::given(method("GET")).and(path("/gone.xml")).respond_with(ResponseTemplate::new(503)).mount(&pods).await;
    let (hub, _dir) = rig(Endpoints { podcast: Some(format!("{}/", pods.uri())), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let shelves = hub.search_each("episode", 4, Duration::from_secs(5)).await;
    match &shelves.iter().find(|s| s.source == PODCAST).unwrap().state {
        ShelfState::Partial { found, missed } => assert_eq!((found.len(), *missed, found[0].title.as_str()), (1, 1, "Episode One")),
        other => panic!("{other:?}"),
    }
}

const STATION: &str = "2f7b8c1e-0000-4000-8000-000000000001";

async fn radio_server(stream_path: &str, codec: &str, hls: u8) -> MockServer {
    let radio = MockServer::start().await;
    let station = serde_json::json!([{"stationuuid": STATION, "name": "Test FM", "url_resolved": format!("{}{stream_path}", radio.uri()), "codec": codec, "hls": hls}]);
    Mock::given(method("GET")).and(path_regex(r"^/json/stations/.*")).respond_with(ResponseTemplate::new(200).set_body_json(station)).mount(&radio).await;
    radio
}

#[tokio::test]
async fn a_radio_station_is_listed_and_plays_live_asking_for_its_titles() {
    let radio = radio_server("/stream", "MP3", 0).await;
    let (hub, _dir) = rig(Endpoints { radio: Some(radio.uri()), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let found = hub.search(RADIO, "test", 5).await.unwrap();
    assert_eq!((found[0].id.clone(), found[0].title.as_str(), found[0].duration_ms), (format!("radio:{STATION}"), "Test FM", None));
    let spec = hub.resolve(&found[0].id).await.unwrap();
    match plan(&spec).unwrap() {
        Plan::Live { url, headers } => {
            assert!(url.ends_with("/stream"));
            assert_eq!(headers, [("icy-metadata".to_owned(), "1".to_owned())]);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_hls_station_is_refused_with_its_reason() {
    let radio = radio_server("/live.m3u8", "AAC", 1).await;
    let (hub, _dir) = rig(Endpoints { radio: Some(radio.uri()), ..Endpoints::default() }, no_ytdlp(), |_| {});
    let spec = hub.resolve(&format!("radio:{STATION}")).await.unwrap();
    let e = plan(&spec).unwrap_err();
    assert_eq!(e.code, "decode_error");
    assert!(e.message.contains("HLS"), "{}", e.message);
}

// ------------------------------------------------------------------ searching them together

#[tokio::test]
async fn one_slow_source_leaves_its_songs_out_and_nobody_elses() {
    let (audius, archive) = (MockServer::start().await, MockServer::start().await);
    Mock::given(method("GET"))
        .and(path("/v1/tracks/search"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(4)).set_body_json(serde_json::json!({"data": []})))
        .mount(&audius)
        .await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"response": {"docs": [{"identifier": "item-1", "title": "A Recording", "creator": "Someone"}]}})))
        .mount(&archive)
        .await;
    let (hub, _dir) = rig(Endpoints { audius: Some(audius.uri()), archive: Some(archive.uri()), ..Endpoints::default() }, no_ytdlp(), |s| {
        // The rest turned off, so only these two are asked.
        for name in [CCMIXTER, PODCAST, RADIO] {
            s.off.insert(name.into());
        }
    });
    let start = std::time::Instant::now();
    let shelves = hub.search_each("recording", 4, Duration::from_millis(400)).await;
    assert!(start.elapsed() < Duration::from_secs(3), "waited for the slow one: {:?}", start.elapsed());
    let state = |name: &str| &shelves.iter().find(|s| s.source == name).unwrap().state;
    assert!(matches!(state(AUDIUS), ShelfState::TimedOut));
    assert_eq!(found(shelves.iter().find(|s| s.source == ARCHIVE).unwrap())[0].id, "archive:item-1");
    // Listed in the order of the sources, whichever answered first; links have nothing to search.
    let order: Vec<_> = shelves.iter().map(|s| s.source).collect();
    assert_eq!(order, ALL.iter().copied().filter(|n| searchable(n)).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_source_that_fails_is_a_failed_shelf_not_a_failed_search() {
    let (audius, archive) = (MockServer::start().await, MockServer::start().await);
    Mock::given(method("GET")).and(path("/v1/tracks/search")).respond_with(ResponseTemplate::new(500)).mount(&audius).await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"response": {"docs": [{"identifier": "item-1", "title": "A Recording", "creator": "Someone"}]}})))
        .mount(&archive)
        .await;
    let (hub, _dir) = rig(Endpoints { audius: Some(audius.uri()), archive: Some(archive.uri()), ..Endpoints::default() }, no_ytdlp(), |s| {
        for name in [CCMIXTER, PODCAST, RADIO] {
            s.off.insert(name.into());
        }
    });
    let shelves = hub.search_each("recording", 4, Duration::from_secs(3)).await;
    assert!(matches!(shelves.iter().find(|s| s.source == AUDIUS).unwrap().state, ShelfState::Failed(ref e) if e.code == "network_error"));
    assert_eq!(found(shelves.iter().find(|s| s.source == ARCHIVE).unwrap()).len(), 1);
}

// ------------------------------------------------------------------ local folders

#[tokio::test]
async fn a_music_folder_is_scanned_searched_and_plays_only_what_is_in_it() {
    let music = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(music.path().join("blue tone.wav"), wav(1)).unwrap();
    std::fs::write(elsewhere.path().join("outside.wav"), wav(1)).unwrap();
    std::fs::write(music.path().join("notes.txt"), "not music").unwrap();
    let folder = music.path().display().to_string();
    let (hub, _dir) = rig(Endpoints::default(), no_ytdlp(), |s| s.folders = vec![folder.clone()]);
    // The scan runs in the background.
    for _ in 0..100 {
        if matches!(hub.scans().get(&folder), Some(super::Scan::Done(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(hub.scans().get(&folder), Some(&super::Scan::Done(1)));
    assert_eq!(hub.why_not(LOCAL), None);
    let found = hub.search(LOCAL, "blue", 5).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title, "blue tone");
    assert!(found[0].id.starts_with("local:file://"));
    let spec = hub.resolve(&found[0].id).await.unwrap();
    assert!(matches!(plan(&spec), Ok(Plan::File { .. })));
    // A client can name any file by id; only those in a folder the listener added play.
    let outside = format!("local:{}", url::Url::from_file_path(elsewhere.path().join("outside.wav")).unwrap());
    assert_eq!(hub.resolve(&outside).await.unwrap_err().code, "invalid_target");
    // `..` is no way out of it.
    let sneaky = format!("local:{}", url::Url::from_file_path(music.path().join("..").join(elsewhere.path().file_name().unwrap()).join("outside.wav")).unwrap());
    assert!(hub.resolve(&sneaky).await.is_err());
    // Removing the folder takes its songs out of search too.
    let mut s = hub.settings();
    s.folders.clear();
    hub.apply(s, SecretsEdit::default()).unwrap();
    assert_eq!(hub.why_not(LOCAL), Some(Why::NoFolders));
    assert_eq!(hub.search(LOCAL, "blue", 5).await.unwrap_err().code, "source_disabled");
    s = hub.settings();
    s.folders = vec![folder];
    hub.apply(s, SecretsEdit::default()).unwrap();
    for _ in 0..100 {
        if matches!(hub.scans().values().next(), Some(super::Scan::Done(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(hub.search(LOCAL, "blue", 5).await.unwrap().len(), 1);
}

// ------------------------------------------------------------------ playing: through the player's own pieces

/// What a decoder over `shared` makes of it: its rate and how many samples it gives.
fn decode(shared: Arc<crate::stream::Shared>) -> (u32, usize) {
    let mut d = crate::stream::decoder(shared, true).unwrap();
    let rate = d.sample_rate().get();
    (rate, d.by_ref().count())
}

#[tokio::test]
async fn a_file_served_in_ranges_plays_through_the_feed_path() {
    let audio = wav(2);
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/a.wav")).respond_with(Ranges(audio.clone())).mount(&server).await;
    // By the steps the app takes: probe it, fill the buffer by range, decode the buffer.
    let url = format!("{}/a.wav", server.uri());
    let http = reqwest::Client::new();
    let (file, size) = crate::stream::probe_feed(&http, &url, "Riff").await.unwrap();
    assert_eq!(size, audio.len() as u64);
    let shared = crate::stream::Shared::feed(size, 2000, false);
    crate::stream::download(http, crate::stream::Media::Feed(file), "Riff".into(), shared.clone(), None).await;
    assert!(shared.error().is_none(), "{:?}", shared.error());
    assert_eq!(shared.bytes().unwrap(), audio);
    let (rate, samples) = tokio::task::spawn_blocking(move || decode(shared)).await.unwrap();
    assert_eq!((rate, samples), (8000, 16000));
}

#[tokio::test]
async fn a_file_held_whole_plays_too_as_a_server_without_ranges_gets() {
    let audio = wav(1);
    let shared = crate::stream::Shared::whole(audio, 1000);
    let (rate, samples) = tokio::task::spawn_blocking(move || decode(shared)).await.unwrap();
    assert_eq!((rate, samples), (8000, 8000));
}

#[tokio::test]
async fn a_station_plays_as_it_comes_and_its_titles_are_taken_out_of_the_audio() {
    let audio = wav(1);
    const EVERY: usize = 2048;
    // As Icecast sends it: a block after every `EVERY` bytes, the first one a title.
    let mut body = Vec::new();
    for (i, chunk) in audio.chunks(EVERY).enumerate() {
        body.extend_from_slice(chunk);
        if chunk.len() == EVERY {
            if i == 0 {
                let block = b"StreamTitle='An Artist - A Song';";
                let padded = block.len().div_ceil(16) * 16;
                body.push((padded / 16) as u8);
                body.extend_from_slice(block);
                body.resize(body.len() + padded - block.len(), 0);
            } else {
                body.push(0);
            }
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/live"))
        .respond_with(ResponseTemplate::new(200).insert_header("icy-metaint", EVERY.to_string().as_str()).insert_header("Content-Type", "audio/wav").set_body_bytes(body))
        .mount(&server)
        .await;
    let station = live::Station { url: format!("{}/live", server.uri()), headers: vec![("icy-metadata".into(), "1".into())], client: reqwest::Client::new(), runtime: tokio::runtime::Handle::current() };
    let shared = live::shared(station);
    assert!(shared.is_complete() && shared.feed);
    let (rate, samples) = tokio::task::spawn_blocking({
        let shared = shared.clone();
        move || decode(shared)
    })
    .await
    .unwrap();
    // All of the tone, none of the titles' bytes.
    assert_eq!((rate, samples), (8000, 8000));
    assert_eq!(live::stream_title().as_deref(), Some("An Artist - A Song"));
    // The station was asked for its titles.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].headers.get("icy-metadata").and_then(|v| v.to_str().ok()), Some("1"));
}

#[tokio::test]
async fn a_station_that_is_down_is_an_error_to_show_not_a_hang() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/live")).respond_with(ResponseTemplate::new(503)).mount(&server).await;
    let station = live::Station { url: format!("{}/live", server.uri()), headers: Vec::new(), client: reqwest::Client::new(), runtime: tokio::runtime::Handle::current() };
    let shared = live::shared(station);
    let error = tokio::task::spawn_blocking(move || crate::stream::decoder(shared, false).err().map(|e| e.to_string())).await.unwrap();
    assert!(error.is_some_and(|e| e.contains("503")));
}

// ------------------------------------------------------------------ live (`cargo test -- --ignored`)

/// These reach the real services, so they stay out of the default run. They print counts only.
mod live_services {
    use super::*;

    #[tokio::test]
    #[ignore = "reaches audius.co"]
    async fn audius_finds_songs_and_a_stream_address_that_answers() {
        let (hub, _dir) = rig(Endpoints::default(), no_ytdlp(), |_| {});
        let found = hub.search(AUDIUS, "chill", 5).await.unwrap();
        println!("audius: {} songs", found.len());
        assert!(!found.is_empty());
        let spec = hub.resolve(&found[0].id).await.unwrap();
        let Ok(Plan::Http { url, .. }) = plan(&spec) else { panic!("not a plain address") };
        let (_, size) = crate::stream::probe_feed(&reqwest::Client::new(), &url, "Riff").await.unwrap();
        println!("audius: first song is {size} bytes");
        assert!(size > 10_000);
    }

    #[tokio::test]
    #[ignore = "reaches archive.org"]
    async fn the_internet_archive_finds_items_and_a_file_that_answers() {
        let (hub, _dir) = rig(Endpoints::default(), no_ytdlp(), |_| {});
        let found = hub.search(ARCHIVE, "folk", 20).await.unwrap();
        println!("archive: {} items", found.len());
        assert!(!found.is_empty());
        let mut size = 0;
        for item in &found {
            let spec = match hub.resolve(&item.id).await {
                Ok(spec) => spec,
                Err(e) => {
                    println!("archive: resolve: {}", e.message);
                    continue;
                }
            };
            let url = match plan(&spec) {
                Ok(Plan::Http { url, .. }) => url,
                other => {
                    println!("archive: plan: {other:?}");
                    continue;
                }
            };
            match crate::stream::probe_feed(&reqwest::Client::new(), &url, "Riff").await {
                Ok((_, bytes)) => {
                    size = bytes;
                    break;
                }
                Err(e) => println!("archive: probe: {e}"),
            }
        }
        // Some items are lending-library or otherwise restricted: the server answers 401 or 403.
        println!("archive: a file of {size} bytes");
        assert!(size > 10_000);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "reaches radio-browser.info and a station"]
    async fn a_radio_station_is_found_and_decodes_some_seconds_of_live_audio() {
        let (hub, _dir) = rig(Endpoints::default(), no_ytdlp(), |_| {});
        let found = hub.search(RADIO, "jazz", 20).await.unwrap();
        println!("radio: {} stations", found.len());
        assert!(!found.is_empty());
        // Stations come and go: the first of the list that plays is enough.
        let mut played = 0usize;
        for station in found.iter().take(8) {
            let Ok(spec) = hub.resolve(&station.id).await else { continue };
            let Ok(Plan::Live { url, headers }) = plan(&spec) else { continue };
            let live = live::Station { url, headers, client: reqwest::Client::new(), runtime: tokio::runtime::Handle::current() };
            let shared = live::shared(live);
            let count = tokio::task::spawn_blocking(move || {
                let mut decoder = crate::stream::decoder(shared, false).ok()?;
                // About two seconds of samples, and no more: the stream never ends.
                let want = (decoder.sample_rate().get() * decoder.channels().get() as u32 * 2) as usize;
                Some(decoder.by_ref().take(want).count())
            })
            .await
            .unwrap();
            if let Some(n) = count.filter(|n| *n > 1000) {
                played = n;
                break;
            }
        }
        println!("radio: decoded {played} samples");
        assert!(played > 1000, "no station played");
    }
}

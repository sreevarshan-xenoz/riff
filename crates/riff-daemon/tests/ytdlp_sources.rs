#![cfg(feature = "source-ytdlp")]

#[path = "fixtures/audio.rs"]
mod audio;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use audio::silent_wav;

use riff_core::source::{SourcesConfig, YtDlpConfig};
use riff_daemon::api::handle_line;
use riff_daemon::{build_daemon_state, DaemonState};
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TRACK: &str = "https://artist.bandcamp.com/track/song";

#[tokio::test]
async fn plays_other_site_links_without_bypassing_disabled_providers() {
    let dir = tempdir().unwrap();
    let executable = compile_fake_extractor(dir.path());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(silent_wav()))
        .mount(&server)
        .await;
    for (fixture, webpage, extractor) in [
        (
            "generic-track",
            "https://video.example/watch/track",
            "vimeo",
        ),
        ("generic-redirect", "https://youtu.be/aBcDeFgHi_1", "vimeo"),
    ] {
        let data = json!({"url":format!("{}/audio.wav", server.uri()), "protocol":"http",
            "ext":"wav", "webpage_url":webpage, "extractor":extractor, "title":"Other Site Track"});
        fs::write(executable.with_extension(fixture), data.to_string()).unwrap();
    }

    let mut config = config(&executable);
    config.ytdlp.youtube_music_enabled = false;
    config.ytdlp.bandcamp_enabled = false;
    config.ytdlp.soundcloud_enabled = false;
    config.allowed_stream_addrs = vec![*server.address()];
    let state = build_daemon_state(true, &config).unwrap();
    let play_link = |uri| json!({"cmd":"play", "source":"ytdlp", "uri":uri});
    for uri in [
        TRACK,
        "https://music.youtube.com/watch?v=aBcDeFgHi_1",
        "https://youtu.be/aBcDeFgHi_1",
        "https://www.youtube-nocookie.com/embed/aBcDeFgHi_1",
        "https://soundcloud.com/artist/song",
        "https://on.soundcloud.com/short-code",
    ] {
        let rejected = reply(&state, play_link(uri)).await;
        assert_eq!(
            rejected["error"]["code"], "source_disabled",
            "{uri}: {rejected}"
        );
    }
    let local = reply(&state, play_link("https://127.0.0.1/track")).await;
    assert_eq!(local["error"]["code"], "invalid_target");
    let redirected = reply(&state, play_link("https://video.example/watch/redirect")).await;
    assert_eq!(redirected["error"]["code"], "network_error");
    assert!(server.received_requests().await.unwrap().is_empty());

    let link = "https://video.example/watch/track";
    let played = reply(&state, play_link(link)).await;
    assert_eq!(played["state"], "playing", "{played}");
    assert_eq!(played["source"], "ytdlp");
    assert!(played["notice"]
        .as_str()
        .unwrap()
        .contains("RIFF_YTDLP_LINKS_ENABLED"));
    assert!(reply(&state, play_link(link)).await.get("notice").is_none());

    config.ytdlp.links_enabled = false;
    let disabled = build_daemon_state(true, &config).unwrap();
    let rejected = reply(&disabled, play_link(link)).await;
    assert_eq!(rejected["error"]["code"], "source_disabled");
    let direct = play(&disabled, &format!("{}/audio.wav", server.uri())).await;
    assert_eq!(direct["source"], "http", "{direct}");
}

#[tokio::test]
async fn searches_named_catalogs_and_plays_stable_track_ids() {
    let dir = tempdir().unwrap();
    let executable = compile_fake_extractor(dir.path());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(silent_wav()))
        .mount(&server)
        .await;
    for (fixture, id) in [
        ("youtube-search", "aBcDeFgHi_1"),
        ("soundcloud-search", "soundcloud:tracks:12345"),
    ] {
        let data = json!({ "entries": [null, {"id": "invalid!", "title": "Invalid"},
            {"id": id, "title": "Night & Day", "artist": "Test Artist", "duration": 1},
            {"id":id, "title":"Private", "availability":"private"} ] });
        fs::write(executable.with_extension(fixture), data.to_string()).unwrap();
    }
    for fixture in ["youtube-track", "soundcloud-track"] {
        let data = json!({ "url":format!("{}/audio.wav", server.uri()), "protocol":"http",
            "ext":"wav", "format_id":"http_test", "title":"Resolved Song" });
        fs::write(executable.with_extension(fixture), data.to_string()).unwrap();
    }
    let mut config = config(&executable);
    config.allowed_stream_addrs = vec![*server.address()];
    let state = build_daemon_state(true, &config).unwrap();

    for (source, id) in [
        ("youtube-music", "youtube-music:aBcDeFgHi_1"),
        ("soundcloud", "soundcloud:12345"),
    ] {
        let request = json!({"cmd":"search", "source":source,"query":"Night & Day","limit":4});
        let result = reply(&state, request.clone()).await;
        assert_eq!(result["results"].as_array().unwrap().len(), 1, "{result}");
        assert_eq!(result["results"][0]["id"], id);
        assert_eq!(result["results"][0]["artist"], "Test Artist");
        assert_eq!(result["notices"].as_array().unwrap().len(), 1);
        assert!(reply(&state, request).await.get("notices").is_none());

        let played = reply(&state, json!({"cmd":"play", "track_id":id})).await;
        assert_eq!(played["state"], "playing", "{played}");
        assert_eq!(played["source"], source);
        assert_eq!(played["title"], "Night & Day");
        assert!(played.get("notice").is_none());
    }
    let played = reply(
        &state,
        json!({"cmd":"play", "source":"soundcloud", "query":"Night & Day"}),
    )
    .await;
    assert_eq!(played["state"], "playing", "{played}");
    assert_eq!(played["source"], "soundcloud");

    let by_link = build_daemon_state(true, &config).unwrap();
    let played = play(
        &by_link,
        "https://music.youtube.com/watch?v=aBcDeFgHi_1&list=ignored",
    )
    .await;
    assert_eq!(played["source"], "youtube-music", "{played}");
    assert!(played["notice"]
        .as_str()
        .unwrap()
        .contains("RIFF_YOUTUBE_MUSIC_ENABLED"));
    let played = play(
        &by_link,
        "https://soundcloud.com/artist/night-and-day?ref=ignored",
    )
    .await;
    assert_eq!(played["source"], "soundcloud", "{played}");
    assert!(played["notice"]
        .as_str()
        .unwrap()
        .contains("RIFF_SOUNDCLOUD_ENABLED"));

    config.ytdlp.youtube_music_enabled = false;
    config.ytdlp.soundcloud_enabled = false;
    let disabled = build_daemon_state(true, &config).unwrap();
    for (source, id, uri) in [
        (
            "youtube-music",
            "youtube-music:aBcDeFgHi_1",
            "https://music.youtube.com/watch?v=aBcDeFgHi_1",
        ),
        (
            "soundcloud",
            "soundcloud:12345",
            "https://soundcloud.com/artist/night-and-day",
        ),
    ] {
        for request in [
            json!({"cmd":"search","source":source,"query":"Night & Day"}),
            json!({"cmd":"play","track_id":id}),
            json!({"cmd":"play","uri":uri}),
        ] {
            let rejected = reply(&disabled, request).await;
            assert_eq!(rejected["error"]["code"], "source_disabled", "{rejected}");
        }
    }
}

#[tokio::test]
#[ignore = "requires FFmpeg on PATH"]
async fn plays_public_soundcloud_hls_without_seeking() {
    let dir = tempdir().unwrap();
    let executable = compile_fake_extractor(dir.path());
    fs::write(dir.path().join("input.wav"), silent_wav()).unwrap();
    let generated = Command::new("ffmpeg")
        .current_dir(dir.path())
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-i",
            "input.wav",
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "track.m3u8",
        ])
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let server = MockServer::start().await;
    for file in fs::read_dir(dir.path()).unwrap() {
        let file = file.unwrap().path();
        if matches!(
            file.extension().and_then(|ext| ext.to_str()),
            Some("m3u8" | "mp4" | "m4s")
        ) {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/{}",
                    file.file_name().unwrap().to_string_lossy()
                )))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(fs::read(file).unwrap()))
                .mount(&server)
                .await;
        }
    }
    let metadata = json!({"url": format!("{}/track.m3u8?signature=private",server.uri()),
        "protocol":"m3u8_native", "format_id":"hls_aac_160k", "ext":"m4a", "title":"HLS fixture", "duration":1});
    fs::write(
        executable.with_extension("soundcloud-track"),
        metadata.to_string(),
    )
    .unwrap();
    let mut config = config(&executable);
    config.allowed_stream_addrs = vec![*server.address()];
    let state = build_daemon_state(true, &config).unwrap();
    let played = reply(&state, json!({"cmd":"play", "track_id":"soundcloud:12345"})).await;
    assert_eq!(played["state"], "playing", "{played}");
    assert_eq!(played["source"], "soundcloud");
    assert_eq!(played["duration_ms"], 1000);
    let seek = reply(&state, json!({"cmd":"seek", "position_ms":500})).await;
    assert_eq!(seek["error"]["code"], "unseekable");

    #[cfg(feature = "source-radio")]
    {
        let id = "00000000-0000-0000-0000-000000000002";
        Mock::given(method("GET"))
            .and(path(format!("/json/stations/byuuid/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "stationuuid": id, "name": "HLS Radio", "codec": "AAC", "hls": 1,
                "url_resolved": format!("{}/track.m3u8", server.uri())
            }])))
            .mount(&server)
            .await;
        let config = SourcesConfig {
            radio: riff_core::source::radio::RadioConfig {
                enabled: true,
                base_url: server.uri(),
            },
            allowed_stream_addrs: vec![*server.address()],
            ..SourcesConfig::default()
        };
        let state = build_daemon_state(true, &config).unwrap();
        let played = reply(
            &state,
            json!({"cmd":"play", "track_id": format!("radio:{id}")}),
        )
        .await;
        assert_eq!(played["state"], "playing", "{played}");
        assert_eq!(played["title"], "HLS Radio");
        assert!(played["duration_ms"].is_null());
        let seek = reply(&state, json!({"cmd":"seek", "position_ms":500})).await;
        assert_eq!(seek["error"]["code"], "unseekable");
    }
}

#[tokio::test]
async fn plays_bandcamp_track_links_and_reports_first_use_once() {
    let dir = tempdir().unwrap();
    let executable = compile_fake_extractor(dir.path());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(silent_wav()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/missing.wav"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    for (slug, path) in [("song", "audio.wav"), ("no-stream", "missing.wav")] {
        let metadata = json!({
            "url": format!("{}/{path}?token=private-signature", server.uri()),
            "protocol": "http", "ext": "wav", "track": "Fixture Song", "artist": "Fixture Artist",
            "duration": 1.0
        });
        fs::write(executable.with_extension(slug), metadata.to_string()).unwrap();
    }
    let mut config = config(&executable);
    config.allowed_stream_addrs = vec![*server.address()];
    let state = build_daemon_state(true, &config).unwrap();
    assert_eq!(bandcamp_status(&state).await["enabled"], true);

    let malformed = play(&state, "https://artist.bandcamp.com/album/record").await;
    assert_eq!(malformed["error"]["code"], "invalid_target");
    let failed = play(&state, "https://artist.bandcamp.com/track/bad").await;
    assert_eq!(failed["error"]["code"], "network_error");
    assert!(!failed.to_string().contains("private-extractor-output"));
    let excess = play(&state, "https://artist.bandcamp.com/track/excess").await;
    assert_eq!(excess["error"]["code"], "network_error");
    assert!(excess.to_string().contains("size limit"));
    let missing = play(&state, "https://artist.bandcamp.com/track/no-stream").await;
    assert_eq!(missing["error"]["code"], "not_found");
    assert!(!missing.to_string().contains("private-signature"));

    let first = play(&state, &format!("{TRACK}?from=artist#player")).await;
    assert_eq!(first["state"], "playing", "{first}");
    assert_eq!(first["source"], "bandcamp");
    assert_eq!(first["title"], "Fixture Song");
    assert_eq!(first["artist"], "Fixture Artist");
    assert_eq!(first["duration_ms"], 1000);
    assert!(first["notice"]
        .as_str()
        .unwrap()
        .contains("RIFF_BANDCAMP_ENABLED=0"));
    let second = play(&state, TRACK).await;
    assert_eq!(second["state"], "playing");
    assert!(second.get("notice").is_none());

    let direct = play(&state, &format!("{}/audio.wav", server.uri())).await;
    assert_eq!(direct["source"], "http", "{direct}");
}

#[tokio::test]
async fn reports_disabled_and_missing_extractors_without_playing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("missing-yt-dlp");
    let mut config = config(&path);
    for (enabled, reason) in [
        (true, "install yt-dlp"),
        (false, "disabled by configuration"),
    ] {
        config.ytdlp.bandcamp_enabled = enabled;
        let state = build_daemon_state(true, &config).unwrap();
        let status = bandcamp_status(&state).await;
        assert_eq!(status["enabled"], false);
        assert!(status["reason"].as_str().unwrap().contains(reason));
        let reply = play(&state, TRACK).await;
        assert_eq!(reply["error"]["code"], "source_disabled");
        assert!(reply["error"]["message"].as_str().unwrap().contains(reason));
    }
}

#[tokio::test]
async fn cancels_timed_out_and_dropped_extractors() {
    let dir = tempdir().unwrap();
    let executable = compile_fake_extractor(dir.path());
    let marker = executable.with_extension("listener");
    let mut config = config(&executable);
    config.request_timeout = Duration::from_secs(2);
    let state = build_daemon_state(true, &config).unwrap();
    let reply = play(&state, "https://artist.bandcamp.com/track/slow").await;
    assert_eq!(reply["error"]["code"], "network_error");
    assert!(reply.to_string().contains("timed out"));
    let addr = fs::read_to_string(&marker).unwrap().parse().unwrap();
    wait_for_exit(addr).await;
    fs::remove_file(&marker).unwrap();

    config.request_timeout = Duration::from_secs(10);
    let state = build_daemon_state(true, &config).unwrap();
    let request =
        tokio::spawn(async move { play(&state, "https://artist.bandcamp.com/track/slow").await });
    let addr = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(addr) = fs::read_to_string(&marker)
                .ok()
                .and_then(|value| value.parse().ok())
            {
                break addr;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    TcpStream::connect(addr).await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    wait_for_exit(addr).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_extractor_takes_its_helper_processes_with_it() {
    let dir = tempdir().unwrap();
    let executable = compile_fake_extractor(dir.path());
    let mut config = config(&executable);
    config.request_timeout = Duration::from_secs(2);
    let state = build_daemon_state(true, &config).unwrap();
    let reply = play(&state, "https://artist.bandcamp.com/track/family").await;
    assert_eq!(reply["error"]["code"], "network_error", "{reply}");
    assert!(reply.to_string().contains("timed out"));
    // The helper is the one holding the listener open; it must be gone, not left sleeping.
    let addr = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(addr) = fs::read_to_string(executable.with_extension("listener"))
                .ok()
                .and_then(|value| value.parse().ok())
            {
                break addr;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("the helper never started");
    wait_for_exit(addr).await;
}

fn config(executable: &Path) -> SourcesConfig {
    SourcesConfig {
        ytdlp: YtDlpConfig {
            executable: Some(executable.to_path_buf()),
            ..YtDlpConfig::default()
        },
        ..SourcesConfig::default()
    }
}

fn compile_fake_extractor(directory: &Path) -> PathBuf {
    let executable = directory.join(format!("fake-yt-dlp{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["--edition=2021", "tests/fixtures/fake_ytdlp.rs", "-o"])
        .arg(&executable)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    executable
}

async fn play(state: &DaemonState, uri: &str) -> Value {
    reply(state, json!({ "cmd": "play", "uri": uri })).await
}

async fn reply(state: &DaemonState, request: Value) -> Value {
    serde_json::from_str(&handle_line(state, &request.to_string()).await).unwrap()
}

async fn bandcamp_status(state: &DaemonState) -> Value {
    let reply = handle_line(state, r#"{"cmd":"sources"}"#).await;
    let response: Value = serde_json::from_str(&reply).unwrap();
    response["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["name"] == "bandcamp")
        .unwrap()
        .clone()
}

async fn wait_for_exit(addr: SocketAddr) {
    timeout(Duration::from_secs(15), async {
        while TcpStream::connect(addr).await.is_ok() {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("request did not stop the extractor");
}

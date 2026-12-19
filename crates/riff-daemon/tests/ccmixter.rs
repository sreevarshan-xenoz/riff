#![cfg(feature = "source-ccmixter")]

mod fixtures {
    pub mod audio;
    pub mod endless;
}

use riff_core::source::{ccmixter::CcMixterConfig, SourcesConfig};
use riff_daemon::{api::handle_line, build_daemon_state, DaemonState};
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn catalog_upload(server: &MockServer) -> Value {
    json!([{
        "upload_id": 42,
        "upload_name": "Night Lights",
        "user_real_name": "Test Artist",
        "license_name": "Attribution 4.0",
        "license_url": "https://creativecommons.org/licenses/by/4.0/",
        "file_page_url": "https://ccmixter.org/files/test/42",
        "files": [{
            "download_url": format!("{}/song.wav", server.uri()),
            "file_is_remote": 0,
            "file_format_info": {"default-ext": "wav", "ps": "0:01"}
        }]
    }])
}

async fn mount_audio(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/song.wav"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(fixtures::audio::silent_wav(), "audio/wav"),
        )
        .mount(server)
        .await;
}

fn state_for(server: &MockServer) -> std::sync::Arc<DaemonState> {
    build_daemon_state(
        true,
        &SourcesConfig {
            ccmixter: CcMixterConfig {
                enabled: true,
                query_url: format!("{}/api/query", server.uri()),
            },
            allowed_stream_addrs: vec![*server.address()],
            ..SourcesConfig::default()
        },
    )
    .unwrap()
}

#[tokio::test]
async fn exposes_track_attribution_and_plays_the_catalog_audio() {
    let server = MockServer::start().await;
    let upload = catalog_upload(&server);
    for (key, value) in [("search", "Night Lights"), ("ids", "42")] {
        Mock::given(method("GET"))
            .and(path("/api/query"))
            .and(query_param("f", "json"))
            .and(query_param(key, value))
            .respond_with(ResponseTemplate::new(200).set_body_json(&upload))
            .expect(if key == "ids" { 3 } else { 2 })
            .mount(&server)
            .await;
    }
    mount_audio(&server).await;
    let state = state_for(&server);
    let reply = handle_line(
        &state,
        r#"{"cmd":"search","source":"ccmixter","query":"Night Lights"}"#,
    )
    .await;
    let results: Value = serde_json::from_str(&reply).unwrap();
    let track = &results["results"][0];
    assert_eq!(track["id"], "ccmixter:42", "{reply}");
    assert_eq!(
        track["license"],
        json!({
            "name": "Attribution 4.0",
            "url": "https://creativecommons.org/licenses/by/4.0/",
            "track_url": "https://ccmixter.org/files/test/42"
        })
    );
    let reply = handle_line(&state, r#"{"cmd":"play","track_id":"ccmixter:42"}"#).await;
    let playback: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(playback["state"], "playing", "{reply}");
    assert_eq!(playback["artist"], "Test Artist");

    let directory = tempfile::tempdir().unwrap();
    let playlist = directory.path().join("catalog.csv");
    std::fs::write(
        &playlist,
        "title,artist\nNight Lights,Test Artist\nNight Lights,\n",
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/api/query"))
        .and(query_param("search", "Test Artist Night Lights"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&upload))
        .expect(1)
        .mount(&server)
        .await;
    let reply = handle_line(
        &state,
        &json!({
            "cmd":"playlist-import","source":"ccmixter","path":playlist
        })
        .to_string(),
    )
    .await;
    let report: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(report["matches"][0]["confidence"], "matched", "{reply}");
    assert_eq!(report["matches"][1]["confidence"], "uncertain", "{reply}");
}

#[tokio::test]
async fn restored_queue_auto_advances_from_catalog_audio_to_a_local_file() {
    use riff_core::audio::PlaybackState;
    use std::time::Duration;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/query"))
        .and(query_param("ids", "42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(catalog_upload(&server)))
        .expect(1)
        .mount(&server)
        .await;
    mount_audio(&server).await;
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("queue.sqlite3");
    let file = directory.path().join("local.wav");
    std::fs::write(&file, fixtures::audio::silent_wav()).unwrap();
    let local_id = format!("local:{}", file.display());
    let state = state_for(&server);
    state.load_queue(&database).await.unwrap();
    for track_id in ["ccmixter:42", &local_id] {
        let reply = handle_line(
            &state,
            &json!({"cmd":"queue","action":"add","track_id":track_id}).to_string(),
        )
        .await;
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], true);
    }
    drop(state);
    let state = state_for(&server);
    state.load_queue(&database).await.unwrap();
    let reply = handle_line(&state, r#"{"cmd":"next"}"#).await;
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["source"], "ccmixter", "{reply}");
    tokio::time::timeout(Duration::from_secs(4), async {
        while state.player.now_playing().state != PlaybackState::Stopped {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state.tick_queue().await, None);
    assert_eq!(state.player.now_playing().source.as_deref(), Some("local"));
}

#[tokio::test]
async fn a_catalog_answer_that_never_ends_is_refused_at_the_size_limit() {
    let (url, sent) = fixtures::endless::endless_json_server();
    let state = build_daemon_state(
        true,
        &SourcesConfig {
            ccmixter: CcMixterConfig {
                enabled: true,
                query_url: format!("{url}/api/query"),
            },
            ..SourcesConfig::default()
        },
    )
    .unwrap();
    let started = std::time::Instant::now();
    let reply: Value = serde_json::from_str(
        &handle_line(
            &state,
            r#"{"cmd":"search","source":"ccmixter","query":"x"}"#,
        )
        .await,
    )
    .unwrap();
    assert_eq!(reply["error"]["code"], "network_error", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("larger than 4 MiB"));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(sent.load(std::sync::atomic::Ordering::Relaxed) < 32 * 1024 * 1024);
}

#![cfg(feature = "source-podcast")]

#[path = "fixtures/audio.rs"]
mod audio;

use riff_core::source::{podcast::PodcastConfig, SourcesConfig};
use riff_daemon::{api::handle_line, build_daemon_state};
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[tokio::test]
async fn searches_podcast_feeds_and_resolves_an_episode_after_restart() {
    let server = MockServer::start().await;
    let directory =
        json!({"results":[{"collectionId":42,"feedUrl":format!("{}/feed.xml",server.uri())}]});
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("term", "Test Show"))
        .and(query_param("media", "podcast"))
        .respond_with(ResponseTemplate::new(200).set_body_json(directory.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/lookup"))
        .and(query_param("id", "42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(directory))
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"<rss><channel><title>Test Show</title>
        <item><title>Text only</title></item>
        <item><title>Episode One</title><guid isPermaLink="false">episode-one</guid><enclosure url="audio.wav" type="audio/wav"/></item>
        </channel></rss>"#)).mount(&server).await;
    let wav = audio::silent_wav();
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(move |request: &Request| {
            let start = request
                .headers
                .get("range")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("bytes="))
                .and_then(|value| value.split_once('-'))
                .and_then(|(start, _)| start.parse::<usize>().ok())
                .unwrap_or(0);
            let length = wav.len();
            if start >= length {
                return ResponseTemplate::new(416)
                    .insert_header("Content-Range", format!("bytes */{length}"));
            }
            ResponseTemplate::new(206)
                .insert_header(
                    "Content-Range",
                    format!("bytes {start}-{}/{length}", length - 1),
                )
                .set_body_bytes(wav[start..].to_vec())
        })
        .mount(&server)
        .await;
    let config = SourcesConfig {
        podcast: PodcastConfig {
            enabled: true,
            directory_url: server.uri(),
        },
        allowed_stream_addrs: vec![*server.address()],
        ..SourcesConfig::default()
    };
    let temp = tempfile::tempdir().unwrap();
    let positions = temp.path().join("positions.json");
    let state = build_daemon_state(true, &config).unwrap();
    let reply = handle_line(
        &state,
        r#"{"cmd":"search","source":"podcast","query":"Test Show"}"#,
    )
    .await;
    let value: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(
        value["results"].as_array().map(Vec::len),
        Some(1),
        "{reply}"
    );
    let id = value["results"][0]["id"].as_str().unwrap();
    assert!(id.starts_with("podcast:42:"));
    state.load_podcast_positions(positions.clone()).unwrap();
    let reply = handle_line(&state, &json!({"cmd":"play","track_id":id}).to_string()).await;
    let value: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(value["state"], "playing", "{reply}");
    assert_eq!(value["title"], "Episode One");
    assert_eq!(value["artist"], "Test Show");
    let seek = handle_line(&state, r#"{"cmd":"seek","position_ms":400}"#).await;
    let seek: Value = serde_json::from_str(&seek).unwrap();
    let seek_position = seek["position_ms"].as_u64().unwrap();
    assert!((250..=420).contains(&seek_position), "{seek}");
    handle_line(&state, r#"{"cmd":"pause"}"#).await;
    drop(state);

    let state = build_daemon_state(true, &config).unwrap();
    state.load_podcast_positions(positions).unwrap();
    let reply = handle_line(&state, &json!({"cmd":"play","track_id":id}).to_string()).await;
    let resumed: Value = serde_json::from_str(&reply).unwrap();
    let resumed_position = resumed["position_ms"].as_u64().unwrap();
    assert!(
        resumed_position >= seek_position && resumed_position < 500,
        "{reply}"
    );
}

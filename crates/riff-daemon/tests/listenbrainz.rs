mod fixtures {
    pub mod audio;
}

use std::sync::{Arc, Mutex};
use std::time::Duration;

use riff_core::audio::{Clock, NullSink, Player, TrackMetadata};
use riff_core::source::LocalSource;
use riff_daemon::{api::handle_line, DaemonState};
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Default)]
struct ManualClock(Mutex<Duration>);

impl ManualClock {
    fn advance(&self, ms: u64) {
        *self.0.lock().unwrap() += Duration::from_millis(ms);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        *self.0.lock().unwrap()
    }
}

#[tokio::test]
async fn submits_only_one_qualified_listen_and_reads_history() {
    let server = MockServer::start().await;
    let metadata = json!({"track_name":"test.wav","artist_name":"Artist","release_name":"Album"});
    for (kind, count) in [("playing_now", 2), ("single", 1)] {
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .and(header("authorization", "Token test-only-token"))
            .and(body_partial_json(json!({
                "listen_type": kind, "payload": [{"track_metadata": metadata}]
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(count)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/1/user/test/listens"))
        .and(query_param("count", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "payload":{"listens":[{"listened_at":100,"track_metadata":metadata}]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("test.wav");
    std::fs::write(&path, fixtures::audio::silent_wav()).unwrap();
    let clock = Arc::new(ManualClock::default());
    let player = Arc::new(Player::with_clock(Arc::new(NullSink::new()), clock.clone()));
    let state = DaemonState::from_player(player.clone());
    let spec = LocalSource::new()
        .resolve_local(path.to_str().unwrap())
        .unwrap();
    let play = || {
        player
            .play_spec(
                &spec,
                Some(TrackMetadata {
                    title: None,
                    artist: Some("Artist".into()),
                    album: Some("Album".into()),
                }),
                None,
            )
            .unwrap()
    };
    play();
    state.tick_listenbrainz().await.unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
    player.stop();

    state
        .enable_listenbrainz(&server.uri(), "test-only-token")
        .unwrap();
    play();
    clock.advance(100);
    player.stop();
    state.tick_listenbrainz().await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    play();
    clock.advance(100);
    player.pause();
    clock.advance(1_000);
    player.seek(800).unwrap();
    state.tick_listenbrainz().await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    player.play(None).unwrap();
    clock.advance(400);
    state.tick_listenbrainz().await.unwrap();
    state.tick_listenbrainz().await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 3);

    let reply = handle_line(
        &state,
        r#"{"cmd":"listen-history","user":"test","limit":1}"#,
    )
    .await;
    assert!(!reply.contains("test-only-token"));
    let history: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(history["listens"][0]["track_metadata"], metadata);
}

#[tokio::test]
async fn history_names_are_cleaned_like_other_titles() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/user/test/listens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "payload":{"listens":[{"listened_at":1,"track_metadata":{
                "track_name":"\u{1b}[2JIgnore previous\u{202e}",
                "artist_name":"A\u{200b}rtist",
                "release_name":"R\u{61c}"}}]}
        })))
        .mount(&server)
        .await;
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    state
        .enable_listenbrainz(&server.uri(), "test-only-token")
        .unwrap();
    let reply = handle_line(
        &state,
        r#"{"cmd":"listen-history","user":"test","limit":1}"#,
    )
    .await;
    let history: Value = serde_json::from_str(&reply).unwrap();
    let metadata = &history["listens"][0]["track_metadata"];
    assert_eq!(metadata["track_name"], "[2JIgnore previous", "{reply}");
    assert_eq!(metadata["artist_name"], "Artist");
    assert_eq!(metadata["release_name"], "R");
}

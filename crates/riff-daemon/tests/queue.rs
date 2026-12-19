mod fixtures {
    pub mod audio;
}

use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{NullSink, PlaybackState, Player};
use riff_daemon::{api::handle_line, DaemonState};
use serde_json::{json, Value};

async fn request(state: &DaemonState, command: Value) -> Value {
    let reply: Value =
        serde_json::from_str(&handle_line(state, &command.to_string()).await).unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    reply
}

#[tokio::test]
async fn priority_entries_survive_restart_and_advance_after_eof() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("queue.sqlite3");
    let first = directory.path().join("first.wav");
    let second = directory.path().join("second.wav");
    for path in [&first, &second] {
        std::fs::write(path, fixtures::audio::silent_wav()).unwrap();
    }
    let first = format!("local:{}", first.display());
    let second = format!("local:{}", second.display());
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    state.load_queue(&database).await.unwrap();
    request(
        &state,
        json!({"cmd":"queue","action":"add","track_id":second}),
    )
    .await;
    request(
        &state,
        json!({"cmd":"queue","action":"play_next","track_id":first}),
    )
    .await;
    drop(state);

    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    state.load_queue(&database).await.unwrap();
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert_eq!(queue["entries"][0]["track_id"], first);
    assert_eq!(queue["entries"][1]["track_id"], second);
    request(
        &state,
        json!({"cmd":"queue","action":"mode","shuffle":true}),
    )
    .await;
    let playing = request(&state, json!({"cmd":"next"})).await;
    assert_eq!(playing["state"], "playing");
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert_eq!(queue["entries"][0]["track_id"], second);
    tokio::time::timeout(Duration::from_secs(4), async {
        while state.player.now_playing().state != PlaybackState::Stopped {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state.tick_queue().await, None);
    assert_eq!(state.player.now_playing().state, PlaybackState::Playing);
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert!(queue["entries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn saved_playlist_restarts_exports_and_enqueues_in_order() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("playlists.sqlite3");
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    state.load_queue(&database).await.unwrap();
    request(
        &state,
        json!({"cmd":"saved-playlist","action":"create","playlist_id":"Focus"}),
    )
    .await;
    for track_id in ["ccmixter:42", "local:/music/two.wav"] {
        request(
            &state,
            json!({
                "cmd":"saved-playlist","action":"add","playlist_id":"Focus","track_id":track_id
            }),
        )
        .await;
    }
    drop(state);
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    state.load_queue(&database).await.unwrap();
    let names = request(&state, json!({"cmd":"saved-playlist"})).await;
    assert_eq!(names["names"], json!(["Focus"]));
    let m3u = request(
        &state,
        json!({
            "cmd":"saved-playlist","action":"export","playlist_id":"Focus","format":"m3u"
        }),
    )
    .await;
    assert!(m3u["text"]
        .as_str()
        .unwrap()
        .ends_with("#EXTINF:-1,local:/music/two.wav\n/music/two.wav\n"));
    let csv = request(
        &state,
        json!({
            "cmd":"saved-playlist","action":"export","playlist_id":"Focus","format":"csv"
        }),
    )
    .await;
    assert_eq!(csv["text"], "title,artist,track_id\nccmixter:42,,ccmixter:42\nlocal:/music/two.wav,,local:/music/two.wav\n");
    request(
        &state,
        json!({"cmd":"saved-playlist","action":"enqueue","playlist_id":"Focus"}),
    )
    .await;
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert_eq!(queue["entries"][0]["track_id"], "ccmixter:42");
    assert_eq!(queue["entries"][1]["track_id"], "local:/music/two.wav");
}

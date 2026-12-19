mod fixtures {
    pub mod audio;
}

use std::sync::Arc;

use riff_core::audio::{NullSink, Player};
use riff_daemon::{api::handle_line, build_daemon_state, DaemonState};
use serde_json::{json, Value};

async fn call(state: &DaemonState, command: Value) -> Value {
    serde_json::from_str(&handle_line(state, &command.to_string()).await).unwrap()
}

async fn request(state: &DaemonState, command: Value) -> Value {
    let reply = call(state, command).await;
    assert_eq!(reply["ok"], true, "{reply}");
    reply
}

fn queue_ids(queue: &Value) -> Vec<String> {
    queue["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["track_id"].as_str().unwrap().to_string())
        .collect()
}

async fn queue_with(tracks: &[&str]) -> (tempfile::TempDir, DaemonState) {
    let directory = tempfile::tempdir().unwrap();
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    state
        .load_queue(&directory.path().join("queue.sqlite3"))
        .await
        .unwrap();
    for track in tracks {
        request(
            &state,
            json!({"cmd":"queue","action":"add","track_id":track}),
        )
        .await;
    }
    (directory, state)
}

#[tokio::test]
async fn queue_entries_can_be_removed_and_reordered_individually() {
    let (_dir, state) = queue_with(&["local:/a.wav", "local:/b.wav", "local:/c.wav"]).await;
    let queue = request(&state, json!({"cmd":"queue"})).await;
    let ids: Vec<i64> = queue["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_i64().unwrap())
        .collect();

    let moved = request(
        &state,
        json!({"cmd":"queue","action":"move","entry_id":ids[2],"to":0}),
    )
    .await;
    assert_eq!(
        queue_ids(&moved),
        ["local:/c.wav", "local:/a.wav", "local:/b.wav"]
    );
    let moved = request(
        &state,
        json!({"cmd":"queue","action":"move","entry_id":ids[2],"to":2}),
    )
    .await;
    assert_eq!(
        queue_ids(&moved),
        ["local:/a.wav", "local:/b.wav", "local:/c.wav"]
    );
    let clamped = request(
        &state,
        json!({"cmd":"queue","action":"move","entry_id":ids[0],"to":99}),
    )
    .await;
    assert_eq!(
        queue_ids(&clamped),
        ["local:/b.wav", "local:/c.wav", "local:/a.wav"]
    );

    let removed = request(
        &state,
        json!({"cmd":"queue","action":"remove","entry_id":ids[1]}),
    )
    .await;
    assert_eq!(queue_ids(&removed), ["local:/c.wav", "local:/a.wav"]);

    for command in [
        json!({"cmd":"queue","action":"remove","entry_id":ids[1]}),
        json!({"cmd":"queue","action":"move","entry_id":999_999,"to":0}),
    ] {
        let reply = call(&state, command).await;
        assert_eq!(reply["error"]["code"], "not_found", "{reply}");
    }
    for command in [
        json!({"cmd":"queue","action":"remove"}),
        json!({"cmd":"queue","action":"move","entry_id":ids[0]}),
    ] {
        let reply = call(&state, command).await;
        assert_eq!(reply["error"]["code"], "invalid_request", "{reply}");
    }
}

#[tokio::test]
async fn reordering_keeps_play_next_entries_ahead_of_appended_ones() {
    let (_dir, state) = queue_with(&["local:/a.wav", "local:/b.wav"]).await;
    request(
        &state,
        json!({"cmd":"queue","action":"play_next","track_id":"local:/first.wav"}),
    )
    .await;
    let queue = request(&state, json!({"cmd":"queue"})).await;
    let last = queue["entries"][2]["id"].as_i64().unwrap();
    request(
        &state,
        json!({"cmd":"queue","action":"move","entry_id":last,"to":1}),
    )
    .await;
    let added = request(
        &state,
        json!({"cmd":"queue","action":"add","track_id":"local:/z.wav"}),
    )
    .await;
    assert_eq!(added["entries"].as_array().unwrap().len(), 4);
    assert_eq!(queue_ids(&added)[3], "local:/z.wav");
    let next = request(
        &state,
        json!({"cmd":"queue","action":"play_next","track_id":"local:/now.wav"}),
    )
    .await;
    assert_eq!(queue_ids(&next)[0], "local:/now.wav");
}

#[tokio::test]
async fn lyrics_command_returns_every_synchronized_line() {
    let directory = tempfile::tempdir().unwrap();
    let track = directory.path().join("song.wav");
    std::fs::write(&track, fixtures::audio::silent_wav()).unwrap();
    std::fs::write(
        track.with_extension("lrc"),
        "[00:01.50]Second line\n[00:00.00]First line\n[00:03.0]\n",
    )
    .unwrap();
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));

    let none = request(&state, json!({"cmd":"lyrics"})).await;
    assert_eq!(none["lines"], json!([]));

    request(&state, json!({"cmd":"play","path":track.to_str().unwrap()})).await;
    let lyrics = request(&state, json!({"cmd":"lyrics"})).await;
    assert_eq!(
        lyrics["lines"],
        json!([
            {"time_ms":0,"text":"First line"},
            {"time_ms":1500,"text":"Second line"},
            {"time_ms":3000,"text":""},
        ])
    );
}

#[tokio::test]
async fn library_list_pages_the_local_index_with_a_total() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["delta", "alpha", "charlie", "bravo"] {
        std::fs::write(
            directory.path().join(format!("{name}.wav")),
            fixtures::audio::silent_wav(),
        )
        .unwrap();
    }
    let state = build_daemon_state(true, &Default::default()).unwrap();
    let scan = request(
        &state,
        json!({"cmd":"library-scan","path":directory.path().to_str().unwrap()}),
    )
    .await;
    assert_eq!(scan["indexed"], 4);

    let titles = |reply: &Value| -> Vec<String> {
        reply["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|track| track["title"].as_str().unwrap().to_string())
            .collect()
    };
    let first = request(&state, json!({"cmd":"library-list","limit":3})).await;
    assert_eq!(titles(&first), ["alpha", "bravo", "charlie"]);
    assert_eq!(first["total"], 4);
    let rest = request(&state, json!({"cmd":"library-list","offset":3,"limit":3})).await;
    assert_eq!(titles(&rest), ["delta"]);
    assert_eq!(rest["total"], 4);
    assert_eq!(first["tracks"][0]["source"], "local");

    let filtered = request(&state, json!({"cmd":"library-list","query":"CHAR"})).await;
    assert_eq!(titles(&filtered), ["charlie"]);
    assert_eq!(filtered["total"], 1);

    // Listed ids are playable.
    let id = first["tracks"][0]["id"].as_str().unwrap();
    request(&state, json!({"cmd":"play","track_id":id})).await;
}

#[tokio::test]
async fn library_list_reports_disabled_without_an_index() {
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let reply = call(&state, json!({"cmd":"library-list"})).await;
    assert_eq!(reply["error"]["code"], "source_disabled", "{reply}");
}

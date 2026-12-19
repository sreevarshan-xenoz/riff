mod fixtures {
    pub mod audio;
}

use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{NullSink, PlaybackState, Player};
use riff_daemon::{api::handle_line, DaemonState};
use serde_json::{json, Value};

async fn send(state: &DaemonState, request: Value) -> Value {
    serde_json::from_str(&handle_line(state, &request.to_string()).await).unwrap()
}

async fn queue_of(files: &[String]) -> (Arc<DaemonState>, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(DaemonState::from_player(Arc::new(Player::new(Arc::new(
        NullSink::new(),
    )))));
    state
        .load_queue(&directory.path().join("queue.sqlite3"))
        .await
        .unwrap();
    for file in files {
        let reply = send(
            &state,
            json!({"cmd":"queue","action":"add","track_id":format!("local:{file}")}),
        )
        .await;
        assert_eq!(reply["ok"], true, "{reply}");
    }
    (state, directory)
}

fn wav(directory: &std::path::Path, name: &str) -> String {
    let path = directory.join(name);
    std::fs::write(&path, fixtures::audio::silent_wav()).unwrap();
    path.display().to_string()
}

async fn wait_until_stopped(state: &DaemonState) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while state.player.now_playing().state != PlaybackState::Stopped {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn next_and_auto_advance_skip_an_entry_that_cannot_play() {
    let files = tempfile::tempdir().unwrap();
    let first = wav(files.path(), "first.wav");
    let second = wav(files.path(), "second.wav");
    let missing = files.path().join("missing.wav").display().to_string();
    let (state, _db) = queue_of(&[first, missing.clone(), second]).await;

    // `next` starts the first entry; when it ends the tick reaches the broken one.
    let started = send(&state, json!({"cmd":"next"})).await;
    assert_eq!(started["state"], "playing", "{started}");
    wait_until_stopped(&state).await;
    assert_eq!(state.tick_queue().await, None);
    let playing = state.player.now_playing();
    assert_eq!(playing.state, PlaybackState::Playing);
    assert_eq!(playing.title.as_deref(), Some("second.wav"));

    // The broken entry stays listed (nothing is silently dropped); the good one is gone.
    let queue = send(&state, json!({"cmd":"queue"})).await;
    let ids: Vec<_> = queue["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["track_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, [format!("local:{missing}")]);
    wait_until_stopped(&state).await;
    assert_eq!(state.tick_queue().await, None);
    assert_eq!(state.player.now_playing().state, PlaybackState::Stopped);
}

#[tokio::test]
async fn next_tells_the_client_what_it_skipped() {
    let files = tempfile::tempdir().unwrap();
    let good = wav(files.path(), "good.wav");
    let missing = files.path().join("missing.wav").display().to_string();
    let (state, _db) = queue_of(&[missing.clone(), missing, good]).await;
    let played = send(&state, json!({"cmd":"next"})).await;
    assert_eq!(played["state"], "playing", "{played}");
    assert_eq!(played["title"], "good.wav");
    assert_eq!(
        played["notice"], "skipped 2 unplayable queue entries",
        "{played}"
    );
}

#[tokio::test]
async fn a_queue_with_nothing_playable_answers_once_and_does_not_loop() {
    let files = tempfile::tempdir().unwrap();
    let one = files.path().join("one.wav").display().to_string();
    let two = files.path().join("two.wav").display().to_string();
    let (state, _db) = queue_of(&[one, two]).await;
    for _ in 0..2 {
        let reply =
            tokio::time::timeout(Duration::from_secs(10), send(&state, json!({"cmd":"next"})))
                .await
                .expect("next looped over the queue");
        assert_eq!(reply["error"]["code"], "not_found", "{reply}");
    }
    let queue = send(&state, json!({"cmd":"queue"})).await;
    assert_eq!(queue["entries"].as_array().unwrap().len(), 2);
    assert_eq!(state.tick_queue().await, None);
}

#[tokio::test]
async fn repeat_all_cycles_the_playable_entries_and_never_stalls_on_the_broken_one() {
    let files = tempfile::tempdir().unwrap();
    let one = wav(files.path(), "one.wav");
    let two = wav(files.path(), "two.wav");
    let missing = files.path().join("missing.wav").display().to_string();
    let (state, _db) = queue_of(&[one, missing.clone(), two]).await;
    let mode = send(
        &state,
        json!({"cmd":"queue","action":"mode","repeat":"all"}),
    )
    .await;
    assert_eq!(mode["ok"], true, "{mode}");

    let first = send(&state, json!({"cmd":"next"})).await;
    assert_eq!(first["title"], "one.wav", "{first}");
    let mut titles = vec![];
    for _ in 0..4 {
        wait_until_stopped(&state).await;
        assert_eq!(state.tick_queue().await, None);
        titles.push(state.player.now_playing().title.unwrap());
    }
    // one, (missing skipped) two, one, two: the broken entry is passed over every lap.
    assert_eq!(titles, ["two.wav", "one.wav", "two.wav", "one.wav"]);
    let queue = send(&state, json!({"cmd":"queue"})).await;
    assert_eq!(queue["entries"].as_array().unwrap().len(), 3);
    assert!(queue["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["track_id"] == format!("local:{missing}")));
}

#[tokio::test]
async fn repeat_one_with_an_active_entry_that_now_fails_stops_instead_of_looping() {
    let files = tempfile::tempdir().unwrap();
    let song = wav(files.path(), "song.wav");
    let (state, _db) = queue_of(std::slice::from_ref(&song)).await;
    let mode = send(
        &state,
        json!({"cmd":"queue","action":"mode","repeat":"one"}),
    )
    .await;
    assert_eq!(mode["ok"], true, "{mode}");
    let started = send(&state, json!({"cmd":"next"})).await;
    assert_eq!(started["state"], "playing", "{started}");
    // The file goes away while it plays; when it ends the repeat has nothing to repeat.
    std::fs::remove_file(&song).unwrap();
    wait_until_stopped(&state).await;
    let failure = state.tick_queue().await.expect("the repeat fails");
    assert_eq!(failure.code, "not_found");
    assert_eq!(
        state.tick_queue().await,
        None,
        "the tick must not retry in a loop"
    );
    assert_eq!(state.player.now_playing().state, PlaybackState::Stopped);
}

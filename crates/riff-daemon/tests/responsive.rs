mod fixtures {
    pub mod audio;
    pub mod slow;
}

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use riff_core::source::SourcesConfig;
use riff_daemon::{api::handle_line, build_daemon_state, DaemonState};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio::time::sleep;

async fn send(state: &DaemonState, request: Value) -> Value {
    serde_json::from_str(&handle_line(state, &request.to_string()).await).unwrap()
}

/// Sends `request` and requires the answer well within the time a stuck play would take.
async fn prompt(state: &DaemonState, request: Value) -> Value {
    let started = Instant::now();
    let reply = send(state, request.clone()).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{request} took {:?} while a play was opening",
        started.elapsed()
    );
    reply
}

/// Waits until the server has accepted `count` connections: the play is really in flight.
async fn reached(accepted: &std::sync::atomic::AtomicUsize, count: usize) {
    for _ in 0..1000 {
        if accepted.load(Ordering::SeqCst) >= count {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("the play never reached the server");
}

fn stuck_play(state: &Arc<DaemonState>, url: String) -> JoinHandle<Value> {
    let state = Arc::clone(state);
    tokio::spawn(async move { send(&state, json!({"cmd":"play","uri":url})).await })
}

async fn finished_promptly(stuck: JoinHandle<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(10), stuck)
        .await
        .expect("the replaced play kept running")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn control_commands_answer_while_a_play_is_stuck_and_replace_it() {
    let wav = fixtures::audio::silent_wav();
    let (addr, stop, _, accepted) = fixtures::slow::slow_server_counting(wav.clone());
    let state = build_daemon_state(
        true,
        &SourcesConfig {
            allowed_stream_addrs: vec![addr],
            ..SourcesConfig::default()
        },
    )
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let local = directory.path().join("local.wav");
    std::fs::write(&local, &wav).unwrap();

    // A server that sends one byte at a time: commands that leave the play alone answer at once,
    // and `pause` answers at once and replaces it.
    let stuck = stuck_play(&state, format!("http://{addr}/trickle"));
    reached(&accepted, 1).await;
    assert_eq!(
        prompt(&state, json!({"cmd":"now-playing"})).await["ok"],
        true
    );
    assert_eq!(prompt(&state, json!({"cmd":"queue"})).await["ok"], true);
    let added = json!({"cmd":"queue","action":"add","track_id":"local:/missing.wav"});
    assert_eq!(prompt(&state, added).await["ok"], true);
    let seek = prompt(&state, json!({"cmd":"seek","position_ms":1})).await;
    assert_eq!(seek["error"]["code"], "no_track");
    assert_eq!(prompt(&state, json!({"cmd":"pause"})).await["ok"], true);
    let replaced = finished_promptly(stuck).await;
    assert_eq!(replaced["error"]["code"], "superseded", "{replaced}");

    // A newer play starts at once and replaces the stuck one.
    let stuck = stuck_play(&state, format!("http://{addr}/trickle"));
    reached(&accepted, 2).await;
    let played = prompt(&state, json!({"cmd":"play","path":local})).await;
    assert_eq!(played["state"], "playing", "{played}");
    assert_eq!(
        finished_promptly(stuck).await["error"]["code"],
        "superseded"
    );

    // `stop` replaces it too, and the slow server answering later does not start playback.
    let stuck = stuck_play(&state, format!("http://{addr}/hold"));
    reached(&accepted, 3).await;
    let stopped = prompt(&state, json!({"cmd":"stop"})).await;
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert_eq!(
        finished_promptly(stuck).await["error"]["code"],
        "superseded"
    );
    // The slow server answers 1.5 s after it was asked; wait well past that.
    sleep(Duration::from_millis(4000)).await;
    let after = send(&state, json!({"cmd":"now-playing"})).await;
    assert_eq!(after["state"], "stopped", "{after}");
    stop.store(true, Ordering::Relaxed);
}

mod fixtures {
    pub mod audio;
    pub mod slow;
}

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use riff_core::audio::{HttpSourceConfig, NullSink, PlaybackState, Player, SystemClock};
use riff_core::source::{SourceProvider, SourceRegistry, StreamSpec, TrackRef};
use riff_core::CoreError;
use riff_daemon::{api::handle_line, DaemonState};
use serde_json::{json, Value};

/// A source whose only track plays from a local file until `slow` is set, then streams from a
/// server that trickles bytes forever.
struct Slow {
    addr: SocketAddr,
    local: std::path::PathBuf,
    slow: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl SourceProvider for Slow {
    fn name(&self) -> &str {
        "slow"
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        Ok(Vec::new())
    }

    async fn resolve(&self, _track_id: &str) -> Result<StreamSpec, CoreError> {
        let url = if self.slow.load(Ordering::SeqCst) {
            format!("http://{}/trickle", self.addr)
        } else {
            url::Url::from_file_path(&self.local)
                .expect("an absolute path")
                .to_string()
        };
        Ok(StreamSpec {
            source: "slow".into(),
            url,
            headers: Default::default(),
            server_auth: None,
            expiry: None,
            content_type: None,
            metadata: None,
            duration_ms: None,
        })
    }
}

async fn send(state: &DaemonState, request: Value) -> Value {
    serde_json::from_str(&handle_line(state, &request.to_string()).await).unwrap()
}

fn state(addr: SocketAddr) -> Arc<DaemonState> {
    state_with(
        addr,
        Default::default(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
    )
}

fn state_with(
    addr: SocketAddr,
    local: std::path::PathBuf,
    slow: Arc<std::sync::atomic::AtomicBool>,
) -> Arc<DaemonState> {
    let player = Player::with_config(
        Arc::new(NullSink::new()),
        Arc::new(SystemClock::new()),
        vec![],
        HttpSourceConfig {
            allow_addrs: vec![addr],
            ..HttpSourceConfig::default()
        },
    );
    Arc::new(DaemonState::new(
        Arc::new(player),
        Arc::new(SourceRegistry::with_providers(vec![Arc::new(Slow {
            addr,
            local,
            slow,
        })])),
    ))
}

/// The server is still trickling, so a connection that closed is a client that gave up.
async fn released(live: &std::sync::atomic::AtomicUsize) {
    for _ in 0..500 {
        if live.load(Ordering::SeqCst) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the open kept its connection to a server that was still trickling");
}

/// Waits until the server has accepted `count` connections: the client has reached it.
async fn reached(accepted: &std::sync::atomic::AtomicUsize, count: usize) {
    for _ in 0..1000 {
        if accepted.load(Ordering::SeqCst) >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the open never reached the server");
}

async fn opening_next(
    state: &Arc<DaemonState>,
    accepted: &std::sync::atomic::AtomicUsize,
) -> tokio::task::JoinHandle<Value> {
    let added = send(
        state,
        json!({"cmd":"queue","action":"add","track_id":"slow:1"}),
    )
    .await;
    assert_eq!(added["ok"], true, "{added}");
    let state = Arc::clone(state);
    let next = tokio::spawn(async move { send(&state, json!({"cmd":"next"})).await });
    reached(accepted, 1).await;
    next
}

async fn replaced(next: tokio::task::JoinHandle<Value>) {
    let reply = tokio::time::timeout(Duration::from_secs(10), next)
        .await
        .expect("the advance kept opening")
        .unwrap();
    assert_eq!(reply["error"]["code"], "superseded", "{reply}");
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_queue_ends_the_advance_that_is_opening() {
    let (addr, stop, live, accepted) =
        fixtures::slow::slow_server_counting(fixtures::audio::silent_wav());
    let state = state(addr);
    let next = opening_next(&state, &accepted).await;
    let cleared = send(&state, json!({"cmd":"queue","action":"clear"})).await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    replaced(next).await;
    // Nothing starts on the emptied queue, and the tick has nothing to continue.
    assert_eq!(state.tick_queue().await, None);
    assert_eq!(state.player.now_playing().state, PlaybackState::Stopped);
    let queue = send(&state, json!({"cmd":"queue"})).await;
    assert!(queue["entries"].as_array().unwrap().is_empty());
    released(&live).await;
    stop.store(true, Ordering::Relaxed);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_the_entry_being_opened_ends_the_advance() {
    let (addr, stop, live, accepted) =
        fixtures::slow::slow_server_counting(fixtures::audio::silent_wav());
    let state = state(addr);
    let next = opening_next(&state, &accepted).await;
    let queue = send(&state, json!({"cmd":"queue"})).await;
    let entry = queue["entries"][0]["id"].as_i64().unwrap();
    let removed = send(
        &state,
        json!({"cmd":"queue","action":"remove","entry_id":entry}),
    )
    .await;
    assert_eq!(removed["ok"], true, "{removed}");
    replaced(next).await;
    assert_eq!(state.player.now_playing().state, PlaybackState::Stopped);
    assert_eq!(state.tick_queue().await, None);
    released(&live).await;
    stop.store(true, Ordering::Relaxed);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_another_entry_leaves_the_advance_alone() {
    let (addr, stop, live, accepted) =
        fixtures::slow::slow_server_counting(fixtures::audio::silent_wav());
    let state = state(addr);
    let next = opening_next(&state, &accepted).await;
    let second = send(
        &state,
        json!({"cmd":"queue","action":"add","track_id":"slow:2"}),
    )
    .await;
    let entry = second["entries"][1]["id"].as_i64().unwrap();
    let removed = send(
        &state,
        json!({"cmd":"queue","action":"remove","entry_id":entry}),
    )
    .await;
    assert_eq!(removed["ok"], true, "{removed}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!next.is_finished(), "an unrelated remove ended the advance");
    let stopped = send(&state, json!({"cmd":"stop"})).await;
    assert_eq!(stopped["state"], "stopped");
    replaced(next).await;
    released(&live).await;
    stop.store(true, Ordering::Relaxed);
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_queue_ends_a_repeat_that_is_opening() {
    let (addr, stop, live, accepted) =
        fixtures::slow::slow_server_counting(fixtures::audio::silent_wav());
    let directory = tempfile::tempdir().unwrap();
    let local = directory.path().join("song.wav");
    std::fs::write(&local, fixtures::audio::silent_wav()).unwrap();
    let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = state_with(addr, local, Arc::clone(&slow));
    for request in [
        json!({"cmd":"queue","action":"add","track_id":"slow:1"}),
        json!({"cmd":"queue","action":"mode","repeat":"one"}),
    ] {
        assert_eq!(send(&state, request).await["ok"], true);
    }
    let started = send(&state, json!({"cmd":"next"})).await;
    assert_eq!(started["state"], "playing", "{started}");
    // From now on the track is on the trickling server; when the song ends the tick repeats it.
    slow.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(20), async {
        while state.player.now_playing().state != PlaybackState::Stopped {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let tick = {
        let state = Arc::clone(&state);
        tokio::spawn(async move { state.tick_queue().await })
    };
    reached(&accepted, 1).await;
    assert!(!tick.is_finished(), "the repeat did not start opening");
    assert_eq!(
        send(&state, json!({"cmd":"queue","action":"clear"})).await["ok"],
        true
    );
    let finished = tokio::time::timeout(Duration::from_secs(10), tick)
        .await
        .expect("clear did not end the repeat that was opening")
        .unwrap();
    assert_eq!(finished, None);
    assert_eq!(state.player.now_playing().state, PlaybackState::Stopped);
    released(&live).await;
    stop.store(true, Ordering::Relaxed);
}

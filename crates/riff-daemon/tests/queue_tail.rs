//! The queue starts the next track only after the last one has been heard, and never throws
//! away audio the speaker still owes. A fake sink plays what the test tells it to.

mod fixtures {
    pub mod audio;
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use riff_core::audio::{Backlog, PlaybackState, Player, Sink};
use riff_core::CoreError;
use riff_daemon::{api::handle_line, DaemonState};
use serde_json::{json, Value};

#[derive(Default)]
struct Speaker {
    backlog: Mutex<Arc<Backlog>>,
    written: AtomicU64,
    /// Unplayed samples dropped by `stop`.
    discarded: AtomicU64,
    unplayed: Mutex<u64>,
}

impl Speaker {
    fn play(&self, samples: u64) {
        let mut unplayed = self.unplayed.lock().unwrap();
        let samples = samples.min(*unplayed);
        *unplayed -= samples;
        self.backlog.lock().unwrap().played(samples);
    }
}

impl Sink for Speaker {
    fn configure(&self, _rate: u32, _channels: u16) -> Result<(), CoreError> {
        Ok(())
    }

    fn write_samples(&self, samples: &[f32], rate: u32, channels: u16) -> Result<(), CoreError> {
        self.backlog
            .lock()
            .unwrap()
            .queue(samples.len(), rate, channels);
        self.written
            .fetch_add(samples.len() as u64, Ordering::SeqCst);
        *self.unplayed.lock().unwrap() += samples.len() as u64;
        Ok(())
    }

    fn pause(&self) {}

    fn resume(&self) {}

    fn stop(&self) {
        let dropped = std::mem::take(&mut *self.unplayed.lock().unwrap());
        self.discarded.fetch_add(dropped, Ordering::SeqCst);
        *self.backlog.lock().unwrap() = Arc::default();
    }

    fn pending(&self) -> Duration {
        self.backlog.lock().unwrap().pending()
    }
}

async fn request(state: &DaemonState, command: Value) -> Value {
    let reply: Value =
        serde_json::from_str(&handle_line(state, &command.to_string()).await).unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    reply
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn the_next_track_starts_after_the_last_one_was_heard() {
    let directory = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for name in ["first.wav", "second.wav"] {
        let path = directory.path().join(name);
        std::fs::write(&path, fixtures::audio::silent_wav()).unwrap();
        ids.push(format!("local:{}", path.display()));
    }
    let speaker = Arc::new(Speaker::default());
    let state = DaemonState::from_player(Arc::new(Player::new(speaker.clone())));
    state
        .load_queue(&directory.path().join("queue.sqlite3"))
        .await
        .unwrap();
    for id in &ids {
        request(&state, json!({"cmd":"queue","action":"add","track_id":id})).await;
    }
    request(&state, json!({"cmd":"next"})).await;
    // One second of 8 kHz mono: half of it is heard before the decoder is allowed to the end.
    until("the first audio", || {
        speaker.written.load(Ordering::SeqCst) >= 4000
    })
    .await;
    speaker.play(4000);
    until("the first track to be decoded", || {
        speaker.written.load(Ordering::SeqCst) >= 8000
    })
    .await;
    for _ in 0..5 {
        assert_eq!(state.tick_queue().await, None);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.player.now_playing().state, PlaybackState::Playing);
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert_eq!(queue["entries"].as_array().unwrap().len(), 1);

    speaker.play(4000);
    until("the first track to end", || {
        state.player.now_playing().state == PlaybackState::Stopped
    })
    .await;
    assert_eq!(state.tick_queue().await, None);
    assert_eq!(state.player.now_playing().state, PlaybackState::Playing);
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert!(queue["entries"].as_array().unwrap().is_empty());
    assert_eq!(speaker.discarded.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_queue_moves_on_when_a_track_ends_without_polling() {
    let directory = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for name in ["first.wav", "second.wav"] {
        let path = directory.path().join(name);
        std::fs::write(&path, fixtures::audio::silent_wav()).unwrap();
        ids.push(format!("local:{}", path.display()));
    }
    let speaker = Arc::new(Speaker::default());
    let state = Arc::new(DaemonState::from_player(Arc::new(Player::new(
        speaker.clone(),
    ))));
    state
        .load_queue(&directory.path().join("queue.sqlite3"))
        .await
        .unwrap();
    // The backstop is an hour: only the player's end-of-track signal can move the queue.
    let advance = riff_daemon::spawn_queue_advance(&state, Duration::from_secs(3600));
    for id in &ids {
        request(&state, json!({"cmd":"queue","action":"add","track_id":id})).await;
    }
    request(&state, json!({"cmd":"next"})).await;
    until("the first audio", || {
        speaker.written.load(Ordering::SeqCst) >= 4000
    })
    .await;
    speaker.play(4000);
    until("the first track to be decoded", || {
        speaker.written.load(Ordering::SeqCst) >= 8000
    })
    .await;
    speaker.play(4000);
    until("the second track to start", || {
        speaker.written.load(Ordering::SeqCst) > 8000
    })
    .await;
    let queue = request(&state, json!({"cmd":"queue"})).await;
    assert!(queue["entries"].as_array().unwrap().is_empty());
    advance.abort();
}

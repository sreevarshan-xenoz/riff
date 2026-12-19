//! A track ends when the sink has played it, not when it has been decoded (a sink with its own
//! playback thread takes audio far faster than it plays it). A fake sink stands in for the
//! speaker: the test decides how much of what it was given has "played".

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use riff_core::audio::{Backlog, PlaybackState, Player, Sink};
use riff_core::CoreError;
use tempfile::tempdir;

const RATE: u32 = 44_100;
const SECONDS: u32 = 2;
const TOTAL: u64 = (RATE * SECONDS) as u64;

#[derive(Default)]
struct Speaker {
    backlog: Mutex<Arc<Backlog>>,
    written: AtomicU64,
    stops: AtomicUsize,
    in_flight: Mutex<u64>,
}

impl Speaker {
    fn play(&self, samples: u64) {
        let mut queued = self.in_flight.lock().unwrap();
        let samples = samples.min(*queued);
        *queued -= samples;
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
        *self.in_flight.lock().unwrap() += samples.len() as u64;
        Ok(())
    }

    fn pause(&self) {}

    fn resume(&self) {}

    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        *self.backlog.lock().unwrap() = Arc::default();
        *self.in_flight.lock().unwrap() = 0;
    }

    fn pending(&self) -> Duration {
        self.backlog.lock().unwrap().pending()
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn silent_wav(path: &std::path::Path) {
    let data_len = TOTAL as u32 * 2;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(bytes.len() + data_len as usize, 0);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn a_track_is_playing_until_its_last_sample_has_played() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    silent_wav(&path);
    let speaker = Arc::new(Speaker::default());
    let player = Player::new(speaker.clone());
    player.play(Some(path.to_str().unwrap())).unwrap();
    let stops_at_start = speaker.stops.load(Ordering::SeqCst);

    // The player keeps only a short way ahead of the speaker, however fast it can decode.
    wait_for("the first audio", || {
        speaker.written.load(Ordering::SeqCst) > 0
    });
    std::thread::sleep(Duration::from_millis(100));
    let ahead = speaker.written.load(Ordering::SeqCst);
    assert!(
        ahead < TOTAL,
        "decoded the whole clip ({ahead}) before any played"
    );

    // The speaker takes 100 ms at a time until everything has been handed over.
    let step = u64::from(RATE) / 10;
    let mut played = 0;
    while speaker.written.load(Ordering::SeqCst) < TOTAL {
        if played + step < TOTAL {
            speaker.play(step);
            played += step;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // All of it is decoded and handed over, but not all of it has been heard.
    std::thread::sleep(Duration::from_millis(150));
    assert!(played < TOTAL);
    assert_eq!(player.now_playing().state, PlaybackState::Playing);
    assert_eq!(player.pause(), PlaybackState::Paused);
    assert_eq!(player.play(None).unwrap().state, PlaybackState::Playing);

    speaker.play(TOTAL);
    wait_for("the end of the track", || {
        player.now_playing().state == PlaybackState::Stopped
    });
    // Nothing was thrown away on the way: the only stop was the one that started the track.
    assert_eq!(speaker.stops.load(Ordering::SeqCst), stops_at_start);
}

#[test]
fn seeking_during_the_last_seconds_is_served() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    silent_wav(&path);
    let speaker = Arc::new(Speaker::default());
    let player = Player::new(speaker.clone());
    player.play(Some(path.to_str().unwrap())).unwrap();
    let step = u64::from(RATE) / 10;
    let mut played = 0;
    while speaker.written.load(Ordering::SeqCst) < TOTAL {
        if played + step < TOTAL {
            speaker.play(step);
            played += step;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(150));

    // The decoder is at the end of the file while the tail is still sounding: a seek works.
    let sought = player.seek(500).unwrap();
    assert_eq!(sought.state, PlaybackState::Playing);
    assert!(sought.position_ms < 1000, "{sought:?}");
    wait_for("the rest of the clip", || {
        speaker.written.load(Ordering::SeqCst) > TOTAL
    });
}

#[test]
fn a_seek_while_paused_is_served_though_the_worker_waits_for_the_speaker() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    silent_wav(&path);
    let speaker = Arc::new(Speaker::default());
    let player = Player::new(speaker.clone());
    player.play(Some(path.to_str().unwrap())).unwrap();
    // The speaker plays nothing, so the worker stops decoding ahead and waits for it.
    wait_for("the first audio", || {
        speaker.written.load(Ordering::SeqCst) > 0
    });
    assert_eq!(player.pause(), PlaybackState::Paused);

    let started = Instant::now();
    let sought = player.seek(500).expect("the seek was not answered");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(sought.state, PlaybackState::Paused);
    assert!(sought.position_ms.abs_diff(500) <= 50, "{sought:?}");
}

#[test]
fn a_stopped_track_does_not_wait_for_its_audio() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    silent_wav(&path);
    let speaker = Arc::new(Speaker::default());
    let player = Player::new(speaker.clone());
    player.play(Some(path.to_str().unwrap())).unwrap();
    wait_for("the first audio", || {
        speaker.written.load(Ordering::SeqCst) > 0
    });
    player.stop();
    assert_eq!(player.now_playing().state, PlaybackState::Stopped);
    // And the worker is free again for the next track.
    player.play(Some(path.to_str().unwrap())).unwrap();
    wait_for("the next track's audio", || {
        speaker.written.load(Ordering::SeqCst) > 0
    });
}

#[test]
fn backlog_counts_what_is_queued_less_what_played() {
    let backlog = Backlog::default();
    assert_eq!(backlog.pending(), Duration::ZERO);
    backlog.queue(88_200, 44_100, 2);
    assert_eq!(backlog.pending(), Duration::from_secs(1));
    backlog.played(44_100);
    assert_eq!(backlog.pending(), Duration::from_millis(500));
    backlog.played(1_000_000);
    assert_eq!(backlog.pending(), Duration::ZERO);
}

#[tokio::test]
async fn the_player_signals_when_a_track_ends_and_when_it_is_stopped() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    silent_wav(&path);
    let speaker = Arc::new(Speaker::default());
    let player = Player::new(speaker.clone());
    let ended = player.ended();
    player.play(Some(path.to_str().unwrap())).unwrap();

    // Nothing to report while the audio is still sounding.
    let early = tokio::time::timeout(Duration::from_millis(200), ended.notified()).await;
    assert!(early.is_err(), "signalled before the track was heard");
    let step = u64::from(RATE) / 10;
    let mut played = 0;
    while speaker.written.load(Ordering::SeqCst) < TOTAL {
        if played + step < TOTAL {
            speaker.play(step);
            played += step;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    speaker.play(TOTAL);
    tokio::time::timeout(Duration::from_secs(10), ended.notified())
        .await
        .expect("no signal at the end of the track");

    player.play(Some(path.to_str().unwrap())).unwrap();
    player.stop();
    tokio::time::timeout(Duration::from_secs(10), ended.notified())
        .await
        .expect("no signal for a stop");
}

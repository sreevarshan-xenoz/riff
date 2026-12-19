use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::audio::decoder::{SymphoniaDecoder, TrackMetadata};
use crate::audio::http_source::{Cancel, HttpSourceConfig};
use crate::audio::listenbrainz::{ListenEvent, ListenTracker};
use crate::audio::lyrics::{local_lyrics, Lyrics};
use crate::audio::sink::Sink;
use crate::source::{LocalSource, SourceProvider, StreamSpec};
use crate::CoreError;

/// Playback state machine states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackState {
    Stopped,
    Playing,
    Paused,
}

/// Monotonic clock abstraction for deterministic position testing.
pub trait Clock: Send + Sync {
    /// Returns elapsed monotonic time from an arbitrary fixed epoch.
    fn now(&self) -> Duration;
}

/// Production clock backed by `std::time::Instant`.
#[derive(Debug)]
pub struct SystemClock {
    epoch: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    /// Creates a new [`SystemClock`].
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }
}

/// Snapshot of current playback status and track metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlaying {
    pub state: PlaybackState,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub source: Option<String>,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyric_line: Option<String>,
}

#[derive(Debug)]
struct CurrentTrack {
    metadata: TrackMetadata,
    source: String,
    duration_ms: Option<u64>,
    seekable: bool,
    live_title: Option<super::http_source::LiveTitle>,
    lyrics: Lyrics,
}

type SeekReply = mpsc::SyncSender<Result<NowPlaying, CoreError>>;

struct PlayerInner {
    state: PlaybackState,
    generation: u64,
    current_track: Option<CurrentTrack>,
    accumulated: Duration,
    started_at: Option<Duration>,
    pending_decoder: Option<(u64, SymphoniaDecoder)>,
    pending_seek: Option<(u64, SeekReply)>,
    shutdown: bool,
    listen_tracker: Option<ListenTracker>,
}

impl PlayerInner {
    fn checkpoint_listens(&mut self, now: Duration) {
        if let Some(tracker) = &mut self.listen_tracker {
            tracker.checkpoint(now, self.state == PlaybackState::Playing);
        }
    }

    fn snapshot(&self, now: Duration) -> NowPlaying {
        let elapsed = match self.state {
            PlaybackState::Playing => {
                let delta = self
                    .started_at
                    .map(|start| now.saturating_sub(start))
                    .unwrap_or(Duration::ZERO);
                self.accumulated + delta
            }
            PlaybackState::Paused => self.accumulated,
            PlaybackState::Stopped => Duration::ZERO,
        };

        let raw_ms = elapsed.as_millis() as u64;
        let duration_ms = self.current_track.as_ref().and_then(|t| t.duration_ms);
        let position_ms = match (self.state, duration_ms) {
            (PlaybackState::Stopped, _) => 0,
            (_, Some(dur)) => raw_ms.min(dur),
            _ => raw_ms,
        };

        if let Some(ref track) = self.current_track {
            NowPlaying {
                state: self.state,
                title: track.metadata.title.clone(),
                artist: track.metadata.artist.clone(),
                album: track.metadata.album.clone(),
                source: Some(track.source.clone()),
                position_ms,
                duration_ms,
                stream_title: track
                    .live_title
                    .as_ref()
                    .and_then(|title| title.lock().unwrap_or_else(|err| err.into_inner()).clone()),
                lyric_line: track.lyrics.line_at(position_ms).map(str::to_string),
            }
        } else {
            NowPlaying {
                state: self.state,
                title: None,
                artist: None,
                album: None,
                source: None,
                position_ms: 0,
                duration_ms: None,
                stream_title: None,
                lyric_line: None,
            }
        }
    }
}

/// Core audio player coordinating decoding, state transitions, seeking, and sink output.
pub struct Player {
    inner: Arc<Mutex<PlayerInner>>,
    cond: Arc<Condvar>,
    sink: Arc<dyn Sink>,
    clock: Arc<dyn Clock>,
    http_config: HttpSourceConfig,
    _sources: Vec<Arc<dyn SourceProvider>>,
    ended: Arc<tokio::sync::Notify>,
    worker: Option<JoinHandle<()>>,
}

impl Player {
    /// Creates a new [`Player`] using [`SystemClock`] and [`LocalSource`].
    pub fn new(sink: Arc<dyn Sink>) -> Self {
        Self::with_clock(sink, Arc::new(SystemClock::new()))
    }

    /// Creates a new [`Player`] with a custom [`Clock`] (useful for deterministic tests).
    pub fn with_clock(sink: Arc<dyn Sink>, clock: Arc<dyn Clock>) -> Self {
        Self::with_sources(sink, clock, vec![Arc::new(LocalSource::new())])
    }

    /// Creates a new [`Player`] with custom [`Clock`] and [`SourceProvider`] list.
    pub fn with_sources(
        sink: Arc<dyn Sink>,
        clock: Arc<dyn Clock>,
        sources: Vec<Arc<dyn SourceProvider>>,
    ) -> Self {
        Self::with_config(sink, clock, sources, HttpSourceConfig::default())
    }

    /// Creates a new [`Player`] with custom [`Clock`], [`SourceProvider`] list, and [`HttpSourceConfig`].
    pub fn with_config(
        sink: Arc<dyn Sink>,
        clock: Arc<dyn Clock>,
        sources: Vec<Arc<dyn SourceProvider>>,
        http_config: HttpSourceConfig,
    ) -> Self {
        let inner = Arc::new(Mutex::new(PlayerInner {
            state: PlaybackState::Stopped,
            generation: 0,
            current_track: None,
            accumulated: Duration::ZERO,
            started_at: None,
            pending_decoder: None,
            pending_seek: None,
            shutdown: false,
            listen_tracker: None,
        }));
        let cond = Arc::new(Condvar::new());

        let worker_inner = Arc::clone(&inner);
        let worker_cond = Arc::clone(&cond);
        let worker_sink = Arc::clone(&sink);
        let worker_clock = Arc::clone(&clock);
        let ended = Arc::new(tokio::sync::Notify::new());
        let worker_ended = Arc::clone(&ended);
        let worker = thread::Builder::new()
            .name("riff-player".to_string())
            .spawn(move || {
                worker_loop(
                    worker_inner,
                    worker_cond,
                    worker_sink,
                    worker_clock,
                    worker_ended,
                )
            })
            .expect("failed to spawn riff player worker thread");

        Self {
            inner,
            cond,
            sink,
            clock,
            http_config,
            _sources: sources,
            ended,
            worker: Some(worker),
        }
    }

    /// Wakes whoever waits on it when a track has ended (its audio has been heard) or playback
    /// was stopped, so a queue can move on without polling the player.
    pub fn ended(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.ended)
    }

    /// Starts playback of a local path, `file://` URI, or direct `http(s)://` URL, or resumes if `target` is `None`.
    pub fn play(&self, target: Option<&str>) -> Result<NowPlaying, CoreError> {
        self.play_unless(target, &Cancel::never())
    }

    /// Like [`Player::play`], but gives up instead of starting the track when `cancelled` says so
    /// at the moment the opened track would replace the current one.
    pub fn play_unless(
        &self,
        target: Option<&str>,
        cancelled: &Cancel,
    ) -> Result<NowPlaying, CoreError> {
        let Some(target_str) = target else {
            return self.resume();
        };

        if target_str.starts_with("http://") || target_str.starts_with("https://") {
            let spec = StreamSpec {
                source: "http".to_string(),
                url: target_str.to_string(),
                headers: Default::default(),
                server_auth: None,
                expiry: None,
                content_type: None,
                metadata: None,
                duration_ms: None,
            };
            return self.play_spec_at_unless(&spec, None, None, 0, cancelled);
        }

        let spec = LocalSource::new().resolve_local(target_str)?;
        self.play_spec_at_unless(&spec, None, None, 0, cancelled)
    }

    /// Opens and plays a resolved [`StreamSpec`] with optional fallback metadata and duration.
    pub fn play_spec(
        &self,
        spec: &StreamSpec,
        fallback_meta: Option<TrackMetadata>,
        fallback_duration_ms: Option<u64>,
    ) -> Result<NowPlaying, CoreError> {
        self.play_spec_at(spec, fallback_meta, fallback_duration_ms, 0)
    }

    /// Starts a resolved track at a saved position when its media supports seeking.
    pub fn play_spec_at(
        &self,
        spec: &StreamSpec,
        fallback_meta: Option<TrackMetadata>,
        fallback_duration_ms: Option<u64>,
        position_ms: u64,
    ) -> Result<NowPlaying, CoreError> {
        self.play_spec_at_unless(
            spec,
            fallback_meta,
            fallback_duration_ms,
            position_ms,
            &Cancel::never(),
        )
    }

    /// Like [`Player::play_spec_at`], but gives up instead of starting the opened track when
    /// `cancelled` says so. Opening can take a while on a slow stream; the check is made under
    /// the player's lock right before the track would replace the current one.
    pub fn play_spec_at_unless(
        &self,
        spec: &StreamSpec,
        fallback_meta: Option<TrackMetadata>,
        fallback_duration_ms: Option<u64>,
        position_ms: u64,
        cancelled: &Cancel,
    ) -> Result<NowPlaying, CoreError> {
        // The open itself gives up (and frees its thread) when the play is replaced.
        let mut http_config = self.http_config.clone();
        http_config.open_cancel = Some(cancelled.clone());
        let open = || {
            SymphoniaDecoder::open_spec(
                spec,
                http_config.clone(),
                fallback_meta.clone(),
                fallback_duration_ms,
            )
        };
        let mut decoder = open()?;
        let mut start_ms = 0;
        if position_ms > 0
            && decoder.is_seekable()
            && decoder
                .duration_ms()
                .is_none_or(|duration| position_ms < duration)
        {
            match decoder.seek_ms(position_ms) {
                Ok(actual) => start_ms = actual,
                Err(_) => decoder = open()?,
            }
        }
        let lyrics = if spec.source == "local" {
            crate::source::local::parse_local_target(&spec.url)
                .map(|path| local_lyrics(&path))
                .unwrap_or_default()
        } else {
            Lyrics::default()
        };
        self.start_decoder(decoder, spec.source.clone(), start_ms, lyrics, cancelled)
    }

    fn start_decoder(
        &self,
        decoder: SymphoniaDecoder,
        source: String,
        start_ms: u64,
        lyrics: Lyrics,
        cancelled: &Cancel,
    ) -> Result<NowPlaying, CoreError> {
        let live = source == crate::source::RADIO_SOURCE;
        let mut metadata = decoder.metadata().clone();
        for text in [
            &mut metadata.title,
            &mut metadata.artist,
            &mut metadata.album,
        ]
        .into_iter()
        .flatten()
        {
            *text = crate::text::clean_text(text);
        }
        let track = CurrentTrack {
            metadata,
            source,
            duration_ms: if live { None } else { decoder.duration_ms() },
            seekable: !live && decoder.is_seekable(),
            live_title: decoder.live_title(),
            lyrics,
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if cancelled.is_cancelled() {
            return Err(CoreError::Network(
                "playback was replaced by a newer command".to_string(),
            ));
        }
        let now = self.clock.now();
        guard.checkpoint_listens(now);
        if let Some(tracker) = &mut guard.listen_tracker {
            tracker.start(now, &track.metadata, &track.source, track.duration_ms);
        }
        self.sink.stop();
        guard.generation = guard.generation.wrapping_add(1);
        let generation = guard.generation;
        guard.current_track = Some(track);
        guard.accumulated = Duration::from_millis(start_ms);
        guard.started_at = Some(now);
        guard.state = PlaybackState::Playing;
        guard.pending_seek = None;
        guard.pending_decoder = Some((generation, decoder));
        self.cond.notify_all();

        Ok(guard.snapshot(self.clock.now()))
    }

    fn resume(&self) -> Result<NowPlaying, CoreError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.state {
            PlaybackState::Playing => Ok(guard.snapshot(self.clock.now())),
            PlaybackState::Paused => {
                guard.checkpoint_listens(self.clock.now());
                self.sink.resume();
                guard.started_at = Some(self.clock.now());
                guard.state = PlaybackState::Playing;
                self.cond.notify_all();
                Ok(guard.snapshot(self.clock.now()))
            }
            PlaybackState::Stopped => Err(CoreError::NoTrack),
        }
    }

    /// Seeks the currently loaded track to `position_ms`.
    pub fn seek(&self, position_ms: u64) -> Result<NowPlaying, CoreError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ref track) = guard.current_track else {
                return Err(CoreError::NoTrack);
            };
            if guard.state == PlaybackState::Stopped {
                return Err(CoreError::NoTrack);
            }
            if !track.seekable {
                return Err(CoreError::Unseekable(
                    "current stream does not support seeking".to_string(),
                ));
            }
            guard.pending_seek = Some((position_ms, reply_tx));
            // Paused or not, the worker may be inside a write that waits on the sink (a paused
            // sink holds its write), where it cannot see the request: stopping the sink frees it.
            self.sink.stop();
            self.cond.notify_all();
        }

        match reply_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(CoreError::NoTrack),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(CoreError::Decode("seek timed out".to_string()))
            }
        }
    }

    /// Returns whether the currently loaded track supports seeking.
    pub fn is_seekable(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .current_track
            .as_ref()
            .is_some_and(|track| track.seekable)
    }

    /// Pauses playback (idempotent). Returns the resulting [`PlaybackState`].
    pub fn pause(&self) -> PlaybackState {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.state == PlaybackState::Playing {
            let now = self.clock.now();
            guard.checkpoint_listens(now);
            let delta = guard
                .started_at
                .map(|start| now.saturating_sub(start))
                .unwrap_or(Duration::ZERO);
            guard.accumulated += delta;
            if let Some(dur_ms) = guard.current_track.as_ref().and_then(|t| t.duration_ms) {
                let dur = Duration::from_millis(dur_ms);
                if guard.accumulated > dur {
                    guard.accumulated = dur;
                }
            }
            guard.started_at = None;
            guard.state = PlaybackState::Paused;
            self.sink.pause();
            self.cond.notify_all();
        }
        guard.state
    }

    /// Stops playback and resets the current track and position.
    pub fn stop(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.checkpoint_listens(self.clock.now());
        guard.generation = guard.generation.wrapping_add(1);
        guard.state = PlaybackState::Stopped;
        guard.current_track = None;
        guard.accumulated = Duration::ZERO;
        guard.started_at = None;
        guard.pending_decoder = None;
        guard.pending_seek = None;
        self.sink.stop();
        self.cond.notify_all();
        self.ended.notify_one();
    }

    /// Returns the current [`NowPlaying`] snapshot.
    pub fn now_playing(&self) -> NowPlaying {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot(self.clock.now())
    }

    /// Enables collection of playback events for a configured scrobbling client.
    pub fn enable_listen_tracking(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard
            .listen_tracker
            .get_or_insert_with(ListenTracker::default);
    }

    /// Collects new playback events, accounting for monotonic listening time.
    pub fn drain_listen_events(&self) -> Vec<ListenEvent> {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.checkpoint_listens(self.clock.now());
        guard
            .listen_tracker
            .as_mut()
            .map(ListenTracker::drain)
            .unwrap_or_default()
    }

    /// Returns every synchronized lyric line for the current track as `(time_ms, text)`.
    pub fn lyric_lines(&self) -> Vec<(u64, String)> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .current_track
            .as_ref()
            .map(|track| track.lyrics.lines().to_vec())
            .unwrap_or_default()
    }

    /// Returns the identity and metadata for the current track when it still needs lyrics.
    pub fn lyrics_lookup_target(&self) -> Option<(u64, NowPlaying)> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let track = guard.current_track.as_ref()?;
        if !track.lyrics.is_empty() || matches!(track.source.as_str(), "radio" | "podcast") {
            return None;
        }
        Some((guard.generation, guard.snapshot(self.clock.now())))
    }

    /// Installs a lyric match only if playback still refers to the original track.
    pub fn install_lyrics(&self, generation: u64, lyrics: Lyrics) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation == generation {
            if let Some(track) = &mut guard.current_track {
                if track.lyrics.is_empty() {
                    track.lyrics = lyrics;
                }
            }
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.generation = guard.generation.wrapping_add(1);
            guard.pending_decoder = None;
            guard.pending_seek = None;
            self.sink.stop();
            self.cond.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    inner: Arc<Mutex<PlayerInner>>,
    cond: Arc<Condvar>,
    sink: Arc<dyn Sink>,
    clock: Arc<dyn Clock>,
    ended: Arc<tokio::sync::Notify>,
) {
    loop {
        let (generation, mut decoder) = {
            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
            while !guard.shutdown && guard.pending_decoder.is_none() {
                guard = cond.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if guard.shutdown {
                return;
            }
            match guard.pending_decoder.take() {
                Some(item) => item,
                None => continue,
            }
        };

        if sink
            .configure(decoder.sample_rate(), decoder.channels())
            .is_err()
        {
            finish_track(&inner, &ended, generation, clock.now());
            continue;
        }

        loop {
            let pending_seek = {
                let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                while guard.state == PlaybackState::Paused
                    && !guard.shutdown
                    && guard.generation == generation
                    && guard.pending_seek.is_none()
                {
                    guard = cond.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                if guard.shutdown || guard.generation != generation {
                    break;
                }
                guard.pending_seek.take()
            };

            if let Some((target_ms, reply_tx)) = pending_seek {
                let reply = match decoder.seek_ms(target_ms) {
                    Ok(actual_ms) => {
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.generation == generation && !guard.shutdown {
                            guard.accumulated = Duration::from_millis(actual_ms);
                            guard.started_at = if guard.state == PlaybackState::Playing {
                                Some(clock.now())
                            } else {
                                None
                            };
                            Ok(guard.snapshot(clock.now()))
                        } else {
                            Err(CoreError::NoTrack)
                        }
                    }
                    Err(err) => Err(err),
                };
                let _ = reply_tx.send(reply);
                continue;
            }

            // Decode no further ahead than the sink can hold: the track must not end, or the
            // next one start, while its audio is still queued.
            if !wait_for_sink(&inner, &cond, &*sink, generation, MAX_AHEAD) {
                continue;
            }

            match decoder.next_chunk() {
                Ok(Some(chunk)) => {
                    // Check generation and pending_seek right before writing in case stop/play/seek happened while decoding.
                    {
                        let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.shutdown || guard.generation != generation {
                            break;
                        }
                        if guard.pending_seek.is_some() {
                            continue;
                        }
                    }
                    if sink
                        .write_samples(&chunk.samples, chunk.sample_rate, chunk.channels)
                        .is_err()
                    {
                        finish_track(&inner, &ended, generation, clock.now());
                        break;
                    }
                }
                // The decoder is done, but its audio may still be sounding: the track ends when
                // the sink has played it.
                Ok(None) | Err(_) => {
                    if !wait_for_sink(&inner, &cond, &*sink, generation, Duration::ZERO) {
                        continue;
                    }
                    finish_track(&inner, &ended, generation, clock.now());
                    break;
                }
            }
        }
    }
}

/// How much decoded audio may wait in the sink.
const MAX_AHEAD: Duration = Duration::from_millis(500);

/// Waits until the sink holds no more than `keep` of unheard audio. Returns `false` as soon as
/// the worker is needed elsewhere (a new track, stop, shutdown, or a seek), `true` when ready.
fn wait_for_sink(
    inner: &Mutex<PlayerInner>,
    cond: &Condvar,
    sink: &dyn Sink,
    generation: u64,
    keep: Duration,
) -> bool {
    loop {
        let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown || guard.generation != generation || guard.pending_seek.is_some() {
            return false;
        }
        let pending = sink.pending();
        if pending <= keep {
            return true;
        }
        // Paused audio does not drain: wait for resume, stop or a seek. Otherwise wake when
        // about enough has played.
        if guard.state == PlaybackState::Paused {
            drop(cond.wait(guard).unwrap_or_else(|e| e.into_inner()));
        } else {
            let wait = (pending - keep).clamp(Duration::from_millis(5), Duration::from_millis(100));
            drop(
                cond.wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }
}

fn finish_track(
    inner: &Arc<Mutex<PlayerInner>>,
    ended: &tokio::sync::Notify,
    generation: u64,
    now: Duration,
) {
    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.shutdown && guard.generation == generation {
        ended.notify_one();
        guard.checkpoint_listens(now);
        guard.state = PlaybackState::Stopped;
        guard.current_track = None;
        guard.accumulated = Duration::ZERO;
        guard.started_at = None;
        guard.pending_seek = None;
    }
}

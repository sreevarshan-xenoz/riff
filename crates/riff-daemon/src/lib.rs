use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use riff_core::audio::{
    HttpSourceConfig, ListenBrainz, LyricsClient, NullSink, Player, Sink, SystemClock,
};
use riff_core::source::{LocalSource, SourceRegistry, SourcesConfig, TrackRef};
use riff_core::CoreError;
use thiserror::Error;

pub mod api;
pub mod ipc;
mod playlist_import;
mod podcast_positions;
mod private;
mod queue;
mod saved_playlists;

const MAX_CACHED_TRACKS: usize = 1024;
const PLAY_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors produced by `riff-daemon`.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("invalid CLI arguments: {0}")]
    Args(String),

    #[error("IPC error: {0}")]
    Ipc(String),

    #[error("audio sink configuration error: {0}")]
    SinkConfig(String),

    #[error("source initialization error: {0}")]
    Sources(#[from] CoreError),

    #[error("RIFF_SERVER_CONFIG: {0}")]
    ServerConfig(&'static str),

    #[error("{0}")]
    UnsupportedPlatform(&'static str),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SQLite state error: {0}")]
    Database(#[from] rusqlite::Error),
}

/// Shared runtime state held by `riff-daemon` IPC handlers.
pub struct DaemonState {
    pub player: Arc<Player>,
    pub sources: Arc<SourceRegistry>,
    track_cache: Mutex<HashMap<String, TrackRef>>,
    pub(crate) podcast_positions: Arc<Mutex<podcast_positions::PodcastPositions>>,
    pub(crate) queue: tokio::sync::Mutex<queue::Queue>,
    /// Counts playback commands; a play whose number is no longer the latest has been replaced.
    pub(crate) play_epoch: Arc<tokio::sync::watch::Sender<u64>>,
    /// Plays a client asked for that have not finished.
    pub(crate) plays_in_flight: Arc<AtomicUsize>,
    /// The epoch of the newest play that actually started audio.
    pub(crate) last_started: std::sync::atomic::AtomicU64,
    /// The queue entry an advance is opening, with its epoch: `queue clear` and `remove` end it.
    pub(crate) advancing: Mutex<Option<(u64, i64)>>,
    /// How long opening a track may take before the play fails.
    pub(crate) play_timeout: Duration,
    pub(crate) online_lyrics: OnceLock<Arc<LyricsClient>>,
    pub(crate) listenbrainz: OnceLock<ListenBrainz>,
}

impl DaemonState {
    /// Creates a new [`DaemonState`] with the given [`Player`] and [`SourceRegistry`].
    pub fn new(player: Arc<Player>, sources: Arc<SourceRegistry>) -> Self {
        Self {
            player,
            sources,
            track_cache: Mutex::new(HashMap::new()),
            podcast_positions: Arc::new(Mutex::new(podcast_positions::PodcastPositions::default())),
            queue: tokio::sync::Mutex::new(queue::Queue::default()),
            play_epoch: Arc::new(tokio::sync::watch::channel(0).0),
            plays_in_flight: Arc::new(AtomicUsize::new(0)),
            last_started: std::sync::atomic::AtomicU64::new(0),
            advancing: Mutex::new(None),
            play_timeout: PLAY_TIMEOUT,
            online_lyrics: OnceLock::new(),
            listenbrainz: OnceLock::new(),
        }
    }

    /// Enables online lyric lookup for tracks without embedded or sidecar lyrics.
    pub fn enable_online_lyrics(&self, base_url: &str) -> Result<(), DaemonError> {
        let _ = self
            .online_lyrics
            .set(Arc::new(LyricsClient::new(base_url)?));
        Ok(())
    }

    /// Enables playback submissions using a local ListenBrainz token.
    pub fn enable_listenbrainz(&self, base_url: &str, token: &str) -> Result<(), DaemonError> {
        let _ = self.listenbrainz.set(ListenBrainz::new(base_url, token)?);
        self.player.enable_listen_tracking();
        Ok(())
    }

    /// Submits pending playback events. Each event is attempted once.
    pub async fn tick_listenbrainz(&self) -> Result<(), CoreError> {
        let Some(service) = self.listenbrainz.get() else {
            return Ok(());
        };
        let mut first_error = None;
        for event in self.player.drain_listen_events() {
            if let Err(error) = service.submit(event).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Loads the SQLite database before serving playback commands.
    pub async fn load_queue(&self, path: &std::path::Path) -> Result<(), DaemonError> {
        *self.queue.lock().await = queue::Queue::open(path)?;
        Ok(())
    }

    /// Advances a completed queue entry. Returns an error for an unavailable next track.
    pub async fn tick_queue(&self) -> Option<api::ApiErrorBody> {
        api::tick_queue(self).await
    }

    /// Loads the file used to persist podcast playback offsets.
    pub fn load_podcast_positions(&self, path: std::path::PathBuf) -> Result<(), DaemonError> {
        *self
            .podcast_positions
            .lock()
            .unwrap_or_else(|err| err.into_inner()) =
            podcast_positions::PodcastPositions::load(path)?;
        Ok(())
    }

    /// Flushes the current podcast position, if any.
    pub fn checkpoint_podcast(&self) {
        self.podcast_positions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .checkpoint(&self.player);
    }

    /// Creates a [`DaemonState`] with default local-only sources (used by Milestone 1 callers).
    pub fn from_player(player: Arc<Player>) -> Self {
        Self::new(player, Arc::new(SourceRegistry::default()))
    }

    /// Caches search results so subsequent `play { track_id }` calls preserve display metadata.
    pub fn cache_tracks(&self, tracks: &[TrackRef]) {
        let mut guard = self.track_cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() + tracks.len() > MAX_CACHED_TRACKS {
            guard.clear();
        }
        for track in tracks {
            guard.insert(track.id.clone(), track.clone());
        }
    }

    /// Looks up a previously searched [`TrackRef`] by `track_id`.
    pub fn cached_track(&self, track_id: &str) -> Option<TrackRef> {
        self.track_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(track_id)
            .cloned()
    }
}

impl Drop for DaemonState {
    fn drop(&mut self) {
        self.checkpoint_podcast();
    }
}

/// Builds a [`Player`] with either [`NullSink`] (`headless = true`) or the device sink.
pub fn build_player(headless: bool) -> Result<Arc<Player>, DaemonError> {
    build_player_with(headless, HttpSourceConfig::default())
}

fn build_player_with(
    headless: bool,
    http_config: HttpSourceConfig,
) -> Result<Arc<Player>, DaemonError> {
    let sink: Arc<dyn Sink> = if headless {
        Arc::new(NullSink::new())
    } else {
        #[cfg(feature = "device")]
        {
            Arc::new(riff_core::audio::DeviceSink::new())
        }
        #[cfg(not(feature = "device"))]
        {
            return Err(DaemonError::SinkConfig(
                "device audio output is disabled in this build; pass --headless or rebuild with `--features device`"
                    .to_string(),
            ));
        }
    };

    Ok(Arc::new(Player::with_config(
        sink,
        Arc::new(SystemClock::new()),
        vec![Arc::new(LocalSource::new())],
        http_config,
    )))
}

/// Starts the task that moves the queue on when a track ends.
///
/// It waits for the player to say a track ended or playback stopped, so an idle daemon does
/// not wake at all. `safety_net` is only a backstop for a missed signal: the longest the
/// queue could sit still. The task ends when the state is dropped.
pub fn spawn_queue_advance(
    state: &Arc<DaemonState>,
    safety_net: Duration,
) -> tokio::task::JoinHandle<()> {
    let ended = state.player.ended();
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = ended.notified() => {}
                _ = tokio::time::sleep(safety_net) => {}
            }
            let Some(state) = state.upgrade() else { break };
            // An entry that cannot be opened is skipped: look at the next one soon.
            while let Some(error) = state.tick_queue().await {
                eprintln!("riff-daemon: queue advance failed ({})", error.code);
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    })
}

/// Starts the task that submits listens to ListenBrainz, if a token is configured.
///
/// It looks every half second while music plays (as it always did) and every few seconds
/// otherwise, since a listen is only complete once playback has stopped or moved on.
pub fn spawn_scrobbler(state: &Arc<DaemonState>) -> Option<tokio::task::JoinHandle<()>> {
    state.listenbrainz.get()?;
    let state = Arc::downgrade(state);
    Some(tokio::spawn(async move {
        loop {
            let Some(strong) = state.upgrade() else { break };
            let playing =
                strong.player.now_playing().state == riff_core::audio::PlaybackState::Playing;
            drop(strong);
            tokio::time::sleep(Duration::from_millis(if playing { 500 } else { 5_000 })).await;
            let Some(state) = state.upgrade() else { break };
            if let Err(error) = state.tick_listenbrainz().await {
                eprintln!("riff-daemon: {error}");
            }
        }
    }))
}

/// Builds [`DaemonState`] using an explicit [`SourcesConfig`].
pub fn build_daemon_state(
    headless: bool,
    config: &SourcesConfig,
) -> Result<Arc<DaemonState>, DaemonError> {
    let player = build_player_with(
        headless,
        HttpSourceConfig {
            allow_addrs: config.allowed_stream_addrs.clone(),
            ..HttpSourceConfig::default()
        },
    )?;
    let registry = SourceRegistry::from_config(config)?;
    Ok(Arc::new(DaemonState::new(player, Arc::new(registry))))
}

/// Builds [`DaemonState`] loading source overrides and the configured personal-server file.
pub fn build_daemon_state_from_env(headless: bool) -> Result<Arc<DaemonState>, DaemonError> {
    let config = SourcesConfig {
        local_database: queue::default_path(),
        ..SourcesConfig::from_env()
    };
    restrict_private_files(config.local_database.as_deref());
    #[cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]
    let config = {
        let mut config = config;
        if let Some(path) = std::env::var_os("RIFF_SERVER_CONFIG").filter(|path| !path.is_empty()) {
            config.servers = load_server_config(std::path::Path::new(&path))?;
        }
        config
    };
    let state = build_daemon_state(headless, &config)?;
    let token = if let Some(path) =
        std::env::var_os("RIFF_LISTENBRAINZ_TOKEN_FILE").filter(|path| !path.is_empty())
    {
        Some(std::fs::read_to_string(path)?)
    } else {
        std::env::var("RIFF_LISTENBRAINZ_TOKEN").ok()
    };
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        state.enable_listenbrainz("https://api.listenbrainz.org", &token)?;
    }
    if std::env::var("RIFF_ONLINE_LYRICS").is_ok_and(|value| value == "1") {
        let base = std::env::var("RIFF_LRCLIB_URL").unwrap_or_else(|_| "https://lrclib.net".into());
        state.enable_online_lyrics(&base)?;
    }
    if let Some(path) = config.local_database.as_deref() {
        *state
            .queue
            .try_lock()
            .map_err(|_| DaemonError::Ipc("new daemon queue unexpectedly in use".into()))? =
            queue::Queue::open(path)?;
    }
    #[cfg(feature = "source-podcast")]
    if config.podcast.enabled {
        if let Some(path) = podcast_positions::default_path() {
            if let Err(err) = state.load_podcast_positions(path) {
                eprintln!("riff-daemon: could not load podcast positions: {err}");
            }
        }
    }
    Ok(state)
}

/// Makes the database, the podcast positions and the files named by `RIFF_SERVER_CONFIG` and
/// `RIFF_LISTENBRAINZ_TOKEN_FILE` readable by this account only (Unix).
fn restrict_private_files(database: Option<&std::path::Path>) {
    #[cfg_attr(not(feature = "source-podcast"), allow(unused_mut))]
    let mut files: Vec<std::path::PathBuf> = ["RIFF_SERVER_CONFIG", "RIFF_LISTENBRAINZ_TOKEN_FILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|path| !path.is_empty())
        .map(Into::into)
        .collect();
    #[cfg(feature = "source-podcast")]
    files.extend(podcast_positions::default_path());
    let changed = private::prepare(database, &files);
    if changed > 0 {
        eprintln!(
            "riff-daemon: made {changed} private files and folders readable by this account only"
        );
    }
}

#[cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]
fn load_server_config(
    path: &std::path::Path,
) -> Result<riff_core::source::ServerConfig, DaemonError> {
    use std::io::Read;

    const MAX_CONFIG_BYTES: u64 = 64 * 1024;
    let file = std::fs::File::open(path)
        .map_err(|_| DaemonError::ServerConfig("could not open the local JSON file"))?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| DaemonError::ServerConfig("could not read the local JSON file"))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(DaemonError::ServerConfig("the JSON file exceeds 64 KiB"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| DaemonError::ServerConfig("invalid personal-server JSON configuration"))
}

#[cfg(all(test, any(feature = "source-subsonic", feature = "source-jellyfin")))]
mod tests {
    use std::io::Write;
    use tempfile::NamedTempFile;

    use super::load_server_config;

    #[test]
    fn server_config_file_supports_both_providers_and_redacts_invalid_values() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(br#"{
            "subsonic":{"url":"https://sonic.example","username":"user","password":"private-password"},
            "jellyfin":{"url":"https://jf.example","token":"private-token", "enabled":false}
        }"#).unwrap();
        let config = load_server_config(file.path()).unwrap();
        assert!(!format!("{config:?}").contains("private-"));
        assert!(config.subsonic.unwrap().enabled);
        assert!(!config.jellyfin.unwrap().enabled);

        let mut invalid = NamedTempFile::new().unwrap();
        invalid
            .write_all(br#"{"jellyfin":{"url":"https://jf.example","token":["private-token"]}}"#)
            .unwrap();
        let error = load_server_config(invalid.path()).unwrap_err();
        assert!(!format!("{error:?}").contains("private-token"));
        assert!(error
            .to_string()
            .contains("invalid personal-server JSON configuration"));
    }
}

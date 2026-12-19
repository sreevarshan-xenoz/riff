//! The app's side of the control API: commands cross to the window's thread and their
//! answers come back, and YouTube Music is the catalog.
//!
//! The window may be in the tray, where it draws nothing. Each command therefore wakes
//! the app's loop, which applies it in `logic` (run with or without a frame to draw), and
//! is woken again while the answer hasn't come.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use tokio::sync::oneshot;

use super::transport;
use super::{ApiError, BoxFuture, Cmd, CoverArt, Host, QueueIds, QueueOp, Recent, Reply, Server, Source, Sources, TrackRef, YOUTUBE_MUSIC};
use crate::backend::Backend;
use crate::model::{Link, Track};

/// How long the app has to answer a command before the client is told it didn't.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// How often the app is woken again while it hasn't answered.
const WAKE_EVERY: Duration = Duration::from_millis(250);
/// Looking a song up by its id, before it is played with only what the client said of it.
const LOOKUP_WITHIN: Duration = Duration::from_secs(8);
const COVER_WITHIN: Duration = Duration::from_secs(10);
const COVER_MAX: usize = 4 * 1024 * 1024;
/// Songs kept as YouTube Music listed them (their artists, album and pictures), by video id.
const LISTED_TRACKS: usize = 512;

/// A command on its way to the app, and where its answer goes.
pub struct Call<T = Track> {
    pub cmd: Cmd<T>,
    reply: oneshot::Sender<Result<Reply, ApiError>>,
}

impl<T> Call<T> {
    /// Whether whoever asked has given up waiting: the command is then not to be applied.
    pub fn abandoned(&self) -> bool {
        self.reply.is_closed()
    }

    pub fn answer(self, reply: Result<Reply, ApiError>) {
        let _ = self.reply.send(reply);
    }
}

/// The app's end: the commands waiting for it, and what it keeps between them.
pub struct Inbox<T = Track> {
    calls: Receiver<Call<T>>,
    /// The queue's rows, named for clients.
    pub ids: QueueIds,
    /// The play (its generation) that `stop` ended, while nothing has played since: what
    /// tells stopped from paused.
    pub stopped: Option<u64>,
}

impl<T> Inbox<T> {
    /// The commands that came since the last call, oldest first, without those whose
    /// client stopped waiting.
    pub fn drain(&self) -> Vec<Call<T>> {
        self.calls.try_iter().filter(|call| !call.abandoned()).collect()
    }
}

/// The server's end: sends a command to the app and waits for its answer.
pub struct Bridge<T = Track> {
    calls: Sender<Call<T>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    answer_within: Duration,
}

/// A way for commands to reach the app. `wake` gets the app's loop to run.
pub fn bridge<T>(wake: Arc<dyn Fn() + Send + Sync>) -> (Bridge<T>, Inbox<T>) {
    let (tx, rx) = unbounded();
    (Bridge { calls: tx, wake, answer_within: ANSWER_WITHIN }, Inbox { calls: rx, ids: QueueIds::default(), stopped: None })
}

impl<T> Bridge<T> {
    pub async fn ask(&self, cmd: Cmd<T>) -> Result<Reply, ApiError> {
        let (reply, mut answer) = oneshot::channel();
        let closing = || ApiError::new("internal", "the app is closing");
        self.calls.send(Call { cmd, reply }).map_err(|_| closing())?;
        let give_up = Instant::now() + self.answer_within;
        loop {
            // Again each time round: a wake can be lost on a window that isn't drawing.
            (self.wake)();
            match tokio::time::timeout(WAKE_EVERY.min(self.answer_within), &mut answer).await {
                Ok(Ok(reply)) => return reply,
                Ok(Err(_)) => return Err(closing()),
                // Dropping `answer` here is what tells the app not to apply it later.
                Err(_) if Instant::now() >= give_up => return Err(ApiError::new("internal", "the app did not answer in time")),
                Err(_) => {}
            }
        }
    }
}

/// A video id as YouTube writes them, so one a client made up can't be anything else
/// (part of an address, say) by the time it is used.
fn video_id(track_id: &str) -> Result<&str, ApiError> {
    let Some(id) = track_id.strip_prefix(YOUTUBE_MUSIC).and_then(|rest| rest.strip_prefix(':')) else {
        return Err(ApiError::new("source_disabled", "Riff plays only youtube-music tracks so far"));
    };
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(ApiError::new("invalid_target", "not a YouTube Music track id"));
    }
    Ok(id)
}

/// A song of the app's, as the control API lists it.
pub fn track_ref(t: &Track) -> TrackRef {
    let artist = t.artist_line();
    // Riff: a song from another source has its source in front of its id already.
    let (id, source) = match crate::sources::source_of(&t.id) {
        Some(source) => (t.id.clone(), source),
        None => (format!("{YOUTUBE_MUSIC}:{}", t.id), YOUTUBE_MUSIC),
    };
    TrackRef {
        id,
        title: t.title.clone(),
        artist: (!artist.is_empty()).then_some(artist),
        album: t.album.as_ref().map(|a| a.name.clone()).filter(|name| !name.is_empty()),
        duration_ms: t.duration.map(|secs| u64::from(secs) * 1000),
        source: source.to_owned(),
    }
}

/// A song the app was only told about: what a client's listing says of it, under `id`.
fn track_from(id: &str, r: &TrackRef) -> Track {
    Track {
        id: id.to_owned(),
        title: r.title.clone(),
        artists: r.artist.iter().map(|name| Link { name: name.clone(), id: None }).collect(),
        album: r.album.as_ref().map(|name| Link { name: name.clone(), id: None }),
        duration: r.duration_ms.map(|ms| (ms / 1000).min(u64::from(u32::MAX)) as u32),
        ..Track::default()
    }
}

/// YouTube Music, through the app's own client.
struct YouTubeMusic {
    backend: Backend,
    /// What searches listed, whole: a song played from one has its artists, album and
    /// pictures, as one clicked in the app does.
    listed: Mutex<Recent<Track>>,
}

impl YouTubeMusic {
    fn listed(&self, id: &str) -> Option<Track> {
        self.listed.lock().unwrap_or_else(|e| e.into_inner()).get(id)
    }

    fn remember(&self, tracks: &[Track]) {
        let mut listed = self.listed.lock().unwrap_or_else(|e| e.into_inner());
        for t in tracks {
            listed.put(&t.id, t.clone());
        }
    }

    /// The app's song for a track id: as a search listed it, else as YouTube Music
    /// describes it now, else made of what the client's listing said.
    async fn track(&self, r: &TrackRef) -> Result<Track, ApiError> {
        let id = video_id(&r.id)?;
        if let Some(t) = self.listed(id) {
            return Ok(t);
        }
        let api = self.backend.api();
        // Signed out: looking a song up is nothing the account needs to hear of.
        match tokio::time::timeout(LOOKUP_WITHIN, crate::ytm::song(&api, id, false)).await {
            Ok(Ok(Some(t))) => {
                self.remember(std::slice::from_ref(&t));
                Ok(t)
            }
            Ok(Ok(None)) if r.title.is_empty() => Err(ApiError::new("not_found", "YouTube Music has no such track")),
            answer => {
                if let Ok(Err(e)) = answer {
                    log::debug!("control: track lookup failed: {e:#}");
                }
                Ok(track_from(id, r))
            }
        }
    }
}

impl Source for YouTubeMusic {
    fn name(&self) -> &str {
        YOUTUBE_MUSIC
    }

    fn search<'a>(&'a self, query: &'a str, limit: usize) -> BoxFuture<'a, Result<Vec<TrackRef>, ApiError>> {
        Box::pin(async move {
            let api = self.backend.api();
            // Signed out, so what an assistant looks for stays out of the account's search
            // history (see `ytm::search_songs`).
            let mut tracks = crate::ytm::search_songs(&api, query, false).await.map_err(|e| {
                // The reply says only that it failed: an error's text can name addresses.
                log::warn!("control: search failed: {e:#}");
                ApiError::new("network_error", "the YouTube Music search failed")
            })?;
            tracks.truncate(limit);
            self.remember(&tracks);
            Ok(tracks.iter().map(track_ref).collect())
        })
    }

    fn cover_art<'a>(&'a self, track_id: &'a str) -> BoxFuture<'a, Result<CoverArt, ApiError>> {
        Box::pin(async move {
            let id = video_id(track_id)?;
            // The picture YouTube Music listed, else the video's own. Never an address a
            // client gave.
            let url = self.listed(id).as_ref().and_then(crate::backend::art_url).unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));
            let failed = |e: reqwest::Error| {
                log::debug!("control: cover art failed: {}", e.without_url());
                ApiError::new("network_error", "the cover art could not be fetched")
            };
            let response = self.backend.http().get(&url).timeout(COVER_WITHIN).send().await.and_then(|r| r.error_for_status()).map_err(failed)?;
            let content_type = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("image/jpeg").to_owned();
            let data = response.bytes().await.map_err(failed)?;
            if !content_type.starts_with("image/") || data.len() > COVER_MAX {
                return Err(ApiError::new("not_found", "no cover art for this track"));
            }
            Ok(CoverArt { content_type, data: data.to_vec() })
        })
    }
}

/// The app as the server's [`Host`]: songs named by id become the app's own, then the
/// command goes to the window's thread.
struct AppHost {
    bridge: Bridge<Track>,
    youtube_music: Arc<YouTubeMusic>,
}

impl AppHost {
    /// The app's song for a track id from any source.
    async fn track(&self, r: &TrackRef) -> Result<Track, ApiError> {
        if crate::sources::is_external(&r.id) { external_track(r).await } else { self.youtube_music.track(r).await }
    }
}

/// The app's song for a track id from one of the other sources: as it was listed, or, when
/// nothing listed it, as the source describes it.
async fn external_track(r: &TrackRef) -> Result<Track, ApiError> {
    if !crate::sources::valid_id(&r.id) {
        return Err(ApiError::new("invalid_target", "not a track id of a source"));
    }
    let mut track = track_from(&r.id, r);
    if r.title.is_empty() {
        let hub = crate::sources::hub().ok_or_else(|| ApiError::new("source_disabled", "the other sources aren't available"))?;
        let spec = hub.resolve(&r.id).await.map_err(crate::sources::api_error)?;
        if let Some(m) = spec.metadata {
            track.title = m.title.unwrap_or_default();
            track.artists = m.artist.into_iter().map(|name| Link { name, id: None }).collect();
            track.album = m.album.map(|name| Link { name, id: None });
        }
        track.duration = spec.duration_ms.map(|ms| (ms / 1000).min(u64::from(u32::MAX)) as u32);
        if track.title.is_empty() {
            track.title = r.id.clone();
        }
    }
    Ok(track)
}

impl Host for AppHost {
    fn call(&self, cmd: Cmd<TrackRef>) -> BoxFuture<'_, Result<Reply, ApiError>> {
        Box::pin(async move {
            let cmd = match cmd {
                Cmd::Play(Some(r)) => Cmd::Play(Some(self.track(&r).await?)),
                Cmd::Queue(QueueOp::Add { track, next }) => Cmd::Queue(QueueOp::Add { track: self.track(&track).await?, next }),
                Cmd::Play(None) => Cmd::Play(None),
                Cmd::Queue(QueueOp::List) => Cmd::Queue(QueueOp::List),
                Cmd::Queue(QueueOp::Clear) => Cmd::Queue(QueueOp::Clear),
                Cmd::Queue(QueueOp::Remove(id)) => Cmd::Queue(QueueOp::Remove(id)),
                Cmd::Queue(QueueOp::Move { entry_id, to }) => Cmd::Queue(QueueOp::Move { entry_id, to }),
                Cmd::Queue(QueueOp::Mode { repeat, shuffle }) => Cmd::Queue(QueueOp::Mode { repeat, shuffle }),
                Cmd::NowPlaying => Cmd::NowPlaying,
                Cmd::Pause => Cmd::Pause,
                Cmd::Stop => Cmd::Stop,
                Cmd::Next => Cmd::Next,
                Cmd::Previous => Cmd::Previous,
                Cmd::Seek(at) => Cmd::Seek(at),
                Cmd::Lyrics => Cmd::Lyrics,
                Cmd::Volume(v) => Cmd::Volume(v),
            };
            self.bridge.ask(cmd).await
        })
    }
}

/// Start serving the control API for this run of the app, and hand back the end the app
/// reads commands from. The endpoint being taken (the old daemon still running, another
/// copy of Riff) or unusable is no reason not to start: it is logged, and the app runs
/// without the control API. `RIFF_CONTROL=0` turns it off.
pub fn start(backend: &Backend) -> Inbox {
    let wake = backend.clone();
    let (bridge, inbox) = bridge(Arc::new(move || wake.wake()));
    if std::env::var_os("RIFF_CONTROL").is_some_and(|v| v == "0") {
        log::info!("control API: off (RIFF_CONTROL=0)");
        return inbox;
    }
    // A test profile (the YTM_DATA_DIR dev hook) leaves the endpoint to the installed
    // copy, as it leaves it the single-instance pipe, unless it names one of its own.
    if std::env::var_os("YTM_DATA_DIR").is_some() && !transport::named() {
        log::info!("control API: off for a YTM_DATA_DIR profile without RIFF_PIPE or RIFF_SOCKET");
        return inbox;
    }
    let endpoint = match transport::endpoint() {
        Ok(endpoint) => endpoint,
        Err(e) => {
            log::warn!("control API: off: {e}");
            return inbox;
        }
    };
    let youtube_music = Arc::new(YouTubeMusic { backend: backend.clone(), listed: Mutex::new(Recent::new(LISTED_TRACKS)) });
    // Other catalogs join here: `sources.register(…)`, and a branch for their ids in `AppHost`.
    let sources = Arc::new(Sources::default());
    sources.register(youtube_music.clone());
    // Riff: the other sources, after YouTube Music, which a search of everything lists first.
    if let Some(hub) = crate::sources::hub() {
        crate::sources::register(&sources, &hub);
    }
    let server = Arc::new(Server::new(Arc::new(AppHost { bridge, youtube_music }), sources));
    // On the backend's runtime: the pipe and the searches both need one.
    backend.spawn(async move {
        match transport::bind(&endpoint) {
            Ok(listener) => {
                log::info!("control API on {endpoint}");
                transport::serve(listener, server).await;
            }
            Err(e) => log::warn!("control API: off: {endpoint} can't be used ({e}); is the old riff-daemon or another Riff running?"),
        }
    });
    inbox
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_a_youtube_video_id_is_taken_for_one() {
        assert_eq!(video_id("youtube-music:dQw4w9WgXcQ"), Ok("dQw4w9WgXcQ"));
        assert_eq!(video_id("youtube-music:a_b-9"), Ok("a_b-9"));
        for bad in ["youtube-music:", "youtube-music:a/b", "youtube-music:a?b=c", "youtube-music:../x", "youtube-music:a b", "youtube-music:é"] {
            assert_eq!(video_id(bad).unwrap_err().code, "invalid_target", "{bad}");
        }
        assert_eq!(video_id("local:/music/a.flac").unwrap_err().code, "source_disabled");
        assert_eq!(video_id("youtube-musicx:abc").unwrap_err().code, "source_disabled");
    }

    #[test]
    fn a_song_is_listed_with_the_contracts_fields_and_comes_back_from_them() {
        let t = Track {
            id: "abc123".into(),
            title: "Song".into(),
            artists: vec![Link { name: "One".into(), id: Some("UC1".into()) }, Link { name: "Two".into(), id: None }],
            album: Some(Link { name: "Album".into(), id: None }),
            duration: Some(215),
            ..Track::default()
        };
        let r = track_ref(&t);
        assert_eq!(r.id, "youtube-music:abc123");
        assert_eq!((r.title.as_str(), r.artist.as_deref(), r.album.as_deref()), ("Song", Some("One, Two"), Some("Album")));
        assert_eq!((r.duration_ms, r.source.as_str()), (Some(215_000), "youtube-music"));
        let back = track_from("abc123", &r);
        assert_eq!((back.id.as_str(), back.title.as_str(), back.artist_line().as_str(), back.duration), ("abc123", "Song", "One, Two", Some(215)));
        // Nothing known but the id.
        let bare = track_ref(&Track { id: "x".into(), ..Track::default() });
        assert_eq!((bare.artist, bare.album, bare.duration_ms), (None, None, None));
    }

    /// An app that answers when woken, on a thread of its own as the window's is.
    fn woken_app(inbox: Inbox<&'static str>, woken: Arc<AtomicUsize>) {
        std::thread::spawn(move || {
            loop {
                if woken.swap(0, Ordering::SeqCst) > 0 {
                    for call in inbox.drain() {
                        let reply = match call.cmd {
                            Cmd::Volume(v) => Ok(Reply::Volume(v.unwrap_or(0.25))),
                            _ => Err(ApiError::new("no_track", "nothing is loaded")),
                        };
                        call.answer(reply);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
    }

    #[tokio::test]
    async fn a_command_wakes_the_app_and_gets_its_answer() {
        let woken = Arc::new(AtomicUsize::new(0));
        let w = woken.clone();
        let (bridge, inbox) = bridge::<&'static str>(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        woken_app(inbox, woken);
        assert_eq!(bridge.ask(Cmd::Volume(None)).await, Ok(Reply::Volume(0.25)));
        assert_eq!(bridge.ask(Cmd::Volume(Some(0.5))).await, Ok(Reply::Volume(0.5)));
        assert_eq!(bridge.ask(Cmd::Next).await.unwrap_err().code, "no_track");
    }

    #[tokio::test]
    async fn an_app_that_doesnt_answer_is_woken_again_and_then_given_up_on() {
        let woken = Arc::new(AtomicUsize::new(0));
        let w = woken.clone();
        let (bridge, inbox) = bridge::<&'static str>(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        let bridge = Bridge { answer_within: Duration::from_millis(600), ..bridge };
        let e = bridge.ask(Cmd::Play(Some("song"))).await.unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("internal", "the app did not answer in time"));
        assert!(woken.load(Ordering::SeqCst) >= 2, "woken {} times", woken.load(Ordering::SeqCst));
        // A command nobody waits for any more isn't applied when the app does get to it.
        assert!(inbox.drain().is_empty());
    }

    #[tokio::test]
    async fn a_closed_app_says_so() {
        let (bridge, inbox) = bridge::<&'static str>(Arc::new(|| {}));
        drop(inbox);
        assert_eq!(bridge.ask(Cmd::Pause).await.unwrap_err().message, "the app is closing");
    }
}

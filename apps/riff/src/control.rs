//! Riff's local control API: the contract FRIDAY drove the old `riff-daemon` with, served
//! by the app itself now that the app owns playback (`docs/FRIDAY.md`).
//!
//! One JSON object per line in, one per line out, over a named pipe (Windows) or a Unix
//! socket that only this user can open. It is not a TCP port, so a web page can't reach
//! it. Field names and error codes are the daemon's.
//!
//! This file is the protocol and nothing else: it talks to the player through [`Host`]
//! and to catalogs through [`Source`], so it runs in tests without a window. `transport`
//! is the pipe and the socket, `app` is the side the window is on.
//!
//! What a client can never do here: read or write a file, run a program, or learn who is
//! signed in. No reply carries the account, a cookie or a token, and request lines are
//! never logged.

mod app;
#[cfg(test)]
mod tests;
mod transport;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};

use base64::Engine;
use serde::{Deserialize, Serialize};

pub use app::{Inbox, start, track_ref};

/// The one catalog the app plays from so far. Track ids are `youtube-music:<videoId>`.
pub const YOUTUBE_MUSIC: &str = "youtube-music";

/// A request line longer than this is refused.
pub const MAX_LINE: usize = 64 * 1024;

/// How many recent search results `play` and `queue` can still name by id.
const RECENT_TRACKS: usize = 512;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One request line. Unknown fields are ignored, as the daemon ignores them.
#[derive(Default, Deserialize)]
pub struct Request {
    #[serde(alias = "command")]
    cmd: String,
    uri: Option<String>,
    path: Option<String>,
    track_id: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
    source: Option<String>,
    position_ms: Option<u64>,
    action: Option<String>,
    repeat: Option<Repeat>,
    shuffle: Option<bool>,
    entry_id: Option<i64>,
    /// Zero-based place among the songs to come, for `queue` `move`.
    to: Option<usize>,
    /// 0.0 to 1.0, for `volume`. Left out, the command only reads it.
    volume: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    #[default]
    Off,
    One,
    All,
}

/// A song as search lists it and the queue names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TrackRef {
    /// `<source>:<the source's own id>`.
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub source: String,
}

impl TrackRef {
    /// A song known only by its id: what `play` is left with when nothing listed it.
    fn bare(id: &str, source: &str) -> Self {
        Self { id: id.to_owned(), title: String::new(), artist: None, album: None, duration_ms: None, source: source.to_owned() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NowPlaying {
    pub state: State,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub source: Option<String>,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    /// The line being sung, when the song has synced lyrics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lyric_line: Option<String>,
    /// What a source asks to be passed on to the listener the first time it plays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// A live station's own title for what it is playing now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueueEntry {
    pub id: i64,
    pub track_id: String,
    pub track: Option<TrackRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceInfo {
    pub name: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub struct CoverArt {
    pub content_type: String,
    pub data: Vec<u8>,
}

/// `error.code` and `error.message` of a failed reply. The codes are the daemon's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }
}

/// What the player is asked to do. `T` is how a song is named: a [`TrackRef`] here, the
/// app's own track once the app's side has looked it up.
#[derive(Debug, PartialEq)]
pub enum Cmd<T> {
    NowPlaying,
    /// `None` resumes what is loaded.
    Play(Option<T>),
    Pause,
    Stop,
    Next,
    Previous,
    Seek(u64),
    Queue(QueueOp<T>),
    Lyrics,
    /// `None` reads it.
    Volume(Option<f32>),
}

#[derive(Debug, PartialEq)]
pub enum QueueOp<T> {
    List,
    /// `next`: right after the song playing, not at the end.
    Add { track: T, next: bool },
    Clear,
    Remove(i64),
    Move { entry_id: i64, to: usize },
    Mode { repeat: Option<Repeat>, shuffle: Option<bool> },
}

#[derive(Debug, PartialEq)]
pub enum Reply {
    NowPlaying(NowPlaying),
    State(State),
    Queue { entries: Vec<QueueEntry>, repeat: Repeat, shuffle: bool },
    Lyrics(Vec<LyricLine>),
    Volume(f32),
}

/// The player, as the server sees it: it takes a command and answers with the state that
/// command left. The app's is `app::AppHost`; tests have their own.
pub trait Host: Send + Sync + 'static {
    fn call(&self, cmd: Cmd<TrackRef>) -> BoxFuture<'_, Result<Reply, ApiError>>;
}

/// A catalog songs come from. Register one with [`Sources::register`] and `sources`
/// lists it, `search` asks it, and ids with its name in front reach the [`Host`].
pub trait Source: Send + Sync + 'static {
    /// The name in front of its track ids, and in `sources`.
    fn name(&self) -> &str;

    /// `Err(why)` while it can't be used.
    fn status(&self) -> Result<(), String> {
        Ok(())
    }

    fn search<'a>(&'a self, query: &'a str, limit: usize) -> BoxFuture<'a, Result<Vec<TrackRef>, ApiError>>;

    /// How long a search of everything waits for this one: a slow source then leaves its
    /// results out rather than hold back the others'. `None`: as long as it takes.
    fn within(&self) -> Option<std::time::Duration> {
        None
    }

    /// Something to tell the listener the first time this source is used.
    fn notice(&self) -> Option<String> {
        None
    }

    fn cover_art<'a>(&'a self, track_id: &'a str) -> BoxFuture<'a, Result<CoverArt, ApiError>> {
        let _ = track_id;
        Box::pin(async { Err(ApiError::new("not_found", "this source has no cover art")) })
    }
}

/// The catalogs the control API knows, in the order they were registered.
#[derive(Default)]
pub struct Sources {
    all: RwLock<Vec<Arc<dyn Source>>>,
}

impl Sources {
    /// Add a catalog. One with a name already taken replaces the earlier one.
    pub fn register(&self, source: Arc<dyn Source>) {
        let mut all = self.all.write().unwrap_or_else(|e| e.into_inner());
        all.retain(|s| s.name() != source.name());
        all.push(source);
    }

    fn all(&self) -> Vec<Arc<dyn Source>> {
        self.all.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn list(&self) -> Vec<SourceInfo> {
        self.all()
            .iter()
            .map(|s| {
                let reason = s.status().err();
                SourceInfo { name: s.name().to_owned(), enabled: reason.is_none(), reason }
            })
            .collect()
    }

    fn notice(&self, name: &str) -> Option<String> {
        self.all().into_iter().find(|s| s.name() == name)?.notice()
    }

    /// The catalog called `name`, if it is known and can be used now.
    fn usable(&self, name: &str) -> Result<Arc<dyn Source>, ApiError> {
        let Some(source) = self.all().into_iter().find(|s| s.name() == name) else {
            return Err(ApiError::new("unknown_source", format!("unknown source: {name}")));
        };
        match source.status() {
            Ok(()) => Ok(source),
            Err(reason) => Err(ApiError::new("source_disabled", format!("source {name} is disabled: {reason}"))),
        }
    }
}

/// The last `cap` values put in, by key: what was listed lately, so it can be named again.
pub struct Recent<V> {
    cap: usize,
    by_key: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V: Clone> Recent<V> {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), by_key: HashMap::new(), order: VecDeque::new() }
    }

    pub fn put(&mut self, key: &str, value: V) {
        if self.by_key.insert(key.to_owned(), value).is_none() {
            self.order.push_back(key.to_owned());
        }
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.by_key.remove(&old);
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<V> {
        self.by_key.get(key).cloned()
    }
}

/// Ids for the queue's rows that stay with their songs while the queue changes under
/// them, in the app or from here: the app's queue has only places, and a place names
/// another song after the next change.
#[derive(Default)]
pub struct QueueIds {
    /// The queue as last seen: each row's id and its song.
    known: Vec<(i64, String)>,
    last: i64,
}

impl QueueIds {
    /// The ids of the queue's rows as they are now (`songs`, in order). A song that was
    /// there keeps its id, wherever it went; a new one gets a new id.
    pub fn sync<'a>(&mut self, songs: impl IntoIterator<Item = &'a str>) -> Vec<i64> {
        let mut old: Vec<Option<(i64, String)>> = std::mem::take(&mut self.known).into_iter().map(Some).collect();
        // Rows mostly keep their order, so the search goes on from the last match; a row
        // that moved up is found by looking at the rest.
        let mut from = 0;
        for song in songs {
            let is = |row: &Option<(i64, String)>| row.as_ref().is_some_and(|(_, s)| s == song);
            let at = old[from.min(old.len())..].iter().position(is).map(|i| i + from).or_else(|| old.iter().position(is));
            let id = match at {
                Some(i) => {
                    from = from.max(i + 1);
                    old[i].take().map_or(0, |(id, _)| id)
                }
                None => {
                    self.last += 1;
                    self.last
                }
            };
            self.known.push((id, song.to_owned()));
        }
        self.known.iter().map(|(id, _)| *id).collect()
    }

    /// The row at `from` went to `to`.
    pub fn moved(&mut self, from: usize, to: usize) {
        if from < self.known.len() && to < self.known.len() {
            let row = self.known.remove(from);
            self.known.insert(to, row);
        }
    }

    /// The row at `at` was taken out.
    pub fn removed(&mut self, at: usize) {
        if at < self.known.len() {
            self.known.remove(at);
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

/// One reply line. Every one has `ok`.
#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    NowPlaying {
        ok: bool,
        #[serde(flatten)]
        now: NowPlaying,
    },
    State {
        ok: bool,
        state: State,
    },
    Search {
        ok: bool,
        results: Vec<TrackRef>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        notices: Vec<String>,
    },
    Sources {
        ok: bool,
        sources: Vec<SourceInfo>,
    },
    CoverArt {
        ok: bool,
        content_type: String,
        data_base64: String,
    },
    Queue {
        ok: bool,
        entries: Vec<QueueEntry>,
        repeat: Repeat,
        shuffle: bool,
    },
    Lyrics {
        ok: bool,
        lines: Vec<LyricLine>,
    },
    Volume {
        ok: bool,
        volume: f32,
    },
    Error {
        ok: bool,
        error: ErrorBody,
    },
}

impl From<ApiError> for Response {
    fn from(e: ApiError) -> Self {
        Self::Error { ok: false, error: ErrorBody { code: e.code, message: e.message } }
    }
}

impl From<Reply> for Response {
    fn from(reply: Reply) -> Self {
        match reply {
            Reply::NowPlaying(now) => Self::NowPlaying { ok: true, now },
            Reply::State(state) => Self::State { ok: true, state },
            Reply::Queue { entries, repeat, shuffle } => Self::Queue { ok: true, entries, repeat, shuffle },
            Reply::Lyrics(lines) => Self::Lyrics { ok: true, lines },
            Reply::Volume(volume) => Self::Volume { ok: true, volume },
        }
    }
}

fn to_line(response: &Response) -> String {
    serde_json::to_string(response).unwrap_or_else(|_| r#"{"ok":false,"error":{"code":"internal","message":"the reply could not be written"}}"#.to_owned())
}

/// The reply to a request line over [`MAX_LINE`].
pub fn too_long_line() -> String {
    to_line(&ApiError::invalid(format!("request line is longer than {MAX_LINE} bytes")).into())
}

/// The reply to a request line that isn't UTF-8.
pub fn not_text_line() -> String {
    to_line(&ApiError::invalid("invalid JSON request: the line is not UTF-8").into())
}

/// The protocol: a request line in, a reply line out.
pub struct Server {
    host: Arc<dyn Host>,
    sources: Arc<Sources>,
    /// Songs listed lately, by id, whichever connection asked: `play` and `queue` name
    /// them by id alone.
    recent: Mutex<Recent<TrackRef>>,
}

impl Server {
    pub fn new(host: Arc<dyn Host>, sources: Arc<Sources>) -> Self {
        Self { host, sources, recent: Mutex::new(Recent::new(RECENT_TRACKS)) }
    }

    /// Answer one request line. Never fails: what goes wrong is the reply.
    pub async fn handle_line(&self, line: &str) -> String {
        let response = match serde_json::from_str::<Request>(line) {
            Ok(request) => match self.handle(request).await {
                Ok(response) => response,
                Err(e) => e.into(),
            },
            // serde_json's message says where the line stops being JSON, not what is in it.
            Err(e) => ApiError::invalid(format!("invalid JSON request: {e}")).into(),
        };
        to_line(&response)
    }

    async fn handle(&self, req: Request) -> Result<Response, ApiError> {
        let host = |cmd| async move { self.host.call(cmd).await.map(Response::from) };
        match req.cmd.as_str() {
            "now-playing" => host(Cmd::NowPlaying).await,
            "play" => {
                let target = self.play_target(&req).await?;
                let notice = target.as_ref().and_then(|t| self.sources.notice(&t.source));
                let mut reply = self.host.call(Cmd::Play(target)).await?;
                if let (Reply::NowPlaying(now), Some(notice)) = (&mut reply, notice) {
                    now.notice = Some(notice);
                }
                Ok(reply.into())
            }
            "pause" => host(Cmd::Pause).await,
            "stop" => host(Cmd::Stop).await,
            "next" => host(Cmd::Next).await,
            "previous" => host(Cmd::Previous).await,
            "seek" => match req.position_ms {
                Some(at) => host(Cmd::Seek(at)).await,
                None => Err(ApiError::invalid("seek requires a 'position_ms' field")),
            },
            "queue" => host(Cmd::Queue(self.queue_op(&req)?)).await,
            "lyrics" => host(Cmd::Lyrics).await,
            "volume" => match req.volume {
                None => host(Cmd::Volume(None)).await,
                Some(v) if (0.0..=1.0).contains(&v) => host(Cmd::Volume(Some(v as f32))).await,
                Some(_) => Err(ApiError::invalid("volume must be between 0.0 and 1.0")),
            },
            "search" => {
                let Some(query) = req.query.as_deref() else {
                    return Err(ApiError::invalid("search requires a 'query' field"));
                };
                let (results, notices) = self.search(query, req.limit.unwrap_or(20).min(100), req.source.as_deref()).await?;
                Ok(Response::Search { ok: true, results, notices })
            }
            "sources" => Ok(Response::Sources { ok: true, sources: self.sources.list() }),
            "cover-art" => {
                let Some(id) = req.track_id.as_deref() else {
                    return Err(ApiError::invalid("cover-art requires a track_id"));
                };
                let (source, _) = self.source_of(id)?;
                let art = source.cover_art(id.trim()).await?;
                Ok(Response::CoverArt { ok: true, content_type: art.content_type, data_base64: base64::engine::general_purpose::STANDARD.encode(art.data) })
            }
            other => Err(ApiError::new("unknown_command", format!("unknown command: {}", shown(other)))),
        }
    }

    /// The catalog a track id belongs to, and the id without surrounding blanks.
    fn source_of<'a>(&self, track_id: &'a str) -> Result<(Arc<dyn Source>, &'a str), ApiError> {
        let id = track_id.trim();
        match id.split_once(':') {
            Some((source, rest)) if !source.is_empty() && !rest.is_empty() => Ok((self.sources.usable(source)?, id)),
            _ => Err(ApiError::new("invalid_target", "a track id is '<source>:<id>', as search returns it")),
        }
    }

    /// A song named by id: as it was listed, or just its id when nothing listed it.
    fn track(&self, track_id: &str) -> Result<TrackRef, ApiError> {
        let (source, id) = self.source_of(track_id)?;
        let listed = self.recent.lock().unwrap_or_else(|e| e.into_inner()).get(id);
        Ok(listed.unwrap_or_else(|| TrackRef::bare(id, source.name())))
    }

    fn remember(&self, tracks: &[TrackRef]) {
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        for t in tracks {
            recent.put(&t.id, t.clone());
        }
    }

    /// The songs found, and what sources have to tell the listener of. Everything that can
    /// be searched is asked at once, each in its own time (`Source::within`), and what comes
    /// back is taken a song from each in turn: the first of a catalog isn't all of the
    /// answer when another has as many.
    async fn search(&self, query: &str, limit: usize, source: Option<&str>) -> Result<(Vec<TrackRef>, Vec<String>), ApiError> {
        let sources = match source {
            Some(name) => vec![self.sources.usable(name)?],
            None => self.sources.all().into_iter().filter(|s| s.status().is_ok()).collect(),
        };
        let answers = futures_util::future::join_all(sources.iter().map(|s| async move {
            let found = s.search(query, limit);
            match s.within() {
                Some(within) => tokio::time::timeout(within, found).await.unwrap_or_else(|_| Err(ApiError::new("network_error", format!("the {} search took too long", s.name())))),
                None => found.await,
            }
        }))
        .await;
        let mut lists = Vec::new();
        let mut failed = None;
        for answer in answers {
            match answer {
                Ok(found) => lists.push(found),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        let mut results = Vec::new();
        'rounds: for round in 0.. {
            let mut any = false;
            for list in &lists {
                if let Some(t) = list.get(round) {
                    any = true;
                    results.push(t.clone());
                    if results.len() >= limit {
                        break 'rounds;
                    }
                }
            }
            if !any {
                break;
            }
        }
        // One catalog failing doesn't hide what the others found.
        if let Some(e) = failed.filter(|_| results.is_empty()) {
            return Err(e);
        }
        let mut notices = Vec::new();
        for t in &results {
            if let Some(notice) = self.sources.notice(&t.source).filter(|n| !notices.contains(n)) {
                notices.push(notice);
            }
        }
        self.remember(&results);
        Ok((results, notices))
    }

    /// What `play` is to play: nothing (resume), or one song.
    async fn play_target(&self, req: &Request) -> Result<Option<TrackRef>, ApiError> {
        let link = req.uri.as_deref().or(req.path.as_deref());
        let named = [req.uri.is_some(), req.path.is_some(), req.track_id.is_some(), req.query.is_some()];
        if named.into_iter().filter(|given| *given).count() > 1 {
            return Err(ApiError::invalid("specify at most one of 'uri', 'path', 'track_id', or 'query'"));
        }
        if let Some(id) = req.track_id.as_deref() {
            return self.track(id).map(Some);
        }
        if let Some(query) = req.query.as_deref() {
            let top = self.search(query, 5, req.source.as_deref()).await?.0.into_iter().next();
            return top.map(Some).ok_or_else(|| ApiError::new("not_found", "no tracks found for that query"));
        }
        match link {
            None => Ok(None),
            // A link to a song is the song. Nothing else is opened: not a file, not a page.
            Some(link) => match crate::link::parse(link) {
                Some(crate::link::Link::Song { id, .. }) => self.track(&format!("{YOUTUBE_MUSIC}:{id}")).map(Some),
                // A page of Bandcamp or SoundCloud: the song it names, through its source.
                _ => match crate::sources::link_id(link) {
                    Some(id) => self.track(&id).map(Some),
                    None => Err(ApiError::new("invalid_target", "only a link to a song of YouTube Music, YouTube, Bandcamp or SoundCloud can be played; files and other addresses can't")),
                },
            },
        }
    }

    fn queue_op(&self, req: &Request) -> Result<QueueOp<TrackRef>, ApiError> {
        Ok(match req.action.as_deref().unwrap_or("list") {
            "list" => QueueOp::List,
            "clear" => QueueOp::Clear,
            "mode" => QueueOp::Mode { repeat: req.repeat, shuffle: req.shuffle },
            action @ ("add" | "play_next") => {
                let Some(id) = req.track_id.as_deref().map(str::trim).filter(|id| !id.is_empty()) else {
                    return Err(ApiError::invalid("queue insertion requires a track_id"));
                };
                QueueOp::Add { track: self.track(id)?, next: action == "play_next" }
            }
            action @ ("remove" | "move") => {
                let Some(entry_id) = req.entry_id else {
                    return Err(ApiError::invalid(format!("queue {action} requires an entry_id")));
                };
                if action == "remove" {
                    QueueOp::Remove(entry_id)
                } else {
                    let Some(to) = req.to else {
                        return Err(ApiError::invalid("queue move requires a 'to' index"));
                    };
                    QueueOp::Move { entry_id, to }
                }
            }
            action => return Err(ApiError::invalid(format!("unknown queue action: {}", shown(action)))),
        })
    }
}

/// A word the client sent, as an error message may repeat it: short, and one line.
fn shown(word: &str) -> String {
    let mut out: String = word.chars().filter(|c| !c.is_control()).take(40).collect();
    if word.chars().count() > 40 {
        out.push('…');
    }
    out
}

//! The control API against a player and a catalog made for the tests: every command's
//! reply and error, then the same over a real pipe (a socket on Unix). Nothing here
//! touches the network or the app's window.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;

fn song(id: &str, title: &str) -> TrackRef {
    TrackRef { id: format!("fake:{id}"), title: title.into(), artist: Some("An Artist".into()), album: None, duration_ms: Some(200_000), source: "fake".into() }
}

/// A catalog of made-up songs: a search finds those whose title has the query in it.
struct FakeSource {
    name: &'static str,
    songs: Vec<TrackRef>,
    disabled: Option<&'static str>,
    fails: bool,
    /// How long a search takes, and how long a search of everything waits for it.
    delay: Option<std::time::Duration>,
    within: Option<std::time::Duration>,
    notice: Option<&'static str>,
    /// The `limit` of each search, as asked.
    limits: Mutex<Vec<usize>>,
}

impl FakeSource {
    fn new(name: &'static str, titles: &[&str]) -> Self {
        let songs = titles.iter().enumerate().map(|(i, t)| TrackRef { id: format!("{name}:{}", i + 1), source: name.into(), ..song("", t) }).collect();
        Self { name, songs, disabled: None, fails: false, delay: None, within: None, notice: None, limits: Mutex::default() }
    }
}

impl Source for FakeSource {
    fn name(&self) -> &str {
        self.name
    }

    fn status(&self) -> Result<(), String> {
        self.disabled.map_or(Ok(()), |why| Err(why.to_owned()))
    }

    fn within(&self) -> Option<std::time::Duration> {
        self.within
    }

    fn notice(&self) -> Option<String> {
        self.notice.map(str::to_owned)
    }

    fn search<'a>(&'a self, query: &'a str, limit: usize) -> BoxFuture<'a, Result<Vec<TrackRef>, ApiError>> {
        Box::pin(async move {
            self.limits.lock().unwrap().push(limit);
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            if self.fails {
                return Err(ApiError::new("network_error", "the search failed"));
            }
            let query = query.to_lowercase();
            Ok(self.songs.iter().filter(|s| s.title.to_lowercase().contains(&query)).take(limit).cloned().collect())
        })
    }

    fn cover_art<'a>(&'a self, track_id: &'a str) -> BoxFuture<'a, Result<CoverArt, ApiError>> {
        Box::pin(async move {
            match self.songs.iter().any(|s| s.id == track_id) {
                true => Ok(CoverArt { content_type: "image/png".into(), data: b"picture".to_vec() }),
                false => Err(ApiError::new("not_found", "no cover art for this track")),
            }
        })
    }
}

#[derive(Default)]
struct Player {
    state: Option<State>,
    current: Option<TrackRef>,
    position_ms: u64,
    /// The songs to come, each with its entry id.
    queue: Vec<(i64, TrackRef)>,
    last_id: i64,
    repeat: Repeat,
    shuffle: bool,
    volume: f32,
    lyrics: Vec<LyricLine>,
}

/// A player that does what the contract says and nothing more.
#[derive(Default)]
struct FakeHost {
    player: Mutex<Player>,
    calls: AtomicUsize,
}

impl FakeHost {
    fn now(p: &Player) -> Reply {
        let t = p.current.as_ref();
        Reply::NowPlaying(NowPlaying {
            state: p.state.unwrap_or(State::Stopped),
            title: t.map(|t| t.title.clone()),
            artist: t.and_then(|t| t.artist.clone()),
            album: t.and_then(|t| t.album.clone()),
            source: t.map(|t| t.source.clone()),
            position_ms: p.position_ms,
            duration_ms: t.and_then(|t| t.duration_ms),
            lyric_line: p.lyrics.iter().rev().find(|l| l.time_ms <= p.position_ms).map(|l| l.text.clone()).filter(|_| t.is_some()),
            notice: None,
            stream_title: None,
        })
    }

    fn queue(p: &Player) -> Reply {
        let entries = p.queue.iter().map(|(id, t)| QueueEntry { id: *id, track_id: t.id.clone(), track: Some(t.clone()) }).collect();
        Reply::Queue { entries, repeat: p.repeat, shuffle: p.shuffle }
    }

    fn apply(p: &mut Player, cmd: Cmd<TrackRef>) -> Result<Reply, ApiError> {
        let no_track = || ApiError::new("no_track", "no track is loaded");
        match cmd {
            Cmd::NowPlaying => {}
            Cmd::Play(Some(t)) => {
                (p.current, p.state, p.position_ms) = (Some(t), Some(State::Playing), 0);
            }
            Cmd::Play(None) => {
                p.current.as_ref().ok_or_else(no_track)?;
                p.state = Some(State::Playing);
            }
            Cmd::Pause => {
                if p.state == Some(State::Playing) {
                    p.state = Some(State::Paused);
                }
                return Ok(Reply::State(p.state.unwrap_or(State::Stopped)));
            }
            Cmd::Stop => (p.state, p.position_ms) = (Some(State::Stopped), 0),
            Cmd::Next => {
                if p.queue.is_empty() {
                    return Err(ApiError::new("queue_empty", "no upcoming tracks"));
                }
                let (_, t) = p.queue.remove(0);
                (p.current, p.state, p.position_ms) = (Some(t), Some(State::Playing), 0);
            }
            Cmd::Previous => {
                p.current.as_ref().ok_or_else(no_track)?;
                p.position_ms = 0;
            }
            Cmd::Seek(at) => {
                p.current.as_ref().ok_or_else(no_track)?;
                p.position_ms = at;
            }
            Cmd::Lyrics => return Ok(Reply::Lyrics(p.lyrics.clone())),
            Cmd::Volume(v) => {
                p.volume = v.unwrap_or(p.volume);
                return Ok(Reply::Volume(p.volume));
            }
            Cmd::Queue(op) => {
                let row = |p: &Player, id: i64| p.queue.iter().position(|(e, _)| *e == id).ok_or_else(|| ApiError::new("not_found", format!("no queue entry {id}")));
                match op {
                    QueueOp::List => {}
                    QueueOp::Clear => p.queue.clear(),
                    QueueOp::Add { track, next } => {
                        p.last_id += 1;
                        let at = if next { 0 } else { p.queue.len() };
                        p.queue.insert(at, (p.last_id, track));
                    }
                    QueueOp::Remove(id) => {
                        let at = row(p, id)?;
                        p.queue.remove(at);
                    }
                    QueueOp::Move { entry_id, to } => {
                        let at = row(p, entry_id)?;
                        let entry = p.queue.remove(at);
                        p.queue.insert(to.min(p.queue.len()), entry);
                    }
                    QueueOp::Mode { repeat, shuffle } => {
                        p.repeat = repeat.unwrap_or(p.repeat);
                        p.shuffle = shuffle.unwrap_or(p.shuffle);
                    }
                }
                return Ok(Self::queue(p));
            }
        }
        Ok(Self::now(p))
    }
}

impl Host for FakeHost {
    fn call(&self, cmd: Cmd<TrackRef>) -> BoxFuture<'_, Result<Reply, ApiError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Self::apply(&mut self.player.lock().unwrap(), cmd)
        })
    }
}

struct Rig {
    server: Arc<Server>,
    host: Arc<FakeHost>,
    fake: Arc<FakeSource>,
    sources: Arc<Sources>,
}

fn rig() -> Rig {
    let host = Arc::new(FakeHost::default());
    host.player.lock().unwrap().volume = 0.8;
    let fake = Arc::new(FakeSource::new("fake", &["First Song", "Second Song", "Another One"]));
    let sources = Arc::new(Sources::default());
    sources.register(fake.clone());
    // The real name too, so links and the id's shape are tried as the app has them.
    sources.register(Arc::new(FakeSource::new(YOUTUBE_MUSIC, &["A Video"])));
    Rig { server: Arc::new(Server::new(host.clone(), sources.clone())), host, fake, sources }
}

impl Rig {
    async fn send(&self, request: Value) -> Value {
        self.line(&request.to_string()).await
    }

    async fn line(&self, line: &str) -> Value {
        let reply = self.server.handle_line(line).await;
        assert!(!reply.contains('\n'), "a reply is one line: {reply}");
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("reply isn't JSON ({e}): {reply}"))
    }

    async fn ok(&self, request: Value) -> Value {
        let reply = self.send(request.clone()).await;
        assert_eq!(reply["ok"], true, "{request} -> {reply}");
        reply
    }

    /// The error code a request is refused with.
    async fn refused(&self, request: Value) -> String {
        let reply = self.send(request.clone()).await;
        assert_eq!(reply["ok"], false, "{request} -> {reply}");
        assert!(reply["error"]["message"].as_str().is_some_and(|m| !m.is_empty()), "{reply}");
        reply["error"]["code"].as_str().unwrap_or_else(|| panic!("no error.code: {reply}")).to_owned()
    }
}

fn keys(v: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = v.as_object().expect("an object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

fn queue_ids(reply: &Value) -> Vec<&str> {
    reply["entries"].as_array().unwrap().iter().map(|e| e["track_id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn what_isnt_a_request_is_refused_as_the_daemon_refuses_it() {
    let rig = rig();
    for line in ["not json", "{", "[]", "42", "\"play\"", "{}", r#"{"cmd":7}"#, r#"{"cmd":"search","limit":-1,"query":"x"}"#, r#"{"cmd":"seek","position_ms":"soon"}"#] {
        let reply = rig.line(line).await;
        assert_eq!(reply["ok"], false, "{line}");
        assert_eq!(reply["error"]["code"], "invalid_request", "{line}");
        assert!(reply["error"]["message"].as_str().unwrap().starts_with("invalid JSON request: "), "{reply}");
    }
    // None of them reached the player.
    assert_eq!(rig.host.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unknown_command_is_named_in_its_error() {
    let rig = rig();
    let reply = rig.send(json!({"cmd": "self-destruct"})).await;
    assert_eq!(reply, json!({"ok": false, "error": {"code": "unknown_command", "message": "unknown command: self-destruct"}}));
    // Nothing that reads or writes files or runs programs is a command, the daemon's included.
    for cmd in ["library-scan", "library-list", "playlist-import", "saved-playlist", "listen-history", "playlists", "playlist", "exec", "open", "read", ""] {
        assert_eq!(rig.refused(json!({"cmd": cmd, "path": "/etc/passwd", "uri": "file:///etc/passwd"})).await, "unknown_command", "{cmd}");
    }
    // What is repeated back is short and one line.
    let long = format!("x\u{7}\ty{}", "z".repeat(500));
    let reply = rig.send(json!({"cmd": long})).await;
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.chars().count() < 70 && !message.chars().any(char::is_control), "{message}");
    assert_eq!(rig.host.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn command_is_another_name_for_cmd() {
    let rig = rig();
    assert_eq!(rig.ok(json!({"command": "now-playing"})).await["state"], "stopped");
}

#[tokio::test]
async fn search_lists_songs_with_the_contracts_fields() {
    let rig = rig();
    let reply = rig.ok(json!({"cmd": "search", "query": "song"})).await;
    assert_eq!(keys(&reply), ["ok", "results"]);
    let results = reply["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0], json!({"id": "fake:1", "title": "First Song", "artist": "An Artist", "album": null, "duration_ms": 200000, "source": "fake"}));
    // Twenty unless asked, and never more than a hundred.
    rig.ok(json!({"cmd": "search", "query": "song", "limit": 100000})).await;
    assert_eq!(*rig.fake.limits.lock().unwrap(), [20, 100]);
    assert_eq!(rig.ok(json!({"cmd": "search", "query": "song", "limit": 1})).await["results"].as_array().unwrap().len(), 1);
    assert_eq!(rig.ok(json!({"cmd": "search", "query": "nothing like it"})).await["results"], json!([]));
    assert_eq!(rig.refused(json!({"cmd": "search"})).await, "invalid_request");
}

#[tokio::test]
async fn search_asks_the_source_named_or_every_one_that_works() {
    let rig = rig();
    let named = rig.ok(json!({"cmd": "search", "query": "a", "source": YOUTUBE_MUSIC})).await;
    assert_eq!(named["results"][0]["id"], "youtube-music:1");
    let all = rig.ok(json!({"cmd": "search", "query": "a"})).await;
    assert_eq!(all["results"].as_array().unwrap().iter().map(|r| r["source"].as_str().unwrap()).collect::<Vec<_>>(), ["fake", "youtube-music"]);
    assert_eq!(rig.refused(json!({"cmd": "search", "query": "a", "source": "jukebox"})).await, "unknown_source");

    rig.sources.register(Arc::new(FakeSource { disabled: Some("needs an account"), ..FakeSource::new("locked", &["A Locked Song"]) }));
    assert_eq!(rig.refused(json!({"cmd": "search", "query": "a", "source": "locked"})).await, "source_disabled");
    // Left out of a search of everything, not an error in it.
    assert!(rig.ok(json!({"cmd": "search", "query": "locked"})).await["results"].as_array().unwrap().is_empty());

    // One that fails says so when it is all there is, and not when another answered.
    rig.sources.register(Arc::new(FakeSource { fails: true, ..FakeSource::new("broken", &[]) }));
    assert_eq!(rig.refused(json!({"cmd": "search", "query": "a", "source": "broken"})).await, "network_error");
    assert_eq!(rig.ok(json!({"cmd": "search", "query": "first"})).await["results"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn search_takes_a_song_from_each_source_in_turn_so_one_catalog_cant_fill_the_answer() {
    let rig = rig();
    rig.sources.register(Arc::new(FakeSource::new("audius", &["Song A1", "Song A2"])));
    let ids = |r: &Value| r["results"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    // `fake` has two songs with "song" in them, `audius` two, and YouTube Music none.
    assert_eq!(ids(&rig.ok(json!({"cmd": "search", "query": "song", "limit": 3})).await), ["fake:1", "audius:1", "fake:2"]);
    assert_eq!(ids(&rig.ok(json!({"cmd": "search", "query": "song", "limit": 10})).await), ["fake:1", "audius:1", "fake:2", "audius:2"]);
    // Each was asked for as many as the client wanted, in case it is the only one with any.
    assert_eq!(*rig.fake.limits.lock().unwrap(), [3, 10]);
}

#[tokio::test]
async fn search_with_a_source_asks_that_one_alone() {
    let rig = rig();
    let audius = Arc::new(FakeSource::new("audius", &["Song A1"]));
    rig.sources.register(audius.clone());
    let only = rig.ok(json!({"cmd": "search", "query": "song", "source": "audius"})).await;
    assert_eq!(only["results"], json!([{"id": "audius:1", "title": "Song A1", "artist": "An Artist", "album": null, "duration_ms": 200000, "source": "audius"}]));
    assert!(rig.fake.limits.lock().unwrap().is_empty(), "the others were asked too");
}

#[tokio::test]
async fn a_slow_source_is_left_out_of_a_search_of_everything_and_the_others_still_answer() {
    let rig = rig();
    let slow = FakeSource { delay: Some(std::time::Duration::from_secs(5)), within: Some(std::time::Duration::from_millis(100)), ..FakeSource::new("slow", &["Song Slow"]) };
    rig.sources.register(Arc::new(slow));
    let start = std::time::Instant::now();
    let all = rig.ok(json!({"cmd": "search", "query": "song"})).await;
    assert!(start.elapsed() < std::time::Duration::from_secs(3), "waited {:?}", start.elapsed());
    let sources: Vec<&str> = all["results"].as_array().unwrap().iter().map(|t| t["source"].as_str().unwrap()).collect();
    assert_eq!(sources, ["fake", "fake"]);
    // Alone, with nothing else to answer, it says so.
    assert_eq!(rig.refused(json!({"cmd": "search", "query": "song", "source": "slow"})).await, "network_error");
}

#[tokio::test]
async fn a_search_carries_the_notices_of_the_sources_it_found_songs_in() {
    let rig = rig();
    rig.sources.register(Arc::new(FakeSource { notice: Some("runs yt-dlp"), ..FakeSource::new("soundcloud", &["Song S1"]) }));
    let reply = rig.ok(json!({"cmd": "search", "query": "song"})).await;
    assert_eq!(reply["notices"], json!(["runs yt-dlp"]));
    // None, and the field isn't there, when no source has one.
    assert!(rig.ok(json!({"cmd": "search", "query": "first"})).await.get("notices").is_none());
}

#[tokio::test]
async fn play_takes_an_id_of_a_source_other_than_youtube_music_and_names_the_source() {
    let rig = rig();
    rig.sources.register(Arc::new(FakeSource::new("audius", &["Nebula Drift"])));
    let reply = rig.ok(json!({"cmd": "play", "track_id": "audius:1"})).await;
    assert_eq!(reply["source"], "audius");
    assert_eq!(reply["state"], "playing");
    // Searched for first, it is played as it was listed.
    rig.ok(json!({"cmd": "search", "query": "nebula"})).await;
    assert_eq!(rig.ok(json!({"cmd": "play", "track_id": "audius:1"})).await["title"], "Nebula Drift");
    // A source that isn't ready refuses with its reason.
    rig.sources.register(Arc::new(FakeSource { disabled: Some("no music folder is added in Riff's settings"), ..FakeSource::new("local", &[]) }));
    let reply = rig.send(json!({"cmd": "play", "track_id": "local:file:///music/a.flac"})).await;
    assert_eq!((reply["error"]["code"].as_str(), reply["error"]["message"].as_str().is_some_and(|m| m.contains("no music folder"))), (Some("source_disabled"), true));
    // And the queue takes one too.
    let queued = rig.ok(json!({"cmd": "queue", "action": "add", "track_id": "audius:1"})).await;
    assert_eq!(queue_ids(&queued), ["audius:1"]);
}

#[tokio::test]
async fn a_page_of_bandcamp_or_soundcloud_plays_through_its_source_and_other_addresses_still_dont() {
    let rig = rig();
    rig.sources.register(Arc::new(FakeSource::new("bandcamp", &[])));
    rig.sources.register(Arc::new(FakeSource::new("soundcloud", &[])));
    let reply = rig.ok(json!({"cmd": "play", "uri": "https://artist.bandcamp.com/track/a-song"})).await;
    assert_eq!(reply["source"], "bandcamp");
    assert_eq!(rig.host.player.lock().unwrap().current.as_ref().unwrap().id, "bandcamp:https://artist.bandcamp.com/track/a-song");
    assert_eq!(rig.ok(json!({"cmd": "play", "uri": "https://soundcloud.com/artist/a-song"})).await["source"], "soundcloud");
    for link in ["https://example.com/a.mp3", "file:///music/a.mp3", "ftp://artist.bandcamp.com/x", "C:\\music\\a.mp3"] {
        assert_eq!(rig.refused(json!({"cmd": "play", "uri": link})).await, "invalid_target", "{link}");
    }
    // Its source off: the reason, not a bare refusal.
    rig.sources.register(Arc::new(FakeSource { disabled: Some("needs yt-dlp"), ..FakeSource::new("bandcamp", &[]) }));
    assert_eq!(rig.refused(json!({"cmd": "play", "uri": "https://artist.bandcamp.com/track/a-song"})).await, "source_disabled");
}

#[tokio::test]
async fn sources_lists_what_is_registered_and_why_one_is_off() {
    let rig = rig();
    assert_eq!(rig.ok(json!({"cmd": "sources"})).await, json!({"ok": true, "sources": [{"name": "fake", "enabled": true}, {"name": "youtube-music", "enabled": true}]}));
    rig.sources.register(Arc::new(FakeSource { disabled: Some("needs an account"), ..FakeSource::new("locked", &[]) }));
    let listed = rig.ok(json!({"cmd": "sources"})).await;
    assert_eq!(listed["sources"][2], json!({"name": "locked", "enabled": false, "reason": "needs an account"}));
    // The same name again takes the place of the first.
    rig.sources.register(Arc::new(FakeSource::new("locked", &[])));
    let listed = rig.ok(json!({"cmd": "sources"})).await;
    assert_eq!(listed["sources"].as_array().unwrap().len(), 3);
    assert_eq!(listed["sources"][2], json!({"name": "locked", "enabled": true}));
}

#[tokio::test]
async fn play_takes_a_listed_song_by_its_id_and_answers_with_what_plays() {
    let rig = rig();
    rig.ok(json!({"cmd": "search", "query": "second"})).await;
    let reply = rig.ok(json!({"cmd": "play", "track_id": "fake:2"})).await;
    assert_eq!(keys(&reply), ["album", "artist", "duration_ms", "ok", "position_ms", "source", "state", "title"]);
    assert_eq!(reply, json!({"ok": true, "state": "playing", "title": "Second Song", "artist": "An Artist", "album": null, "source": "fake", "position_ms": 0, "duration_ms": 200000}));
    // Blanks around an id are not part of it.
    assert_eq!(rig.ok(json!({"cmd": "play", "track_id": "  fake:2 "})).await["title"], "Second Song");
}

#[tokio::test]
async fn play_takes_an_id_nothing_listed_and_refuses_what_isnt_one() {
    let rig = rig();
    // Never searched for here: the player gets the id and the source, and nothing else.
    let reply = rig.ok(json!({"cmd": "play", "track_id": "youtube-music:dQw4w9WgXcQ"})).await;
    assert_eq!((&reply["state"], &reply["source"], &reply["title"]), (&json!("playing"), &json!("youtube-music"), &json!("")));
    assert_eq!(rig.host.player.lock().unwrap().current.as_ref().unwrap().id, "youtube-music:dQw4w9WgXcQ");

    for bad in ["dQw4w9WgXcQ", ":x", "fake:", "", "   "] {
        assert_eq!(rig.refused(json!({"cmd": "play", "track_id": bad})).await, "invalid_target", "{bad:?}");
    }
    assert_eq!(rig.refused(json!({"cmd": "play", "track_id": "jukebox:42"})).await, "unknown_source");
    rig.sources.register(Arc::new(FakeSource { disabled: Some("needs an account"), ..FakeSource::new("locked", &[]) }));
    assert_eq!(rig.refused(json!({"cmd": "play", "track_id": "locked:1"})).await, "source_disabled");
}

#[tokio::test]
async fn play_takes_one_target_a_query_or_a_song_link_and_never_a_file() {
    let rig = rig();
    for two in [json!({"cmd": "play", "track_id": "fake:1", "query": "x"}), json!({"cmd": "play", "uri": "a", "path": "b"}), json!({"cmd": "play", "path": "a", "query": "b"})] {
        assert_eq!(rig.refused(two).await, "invalid_request");
    }
    assert_eq!(rig.ok(json!({"cmd": "play", "query": "another", "source": "fake"})).await["title"], "Another One");
    assert_eq!(rig.refused(json!({"cmd": "play", "query": "no such thing"})).await, "not_found");

    for link in ["https://music.youtube.com/watch?v=dQw4w9WgXcQ", "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLx", "https://youtu.be/dQw4w9WgXcQ"] {
        rig.ok(json!({"cmd": "play", "uri": link})).await;
        assert_eq!(rig.host.player.lock().unwrap().current.as_ref().unwrap().id, "youtube-music:dQw4w9WgXcQ", "{link}");
    }
    let calls = rig.host.calls.load(Ordering::SeqCst);
    for (field, target) in [("path", "/home/someone/song.flac"), ("path", r"C:\Music\song.mp3"), ("uri", "file:///etc/passwd"), ("uri", "https://example.com/stream.mp3"), ("uri", "https://music.youtube.com/playlist?list=PLx")] {
        assert_eq!(rig.refused(json!({"cmd": "play", field: target})).await, "invalid_target", "{target}");
    }
    assert_eq!(rig.host.calls.load(Ordering::SeqCst), calls, "a refused target reached the player");
}

#[tokio::test]
async fn play_without_a_target_resumes_and_pause_stop_and_seek_answer_as_the_daemon_does() {
    let rig = rig();
    assert_eq!(rig.refused(json!({"cmd": "play"})).await, "no_track");
    assert_eq!(rig.ok(json!({"cmd": "pause"})).await, json!({"ok": true, "state": "stopped"}));
    assert_eq!(rig.refused(json!({"cmd": "seek", "position_ms": 1000})).await, "no_track");
    assert_eq!(rig.refused(json!({"cmd": "previous"})).await, "no_track");

    rig.ok(json!({"cmd": "play", "track_id": "fake:1"})).await;
    assert_eq!(rig.ok(json!({"cmd": "pause"})).await, json!({"ok": true, "state": "paused"}));
    assert_eq!(rig.ok(json!({"cmd": "now-playing"})).await["state"], "paused");
    assert_eq!(rig.ok(json!({"cmd": "play"})).await["state"], "playing");

    let sought = rig.ok(json!({"cmd": "seek", "position_ms": 42000})).await;
    assert_eq!((&sought["position_ms"], &sought["state"]), (&json!(42000), &json!("playing")));
    assert_eq!(rig.refused(json!({"cmd": "seek"})).await, "invalid_request");
    assert_eq!(rig.ok(json!({"cmd": "previous"})).await["position_ms"], 0);

    let stopped = rig.ok(json!({"cmd": "stop"})).await;
    assert_eq!((&stopped["state"], &stopped["position_ms"]), (&json!("stopped"), &json!(0)));
}

#[tokio::test]
async fn next_plays_what_is_queued_and_says_when_nothing_is() {
    let rig = rig();
    assert_eq!(rig.refused(json!({"cmd": "next"})).await, "queue_empty");
    rig.ok(json!({"cmd": "queue", "action": "add", "track_id": "fake:3"})).await;
    let reply = rig.ok(json!({"cmd": "next"})).await;
    assert_eq!((&reply["state"], &reply["title"]), (&json!("playing"), &json!("")));
    assert_eq!(rig.refused(json!({"cmd": "next"})).await, "queue_empty");
}

#[tokio::test]
async fn now_playing_has_every_field_and_a_lyric_line_only_while_one_is_sung() {
    let rig = rig();
    let idle = rig.ok(json!({"cmd": "now-playing"})).await;
    assert_eq!(idle, json!({"ok": true, "state": "stopped", "title": null, "artist": null, "album": null, "source": null, "position_ms": 0, "duration_ms": null}));
    rig.host.player.lock().unwrap().lyrics = vec![LyricLine { time_ms: 1000, text: "la la".into() }];
    rig.ok(json!({"cmd": "search", "query": "first"})).await;
    rig.ok(json!({"cmd": "play", "track_id": "fake:1"})).await;
    assert!(rig.ok(json!({"cmd": "now-playing"})).await.get("lyric_line").is_none());
    assert_eq!(rig.ok(json!({"cmd": "seek", "position_ms": 1500})).await["lyric_line"], "la la");
    assert_eq!(rig.ok(json!({"cmd": "lyrics"})).await, json!({"ok": true, "lines": [{"time_ms": 1000, "text": "la la"}]}));
}

#[tokio::test]
async fn lyrics_is_an_empty_list_when_there_are_none() {
    assert_eq!(rig().ok(json!({"cmd": "lyrics"})).await, json!({"ok": true, "lines": []}));
}

#[tokio::test]
async fn the_queue_is_listed_added_to_reordered_and_cleared() {
    let rig = rig();
    assert_eq!(rig.ok(json!({"cmd": "queue"})).await, json!({"ok": true, "entries": [], "repeat": "off", "shuffle": false}));
    rig.ok(json!({"cmd": "search", "query": "o"})).await;
    for id in ["fake:1", "fake:2"] {
        rig.ok(json!({"cmd": "queue", "action": "add", "track_id": id})).await;
    }
    let queue = rig.ok(json!({"cmd": "queue", "action": "play_next", "track_id": "fake:3"})).await;
    assert_eq!(queue_ids(&queue), ["fake:3", "fake:1", "fake:2"]);
    assert_eq!(queue["entries"][1], json!({"id": 1, "track_id": "fake:1", "track": {"id": "fake:1", "title": "First Song", "artist": "An Artist", "album": null, "duration_ms": 200000, "source": "fake"}}));
    // "list" is what no action means.
    assert_eq!(rig.ok(json!({"cmd": "queue", "action": "list"})).await, queue);

    let moved = rig.ok(json!({"cmd": "queue", "action": "move", "entry_id": 2, "to": 0})).await;
    assert_eq!(queue_ids(&moved), ["fake:2", "fake:3", "fake:1"]);
    let clamped = rig.ok(json!({"cmd": "queue", "action": "move", "entry_id": 2, "to": 99})).await;
    assert_eq!(queue_ids(&clamped), ["fake:3", "fake:1", "fake:2"]);
    let removed = rig.ok(json!({"cmd": "queue", "action": "remove", "entry_id": 1})).await;
    assert_eq!(queue_ids(&removed), ["fake:3", "fake:2"]);

    let mode = rig.ok(json!({"cmd": "queue", "action": "mode", "repeat": "all", "shuffle": true})).await;
    assert_eq!((&mode["repeat"], &mode["shuffle"]), (&json!("all"), &json!(true)));
    // Only what is named changes.
    assert_eq!(rig.ok(json!({"cmd": "queue", "action": "mode", "repeat": "one"})).await["shuffle"], true);
    assert_eq!(rig.ok(json!({"cmd": "queue", "action": "clear"})).await["entries"], json!([]));
}

#[tokio::test]
async fn a_queue_request_that_lacks_something_or_names_nothing_is_refused() {
    let rig = rig();
    for (request, code) in [
        (json!({"cmd": "queue", "action": "add"}), "invalid_request"),
        (json!({"cmd": "queue", "action": "add", "track_id": "  "}), "invalid_request"),
        (json!({"cmd": "queue", "action": "play_next", "track_id": "nowhere"}), "invalid_target"),
        (json!({"cmd": "queue", "action": "add", "track_id": "jukebox:1"}), "unknown_source"),
        (json!({"cmd": "queue", "action": "remove"}), "invalid_request"),
        (json!({"cmd": "queue", "action": "move", "entry_id": 1}), "invalid_request"),
        (json!({"cmd": "queue", "action": "move", "to": 1}), "invalid_request"),
        (json!({"cmd": "queue", "action": "remove", "entry_id": 404}), "not_found"),
        (json!({"cmd": "queue", "action": "move", "entry_id": 404, "to": 0}), "not_found"),
        (json!({"cmd": "queue", "action": "shred"}), "invalid_request"),
        (json!({"cmd": "queue", "action": "mode", "repeat": "forever"}), "invalid_request"),
    ] {
        assert_eq!(rig.refused(request.clone()).await, code, "{request}");
    }
}

#[tokio::test]
async fn volume_is_read_and_set_between_nought_and_one() {
    let rig = rig();
    assert_eq!(rig.ok(json!({"cmd": "volume"})).await, json!({"ok": true, "volume": 0.8}));
    assert_eq!(rig.ok(json!({"cmd": "volume", "volume": 0.25})).await, json!({"ok": true, "volume": 0.25}));
    assert_eq!(rig.ok(json!({"cmd": "volume", "volume": 0})).await["volume"], 0.0);
    assert_eq!(rig.ok(json!({"cmd": "volume", "volume": 1})).await["volume"], 1.0);
    for bad in [json!(1.01), json!(-0.1), json!(100), json!("loud"), json!(true), json!([0.5])] {
        assert_eq!(rig.refused(json!({"cmd": "volume", "volume": bad})).await, "invalid_request", "{bad}");
    }
    assert_eq!(rig.ok(json!({"cmd": "volume"})).await["volume"], 1.0);
}

#[tokio::test]
async fn cover_art_is_the_sources_picture_in_base64() {
    let rig = rig();
    assert_eq!(rig.ok(json!({"cmd": "cover-art", "track_id": "fake:1"})).await, json!({"ok": true, "content_type": "image/png", "data_base64": "cGljdHVyZQ=="}));
    assert_eq!(rig.refused(json!({"cmd": "cover-art"})).await, "invalid_request");
    assert_eq!(rig.refused(json!({"cmd": "cover-art", "track_id": "fake:99"})).await, "not_found");
    assert_eq!(rig.refused(json!({"cmd": "cover-art", "track_id": "jukebox:1"})).await, "unknown_source");
}

#[test]
fn recent_keeps_the_newest_and_drops_the_oldest() {
    let mut recent = Recent::new(2);
    recent.put("a", 1);
    recent.put("b", 2);
    // Listed again: its newer value, without taking another place.
    recent.put("a", 10);
    assert_eq!((recent.get("a"), recent.get("b")), (Some(10), Some(2)));
    recent.put("c", 3);
    assert_eq!((recent.get("a"), recent.get("b"), recent.get("c")), (None, Some(2), Some(3)));
}

#[test]
fn queue_ids_stay_with_their_songs() {
    let mut ids = QueueIds::default();
    assert_eq!(ids.sync(["a", "b", "c"]), [1, 2, 3]);
    assert_eq!(ids.sync(["a", "b", "c"]), [1, 2, 3]);
    // One taken out in the app, one added at the end, one moved to the top.
    assert_eq!(ids.sync(["a", "c", "d"]), [1, 3, 4]);
    assert_eq!(ids.sync(["d", "a", "c"]), [4, 1, 3]);
    // The same song twice is two rows; a third copy is a new one.
    assert_eq!(ids.sync(["d", "a", "a", "c"]), [4, 1, 5, 3]);
    assert_eq!(ids.sync(["a", "d", "a", "c", "a"]), [1, 4, 5, 3, 6]);
    // A whole new queue; an id is never given out twice.
    assert_eq!(ids.sync(["x", "a"]), [7, 1]);
    assert_eq!(ids.sync([]), [0i64; 0]);
    assert_eq!(ids.sync(["a"]), [8]);
}

#[test]
fn queue_ids_follow_a_move_or_a_removal_made_from_here() {
    let mut ids = QueueIds::default();
    assert_eq!(ids.sync(["a", "a", "b"]), [1, 2, 3]);
    // The second copy to the end: told, it is that row and not the first that moved.
    ids.moved(1, 2);
    assert_eq!(ids.sync(["a", "b", "a"]), [1, 3, 2]);
    ids.removed(0);
    assert_eq!(ids.sync(["b", "a"]), [3, 2]);
    // Rows that aren't there change nothing.
    ids.moved(5, 0);
    ids.removed(9);
    assert_eq!(ids.sync(["b", "a"]), [3, 2]);
}

/// The real thing: a pipe (a socket on Unix) with a name of its own, served in this
/// process, and clients that speak the protocol over it.
mod over_the_wire {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::super::transport::{self, Endpoint};
    use super::*;

    #[cfg(windows)]
    type Stream = tokio::net::windows::named_pipe::NamedPipeClient;
    #[cfg(unix)]
    type Stream = tokio::net::UnixStream;

    /// An endpoint no other test or program has. The socket's folder is removed with it.
    struct Place {
        endpoint: Endpoint,
        #[cfg(unix)]
        dir: std::path::PathBuf,
    }

    impl Place {
        #[cfg(windows)]
        fn new(test: &str) -> Self {
            Self { endpoint: Endpoint::Pipe(format!(r"\\.\pipe\riff-test-{}-{test}", std::process::id())) }
        }

        #[cfg(unix)]
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("riff-test-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self { endpoint: Endpoint::Socket(dir.join("sub").join("riff.sock")), dir }
        }

        async fn connect(&self) -> Client {
            #[cfg(windows)]
            let stream = {
                let Endpoint::Pipe(name) = &self.endpoint else { unreachable!() };
                loop {
                    match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
                        Ok(stream) => break stream,
                        // ERROR_PIPE_BUSY: no instance is waiting just now. As Windows' own
                        // clients do, wait a moment and try again.
                        Err(e) if e.raw_os_error() == Some(231) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                        Err(e) => panic!("{name}: {e}"),
                    }
                }
            };
            #[cfg(unix)]
            let stream = {
                let Endpoint::Socket(path) = &self.endpoint else { unreachable!() };
                tokio::net::UnixStream::connect(path).await.unwrap()
            };
            Client(BufReader::new(stream))
        }
    }

    #[cfg(unix)]
    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct Client(BufReader<Stream>);

    impl Client {
        async fn raw(&mut self, line: &[u8]) -> Value {
            self.0.get_mut().write_all(line).await.unwrap();
            self.0.get_mut().write_all(b"\n").await.unwrap();
            self.read().await
        }

        async fn read(&mut self) -> Value {
            let mut reply = String::new();
            let read = tokio::time::timeout(std::time::Duration::from_secs(10), self.0.read_line(&mut reply)).await;
            read.expect("no reply within 10 s").unwrap();
            assert!(reply.ends_with('\n'), "a reply ends with a newline: {reply:?}");
            serde_json::from_str(&reply).unwrap_or_else(|e| panic!("reply isn't JSON ({e}): {reply}"))
        }

        async fn send(&mut self, request: Value) -> Value {
            self.raw(request.to_string().as_bytes()).await
        }
    }

    /// Serve `rig` at `place`, as the app serves its own.
    fn serve(place: &Place, rig: &Rig) -> tokio::task::JoinHandle<()> {
        let listener = transport::bind(&place.endpoint).unwrap();
        tokio::spawn(transport::serve(listener, rig.server.clone()))
    }

    #[tokio::test]
    async fn a_client_searches_plays_pauses_and_skips_over_the_real_endpoint() {
        let (place, rig) = (Place::new("flow"), rig());
        let _serving = serve(&place, &rig);
        let mut friday = place.connect().await;

        let found = friday.send(json!({"cmd": "search", "query": "first", "limit": 5})).await;
        assert_eq!(found["ok"], true, "{found}");
        let id = found["results"][0]["id"].as_str().unwrap().to_owned();
        assert_eq!(id, "fake:1");
        // The connection stays open from one command to the next.
        let playing = friday.send(json!({"cmd": "play", "track_id": id})).await;
        assert_eq!((&playing["ok"], &playing["state"], &playing["title"]), (&json!(true), &json!("playing"), &json!("First Song")));
        let now = friday.send(json!({"cmd": "now-playing"})).await;
        assert_eq!((&now["state"], &now["artist"], &now["source"]), (&json!("playing"), &json!("An Artist"), &json!("fake")));
        assert_eq!(friday.send(json!({"cmd": "pause"})).await, json!({"ok": true, "state": "paused"}));
        assert_eq!(friday.send(json!({"cmd": "next"})).await["error"]["code"], "queue_empty");
        friday.send(json!({"cmd": "queue", "action": "add", "track_id": "fake:2"})).await;
        let next = friday.send(json!({"cmd": "next"})).await;
        assert_eq!((&next["state"], &next["title"]), (&json!("playing"), &json!("")));
        assert_eq!(friday.send(json!({"cmd": "volume", "volume": 0.5})).await, json!({"ok": true, "volume": 0.5}));
        assert_eq!(friday.send(json!({"cmd": "sources"})).await["sources"][1]["name"], "youtube-music");
    }

    #[tokio::test]
    async fn bad_lines_get_an_error_each_and_the_connection_goes_on() {
        let (place, rig) = (Place::new("bad"), rig());
        let _serving = serve(&place, &rig);
        let mut client = place.connect().await;

        assert_eq!(client.raw(b"this is not json").await["error"]["code"], "invalid_request");
        assert_eq!(client.send(json!({"cmd": "make-coffee"})).await, json!({"ok": false, "error": {"code": "unknown_command", "message": "unknown command: make-coffee"}}));
        assert_eq!(client.raw(&[b'{', 0xff, 0xfe, b'}']).await["error"]["code"], "invalid_request");
        // Empty lines are skipped, not answered: the next reply is the next command's.
        client.0.get_mut().write_all(b"\n   \n\r\n").await.unwrap();
        assert_eq!(client.send(json!({"cmd": "pause"})).await, json!({"ok": true, "state": "stopped"}));

        // A line over 64 KiB: refused whole, though it is a well-formed request, and the
        // player never hears of it.
        let calls = rig.host.calls.load(Ordering::SeqCst);
        let big = json!({"cmd": "search", "query": "x".repeat(MAX_LINE)}).to_string();
        assert!(big.len() > MAX_LINE);
        let reply = client.raw(big.as_bytes()).await;
        assert_eq!(reply["error"]["code"], "invalid_request", "{reply}");
        assert!(reply["error"]["message"].as_str().unwrap().contains("65536"), "{reply}");
        assert_eq!(rig.host.calls.load(Ordering::SeqCst), calls);
        assert!(rig.fake.limits.lock().unwrap().is_empty(), "the oversize search was run");
        // One just under the limit is a request like any other.
        let fits = json!({"cmd": "search", "query": "x".repeat(MAX_LINE - 100)}).to_string();
        assert!(fits.len() <= MAX_LINE);
        assert_eq!(client.raw(fits.as_bytes()).await, json!({"ok": true, "results": []}));
        assert_eq!(client.send(json!({"cmd": "now-playing"})).await["state"], "stopped");
    }

    #[tokio::test]
    async fn two_clients_at_once_share_the_player_and_what_was_searched_for() {
        let (place, rig) = (Place::new("two"), rig());
        let _serving = serve(&place, &rig);
        let (mut one, mut two) = (place.connect().await, place.connect().await);

        // Found on one connection, played by id on the other.
        one.send(json!({"cmd": "search", "query": "another"})).await;
        let playing = two.send(json!({"cmd": "play", "track_id": "fake:3"})).await;
        assert_eq!((&playing["state"], &playing["title"]), (&json!("playing"), &json!("Another One")));
        assert_eq!(one.send(json!({"cmd": "now-playing"})).await["title"], "Another One");
        assert_eq!(two.send(json!({"cmd": "pause"})).await["state"], "paused");
        assert_eq!(one.send(json!({"cmd": "now-playing"})).await["state"], "paused");

        // Both asking at the same moment: each gets its own answer.
        let (a, b) = tokio::join!(one.send(json!({"cmd": "volume", "volume": 0.5})), two.send(json!({"cmd": "sources"})));
        assert_eq!(a, json!({"ok": true, "volume": 0.5}));
        assert_eq!(b["sources"][0]["name"], "fake");

        // One hanging up leaves the other served, and a new one is let in.
        drop(one);
        assert_eq!(two.send(json!({"cmd": "play"})).await["state"], "playing");
        let mut three = place.connect().await;
        assert_eq!(three.send(json!({"cmd": "now-playing"})).await["state"], "playing");
    }

    #[tokio::test]
    async fn an_endpoint_already_taken_is_an_error_to_bind_and_is_left_alone() {
        let (place, rig) = (Place::new("taken"), rig());
        let _serving = serve(&place, &rig);
        // What the app sees when the old daemon (or another Riff) is running.
        assert!(transport::bind(&place.endpoint).is_err());
        // The first one is still there.
        let mut client = place.connect().await;
        assert_eq!(client.send(json!({"cmd": "now-playing"})).await["ok"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_is_this_users_alone_and_one_left_behind_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let (place, rig) = (Place::new("rights"), rig());
        let Endpoint::Socket(path) = place.endpoint.clone() else { unreachable!() };
        let serving = serve(&place, &rig);
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        // The app gone without tidying up: the file is still there, nobody answers.
        serving.abort();
        let _ = serving.await;
        std::os::unix::net::UnixListener::bind(&path).map(drop).ok();
        let _again = serve(&place, &rig);
        let mut client = place.connect().await;
        assert_eq!(client.send(json!({"cmd": "now-playing"})).await["ok"], true);
        // A file that isn't a socket is never replaced.
        let other = Place::new("rights-file");
        let Endpoint::Socket(file) = other.endpoint.clone() else { unreachable!() };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"keep me").unwrap();
        assert!(transport::bind(&other.endpoint).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
    }
}

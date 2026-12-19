use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use riff_core::audio::{Cancel, HistoryListen, NowPlaying, PlaybackState, TrackMetadata};
use riff_core::source::{PlaylistRef, SourceInfo, StreamSpec, TrackRef, YTDLP_LINK_SOURCE};
use riff_core::CoreError;
use serde::{Deserialize, Serialize};

use crate::queue::{QueueEntry, Repeat};
use crate::DaemonState;

/// Incoming NDJSON command request.
#[derive(Debug, Default, Deserialize)]
pub struct Request {
    #[serde(alias = "command")]
    pub cmd: String,
    pub uri: Option<String>,
    pub path: Option<String>,
    pub track_id: Option<String>,
    pub query: Option<String>,
    pub limit: Option<usize>,
    pub source: Option<String>,
    pub position_ms: Option<u64>,
    pub playlist_id: Option<String>,
    pub offset: Option<usize>,
    pub action: Option<String>,
    pub repeat: Option<Repeat>,
    pub shuffle: Option<bool>,
    pub format: Option<String>,
    pub entry_id: Option<i64>,
    /// Zero-based destination index for `queue` `move`.
    pub to: Option<usize>,
    pub user: Option<String>,
}

/// One synchronized lyric line.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
}

/// Uniform error payload matching `docs/DESIGN.md`.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
}

/// Uniform NDJSON response envelope.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Response {
    NowPlaying {
        ok: bool,
        state: PlaybackState,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        source: Option<String>,
        position_ms: u64,
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lyric_line: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
    },
    Pause {
        ok: bool,
        state: PlaybackState,
    },
    Search {
        ok: bool,
        results: Vec<TrackRef>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    Playlists {
        ok: bool,
        playlists: Vec<PlaylistRef>,
    },
    PlaylistTracks {
        ok: bool,
        tracks: Vec<TrackRef>,
    },
    PlaylistImport {
        ok: bool,
        matches: Vec<crate::playlist_import::Match>,
    },
    Queue {
        ok: bool,
        entries: Vec<QueueEntry>,
        repeat: Repeat,
        shuffle: bool,
    },
    SavedPlaylists {
        ok: bool,
        names: Vec<String>,
    },
    SavedPlaylist {
        ok: bool,
        name: String,
        entries: Vec<QueueEntry>,
    },
    PlaylistExport {
        ok: bool,
        format: String,
        text: String,
    },
    LibraryScan {
        ok: bool,
        indexed: usize,
    },
    LibraryList {
        ok: bool,
        tracks: Vec<TrackRef>,
        total: usize,
    },
    Lyrics {
        ok: bool,
        lines: Vec<LyricLine>,
    },
    ListenHistory {
        ok: bool,
        listens: Vec<HistoryListen>,
    },
    Error {
        ok: bool,
        error: ApiErrorBody,
    },
}

impl Response {
    fn from_now_playing(np: NowPlaying) -> Self {
        Self::NowPlaying {
            ok: true,
            state: np.state,
            title: np.title,
            artist: np.artist,
            album: np.album,
            source: np.source,
            position_ms: np.position_ms,
            duration_ms: np.duration_ms,
            stream_title: np.stream_title,
            lyric_line: np.lyric_line,
            notice: None,
        }
    }

    pub(crate) fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Error {
            ok: false,
            error: ApiErrorBody {
                code: code.into(),
                message: message.into(),
            },
        }
    }
}

/// One serialized error reply, for failures before a request could be parsed.
pub(crate) fn error_line(code: &str, message: impl Into<String>) -> String {
    serde_json::to_string(&Response::error(code, message)).unwrap_or_default()
}

/// Parses one NDJSON line, dispatches the command against [`DaemonState`], and returns a JSON line.
pub async fn handle_line(state: &DaemonState, line: &str) -> String {
    let response = match serde_json::from_str::<Request>(line) {
        Ok(req) => handle_request(state, req).await,
        Err(err) => Response::error("invalid_request", format!("invalid JSON request: {err}")),
    };
    serde_json::to_string(&response).unwrap_or_else(|err| {
        format!(
            r#"{{"ok":false,"error":{{"code":"internal","message":"serialization error: {err}"}}}}"#
        )
    })
}

/// Dispatches a parsed [`Request`] against [`DaemonState`].
pub async fn handle_request(state: &DaemonState, req: Request) -> Response {
    match req.cmd.as_str() {
        "play" => {
            let has_target = [&req.track_id, &req.query, &req.uri, &req.path]
                .iter()
                .any(|target| target.is_some());
            let ticket = state.ticket(has_target);
            let response = run_play(state, &ticket, req).await;
            if has_target && matches!(response, Response::NowPlaying { ok: true, .. }) {
                // This play started audio, so the queue no longer drives playback, unless a newer
                // play has started audio since (a `next` sets `active` itself). A pause or a
                // failed play in between does not matter: it started nothing.
                let mut queue = state.queue.lock().await;
                if state.last_started.load(Ordering::SeqCst) == ticket.epoch {
                    queue.active = None;
                }
            }
            response
        }
        "pause" => {
            state.supersede();
            let player = Arc::clone(&state.player);
            let positions = Arc::clone(&state.podcast_positions);
            match tokio::task::spawn_blocking(move || {
                let mut positions = positions.lock().unwrap_or_else(|err| err.into_inner());
                let playback_state = player.pause();
                positions.checkpoint(&player);
                playback_state
            })
            .await
            {
                Ok(state) => Response::Pause { ok: true, state },
                Err(err) => Response::error("internal", format!("pause worker failed: {err}")),
            }
        }
        "now-playing" => Response::from_now_playing(state.player.now_playing()),
        "stop" => {
            {
                // Under the queue lock, so the queue tick either sees the cleared queue state
                // or holds a ticket that this supersedes.
                let mut queue = state.queue.lock().await;
                state.supersede();
                queue.active = None;
            }
            let player = Arc::clone(&state.player);
            let positions = Arc::clone(&state.podcast_positions);
            run_blocking_player(move || {
                let mut positions = positions.lock().unwrap_or_else(|error| error.into_inner());
                positions.checkpoint(&player);
                positions.active = None;
                player.stop();
                Ok(player.now_playing())
            })
            .await
        }
        "search" => handle_search(state, req).await,
        "cover-art" => handle_cover_art(state, req).await,
        "playlists" => handle_playlists(state, req).await,
        "playlist" => handle_playlist_tracks(state, req).await,
        "playlist-import" => {
            if let Some(uri) = req.uri.as_deref() {
                if req.path.is_some() {
                    return Response::error("invalid_request", "supply one playlist target");
                }
                if uri.starts_with("https://open.spotify.com/")
                    || uri.starts_with("https://music.apple.com/")
                {
                    return Response::error(
                        "source_disabled",
                        "playlist links require an authorized catalog integration; import a CSV, M3U, or TXT file",
                    );
                }
            }
            let Some(path) = req.path else {
                return Response::error("invalid_request", "playlist-import requires a file path");
            };
            match crate::playlist_import::import(&state.sources, path.into(), req.source.as_deref())
                .await
            {
                Ok(matches) => {
                    state.cache_tracks(
                        &matches
                            .iter()
                            .filter_map(|entry| entry.track.clone())
                            .collect::<Vec<_>>(),
                    );
                    Response::PlaylistImport { ok: true, matches }
                }
                Err(err) => map_core_error(err),
            }
        }
        "sources" => Response::Sources {
            ok: true,
            sources: state.sources.sources(),
        },
        "seek" => handle_seek(state, req).await,
        "queue" => handle_queue(state, req).await,
        "next" => advance_queue(state, &state.ticket(true), false).await,
        "saved-playlist" => crate::saved_playlists::handle(state, req).await,
        "listen-history" => {
            let Some(user) = req
                .user
                .as_deref()
                .map(str::trim)
                .filter(|user| !user.is_empty())
            else {
                return Response::error(
                    "invalid_request",
                    "listen-history requires a MusicBrainz user",
                );
            };
            let Some(client) = state.listenbrainz.get() else {
                return Response::error(
                    "source_disabled",
                    "configure a ListenBrainz token to enable the integration",
                );
            };
            match client.history(user, req.limit.unwrap_or(20)).await {
                Ok(listens) => Response::ListenHistory { ok: true, listens },
                Err(error) => map_core_error(error),
            }
        }
        "library-scan" => {
            let Some(path) = req.path.filter(|path| !path.trim().is_empty()) else {
                return Response::error(
                    "invalid_request",
                    "library-scan requires a directory path",
                );
            };
            match state.sources.scan_local(std::path::Path::new(&path)).await {
                Ok(indexed) => Response::LibraryScan { ok: true, indexed },
                Err(err) => map_core_error(err),
            }
        }
        "library-list" => match state
            .sources
            .list_local(
                req.query.as_deref(),
                req.offset.unwrap_or(0),
                req.limit.unwrap_or(50).min(100),
            )
            .await
        {
            Ok((tracks, total)) => {
                state.cache_tracks(&tracks);
                Response::LibraryList {
                    ok: true,
                    tracks,
                    total,
                }
            }
            Err(err) => map_core_error(err),
        },
        "lyrics" => Response::Lyrics {
            ok: true,
            lines: state
                .player
                .lyric_lines()
                .into_iter()
                .map(|(time_ms, text)| LyricLine { time_ms, text })
                .collect(),
        },
        other => Response::error("unknown_command", format!("unknown command: {other}")),
    }
}

async fn handle_queue(state: &DaemonState, req: Request) -> Response {
    let mut queue = state.queue.lock().await;
    let result = match req.action.as_deref().unwrap_or("list") {
        "list" => Ok(()),
        "clear" => {
            state.cancel_advance(None);
            queue.clear()
        }
        action @ ("remove" | "move") => {
            let Some(entry_id) = req.entry_id else {
                return Response::error(
                    "invalid_request",
                    format!("queue {action} requires an entry_id"),
                );
            };
            let found = if action == "remove" {
                state.cancel_advance(Some(entry_id));
                queue.remove(entry_id)
            } else {
                let Some(to) = req.to else {
                    return Response::error("invalid_request", "queue move requires a 'to' index");
                };
                queue.move_to(entry_id, to)
            };
            match found {
                Ok(true) => Ok(()),
                Ok(false) => {
                    return Response::error("not_found", format!("no queue entry {entry_id}"))
                }
                Err(err) => Err(err),
            }
        }
        "mode" => {
            if let Some(repeat) = req.repeat {
                queue.repeat = repeat;
            }
            if let Some(shuffle) = req.shuffle {
                queue.shuffle = shuffle;
            }
            Ok(())
        }
        action @ ("add" | "play_next") => {
            let Some(id) = req.track_id.as_deref().and_then(valid_track_id) else {
                return Response::error("invalid_request", INVALID_TRACK_ID);
            };
            queue.add(id, state.cached_track(id).as_ref(), action == "play_next")
        }
        action => {
            return Response::error("invalid_request", format!("unknown queue action: {action}"))
        }
    };
    match result.and_then(|()| queue.list()) {
        Ok(entries) => Response::Queue {
            ok: true,
            entries,
            repeat: queue.repeat,
            shuffle: queue.shuffle,
        },
        Err(err) => database_error(err),
    }
}

pub(crate) async fn tick_queue(state: &DaemonState) -> Option<ApiErrorBody> {
    // Look at the epoch before anything else: the tick only gets a ticket if no playback command
    // has arrived since. The queue lock is what `stop` also holds when it supersedes.
    let seen = *state.play_epoch.borrow();
    let ticket = {
        let queue = state.queue.lock().await;
        if queue.active.is_none() || state.player.now_playing().state != PlaybackState::Stopped {
            return None;
        }
        state.tick_ticket(seen)?
    };
    match advance_queue(state, &ticket, true).await {
        Response::Error { error, .. } if error.code == SUPERSEDED => None,
        Response::Error { error, .. } => {
            let mut queue = state.queue.lock().await;
            if !ticket.cancelled() {
                queue.active = None;
            }
            (error.code != "queue_empty").then_some(error)
        }
        _ => None,
    }
}

/// Starts the next playable queue entry. An entry that fails to play is set aside (until the queue
/// is emptied or one full lap found nothing to play) and the one after it is tried.
async fn advance_queue(state: &DaemonState, ticket: &Ticket, automatic: bool) -> Response {
    let mut skipped = 0;
    let mut last_error = None;
    loop {
        let (entry, repeating) = {
            let mut queue = state.queue.lock().await;
            // Replaced while waiting for the lock: touch nothing, in particular not the record of
            // the advance that replaced this one.
            if ticket.cancelled() {
                return Response::error(SUPERSEDED, "a newer command replaced this play");
            }
            let repeating = automatic && queue.repeat == Repeat::One;
            let entry = if repeating {
                Ok(queue.active.clone())
            } else {
                queue.candidate()
            };
            match entry {
                Ok(Some(entry)) => {
                    // Recorded while the queue lock is still held, so a `queue clear` or
                    // `remove` either ran before the candidate was chosen or sees this advance.
                    // A repeat is tracked too.
                    *state.advancing.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((ticket.epoch, entry.id));
                    (entry, repeating)
                }
                Ok(None) => {
                    queue.failed.clear();
                    return last_error
                        .unwrap_or_else(|| Response::error("queue_empty", "no upcoming tracks"));
                }
                Err(err) => return database_error(err),
            }
        };
        if let Some(track) = &entry.track {
            state.cache_tracks(std::slice::from_ref(track));
        }
        let request = Request {
            cmd: "play".into(),
            track_id: Some(entry.track_id.clone()),
            ..Request::default()
        };
        let played = run_play(state, ticket, request).await;
        finish_advance(&state.advancing, ticket.epoch);
        match played {
            Response::NowPlaying {
                ok: true,
                state: playback,
                title,
                artist,
                album,
                source,
                position_ms,
                duration_ms,
                stream_title,
                lyric_line,
                notice,
            } => {
                if !repeating {
                    let mut queue = state.queue.lock().await;
                    if !ticket.cancelled() {
                        if let Err(err) = queue.started(entry) {
                            state.player.stop();
                            queue.active = None;
                            return database_error(err);
                        }
                    }
                }
                let notice = (skipped > 0).then(|| {
                    let skipped = format!(
                        "skipped {skipped} unplayable queue {}",
                        if skipped == 1 { "entry" } else { "entries" }
                    );
                    notice.map_or(skipped.clone(), |notice| format!("{notice}; {skipped}"))
                });
                return Response::NowPlaying {
                    ok: true,
                    state: playback,
                    title,
                    artist,
                    album,
                    source,
                    position_ms,
                    duration_ms,
                    stream_title,
                    lyric_line,
                    notice,
                };
            }
            failure @ Response::Error { .. } => {
                if repeating || ticket.cancelled() {
                    return failure;
                }
                state.queue.lock().await.failed.insert(entry.id);
                skipped += 1;
                last_error = Some(failure);
            }
            other => return other,
        }
    }
}

pub(crate) const INVALID_TRACK_ID: &str =
    "a track_id like <source>:<id> is required (at most 512 bytes, no control characters)";

/// The trimmed `track_id` when it has the `<source>:<id>` shape and a sane size.
pub(crate) fn valid_track_id(raw: &str) -> Option<&str> {
    let id = raw.trim();
    let (source, rest) = id.split_once(':')?;
    let source_ok = !source.is_empty()
        && source.len() <= 32
        && source.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte)
        });
    (source_ok
        && !rest.is_empty()
        && id.len() <= 512
        && !id.chars().any(riff_core::text::is_unsafe_char))
    .then_some(id)
}

pub(crate) fn database_error(error: rusqlite::Error) -> Response {
    Response::error(
        "database_error",
        format!("SQLite playback state operation failed: {error}"),
    )
}

/// Marks one play (or queue advance) as the newest playback command, so it can be replaced.
pub(crate) struct Ticket {
    epoch: u64,
    current: Arc<tokio::sync::watch::Sender<u64>>,
    in_flight: Option<Arc<AtomicUsize>>,
}

impl Ticket {
    fn cancelled(&self) -> bool {
        *self.current.borrow() != self.epoch
    }

    /// A check the player can run from its worker thread.
    fn canceller(&self) -> Cancel {
        let (current, epoch) = (Arc::clone(&self.current), self.epoch);
        Cancel::new(move || *current.borrow() != epoch)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(in_flight) = &self.in_flight {
            in_flight.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl DaemonState {
    /// Replaces every play that is still opening, and returns the new latest number.
    pub(crate) fn supersede(&self) -> u64 {
        let mut latest = 0;
        self.play_epoch.send_modify(|epoch| {
            *epoch += 1;
            latest = *epoch;
        });
        latest
    }

    /// Replaces the plays still opening, but only if `epoch` is still the latest: a play that
    /// times out must not replace the newer one that came after it.
    pub(crate) fn supersede_if(&self, epoch: u64) {
        self.play_epoch.send_if_modified(|latest| {
            let current = *latest == epoch;
            if current {
                *latest += 1;
            }
            current
        });
    }

    /// Ends the queue advance that is opening `entry` (every advance when `None`).
    fn cancel_advance(&self, entry: Option<i64>) {
        let advancing = *self.advancing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((epoch, id)) = advancing {
            if entry.is_none_or(|entry| entry == id) {
                self.supersede_if(epoch);
            }
        }
    }

    /// A ticket for the queue tick: only if the epoch is still `seen` and no play the client
    /// asked for is in flight. Checking and taking happen in one step under the epoch's lock, so
    /// a client command can never be replaced by a tick that looked before it arrived.
    pub(crate) fn tick_ticket(&self, seen: u64) -> Option<Ticket> {
        let mut epoch = 0;
        let claimed = self.play_epoch.send_if_modified(|latest| {
            let claimed = claim_tick(latest, seen, &self.plays_in_flight);
            epoch = *latest;
            claimed
        });
        claimed.then(|| Ticket {
            epoch,
            current: Arc::clone(&self.play_epoch),
            in_flight: Some(Arc::clone(&self.plays_in_flight)),
        })
    }

    /// A ticket for a play. With `newest` it replaces plays still opening; a resume does not.
    pub(crate) fn ticket(&self, newest: bool) -> Ticket {
        if newest {
            self.plays_in_flight.fetch_add(1, Ordering::SeqCst);
        }
        let epoch = if newest {
            self.supersede()
        } else {
            *self.play_epoch.borrow()
        };
        Ticket {
            epoch,
            current: Arc::clone(&self.play_epoch),
            in_flight: newest.then(|| Arc::clone(&self.plays_in_flight)),
        }
    }
}

/// The step of taking a tick ticket: the epoch must still be what the tick saw and no client
/// play may be in flight; then the tick becomes the newest.
fn claim_tick(epoch: &mut u64, seen: u64, in_flight: &AtomicUsize) -> bool {
    if *epoch != seen {
        return false;
    }
    if in_flight
        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    *epoch += 1;
    true
}

/// Forgets the entry an advance was opening, but only if it is still this advance's: a replaced
/// advance waking up late must not wipe the one that replaced it.
fn finish_advance(advancing: &std::sync::Mutex<Option<(u64, i64)>>, epoch: u64) {
    let mut slot = advancing.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_some_and(|(current, _)| current == epoch) {
        *slot = None;
    }
}

const SUPERSEDED: &str = "superseded";

/// Runs a play without holding any lock while it opens the track. It ends early when a newer
/// playback command replaces it, or after the daemon's play timeout.
async fn run_play(state: &DaemonState, ticket: &Ticket, req: Request) -> Response {
    let mut replaced = state.play_epoch.subscribe();
    let epoch = ticket.epoch;
    tokio::select! {
        done = tokio::time::timeout(state.play_timeout, handle_play(state, req, ticket)) => {
            match done {
                Ok(response) => {
                    if matches!(response, Response::NowPlaying { ok: true, .. }) {
                        state.last_started.fetch_max(epoch, Ordering::SeqCst);
                    }
                    response
                }
                Err(_) => {
                    // The track may still finish opening on its worker thread: make it give up
                    // (unless a newer command already replaced this play).
                    state.supersede_if(epoch);
                    Response::error("network_error", "timed out opening the track")
                }
            }
        }
        _ = replaced.wait_for(|latest| *latest != epoch) => {
            Response::error(SUPERSEDED, "a newer command replaced this play")
        }
    }
}

async fn handle_play(state: &DaemonState, req: Request, ticket: &Ticket) -> Response {
    let has_target = [&req.track_id, &req.query, &req.uri, &req.path]
        .iter()
        .any(|target| target.is_some());
    let response = play_target(state, req, ticket).await;
    if has_target && matches!(response, Response::NowPlaying { ok: true, .. }) {
        if let (Some(client), Some((generation, track))) = (
            state.online_lyrics.get(),
            state.player.lyrics_lookup_target(),
        ) {
            let client = Arc::clone(client);
            let player = Arc::downgrade(&state.player);
            tokio::spawn(async move {
                if let Some(lyrics) = client.lookup(&track).await {
                    if let Some(player) = player.upgrade() {
                        player.install_lyrics(generation, lyrics);
                    }
                }
            });
        }
    }
    response
}

async fn play_target(state: &DaemonState, req: Request, ticket: &Ticket) -> Response {
    let target_count = [
        req.uri.is_some(),
        req.path.is_some(),
        req.track_id.is_some(),
        req.query.is_some(),
    ]
    .into_iter()
    .filter(|&present| present)
    .count();

    if target_count > 1 {
        return Response::error(
            "invalid_request",
            "specify at most one of 'uri', 'path', 'track_id', or 'query'",
        );
    }

    if let Some(track_id) = req.track_id.as_deref() {
        let spec = match state.sources.resolve(track_id).await {
            Ok(spec) => spec,
            Err(err) => return map_core_error(err),
        };
        let cached = state.cached_track(track_id);
        let fallback_meta = cached.as_ref().map(|t| TrackMetadata {
            title: Some(t.title.clone()),
            artist: t.artist.clone(),
            album: t.album.clone(),
        });
        let fallback_duration = cached.and_then(|t| t.duration_ms);
        return play_stream(
            state,
            spec,
            fallback_meta,
            fallback_duration,
            Some(track_id),
            ticket,
        )
        .await;
    }

    if let Some(query) = req.query.as_deref() {
        let hits = match state.sources.search(query, 5, req.source.as_deref()).await {
            Ok(hits) => hits,
            Err(err) => return map_core_error(err),
        };
        state.cache_tracks(&hits);
        let Some(top) = hits.into_iter().next() else {
            return Response::error("not_found", format!("no tracks found for query: {query}"));
        };
        let spec = match state.sources.resolve(&top.id).await {
            Ok(spec) => spec,
            Err(err) => return map_core_error(err),
        };
        let fallback_meta = Some(TrackMetadata {
            title: Some(top.title),
            artist: top.artist,
            album: top.album,
        });
        return play_stream(
            state,
            spec,
            fallback_meta,
            top.duration_ms,
            Some(&top.id),
            ticket,
        )
        .await;
    }

    let local_or_uri = req.uri.or(req.path);
    if let Some(uri) = local_or_uri.as_deref() {
        let resolved = if req.source.as_deref() == Some(YTDLP_LINK_SOURCE) {
            Some(state.sources.resolve_link(uri).await)
        } else {
            state.sources.resolve_webpage(uri).await
        };
        if let Some(resolved) = resolved {
            let spec = match resolved {
                Ok(spec) => spec,
                Err(err) => return map_core_error(err),
            };
            return play_stream(state, spec, None, None, None, ticket).await;
        }
    }

    let player = Arc::clone(&state.player);
    let positions = Arc::clone(&state.podcast_positions);
    let cancelled = ticket.canceller();
    run_blocking_player(move || {
        // The positions lock is not held while the track opens: pause and stop need it too.
        positions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .checkpoint(&player);
        let played = player.play_unless(local_or_uri.as_deref(), &cancelled)?;
        if local_or_uri.is_some() {
            let mut positions = positions.lock().unwrap_or_else(|err| err.into_inner());
            if !cancelled.is_cancelled() {
                positions.active = None;
            }
        }
        Ok(played)
    })
    .await
}

async fn play_stream(
    state: &DaemonState,
    spec: StreamSpec,
    metadata: Option<TrackMetadata>,
    duration_ms: Option<u64>,
    track_id: Option<&str>,
    ticket: &Ticket,
) -> Response {
    let provider = state.sources.get(&spec.source);
    let player = Arc::clone(&state.player);
    let positions = Arc::clone(&state.podcast_positions);
    let episode = track_id
        .filter(|_| spec.source == "podcast")
        .map(|id| id.trim().to_string());
    let cancelled = ticket.canceller();
    let mut response = run_blocking_player(move || {
        // The positions lock is not held while the track opens: pause and stop need it too.
        let offset = {
            let mut positions = positions.lock().unwrap_or_else(|err| err.into_inner());
            positions.checkpoint(&player);
            episode.as_deref().map_or(0, |id| positions.offset(id))
        };
        let played =
            player.play_spec_at_unless(&spec, metadata, duration_ms, offset, &cancelled)?;
        // Only the newest play says which episode is being tracked.
        let mut positions = positions.lock().unwrap_or_else(|err| err.into_inner());
        if !cancelled.is_cancelled() {
            positions.active = episode.filter(|_| player.is_seekable());
        }
        Ok(played)
    })
    .await;
    if let (Response::NowPlaying { notice, .. }, Some(provider)) = (&mut response, provider) {
        *notice = provider.take_first_use_notice().map(str::to_string);
    }
    response
}

async fn handle_search(state: &DaemonState, req: Request) -> Response {
    let Some(query) = req.query.as_deref() else {
        return Response::error("invalid_request", "search requires a 'query' field");
    };
    let limit = req.limit.unwrap_or(20).min(100);
    match state
        .sources
        .search(query, limit, req.source.as_deref())
        .await
    {
        Ok(results) => {
            state.cache_tracks(&results);
            let notices = results
                .iter()
                .filter_map(|track| {
                    state
                        .sources
                        .get(&track.source)?
                        .take_first_use_notice()
                        .map(str::to_string)
                })
                .collect();
            Response::Search {
                ok: true,
                results,
                notices,
            }
        }
        Err(err) => map_core_error(err),
    }
}

async fn handle_seek(state: &DaemonState, req: Request) -> Response {
    let Some(position_ms) = req.position_ms else {
        return Response::error("invalid_request", "seek requires a 'position_ms' field");
    };
    let player = Arc::clone(&state.player);
    let positions = Arc::clone(&state.podcast_positions);
    run_blocking_player(move || {
        let mut positions = positions.lock().unwrap_or_else(|err| err.into_inner());
        let seek = player.seek(position_ms)?;
        positions.checkpoint(&player);
        Ok(seek)
    })
    .await
}

async fn handle_cover_art(state: &DaemonState, req: Request) -> Response {
    let Some(id) = req.track_id.as_deref() else {
        return Response::error("invalid_request", "cover-art requires a track_id");
    };
    match state.sources.cover_art(id).await {
        Ok(art) => Response::CoverArt {
            ok: true,
            content_type: art.content_type,
            data_base64: STANDARD.encode(art.data),
        },
        Err(err) => map_core_error(err),
    }
}

async fn handle_playlists(state: &DaemonState, req: Request) -> Response {
    let Some(source) = req.source.as_deref() else {
        return Response::error("invalid_request", "playlists requires a source");
    };
    match state.sources.playlists(source).await {
        Ok(playlists) => Response::Playlists {
            ok: true,
            playlists,
        },
        Err(err) => map_core_error(err),
    }
}

async fn handle_playlist_tracks(state: &DaemonState, req: Request) -> Response {
    let Some(id) = req.playlist_id.as_deref() else {
        return Response::error("invalid_request", "playlist requires a playlist_id");
    };
    match state
        .sources
        .playlist_tracks(
            id,
            req.offset.unwrap_or(0),
            req.limit.unwrap_or(50).min(100),
        )
        .await
    {
        Ok(tracks) => {
            state.cache_tracks(&tracks);
            Response::PlaylistTracks { ok: true, tracks }
        }
        Err(err) => map_core_error(err),
    }
}

async fn run_blocking_player<F>(op: F) -> Response
where
    F: FnOnce() -> Result<NowPlaying, CoreError> + Send + 'static,
{
    match tokio::task::spawn_blocking(op).await {
        Ok(Ok(np)) => Response::from_now_playing(np),
        Ok(Err(err)) => map_core_error(err),
        Err(err) => Response::error("internal", format!("playback worker panic: {err}")),
    }
}

fn map_core_error(err: CoreError) -> Response {
    let code = match &err {
        CoreError::NotFound(_) => "not_found",
        CoreError::InvalidTarget(_) => "invalid_target",
        CoreError::SourceDisabled { .. } => "source_disabled",
        CoreError::SourceAuth { .. } => "source_auth",
        CoreError::UnknownSource(_) => "unknown_source",
        CoreError::Network(_) => "network_error",
        CoreError::Unseekable(_) => "unseekable",
        CoreError::NoTrack => "no_track",
        CoreError::Decode(_) => "decode_error",
        CoreError::Sink(_) => "sink_error",
        CoreError::Io(_) => "io_error",
    };
    // Errors can carry text a remote service wrote: clean it like any other text.
    Response::error(code, riff_core::text::clean_text_max(&err.to_string(), 512))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use riff_core::audio::{NullSink, Player};
    use serde_json::Value;

    use super::handle_line;
    use crate::{build_daemon_state, DaemonState};

    #[tokio::test]
    async fn sources_api_reports_only_compiled_providers() {
        let state = build_daemon_state(true, &Default::default()).unwrap();
        let response: Value =
            serde_json::from_str(&handle_line(&state, r#"{"cmd":"sources"}"#).await).unwrap();
        assert_eq!(response["ok"], true);

        let mut reported: Vec<_> = response["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|source| source["name"].as_str().unwrap())
            .collect();
        reported.sort_unstable();
        let expected: Vec<_> = [
            ("archive", cfg!(feature = "source-archive")),
            ("audius", cfg!(feature = "source-audius")),
            ("bandcamp", cfg!(feature = "source-ytdlp")),
            ("ccmixter", cfg!(feature = "source-ccmixter")),
            ("jamendo", cfg!(feature = "source-jamendo")),
            ("jellyfin", cfg!(feature = "source-jellyfin")),
            ("local", true),
            ("podcast", cfg!(feature = "source-podcast")),
            ("radio", cfg!(feature = "source-radio")),
            ("soundcloud", cfg!(feature = "source-ytdlp")),
            ("subsonic", cfg!(feature = "source-subsonic")),
            ("youtube-music", cfg!(feature = "source-ytdlp")),
            ("ytdlp", cfg!(feature = "source-ytdlp")),
        ]
        .into_iter()
        .filter_map(|(name, compiled)| compiled.then_some(name))
        .collect();
        assert_eq!(reported, expected);
    }

    #[tokio::test]
    async fn unregistered_ytdlp_targets_report_source_disabled() {
        let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
        for request in [
            r#"{"cmd":"play","uri":"https://artist.bandcamp.com/track/song"}"#,
            r#"{"cmd":"play","path":"https://soundcloud.com/artist/song"}"#,
            r#"{"cmd":"play","track_id":"youtube-music:aBcDeFgHi_1"}"#,
            r#"{"cmd":"search","source":"soundcloud","query":"ambient"}"#,
            r#"{"cmd":"play","source":"ytdlp","uri":"https://vimeo.com/123"}"#,
        ] {
            let reply = handle_line(&state, request).await;
            let response: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(response["error"]["code"], "source_disabled", "{request}");
        }
    }

    #[tokio::test]
    async fn roadmap_sources_without_supported_interfaces_report_unavailable() {
        let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
        for request in [
            r#"{"cmd":"search","source":"mixcloud","query":"ambient"}"#,
            r#"{"cmd":"search","source":"fma","query":"ambient"}"#,
            r#"{"cmd":"play","track_id":"musopen:42"}"#,
            r#"{"cmd":"playlist-import","uri":"https://open.spotify.com/playlist/42"}"#,
            r#"{"cmd":"playlist-import","uri":"https://music.apple.com/us/playlist/test/pl.42"}"#,
        ] {
            let response: Value =
                serde_json::from_str(&handle_line(&state, request).await).unwrap();
            assert_eq!(response["error"]["code"], "source_disabled", "{request}");
        }
    }

    #[tokio::test]
    async fn api_handles_edge_cases_without_hardware() {
        let player = Arc::new(Player::new(Arc::new(NullSink::new())));
        let state = DaemonState::from_player(player);

        let paused_while_stopped: Value =
            serde_json::from_str(&handle_line(&state, r#"{"cmd":"pause"}"#).await).unwrap();
        assert_eq!(paused_while_stopped["ok"], true);
        assert_eq!(paused_while_stopped["state"], "stopped");

        let both_targets: Value = serde_json::from_str(
            &handle_line(
                &state,
                r#"{"cmd":"play","uri":"/tmp/a.wav","path":"/tmp/b.wav"}"#,
            )
            .await,
        )
        .unwrap();
        assert_eq!(both_targets["ok"], false);
        assert_eq!(both_targets["error"]["code"], "invalid_request");

        let unknown_source: Value = serde_json::from_str(
            &handle_line(&state, r#"{"cmd":"play","track_id":"bogus:123"}"#).await,
        )
        .unwrap();
        assert_eq!(unknown_source["ok"], false);
        assert_eq!(unknown_source["error"]["code"], "unknown_source");

        let no_track: Value =
            serde_json::from_str(&handle_line(&state, r#"{"cmd":"play"}"#).await).unwrap();
        assert_eq!(no_track["ok"], false);
        assert_eq!(no_track["error"]["code"], "no_track");
    }

    #[tokio::test]
    async fn queue_and_saved_playlists_refuse_malformed_track_ids() {
        let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
        let created: Value = serde_json::from_str(
            &handle_line(
                &state,
                r#"{"cmd":"saved-playlist","action":"create","playlist_id":"mix"}"#,
            )
            .await,
        )
        .unwrap();
        assert_eq!(created["ok"], true);
        let huge = format!("local:{}", "a".repeat(1_000_000));
        for bad in [
            "bogus",
            ":x",
            "radio:",
            "Radio:1",
            "a b:1",
            "radio:line\nbreak",
            "radio:\u{1b}[31mred",
            "local:\u{202e}",
            huge.as_str(),
        ] {
            for request in [
                serde_json::json!({"cmd":"queue","action":"add","track_id":bad}),
                serde_json::json!({"cmd":"queue","action":"play_next","track_id":bad}),
                serde_json::json!({"cmd":"saved-playlist","action":"add","playlist_id":"mix","track_id":bad}),
            ] {
                let reply: Value =
                    serde_json::from_str(&handle_line(&state, &request.to_string()).await).unwrap();
                let shown: String = bad.chars().take(20).collect();
                assert_eq!(reply["error"]["code"], "invalid_request", "{shown:?}");
            }
        }
        let queue: Value =
            serde_json::from_str(&handle_line(&state, r#"{"cmd":"queue"}"#).await).unwrap();
        assert!(queue["entries"].as_array().unwrap().is_empty());
        for good in [
            "local:/music/My Song \u{e9}.mp3",
            "radio:0123-abcd",
            "ccmixter:42",
        ] {
            let reply: Value = serde_json::from_str(
                &handle_line(
                    &state,
                    &serde_json::json!({"cmd":"queue","action":"add","track_id":good}).to_string(),
                )
                .await,
            )
            .unwrap();
            assert_eq!(reply["ok"], true, "{good}");
        }
    }

    #[test]
    fn a_play_that_never_opens_fails_after_the_play_timeout() {
        // The open waits on a silent server: once the play has timed out, the cancel check must
        // end it, so shutting the runtime down (which waits for blocking work) is quick.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(never_opening_play());
        let started = std::time::Instant::now();
        runtime.shutdown_timeout(std::time::Duration::from_secs(10));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "the open outlived its play: {:?}",
            started.elapsed()
        );
    }

    async fn never_opening_play() {
        use std::io::Read;
        use std::time::{Duration, Instant};

        // Accepts the connection and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.read(&mut [0u8; 1024]);
                held.push(stream);
            }
        });
        let player = Player::with_config(
            Arc::new(NullSink::new()),
            Arc::new(riff_core::audio::SystemClock::new()),
            vec![],
            riff_core::audio::HttpSourceConfig {
                allow_addrs: vec![addr],
                ..Default::default()
            },
        );
        let mut state = DaemonState::from_player(Arc::new(player));
        state.play_timeout = Duration::from_millis(400);
        let started = Instant::now();
        let reply: Value = serde_json::from_str(
            &handle_line(
                &state,
                &format!(r#"{{"cmd":"play","uri":"http://{addr}/never"}}"#),
            )
            .await,
        )
        .unwrap();
        assert_eq!(reply["error"]["code"], "network_error", "{reply}");
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(10));
        let paused: Value =
            serde_json::from_str(&handle_line(&state, r#"{"cmd":"pause"}"#).await).unwrap();
        assert_eq!(paused["ok"], true);
    }

    #[tokio::test]
    async fn saved_playlist_names_refuse_bidi_and_zero_width_characters() {
        let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
        for name in ["mix\u{202e}", "mi\u{200b}x", "mix\u{61c}", "mix\u{e0041}"] {
            let request =
                serde_json::json!({"cmd":"saved-playlist","action":"create","playlist_id":name});
            let reply: Value =
                serde_json::from_str(&handle_line(&state, &request.to_string()).await).unwrap();
            assert_eq!(reply["error"]["code"], "invalid_request", "{name:?}");
        }
    }

    #[test]
    fn the_tick_never_takes_a_ticket_from_a_client_play_and_replaces_only_what_is_older() {
        let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
        // A client play is in flight: the tick gets no ticket and replaces nothing.
        let seen = *state.play_epoch.borrow();
        let client = state.ticket(true);
        assert!(state.tick_ticket(seen).is_none());
        assert!(!client.cancelled());
        drop(client);
        // The tick looked before that client command: its epoch is stale, so it gets nothing.
        assert!(state.tick_ticket(seen).is_none());
        // With none in flight and nothing newer, the tick gets the newest ticket, once.
        let seen = *state.play_epoch.borrow();
        let tick = state.tick_ticket(seen).expect("no play in flight");
        assert!(state.tick_ticket(seen).is_none());
        // A client command that arrives later replaces the tick's play.
        let client = state.ticket(true);
        assert!(tick.cancelled());
        assert!(!client.cancelled());
    }

    #[test]
    fn a_timeout_replaces_only_the_play_that_timed_out() {
        let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
        let old = state.ticket(true);
        let newer = state.ticket(true);
        assert!(old.cancelled());
        // The old play times out later: the newer one must survive.
        state.supersede_if(old.epoch);
        assert!(!newer.cancelled());
        state.supersede_if(newer.epoch);
        assert!(newer.cancelled());
    }

    fn one_second_wav() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        let data_len = 8000u32 * 2;
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);
        bytes
    }

    #[test]
    fn claiming_a_tick_ticket_checks_the_epoch_and_the_flight_count_in_one_step() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let in_flight = AtomicUsize::new(0);
        // A client command moved the epoch after the tick looked: nothing is claimed.
        let mut epoch = 5;
        assert!(!super::claim_tick(&mut epoch, 4, &in_flight));
        assert_eq!((epoch, in_flight.load(Ordering::SeqCst)), (5, 0));
        // A client play is in flight: nothing is claimed.
        in_flight.store(1, Ordering::SeqCst);
        assert!(!super::claim_tick(&mut epoch, 5, &in_flight));
        assert_eq!((epoch, in_flight.load(Ordering::SeqCst)), (5, 1));
        // Otherwise the tick becomes the newest and counts as in flight.
        in_flight.store(0, Ordering::SeqCst);
        assert!(super::claim_tick(&mut epoch, 5, &in_flight));
        assert_eq!((epoch, in_flight.load(Ordering::SeqCst)), (6, 1));
    }

    #[test]
    fn a_replaced_advance_waking_late_does_not_wipe_the_one_that_replaced_it() {
        let advancing = std::sync::Mutex::new(Some((2, 7)));
        super::finish_advance(&advancing, 1);
        assert_eq!(*advancing.lock().unwrap(), Some((2, 7)));
        super::finish_advance(&advancing, 2);
        assert_eq!(*advancing.lock().unwrap(), None);
    }

    /// Waits until a play has finished opening and recorded that it started audio, which is the
    /// last thing it does before it waits for the queue lock. The player's state turns
    /// non-Stopped earlier, while the track is still opening, so it is no signal for this.
    async fn play_has_started(state: &DaemonState) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while state.last_started.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the play never started");
    }

    #[tokio::test]
    async fn a_play_that_finishes_after_a_next_took_over_does_not_clear_the_queue_state() {
        use crate::queue::QueueEntry;

        let directory = tempfile::tempdir().unwrap();
        let wav = directory.path().join("a.wav");
        std::fs::write(&wav, one_second_wav()).unwrap();
        let state = Arc::new(DaemonState::from_player(Arc::new(Player::new(Arc::new(
            NullSink::new(),
        )))));
        // Hold the queue lock so the play, once started, waits for it.
        let mut queue = state.queue.lock().await;
        let task = {
            let state = Arc::clone(&state);
            let request = serde_json::json!({"cmd":"play","path":wav}).to_string();
            tokio::spawn(async move { handle_line(&state, &request).await })
        };
        play_has_started(&state).await;
        // A `next` takes over: it supersedes, and its entry becomes the active one.
        let next = state.supersede();
        state
            .last_started
            .store(next, std::sync::atomic::Ordering::SeqCst);
        queue.active = Some(QueueEntry {
            id: 1,
            track_id: "local:/b.wav".into(),
            track: None,
        });
        drop(queue);
        let reply: Value = serde_json::from_str(&task.await.unwrap()).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(state.queue.lock().await.active.is_some());
    }

    #[tokio::test]
    async fn a_pause_after_a_target_play_started_does_not_leave_the_queue_entry_active() {
        use crate::queue::QueueEntry;
        let directory = tempfile::tempdir().unwrap();
        let wav = directory.path().join("a.wav");
        std::fs::write(&wav, one_second_wav()).unwrap();
        let state = Arc::new(DaemonState::from_player(Arc::new(Player::new(Arc::new(
            NullSink::new(),
        )))));
        let mut queue = state.queue.lock().await;
        queue.active = Some(QueueEntry {
            id: 1,
            track_id: "local:/old.wav".into(),
            track: None,
        });
        // The play starts audio and then waits for the queue lock, which is held here.
        let task = {
            let state = Arc::clone(&state);
            let request = serde_json::json!({"cmd":"play","path":wav}).to_string();
            tokio::spawn(async move { handle_line(&state, &request).await })
        };
        play_has_started(&state).await;
        // A pause bumps the epoch before the play looks at the queue.
        state.supersede();
        drop(queue);
        let reply: Value = serde_json::from_str(&task.await.unwrap()).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(state.queue.lock().await.active.is_none());
    }

    #[tokio::test]
    async fn a_replaced_advance_waking_up_on_the_queue_lock_touches_nothing() {
        let state = Arc::new(DaemonState::from_player(Arc::new(Player::new(Arc::new(
            NullSink::new(),
        )))));
        let stale = state.ticket(true);
        let queue = state.queue.lock().await;
        let advance = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let reply = super::advance_queue(&state, &stale, true).await;
                (reply, stale)
            })
        };
        tokio::task::yield_now().await;
        // A newer advance replaces it and records what it is opening.
        let newer = state.ticket(true);
        *state.advancing.lock().unwrap() = Some((newer.epoch, 7));
        drop(queue);
        let (reply, _stale) = advance.await.unwrap();
        assert!(
            matches!(&reply, super::Response::Error { error, .. } if error.code == "superseded")
        );
        assert_eq!(*state.advancing.lock().unwrap(), Some((newer.epoch, 7)));
    }

    #[test]
    fn every_error_message_is_cleaned_and_capped_before_it_reaches_a_client() {
        // A message no source pre-cleaned: escape, bidi override, and far over the cap.
        let rude = format!("\u{1b}[2Jevil\u{202e}{}", "x".repeat(600));
        let super::Response::Error { error, .. } =
            super::map_core_error(riff_core::CoreError::Network(rude))
        else {
            panic!("an error response");
        };
        assert_eq!(error.code, "network_error");
        assert!(
            error.message.starts_with("network error: [2Jevil"),
            "{:?}",
            error.message
        );
        assert!(!error
            .message
            .chars()
            .any(|c| c.is_control() || c == '\u{202e}'));
        assert_eq!(error.message.chars().count(), 512);
    }
}

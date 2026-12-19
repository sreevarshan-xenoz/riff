//! Riff: the control API's commands (`crate::control`), applied to the app.
//!
//! Called from `pump`, which runs in `logic`: with the window in the tray too, where no
//! frame is drawn. Each command goes the way the same thing does from the window (the
//! media keys' play and pause, a song clicked, the queue's own buttons), so the two can't
//! come to differ.

use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::audio::AudioCmd;
use crate::control::{ApiError, Cmd, LyricLine, NowPlaying, QueueEntry, QueueOp, Reply, State, track_ref};
use crate::model::Track;

use super::{Action, App, Repeat};

impl App {
    /// Apply the commands that came over the control API since the last pass, and answer each.
    pub(super) fn pump_control(&mut self) {
        for call in self.control.drain() {
            let reply = self.on_control(&call.cmd);
            call.answer(reply);
        }
    }

    fn on_control(&mut self, cmd: &Cmd<Track>) -> Result<Reply, ApiError> {
        let no_track = || ApiError::new("no_track", "no track is loaded");
        match cmd {
            Cmd::NowPlaying => Ok(Reply::NowPlaying(self.control_now_playing())),
            Cmd::Play(None) => {
                if self.current().is_none() {
                    return Err(no_track());
                }
                // Where a song waiting unloaded (stopped, or last session's) starts from.
                let (before, from) = (self.generation, self.resume_at.unwrap_or_default());
                // Paused, stopped, or not loaded yet: Play, as the player bar's button.
                if !self.playing() && !self.buffering {
                    self.toggle();
                }
                Ok(Reply::NowPlaying(self.control_playing(before, from)))
            }
            Cmd::Play(Some(track)) => {
                // As a song opened from a link: it plays now, and what follows it is what
                // would follow a song clicked in the app.
                let before = self.generation;
                self.play_linked(track.clone());
                if !self.playing_song().is(&track.id) {
                    return Err(ApiError::new("invalid_target", "the app did not start this track (explicit songs may be hidden in Settings)"));
                }
                Ok(Reply::NowPlaying(self.control_playing(before, Duration::ZERO)))
            }
            Cmd::Pause => {
                if self.current().is_none() {
                    return Ok(Reply::State(State::Stopped));
                }
                if self.resume_at.is_some() {
                    // Waiting unloaded already: stopped, or last session's song.
                } else if self.buffering {
                    // The player's own pause doesn't hold back a song still loading.
                    let at = if self.audio.status.started(self.generation) { self.audio.status.position() } else { Duration::ZERO };
                    self.control_hold(at, false);
                } else if self.playing() {
                    self.toggle();
                }
                Ok(Reply::State(if self.control_stopped() { State::Stopped } else { State::Paused }))
            }
            Cmd::Stop => {
                if self.current().is_some() {
                    self.control_hold(Duration::ZERO, true);
                }
                Ok(Reply::NowPlaying(self.control_now_playing()))
            }
            Cmd::Next => {
                let before = self.generation;
                if self.current().is_some() {
                    self.next();
                }
                if self.generation == before {
                    return Err(ApiError::new("queue_empty", "no upcoming tracks"));
                }
                Ok(Reply::NowPlaying(self.control_playing(before, Duration::ZERO)))
            }
            Cmd::Previous => {
                if self.current().is_none() {
                    return Err(no_track());
                }
                let before = self.generation;
                // Back to the song's start when it is more than a few seconds in, as the
                // Previous button; to the start too when there is no song before it.
                self.prev();
                if self.generation != before {
                    return Ok(Reply::NowPlaying(self.control_playing(before, Duration::ZERO)));
                }
                self.seek_to(Duration::ZERO);
                Ok(Reply::NowPlaying(NowPlaying { position_ms: 0, ..self.control_now_playing() }))
            }
            Cmd::Seek(at) => {
                if self.current().is_none() {
                    return Err(no_track());
                }
                if self.playing_id().is_some_and(crate::sources::is_live) {
                    return Err(ApiError::new("unseekable", "a live station can't seek"));
                }
                let now = self.control_now_playing();
                let at = now.duration_ms.map_or(*at, |length| (*at).min(length));
                self.apply(Action::Seek(at as f32 / 1000.0));
                // The player gets there in a moment: the answer says where it is going.
                Ok(Reply::NowPlaying(NowPlaying { position_ms: at, ..now }))
            }
            Cmd::Queue(op) => self.control_queue(op),
            Cmd::Lyrics => Ok(Reply::Lyrics(self.control_lyrics().map(lyric_lines).unwrap_or_default())),
            Cmd::Volume(set) => {
                if let Some(v) = set {
                    self.audio.set_volume(v.clamp(0.0, 1.0));
                }
                Ok(Reply::Volume(self.audio.volume()))
            }
        }
    }

    /// What plays after a command that starts or resumes playback. `before`: the play
    /// (its generation) there was when the command came. A new one has only been asked
    /// for, to start at `from`: until it does, the player still has the last song's position.
    fn control_playing(&self, before: u64, from: Duration) -> NowPlaying {
        let now = self.control_now_playing();
        if self.generation == before {
            return NowPlaying { state: State::Playing, ..now };
        }
        NowPlaying { state: State::Playing, position_ms: from.as_millis() as u64, lyric_line: None, ..now }
    }

    /// Whether `stop` ended the play that is waiting now.
    fn control_stopped(&self) -> bool {
        self.resume_at.is_some() && self.control.stopped == Some(self.generation)
    }

    fn control_state(&self) -> State {
        if self.current().is_none() || self.control_stopped() {
            State::Stopped
        } else if self.playing() || self.buffering {
            // Loading counts as playing: it is what the song is about to do.
            State::Playing
        } else {
            State::Paused
        }
    }

    fn control_now_playing(&self) -> NowPlaying {
        let track = self.playing_track();
        let position = self.resume_at.unwrap_or_else(|| self.audio.status.position());
        let position_ms = position.as_millis() as u64;
        let length = self.audio.status.duration().map(|d| d.as_millis() as u64).or_else(|| track.and_then(|t| t.duration).map(|secs| u64::from(secs) * 1000));
        let listed = track.map(track_ref);
        NowPlaying {
            state: self.control_state(),
            title: listed.as_ref().map(|t| t.title.clone()),
            artist: listed.as_ref().and_then(|t| t.artist.clone()),
            album: listed.as_ref().and_then(|t| t.album.clone()),
            source: listed.as_ref().map(|t| t.source.clone()),
            position_ms,
            duration_ms: length.filter(|_| track.is_some()),
            lyric_line: self.control_lyrics().and_then(|l| lyric_line_at(l, position_ms)),
            notice: None,
            stream_title: self.playing_id().filter(|id| crate::sources::is_live(id)).and_then(|_| crate::sources::live::stream_title()),
        }
    }

    /// The synced lyrics on show for the song playing, as the lyrics view picks them.
    fn control_lyrics(&self) -> Option<&crate::lyrics::Lyrics> {
        let (id, set) = self.lyrics.as_ref()?;
        // Not the song before's, while this one's are on their way.
        if self.playing_id() != Some(id.as_str()) {
            return None;
        }
        let lyrics = set.get(self.lyric_prefs.choose(id, set)?)?;
        (lyrics.sync != crate::lyrics::Sync::None).then_some(lyrics)
    }

    /// Stop the player and leave the current song waiting unloaded at `at`, as last
    /// session's song waits: Play starts it from there. `stopped`: it reads as stopped
    /// rather than paused until something plays.
    fn control_hold(&mut self, at: Duration, stopped: bool) {
        self.note_where_left();
        self.left_from = None;
        self.drop_pending_play();
        self.clear_staged();
        // A new generation, so a stream still on its way for the old one is dropped.
        self.gen_counter += 1;
        self.generation = self.gen_counter;
        self.audio.status.wanted_gen.store(self.generation, Ordering::Relaxed);
        self.audio.send(AudioCmd::Stop);
        self.buffering = false;
        self.seek_drag = None;
        self.audio.status.position_ms.store(at.as_millis() as u64, Ordering::Relaxed);
        self.resume_at = Some(at);
        self.resume_counts = at.is_zero();
        self.control.stopped = stopped.then_some(self.generation);
    }

    /// The queue as the contract has it: the songs to come after the one playing.
    fn control_queue(&mut self, op: &QueueOp<Track>) -> Result<Reply, ApiError> {
        match op {
            QueueOp::List => {}
            QueueOp::Clear => self.apply(Action::QueueClear),
            QueueOp::Mode { repeat, shuffle } => {
                if let Some(repeat) = repeat {
                    self.queue.repeat = match repeat {
                        crate::control::Repeat::Off => Repeat::Off,
                        crate::control::Repeat::One => Repeat::One,
                        crate::control::Repeat::All => Repeat::All,
                    };
                }
                if shuffle.is_some_and(|on| on != self.queue.shuffled()) {
                    self.toggle_shuffle();
                }
            }
            QueueOp::Add { track, next } => {
                if self.explicit_hidden(track) {
                    return Err(ApiError::new("invalid_target", "explicit songs are hidden in Settings"));
                }
                // With nothing loaded the song starts, as Add to queue does in the app.
                self.apply(if *next { Action::PlayNext(track.clone()) } else { Action::Enqueue(track.clone()) });
            }
            QueueOp::Remove(entry_id) => {
                let row = self.control_queue_row(*entry_id)?;
                let before = self.queue.entries.len();
                self.apply(Action::QueueRemove(row));
                if self.queue.entries.len() < before {
                    self.control.ids.removed(row);
                }
            }
            QueueOp::Move { entry_id, to } => {
                let row = self.control_queue_row(*entry_id)?;
                let first = self.queue.index.map_or(0, |playing| playing + 1);
                let last = self.queue.entries.len().saturating_sub(1);
                let target = first.saturating_add(*to).min(last);
                // `move_track` counts the gaps between rows as they are before the move.
                let gap = if target > row { target + 1 } else { target };
                if target != row && self.queue.move_track(row, gap) {
                    self.control.ids.moved(row, target);
                    self.prefetch_next();
                }
            }
        }
        Ok(self.control_queue_reply())
    }

    /// Where in the queue the entry a client names is, if it is still to come.
    fn control_queue_row(&mut self, entry_id: i64) -> Result<usize, ApiError> {
        let ids = self.control.ids.sync(self.queue.entries.iter().map(|e| e.track.id.as_str()));
        let first = self.queue.index.map_or(0, |playing| playing + 1);
        ids.iter().position(|id| *id == entry_id).filter(|row| *row >= first).ok_or_else(|| ApiError::new("not_found", format!("no queue entry {entry_id}")))
    }

    fn control_queue_reply(&mut self) -> Reply {
        let ids = self.control.ids.sync(self.queue.entries.iter().map(|e| e.track.id.as_str()));
        let first = self.queue.index.map_or(0, |playing| playing + 1);
        let entries = self
            .queue
            .entries
            .iter()
            .zip(ids)
            .skip(first)
            .map(|(entry, id)| QueueEntry { id, track_id: track_ref(&entry.track).id, track: Some(track_ref(&entry.track)) })
            .collect();
        let repeat = match self.queue.repeat {
            Repeat::Off => crate::control::Repeat::Off,
            Repeat::One => crate::control::Repeat::One,
            Repeat::All => crate::control::Repeat::All,
        };
        Reply::Queue { entries, repeat, shuffle: self.queue.shuffled() }
    }
}

/// Synced lyrics as the contract lists them: when each line starts and its words, a
/// stretch nobody sings over being a line with none.
fn lyric_lines(lyrics: &crate::lyrics::Lyrics) -> Vec<LyricLine> {
    lyrics.lines.iter().map(|line| LyricLine { time_ms: line.start.max(0) as u64, text: if line.instrumental { String::new() } else { line.text.clone() } }).collect()
}

/// The line being sung at `position_ms`, if one is.
fn lyric_line_at(lyrics: &crate::lyrics::Lyrics, position_ms: u64) -> Option<String> {
    let line = lyrics.lines.iter().rev().find(|line| line.start.max(0) as u64 <= position_ms)?;
    (!line.instrumental && !line.text.trim().is_empty()).then(|| line.text.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lyrics::{Line, Lyrics, Provider, Sync};

    fn line(start: i32, text: &str, instrumental: bool) -> Line {
        Line { start, dur: 1000, text: text.into(), parts: Vec::new(), agent: None, instrumental, translations: Vec::new(), romanization: None, timed_roman: Vec::new() }
    }

    fn lyrics() -> Lyrics {
        Lyrics {
            lines: vec![line(-20, "before the start", false), line(1000, "first", false), line(5000, "", true), line(12000, "second", false)],
            sync: Sync::Line,
            provider: Provider::ALL[0],
            language: None,
            songwriters: Vec::new(),
            unison: None,
        }
    }

    #[test]
    fn lyrics_are_listed_by_start_time_with_gaps_as_empty_lines() {
        let lines = lyric_lines(&lyrics());
        assert_eq!(lines.iter().map(|l| (l.time_ms, l.text.as_str())).collect::<Vec<_>>(), [(0, "before the start"), (1000, "first"), (5000, ""), (12000, "second")]);
    }

    #[test]
    fn the_line_being_sung_is_the_last_one_started_and_a_gap_has_none() {
        let l = lyrics();
        assert_eq!(lyric_line_at(&l, 0).as_deref(), Some("before the start"));
        assert_eq!(lyric_line_at(&l, 1000).as_deref(), Some("first"));
        assert_eq!(lyric_line_at(&l, 4999).as_deref(), Some("first"));
        assert_eq!(lyric_line_at(&l, 6000), None);
        assert_eq!(lyric_line_at(&l, 999_999).as_deref(), Some("second"));
    }
}

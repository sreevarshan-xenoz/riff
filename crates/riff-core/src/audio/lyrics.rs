use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::TaggedFileExt;
use lofty::id3::v2::{Frame, Id3v2Tag, SynchronizedTextFrame, TimestampFormat};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, TagType};
use serde::Deserialize;

use super::NowPlaying;
use crate::CoreError;

const MAX_LYRICS_BYTES: u64 = 512 * 1024;

/// Time-stamped lyric lines in playback order.
#[derive(Debug, Default)]
pub struct Lyrics(Vec<(u64, String)>);

impl Lyrics {
    fn sorted(mut lines: Vec<(u64, String)>) -> Self {
        // Lyrics come from files and the network: no escape sequences or bidi tricks, and a
        // line is capped like any other text shown to a client.
        for (_, text) in &mut lines {
            *text = crate::text::clean_text(text);
        }
        lines.sort_by_key(|line| line.0);
        Self(lines)
    }

    /// Parses LRC timestamps, shared lines, and a signed offset in milliseconds.
    pub fn from_lrc(text: &str) -> Self {
        let text = text.trim_start_matches('\u{feff}');
        let offset = text
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("[offset:")?
                    .strip_suffix(']')?
                    .trim()
                    .parse::<i64>()
                    .ok()
            })
            .unwrap_or(0);
        let mut lines = Vec::new();
        for line in text.lines() {
            let mut content = line.trim();
            let mut times = Vec::new();
            while let Some((mark, rest)) = content
                .strip_prefix('[')
                .and_then(|value| value.split_once(']'))
            {
                let Some(time) = timestamp(mark) else { break };
                times.push(time.saturating_add_signed(offset));
                content = rest;
            }
            lines.extend(
                times
                    .into_iter()
                    .map(|time| (time, content.trim().to_string())),
            );
        }
        Self::sorted(lines)
    }

    /// Returns the active line at a playback position.
    pub fn line_at(&self, position_ms: u64) -> Option<&str> {
        let end = self.0.partition_point(|(time, _)| *time <= position_ms);
        self.0
            .get(end.checked_sub(1)?)
            .map(|(_, line)| line.as_str())
            .filter(|line| !line.is_empty())
    }

    /// Returns every `(time_ms, text)` line in playback order.
    pub fn lines(&self) -> &[(u64, String)] {
        &self.0
    }

    /// Reports whether any valid timestamps are available.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn timestamp(mark: &str) -> Option<u64> {
    let (minutes, clock) = mark.split_once(':')?;
    let (seconds, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    if !minutes.bytes().all(|value| value.is_ascii_digit())
        || !seconds.bytes().all(|value| value.is_ascii_digit())
        || fraction.len() > 3
        || !fraction.bytes().all(|value| value.is_ascii_digit())
    {
        return None;
    }
    let minutes: u64 = minutes.parse().ok()?;
    let seconds: u64 = seconds.parse().ok()?;
    if seconds >= 60 {
        return None;
    }
    let fraction = fraction.parse::<u64>().unwrap_or(0) * 10_u64.pow(3 - fraction.len() as u32);
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds * 1_000 + fraction)
}

pub(super) fn local_lyrics(path: &Path) -> Lyrics {
    let sidecar = path.with_extension("lrc");
    if sidecar
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_LYRICS_BYTES)
    {
        if let Ok(file) = File::open(sidecar) {
            let mut text = String::new();
            if file
                .take(MAX_LYRICS_BYTES + 1)
                .read_to_string(&mut text)
                .is_ok()
                && text.len() as u64 <= MAX_LYRICS_BYTES
            {
                let lyrics = Lyrics::from_lrc(&text);
                if !lyrics.is_empty() {
                    return lyrics;
                }
            }
        }
    }
    embedded_lyrics(path).unwrap_or_default()
}

fn embedded_lyrics(path: &Path) -> Option<Lyrics> {
    let file = Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .read()
        .ok()?;
    if let Some(tag) = file.tag(TagType::Id3v2) {
        let tag = Id3v2Tag::from(tag.clone());
        for frame in tag {
            if let Frame::Binary(binary) = frame {
                if binary.id().as_str() == "SYLT" {
                    if let Ok(sync) = SynchronizedTextFrame::parse(
                        &binary.data,
                        ParsingMode::Relaxed,
                        binary.flags(),
                    ) {
                        if sync.timestamp_format == TimestampFormat::MS && !sync.content.is_empty()
                        {
                            return Some(Lyrics::sorted(
                                sync.content
                                    .into_iter()
                                    .map(|(time, line)| (u64::from(time), line))
                                    .collect(),
                            ));
                        }
                    }
                }
            }
        }
    }
    let lyrics = file
        .tags()
        .iter()
        .flat_map(|tag| {
            [
                tag.get_string(ItemKey::Lyrics),
                tag.get_string(ItemKey::UnsyncLyrics),
            ]
        })
        .flatten()
        .map(Lyrics::from_lrc)
        .find(|lyrics| !lyrics.is_empty());
    lyrics
}

/// Optional client for synchronized lyrics from LRCLIB.
pub struct LyricsClient {
    client: reqwest::Client,
    endpoint: url::Url,
}

impl LyricsClient {
    /// Opens a client using the configured LRCLIB API base URL.
    pub fn new(base: &str) -> Result<Self, CoreError> {
        let mut endpoint = url::Url::parse(base)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| CoreError::InvalidTarget("invalid LRCLIB URL".into()))?;
        endpoint
            .path_segments_mut()
            .map_err(|_| CoreError::InvalidTarget("invalid LRCLIB URL".into()))?
            .pop_if_empty()
            .extend(["api", "get"]);
        Ok(Self {
            client: crate::source::build_http_client(Duration::from_secs(5))?,
            endpoint,
        })
    }

    /// Looks up synchronized lyrics by title, artist, and optional album and duration.
    pub async fn lookup(&self, track: &NowPlaying) -> Option<Lyrics> {
        let mut query = vec![
            ("track_name", track.title.clone()?),
            ("artist_name", track.artist.clone()?),
        ];
        if let Some(album) = &track.album {
            query.push(("album_name", album.clone()));
        }
        if let Some(duration) = track.duration_ms {
            query.push(("duration", (duration as f64 / 1_000.0).to_string()));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reply {
            synced_lyrics: Option<String>,
        }
        let response = self
            .client
            .get(self.endpoint.clone())
            .query(&query)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let reply: Reply = crate::source::read_json(response, MAX_LYRICS_BYTES as usize * 2)
            .await
            .ok()?;
        let lyrics = Lyrics::from_lrc(&reply.synced_lyrics?);
        (!lyrics.is_empty()).then_some(lyrics)
    }
}

#[cfg(test)]
mod cleaning_tests {
    use super::Lyrics;

    #[test]
    fn lyric_lines_lose_escape_and_bidi_characters_and_are_capped() {
        let long = "w".repeat(1000);
        let text = format!("[00:01.00]\u{1b}[31mred\u{202e}\u{61c}\n[00:02.00]{long}\n");
        let lyrics = Lyrics::from_lrc(&text);
        assert_eq!(lyrics.lines()[0].1, "[31mred");
        assert_eq!(lyrics.lines()[1].1.chars().count(), 256);
    }
}

//! Riff: how songs from the other sources (`sources`) reach the player, and what the
//! requests that only YouTube Music can answer get for them. A child of `backend`, which
//! follows upstream, to reach what it keeps private.

use std::sync::Arc;
use std::time::Duration;

use super::{Backend, Found, Req, ResolvedStream, Resp, Source, stream};
use crate::sources::{self, play::Plan};

const UA: &str = "Riff";
/// The most a file fetched whole may be: it's held in memory.
const WHOLE_MAX: u64 = 512 * 1024 * 1024;
const WHOLE_STALL: Duration = Duration::from_secs(30);

impl Backend {
    /// Where a song from another source plays from.
    pub(super) async fn find_external(&self, id: &str) -> anyhow::Result<Found> {
        let plan = self.external_plan(id).await?;
        match plan {
            Plan::Live { url, headers } => {
                log::info!("stream {id}: a live station");
                let station = sources::live::Station { url, headers, client: self.http(), runtime: tokio::runtime::Handle::current() };
                Ok(Found::Saved(sources::live::shared(station)))
            }
            Plan::File { path, duration_ms } => {
                log::info!("stream {id}: a file on this computer");
                let data = tokio::task::spawn_blocking(move || read_file(&path)).await??;
                Ok(Found::Saved(stream::Shared::whole(data, duration_ms)))
            }
            Plan::Http { url, duration_ms } => match self.external_ranges(&url, duration_ms).await {
                Ok(s) => Ok(Found::Url(Source::External, s)),
                // A server that sends whole files only: it's fetched whole, and then seeks too.
                Err(e) => {
                    log::info!("stream {id}: no ranges ({e:#}); fetching it whole");
                    let data = self.fetch_whole(&url).await?;
                    Ok(Found::Saved(stream::Shared::whole(data, duration_ms)))
                }
            },
        }
    }

    /// The stream of a song from another source again, for the download that needs a fresh
    /// address: only one that is a file by range.
    pub(super) async fn external_media(&self, id: &str) -> anyhow::Result<ResolvedStream> {
        match self.external_plan(id).await? {
            Plan::Http { url, duration_ms } => self.external_ranges(&url, duration_ms).await,
            _ => anyhow::bail!("this song isn't a file fetched by range"),
        }
    }

    async fn external_plan(&self, id: &str) -> anyhow::Result<Plan> {
        let hub = sources::hub().ok_or_else(|| anyhow::anyhow!("the other sources aren't available"))?;
        let spec = hub.resolve(id).await?;
        Ok(sources::play::plan(&spec)?)
    }

    async fn external_ranges(&self, url: &str, duration_ms: u64) -> anyhow::Result<ResolvedStream> {
        let (url, size) = stream::probe_feed(&self.http(), url, UA).await?;
        anyhow::ensure!(size > 0, "the file is empty");
        Ok(ResolvedStream { media: stream::Media::Feed(url), starts: None, size, duration_ms, user_agent: UA.to_owned(), loudness_db: None, opus: false })
    }

    async fn fetch_whole(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let mut response = tokio::time::timeout(WHOLE_STALL, self.http().get(url).header("User-Agent", UA).send())
            .await
            .map_err(|_| anyhow::anyhow!("the server didn't answer"))?
            .and_then(reqwest::Response::error_for_status)
            .map_err(reqwest::Error::without_url)?;
        anyhow::ensure!(response.content_length().is_none_or(|n| n <= WHOLE_MAX), "the file is too big to hold");
        let mut data = Vec::with_capacity(response.content_length().unwrap_or(0).min(WHOLE_MAX) as usize);
        while let Some(chunk) = tokio::time::timeout(WHOLE_STALL, response.chunk()).await.map_err(|_| anyhow::anyhow!("the server stopped sending"))?.map_err(reqwest::Error::without_url)? {
            data.extend_from_slice(&chunk);
            anyhow::ensure!(data.len() as u64 <= WHOLE_MAX, "the file is too big to hold");
        }
        anyhow::ensure!(!data.is_empty(), "the file is empty");
        Ok(data)
    }
}

fn read_file(path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    let size = std::fs::metadata(path)?.len();
    anyhow::ensure!(size <= WHOLE_MAX, "the file is too big to hold");
    Ok(std::fs::read(path)?)
}

/// What a request about a song from another source is answered without asking YouTube
/// Music, which has never heard of it. `None`: it isn't about one, or it's one to carry out.
/// `Some(Err(..))`: it can't be done for a song from here.
pub(super) fn early(req: &Req) -> Option<anyhow::Result<Option<Resp>>> {
    let ext = |id: &str| sources::is_external(id);
    let nothing = |what: &str| Some(Err(anyhow::anyhow!("{what} is for YouTube Music songs")));
    Some(Ok(Some(match req {
        Req::Segments { video_id } if ext(video_id) => Resp::Segments { video_id: video_id.clone(), segments: Vec::new() },
        Req::SongRating { video_id, round } if ext(video_id) => Resp::SongRating { video_id: video_id.clone(), round: *round, rating: None },
        Req::Comments { video_id } if ext(video_id) => Resp::CommentsPage { token: format!("video:{video_id}"), page: Some(serde_json::json!({ "commentsOff": true })) },
        Req::Related { video_id, generation, epoch } if ext(video_id) => Resp::Related { generation: *generation, epoch: *epoch, shelves: Some(Vec::new()) },
        Req::Canvas(t) if ext(&t.id) => Resp::Canvas { video_id: t.id.clone(), clip: None },
        Req::MusicVideo(t) if ext(&t.id) => Resp::MusicVideo { song: t.id.clone(), video: None },
        Req::VideoStream { video_id, max_height } if ext(video_id) => Resp::VideoStream { video_id: video_id.clone(), max_height: *max_height, stream: None },
        Req::Credits(t) if ext(&t.id) => Resp::Credits { video_id: t.id.clone(), credits: None },
        Req::Radio { seed, ask, .. } if ext(seed) => Resp::RadioFailed { ask: *ask },
        // Shown as done already: told apart, so it comes back as it was.
        Req::Like { video_id, like } if ext(video_id) => Resp::LikedMany { video_ids: Vec::new(), failed: vec![video_id.clone()], like: *like, others: Vec::new() },
        Req::LikeMany { video_ids, like, .. } if !video_ids.is_empty() && video_ids.iter().all(|id| ext(id)) => Resp::LikedMany { video_ids: Vec::new(), failed: video_ids.clone(), like: *like, others: Vec::new() },
        Req::Dislike { video_id, skip_generation } if ext(video_id) => Resp::Disliked { video_id: video_id.clone(), skip_generation: *skip_generation, ok: false },
        Req::RemoveRating { video_id, was_disliked } if ext(video_id) => Resp::RatingRemoved { video_id: video_id.clone(), was_disliked: *was_disliked, ok: false },
        Req::PlaylistsWith(id) if ext(id) => Resp::PlaylistsWith { video_id: id.clone(), ids: None },
        // A song from a music folder stays on this computer: its title, artist and file path
        // are asked of no lyrics service, so it has none.
        Req::Lyrics(t) if sources::source_of(&t.id) == Some(sources::LOCAL) => Resp::Lyrics { video_id: t.id.clone(), lyrics: crate::lyrics::LyricsSet::default() },
        Req::Download { track, .. } if ext(&track.id) => return nothing("Downloading"),
        Req::AddToPlaylist { tracks, .. } if tracks.iter().any(|t| ext(&t.id)) => return nothing("A YouTube Music playlist"),
        Req::CreatePlaylist { video_ids, .. } if video_ids.iter().any(|id| ext(id)) => return nothing("A YouTube Music playlist"),
        _ => return None,
    })))
}


/// refresher only through `resolve_from`.
#[allow(dead_code)]
fn _assert_send(_: Arc<stream::Shared>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Track;

    fn song(id: &str) -> Req {
        Req::Lyrics(Track { id: id.into(), title: "Song".into(), ..Default::default() })
    }

    /// `early` takes only the request, so an answer from it is made without any network.
    #[test]
    fn a_music_folder_song_has_no_lyrics_lookup() {
        let Some(Ok(Some(Resp::Lyrics { video_id, lyrics }))) = early(&song("local:file:///music/a.flac")) else { panic!("a local song's lyrics weren't answered at once") };
        assert_eq!(video_id, "local:file:///music/a.flac");
        assert!(lyrics.sources.is_empty());
    }

    /// The other sources' songs, and YouTube Music's, are still looked up as before.
    #[test]
    fn other_songs_still_have_theirs_looked_up() {
        for id in ["audius:1", "archive:item/file.mp3", "dQw4w9WgXcQ"] {
            assert!(early(&song(id)).is_none(), "{id}");
        }
    }
}

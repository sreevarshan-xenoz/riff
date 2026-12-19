//! The other sources as the control API's catalogs: each is listed by `sources` with its
//! state and reason, searched by `search`, and plays by `play` with its ids.

use std::sync::Arc;
use std::time::Duration;

use super::hub::{Error, Hub, SEARCH_WITHIN};
use super::{ALL, searchable};
use crate::control::{ApiError, BoxFuture, CoverArt, Source, Sources, TrackRef};

const COVER_MAX: usize = 4 * 1024 * 1024;

struct Catalog {
    name: &'static str,
    hub: Arc<Hub>,
}

pub fn api_error(e: Error) -> ApiError {
    ApiError::new(e.code, e.message)
}

/// A song as the control API lists it.
pub fn track_ref(t: &riff_core::source::TrackRef) -> TrackRef {
    TrackRef { id: t.id.clone(), title: t.title.clone(), artist: t.artist.clone(), album: t.album.clone(), duration_ms: t.duration_ms, source: t.source.clone() }
}

/// Make each of the other sources one of `sources`.
pub fn register(sources: &Sources, hub: &Arc<Hub>) {
    for name in ALL {
        sources.register(Arc::new(Catalog { name, hub: hub.clone() }));
    }
}

impl Source for Catalog {
    fn name(&self) -> &str {
        self.name
    }

    fn status(&self) -> Result<(), String> {
        self.hub.why_not(self.name).map_or(Ok(()), |why| Err(why.english()))
    }

    fn search<'a>(&'a self, query: &'a str, limit: usize) -> BoxFuture<'a, Result<Vec<TrackRef>, ApiError>> {
        Box::pin(async move {
            // Bandcamp and the other sites are opened from a link: nothing to search.
            if !searchable(self.name) {
                return Ok(Vec::new());
            }
            let found = self.hub.search(self.name, query, limit).await.map_err(api_error)?;
            Ok(found.iter().map(track_ref).collect())
        })
    }

    fn within(&self) -> Option<Duration> {
        Some(SEARCH_WITHIN)
    }

    fn notice(&self) -> Option<String> {
        self.hub.notice(self.name)
    }

    fn cover_art<'a>(&'a self, track_id: &'a str) -> BoxFuture<'a, Result<CoverArt, ApiError>> {
        Box::pin(async move {
            let art = self.hub.cover_art(track_id).await.map_err(api_error)?;
            if art.data.len() > COVER_MAX {
                return Err(ApiError::new("not_found", "no cover art for this track"));
            }
            Ok(CoverArt { content_type: art.content_type, data: art.data })
        })
    }
}

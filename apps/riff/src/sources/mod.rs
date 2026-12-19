//! Riff: music from sources other than YouTube Music. The catalogs are the repository's
//! `riff-core` crate (the same ones the old daemon served); this is the app's side of them:
//! which are ready, their settings, searching them at once, and turning what they resolve
//! into something the player plays (`play`, `live`).
//!
//! YouTube Music stays the app's own, in `backend`. A song from here has an id with its
//! source in front (`audius:123`), which no YouTube video id can have, so the two are told
//! apart by [`is_external`] and nothing in YouTube's code needs to know more.
//!
//! The control API (`catalog`) and the window (`ui/sources.rs`) both go through [`Hub`].

mod catalog;
pub mod hub;
pub mod live;
pub mod play;
mod settings;

use std::sync::{Arc, OnceLock};

pub use catalog::{api_error, register};
pub use hub::{Hub, Scan, SecretsEdit, ShelfState, Why};
pub use settings::{Settings, Vault};

use crate::model::{Link, Track};

pub const LOCAL: &str = "local";
pub const SUBSONIC: &str = "subsonic";
pub const JELLYFIN: &str = "jellyfin";
pub const AUDIUS: &str = "audius";
pub const JAMENDO: &str = "jamendo";
pub const ARCHIVE: &str = "archive";
pub const CCMIXTER: &str = "ccmixter";
pub const SOUNDCLOUD: &str = "soundcloud";
pub const PODCAST: &str = "podcast";
pub const RADIO: &str = "radio";
pub const BANDCAMP: &str = "bandcamp";
pub const YTDLP: &str = "ytdlp";

/// The sources, in the order they're listed and searched. The first two kinds are the
/// listener's own (folders, servers); the rest are public catalogs.
pub const ALL: [&str; 12] = [LOCAL, SUBSONIC, JELLYFIN, AUDIUS, JAMENDO, ARCHIVE, CCMIXTER, SOUNDCLOUD, PODCAST, RADIO, BANDCAMP, YTDLP];

/// The longest id taken for one: Archive's carry a folder and a file name, and a page's
/// is its address.
const MAX_ID: usize = 2048;

/// The source an id belongs to (`audius:123`), when it is one of these. A YouTube video id
/// has no colon, so none is ever taken for one.
pub fn source_of(id: &str) -> Option<&'static str> {
    let (prefix, rest) = id.split_once(':')?;
    ALL.iter().find(|name| **name == prefix).filter(|_| !rest.is_empty()).copied()
}

/// Whether `id` is a song from one of these sources rather than from YouTube Music.
pub fn is_external(id: &str) -> bool {
    source_of(id).is_some()
}

/// Whether `id` is a station: a stream with no end, no length and no way back in it.
pub fn is_live(id: &str) -> bool {
    source_of(id) == Some(RADIO)
}

/// An id a client can have made up: it has to be one of these sources', and not one that
/// is long, or has control characters in it, which no catalog gives.
pub fn valid_id(id: &str) -> bool {
    is_external(id) && id.len() <= MAX_ID && !id.chars().any(char::is_control)
}

/// What a source is called in the window.
pub fn label(name: &str) -> &'static str {
    match name {
        LOCAL => crate::tr!("sources-name-local"),
        SUBSONIC => "Subsonic",
        JELLYFIN => "Jellyfin",
        AUDIUS => "Audius",
        JAMENDO => "Jamendo",
        ARCHIVE => "Internet Archive",
        CCMIXTER => "ccMixter",
        SOUNDCLOUD => "SoundCloud",
        PODCAST => crate::tr!("sources-name-podcast"),
        RADIO => crate::tr!("sources-name-radio"),
        BANDCAMP => "Bandcamp",
        YTDLP => crate::tr!("sources-name-links"),
        _ => "",
    }
}

/// Whether a search can ask this source: Bandcamp and the other sites are opened from a
/// link, and have nothing to search.
pub fn searchable(name: &str) -> bool {
    !matches!(name, BANDCAMP | YTDLP)
}

/// A song of the app's from a source's listing: its title, artists and length, and the id
/// that plays it. The sources give no pictures, so it has none.
pub fn track_from(t: &riff_core::source::TrackRef) -> Track {
    Track {
        id: t.id.clone(),
        title: t.title.clone(),
        artists: t.artist.iter().filter(|a| !a.trim().is_empty()).map(|name| Link { name: name.clone(), id: None }).collect(),
        album: t.album.iter().filter(|a| !a.trim().is_empty()).map(|name| Link { name: name.clone(), id: None }).next(),
        duration: t.duration_ms.map(|ms| (ms / 1000).min(u64::from(u32::MAX)) as u32),
        ..Track::default()
    }
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

/// This run's hub, once [`init`] has made it.
pub fn hub() -> Option<Arc<Hub>> {
    HUB.get().cloned()
}

/// Make this run's hub, reading its settings from the app's data folder. Only the first
/// call counts.
pub fn init(backend: &crate::backend::Backend) -> Arc<Hub> {
    HUB.get_or_init(|| {
        let dir = backend.data_dir().to_owned();
        let (spawner, waker) = (backend.clone(), backend.clone());
        Arc::new(Hub::new(dir.clone(), Arc::new(Vault::new(&dir)), hub::app_env(dir), Arc::new(move |f| spawner.spawn(f)), Arc::new(move || waker.wake())))
    })
    .clone()
}

/// The id that plays a page of Bandcamp or SoundCloud: `bandcamp:<address>`.
pub fn link_id(link: &str) -> Option<String> {
    let url = url::Url::parse(link.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let under = |domain: &str| host == domain || host.strip_suffix(domain).is_some_and(|left| left.ends_with('.'));
    let name = if under("bandcamp.com") {
        BANDCAMP
    } else if under("soundcloud.com") || under("snd.sc") {
        SOUNDCLOUD
    } else {
        return None;
    };
    Some(format!("{name}:{url}")).filter(|id| id.len() <= MAX_ID)
}

#[cfg(test)]
mod tests;

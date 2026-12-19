//! Which songs Last.fm, ListenBrainz and Discord are told about, by where the song comes
//! from (Settings › Connections › Share plays by source). Each service's own switch (being
//! connected, or Rich Presence on) still comes first: with it off nothing is sent, whatever
//! is ticked here. Nothing here connects or turns on a service.

use crate::sources;

/// What a song is, for this purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The listener's own music: folders, and their Subsonic or Jellyfin server.
    Local,
    /// YouTube Music, and the public catalogs searched along with it (Audius, the Internet
    /// Archive, SoundCloud, ...).
    Online,
    Radio,
    Podcast,
}

/// The kind of song `id` is.
pub fn kind_of(id: &str) -> Kind {
    match sources::source_of(id) {
        Some(sources::LOCAL | sources::SUBSONIC | sources::JELLYFIN) => Kind::Local,
        Some(sources::RADIO) => Kind::Radio,
        Some(sources::PODCAST) => Kind::Podcast,
        _ => Kind::Online,
    }
}

/// One tick per kind. The start: music on this PC and YouTube Music on; radio and podcasts
/// off, as what someone listens to there says more about them than a song does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub local: bool,
    pub online: bool,
    pub radio: bool,
    pub podcast: bool,
}

impl Default for Report {
    fn default() -> Self {
        Self { local: true, online: true, radio: false, podcast: false }
    }
}

/// The saved keys, in the order they are listed.
const KEYS: [&str; 4] = ["report_local", "report_online", "report_radio", "report_podcast"];

impl Report {
    /// A key the saved settings lack (an older version's) takes its start; one they have is
    /// what the listener chose.
    pub fn load(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let d = Self::default();
        let tick = |key: &str, start: bool| get(key).map_or(start, |v| v == "1");
        Self { local: tick(KEYS[0], d.local), online: tick(KEYS[1], d.online), radio: tick(KEYS[2], d.radio), podcast: tick(KEYS[3], d.podcast) }
    }

    pub fn save(&self, storage: &mut dyn eframe::Storage) {
        for (key, on) in self.pairs() {
            storage.set_string(key, if on { "1" } else { "0" }.to_owned());
        }
    }

    fn pairs(&self) -> [(&'static str, bool); 4] {
        [(KEYS[0], self.local), (KEYS[1], self.online), (KEYS[2], self.radio), (KEYS[3], self.podcast)]
    }

    /// Whether a play of `id` may be reported to a service that is itself `on`.
    pub fn allows(&self, service_on: bool, id: &str) -> bool {
        service_on
            && match kind_of(id) {
                Kind::Local => self.local,
                Kind::Online => self.online,
                Kind::Radio => self.radio,
                Kind::Podcast => self.podcast,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Saved(HashMap<String, String>);

    impl eframe::Storage for Saved {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }

    const LOCAL: &str = "local:file:///music/a.flac";
    const YOUTUBE: &str = "dQw4w9WgXcQ";
    const RADIO: &str = "radio:station-1";
    const PODCAST: &str = "podcast:feed/episode";

    #[test]
    fn ids_are_sorted_by_where_they_come_from() {
        assert_eq!(kind_of(LOCAL), Kind::Local);
        assert_eq!(kind_of("subsonic:42"), Kind::Local);
        assert_eq!(kind_of("jellyfin:42"), Kind::Local);
        assert_eq!(kind_of(YOUTUBE), Kind::Online);
        assert_eq!(kind_of("audius:1"), Kind::Online);
        assert_eq!(kind_of(RADIO), Kind::Radio);
        assert_eq!(kind_of(PODCAST), Kind::Podcast);
    }

    #[test]
    fn by_default_local_and_youtube_music_are_reported_and_radio_and_podcasts_are_not() {
        let r = Report::default();
        assert!(r.allows(true, LOCAL));
        assert!(r.allows(true, YOUTUBE));
        assert!(!r.allows(true, RADIO));
        assert!(!r.allows(true, PODCAST));
    }

    #[test]
    fn a_service_that_is_off_gets_nothing_whatever_is_ticked() {
        let all = Report { local: true, online: true, radio: true, podcast: true };
        for id in [LOCAL, YOUTUBE, RADIO, PODCAST] {
            assert!(!all.allows(false, id), "{id}");
            assert!(all.allows(true, id), "{id}");
        }
    }

    #[test]
    fn each_tick_decides_its_own_kind_only() {
        let only = |r: Report| [LOCAL, YOUTUBE, RADIO, PODCAST].map(|id| r.allows(true, id));
        let none = Report { local: false, online: false, radio: false, podcast: false };
        assert_eq!(only(none), [false; 4]);
        assert_eq!(only(Report { local: true, ..none }), [true, false, false, false]);
        assert_eq!(only(Report { online: true, ..none }), [false, true, false, false]);
        assert_eq!(only(Report { radio: true, ..none }), [false, false, true, false]);
        assert_eq!(only(Report { podcast: true, ..none }), [false, false, false, true]);
    }

    /// Settings saved before the ticks existed hold none of their keys.
    #[test]
    fn settings_saved_without_the_new_keys_load_the_defaults() {
        let old: HashMap<String, String> = HashMap::from([("discord_enabled".to_owned(), "1".to_owned())]);
        assert_eq!(Report::load(&|k| old.get(k).cloned()), Report::default());
    }

    #[test]
    fn a_key_that_was_saved_is_kept_and_the_others_take_their_start() {
        let saved: HashMap<String, String> = HashMap::from([("report_radio".to_owned(), "1".to_owned()), ("report_local".to_owned(), "0".to_owned())]);
        let r = Report::load(&|k| saved.get(k).cloned());
        assert_eq!(r, Report { local: false, online: true, radio: true, podcast: false });
    }

    #[test]
    fn the_ticks_survive_a_save_and_a_load() {
        for bits in 0..16u8 {
            let r = Report { local: bits & 1 != 0, online: bits & 2 != 0, radio: bits & 4 != 0, podcast: bits & 8 != 0 };
            let mut saved = Saved::default();
            r.save(&mut saved);
            assert_eq!(Report::load(&|k| saved.0.get(k).cloned()), r);
        }
    }
}

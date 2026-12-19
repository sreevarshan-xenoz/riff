use std::sync::Arc;

use async_trait::async_trait;
use riff_core::source::{
    PlaylistRef, SourceProvider, SourceRegistry, StreamSpec, TrackLicense, TrackRef,
};
use riff_core::CoreError;

const DIRTY: &str = "\u{1b}[31mred\u{202e}\u{61c}\u{e0041}";

struct Dirty;

#[async_trait]
impl SourceProvider for Dirty {
    fn name(&self) -> &str {
        "dirty"
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        let mut bad = Vec::new();
        for id in [
            "dirty:\u{202e}spoof".to_string(),
            format!("dirty:{}", "x".repeat(600)),
        ] {
            bad.push(TrackRef {
                id,
                title: "bad id".into(),
                artist: None,
                album: None,
                duration_ms: None,
                source: "dirty".into(),
                license: None,
            });
        }
        let mut found = bad;
        found.push(TrackRef {
            id: "dirty:2".into(),
            title: "empty after cleaning".into(),
            artist: Some("\u{202e}\u{200b}".into()),
            album: Some("   ".into()),
            duration_ms: None,
            source: "dirty".into(),
            license: None,
        });
        found.push(TrackRef {
            id: "dirty:1".into(),
            title: format!("  {DIRTY} title"),
            artist: Some(DIRTY.into()),
            album: Some(DIRTY.into()),
            duration_ms: None,
            source: "dirty".into(),
            license: Some(TrackLicense {
                name: format!("{DIRTY}CC-BY"),
                url: "https://example.com/license".into(),
                track_url: format!("https://example.com/t\u{1b}x{DIRTY}"),
            }),
        });
        Ok(found)
    }

    async fn resolve(&self, _track_id: &str) -> Result<StreamSpec, CoreError> {
        Err(CoreError::NotFound("none".into()))
    }

    async fn playlists(&self) -> Result<Vec<PlaylistRef>, CoreError> {
        Ok(vec![
            PlaylistRef {
                id: "dirty:p".into(),
                name: format!("{DIRTY}{}", "x".repeat(1000)),
                track_count: None,
            },
            PlaylistRef {
                id: "dirty:\u{1b}[2J".into(),
                name: "bad id".into(),
                track_count: None,
            },
        ])
    }
}

#[tokio::test]
async fn licence_and_playlist_names_are_cleaned_like_titles() {
    let registry = SourceRegistry::with_providers(vec![Arc::new(Dirty)]);
    let found = registry.search("x", 5, Some("dirty")).await.unwrap();
    // The two results with an unsafe or oversized id are dropped.
    assert_eq!(found.len(), 2, "{found:?}");
    // Text that cleans to nothing is absent, not an empty string.
    let empty = found.iter().find(|track| track.id == "dirty:2").unwrap();
    assert_eq!(
        (empty.artist.as_deref(), empty.album.as_deref()),
        (None, None)
    );
    let found: Vec<_> = found
        .into_iter()
        .filter(|track| track.id == "dirty:1")
        .collect();
    assert_eq!(found[0].title, "[31mred title");
    assert_eq!(found[0].artist.as_deref(), Some("[31mred"));
    let license = found[0].license.as_ref().unwrap();
    assert_eq!(license.name, "[31mredCC-BY");
    assert_eq!(license.track_url, "https://example.com/tx[31mred");
    let playlists = registry.playlists("dirty").await.unwrap();
    assert!(playlists[0].name.starts_with("[31mredxxx"));
    assert_eq!(playlists[0].name.chars().count(), 256);
    assert_eq!(playlists.len(), 1);
}

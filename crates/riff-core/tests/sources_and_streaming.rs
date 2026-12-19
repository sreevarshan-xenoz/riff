use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{HttpSourceConfig, NullSink, PlaybackState, Player};
use riff_core::source::StreamSpec;
use riff_core::CoreError;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn build_wav_bytes(duration_secs: u32) -> Vec<u8> {
    let sample_rate: u32 = 44_100;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let num_samples = sample_rate * duration_secs;
    let data_len = num_samples * (bits_per_sample as u32 / 8) * channels as u32;
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);
    let riff_size = 4 + (8 + 16) + (8 + data_len);

    let mut bytes = Vec::with_capacity((riff_size + 8) as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");

    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&bits_per_sample.to_le_bytes());

    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(bytes.len() + data_len as usize, 0);
    bytes
}

struct RangeWavResponder {
    data: Vec<u8>,
    range_requests: Arc<AtomicUsize>,
}

impl Respond for RangeWavResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let total = self.data.len();
        if let Some(range_hdr) = request.headers.get("range").and_then(|v| v.to_str().ok()) {
            if let Some(spec) = range_hdr.strip_prefix("bytes=") {
                if let Some((start_s, end_s)) = spec.split_once('-') {
                    self.range_requests.fetch_add(1, Ordering::SeqCst);
                    let start: usize = start_s.parse().unwrap_or(0);
                    let end: usize = if end_s.is_empty() {
                        total.saturating_sub(1)
                    } else {
                        end_s.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                    };
                    if start >= total || start > end {
                        return ResponseTemplate::new(416)
                            .insert_header("Content-Range", format!("bytes */{total}"));
                    }
                    return ResponseTemplate::new(206)
                        .insert_header("Accept-Ranges", "bytes")
                        .insert_header("Content-Type", "audio/wav")
                        .insert_header("Content-Range", format!("bytes {start}-{end}/{total}"))
                        .set_body_bytes(self.data[start..=end].to_vec());
                }
            }
        }
        ResponseTemplate::new(200)
            .insert_header("Content-Type", "audio/wav")
            .set_body_bytes(self.data.clone())
    }
}

#[test]
fn http_player_streams_range_wav_advances_position_pauses_and_seeks() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let wav = build_wav_bytes(4);
    let range_count = Arc::new(AtomicUsize::new(0));

    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/track.wav"))
            .respond_with(RangeWavResponder {
                data: wav,
                range_requests: Arc::clone(&range_count),
            })
            .mount(&server)
            .await;
    });

    let http_config = HttpSourceConfig {
        buffer_capacity: 64 * 1024,
        chunk_size: 16 * 1024,
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        allow_addrs: vec![*server.address()],
        ..HttpSourceConfig::default()
    };
    let player = Player::with_config(
        Arc::new(NullSink::new()),
        Arc::new(riff_core::audio::SystemClock::new()),
        vec![],
        http_config,
    );

    let spec = StreamSpec {
        source: "audius".to_string(),
        url: format!("{}/track.wav", server.uri()),
        headers: BTreeMap::new(),
        server_auth: None,
        expiry: None,
        content_type: Some("audio/wav".to_string()),
        metadata: Some(riff_core::audio::TrackMetadata {
            title: Some("Streamed Fixture".to_string()),
            artist: Some("Mock Artist".to_string()),
            album: None,
        }),
        duration_ms: None,
    };

    let started = player.play_spec(&spec, None, None).unwrap();
    assert_eq!(started.state, PlaybackState::Playing);
    assert_eq!(started.source.as_deref(), Some("audius"));
    assert_eq!(started.title.as_deref(), Some("Streamed Fixture"));
    assert_eq!(started.duration_ms, Some(4000));
    assert!(player.is_seekable());

    std::thread::sleep(Duration::from_millis(80));
    let pos_before = player.now_playing().position_ms;
    assert!(pos_before > 0, "expected position_ms to advance");

    let seeked = player.seek(2000).unwrap();
    assert_eq!(seeked.state, PlaybackState::Playing);
    assert!(seeked.position_ms >= 1950);

    std::thread::sleep(Duration::from_millis(60));
    let pos_after_seek = player.now_playing().position_ms;
    assert!(pos_after_seek > seeked.position_ms);

    assert_eq!(player.pause(), PlaybackState::Paused);
    let paused_pos = player.now_playing().position_ms;
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(player.now_playing().position_ms, paused_pos);

    assert!(range_count.load(Ordering::SeqCst) >= 2);
}

#[test]
fn http_player_degrades_cleanly_without_range_support() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let wav = build_wav_bytes(3);

    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/no-range.wav"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "audio/wav")
                    .set_body_bytes(wav),
            )
            .mount(&server)
            .await;
    });

    let http_config = HttpSourceConfig {
        buffer_capacity: 64 * 1024,
        chunk_size: 16 * 1024,
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        allow_addrs: vec![*server.address()],
        ..HttpSourceConfig::default()
    };
    let player = Player::with_config(
        Arc::new(NullSink::new()),
        Arc::new(riff_core::audio::SystemClock::new()),
        vec![],
        http_config,
    );

    let spec = StreamSpec {
        source: "archive".to_string(),
        url: format!("{}/no-range.wav", server.uri()),
        headers: BTreeMap::new(),
        server_auth: None,
        expiry: None,
        content_type: Some("audio/wav".to_string()),
        metadata: None,
        duration_ms: None,
    };

    let started = player.play_spec(&spec, None, None).unwrap();
    assert_eq!(started.state, PlaybackState::Playing);
    assert!(!player.is_seekable());

    std::thread::sleep(Duration::from_millis(60));
    let pos1 = player.now_playing().position_ms;
    assert!(pos1 > 0);

    // Seeking degrades cleanly with CoreError::Unseekable while playback keeps running.
    let seek_err = player.seek(1500).unwrap_err();
    assert!(matches!(seek_err, CoreError::Unseekable(_)));

    std::thread::sleep(Duration::from_millis(60));
    let np = player.now_playing();
    assert_eq!(np.state, PlaybackState::Playing);
    assert!(np.position_ms > pos1);
}

#[cfg(feature = "source-audius")]
#[tokio::test]
async fn audius_host_discovery_search_and_resolve() {
    use riff_core::source::{AudiusConfig, AudiusSource, SourceProvider};
    use wiremock::matchers::query_param;

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [server.uri()]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1/tracks/search"))
        .and(query_param("query", "nebula"))
        .and(query_param("app_name", "riff"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {
                    "id": "abc99",
                    "title": "Nebula Drift",
                    "duration": 185,
                    "user": { "name": "Starlight", "handle": "starlight" }
                }
            ]
        })))
        .mount(&server)
        .await;

    let source = AudiusSource::new(AudiusConfig {
        enabled: true,
        base_url: None,
        discovery_url: server.uri(),
        app_name: "riff".to_string(),
    })
    .unwrap()
    .allowing(vec![*server.address()]);

    let hits = source.search("nebula", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "audius:abc99");
    assert_eq!(hits[0].title, "Nebula Drift");
    assert_eq!(hits[0].artist.as_deref(), Some("Starlight"));
    assert_eq!(hits[0].duration_ms, Some(185_000));
    assert_eq!(hits[0].source, "audius");

    let spec = source.resolve("audius:abc99").await.unwrap();
    assert_eq!(spec.source, "audius");
    assert_eq!(
        spec.url,
        format!("{}/v1/tracks/abc99/stream?app_name=riff", server.uri())
    );
}

#[cfg(feature = "source-audius")]
#[tokio::test]
async fn audius_discovery_never_picks_a_node_inside_the_network() {
    use riff_core::source::{AudiusConfig, AudiusSource, SourceProvider};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": ["http://169.254.169.254", "http://100.100.100.200", server.uri()]
        })))
        .mount(&server)
        .await;
    let source = AudiusSource::new(AudiusConfig {
        enabled: true,
        base_url: None,
        discovery_url: server.uri(),
        app_name: "riff".to_string(),
    })
    .unwrap();
    // Every node on offer is internal (the mock server is on loopback): none may be used.
    let error = source.search("x", 5).await.unwrap_err().to_string();
    assert!(error.contains("no valid discovery nodes"), "{error}");
}

#[cfg(feature = "source-jamendo")]
#[tokio::test]
async fn jamendo_requires_client_id_and_makes_no_network_calls_when_missing() {
    use riff_core::source::{JamendoConfig, JamendoSource, SourceProvider};

    let server = MockServer::start().await;

    let disabled = JamendoSource::new(JamendoConfig {
        enabled: true,
        client_id: None,
        base_url: server.uri(),
        audio_format: "mp32".to_string(),
    })
    .unwrap();

    assert!(!disabled.is_enabled());
    assert_eq!(disabled.disabled_reason().as_deref(), Some("no client id"));

    let search_err = disabled.search("jazz", 5).await.unwrap_err();
    assert!(matches!(
        search_err,
        CoreError::SourceDisabled { ref reason, .. } if reason == "no client id"
    ));
    let resolve_err = disabled.resolve("jamendo:123").await.unwrap_err();
    assert!(matches!(
        resolve_err,
        CoreError::SourceDisabled { ref reason, .. } if reason == "no client id"
    ));

    let received = server.received_requests().await.unwrap();
    assert!(
        received.is_empty(),
        "disabled Jamendo must make zero network calls, got {}",
        received.len()
    );

    // Env lookup helper picks up RIFF_JAMENDO_CLIENT_ID cleanly.
    let from_env = JamendoConfig::from_env_lookup(|k| {
        if k == "RIFF_JAMENDO_CLIENT_ID" {
            Some("user-supplied-id".to_string())
        } else {
            None
        }
    });
    assert_eq!(from_env.client_id.as_deref(), Some("user-supplied-id"));
}

#[cfg(feature = "source-archive")]
#[tokio::test]
async fn archive_search_and_metadata_picks_best_playable_audio() {
    use riff_core::source::{ArchiveConfig, ArchiveSource, SourceProvider};
    use wiremock::matchers::query_param;

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .and(query_param("output", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {
                "docs": [
                    {
                        "identifier": "folk-session-01",
                        "title": "Evening Folk Session",
                        "creator": ["Alice", "Bob"]
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    // Include an unsupported `.shn` original and non-audio XML alongside VBR MP3 and 64Kbps MP3.
    Mock::given(method("GET"))
        .and(path("/metadata/folk-session-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {
                "title": "Evening Folk Session",
                "creator": "Alice, Bob",
                "album": "Live 1999"
            },
            "files": [
                { "name": "folk_meta.xml", "source": "metadata", "format": "Metadata" },
                { "name": "track01.shn", "source": "original", "format": "Shorten" },
                { "name": "track01_64kb.mp3", "source": "derivative", "format": "64Kbps MP3", "length": "95" },
                { "name": "track01_vbr.mp3", "source": "derivative", "format": "VBR MP3", "length": "95.5" }
            ]
        })))
        .mount(&server)
        .await;

    let source = ArchiveSource::new(ArchiveConfig {
        enabled: true,
        base_url: server.uri(),
    })
    .unwrap();

    let hits = source.search("folk", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "archive:folk-session-01");
    assert_eq!(hits[0].artist.as_deref(), Some("Alice, Bob"));
    assert_eq!(hits[0].source, "archive");

    let spec = source.resolve("archive:folk-session-01").await.unwrap();
    assert_eq!(
        spec.url,
        format!("{}/download/folk-session-01/track01_vbr.mp3", server.uri())
    );
    assert_eq!(spec.content_type.as_deref(), Some("audio/mpeg"));
    assert_eq!(spec.duration_ms, Some(95_500));
    assert_eq!(
        spec.metadata.as_ref().and_then(|m| m.album.as_deref()),
        Some("Live 1999")
    );
}

#[cfg(all(
    feature = "source-audius",
    feature = "source-jamendo",
    feature = "source-archive"
))]
#[tokio::test]
async fn registry_ranks_across_sources_and_skips_disabled_without_requests() {
    use riff_core::source::{SourceRegistry, SourcesConfig};
    let audius_mock = MockServer::start().await;
    let jamendo_mock = MockServer::start().await;
    let archive_mock = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/v1/tracks/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                { "id": "a1", "title": "Some Dusk Ambient Mix", "duration": 100, "user": { "name": "Artist A" } }
            ]
        })))
        .mount(&audius_mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/v3.0/tracks/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "headers": { "status": "success", "code": 0 },
            "results": [
                { "id": "j1", "name": "Calm Horizon", "duration": 200, "artist_name": "Artist J", "audio": "http://localhost/j1.mp3" }
            ]
        })))
        .mount(&jamendo_mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {
                "docs": [
                    { "identifier": "ar1", "title": "Calm Horizon", "creator": "Archive Band" }
                ]
            }
        })))
        .mount(&archive_mock)
        .await;

    // 1. All enabled: exact match "Calm Horizon" ranks above partial match.
    let mut cfg = SourcesConfig::default();
    #[cfg(feature = "source-ytdlp")]
    {
        cfg.ytdlp.youtube_music_enabled = false;
        cfg.ytdlp.soundcloud_enabled = false;
    }
    cfg.audius.base_url = Some(audius_mock.uri());
    cfg.jamendo.base_url = jamendo_mock.uri();
    cfg.jamendo.client_id = Some("key".to_string());
    cfg.archive.base_url = archive_mock.uri();

    let registry = SourceRegistry::from_config(&cfg).unwrap();
    let results = registry.search("Calm Horizon", 10, None).await.unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].title, "Calm Horizon");
    assert_ne!(results[2].source, "jamendo"); // partial match ranks last
    assert_eq!(results[2].source, "audius");

    // 2. Disable Audius at runtime: assert zero requests hit audius_mock.
    let audius_disabled_mock = MockServer::start().await;
    cfg.audius.enabled = false;
    cfg.audius.base_url = Some(audius_disabled_mock.uri());
    let registry_disabled = SourceRegistry::from_config(&cfg).unwrap();

    let err = registry_disabled
        .search("Calm Horizon", 10, Some("audius"))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::SourceDisabled { .. }));

    let resolve_err = registry_disabled.resolve("audius:a1").await.unwrap_err();
    assert!(matches!(resolve_err, CoreError::SourceDisabled { .. }));

    // Searching all sources skips disabled audius without hitting it.
    let partial = registry_disabled
        .search("Calm Horizon", 10, None)
        .await
        .unwrap();
    assert_eq!(partial.len(), 2);
    assert!(audius_disabled_mock
        .received_requests()
        .await
        .unwrap()
        .is_empty());

    // Unknown source returns UnknownSource without network calls.
    let unknown = registry_disabled
        .search("Calm Horizon", 10, Some("spotify"))
        .await
        .unwrap_err();
    assert!(matches!(unknown, CoreError::UnknownSource(ref s) if s == "spotify"));
}

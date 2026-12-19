#![cfg(all(
    unix,
    feature = "source-audius",
    feature = "source-jamendo",
    feature = "source-archive"
))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{HttpSourceConfig, NullSink, Player, SystemClock};
use riff_core::source::{LocalSource, SourceRegistry, SourcesConfig};
use riff_daemon::ipc::{bind_unix_socket, serve_unix_listener_with_state};
use riff_daemon::DaemonState;
use serde_json::Value;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn build_silent_wav(duration_secs: u32) -> Vec<u8> {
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
    range_hits: Arc<AtomicUsize>,
}

impl Respond for RangeWavResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let total = self.data.len();
        if let Some(range_hdr) = request.headers.get("range").and_then(|v| v.to_str().ok()) {
            if let Some(spec) = range_hdr.strip_prefix("bytes=") {
                if let Some((start_s, end_s)) = spec.split_once('-') {
                    self.range_hits.fetch_add(1, Ordering::SeqCst);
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

async fn send_cmd(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    payload: &str,
) -> Value {
    writer.write_all(payload.as_bytes()).await.unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();

    let mut line = String::new();
    let n = reader.read_line(&mut line).await.unwrap();
    assert!(n > 0, "unexpected EOF from daemon socket");
    serde_json::from_str(&line).expect("daemon returned invalid JSON")
}

#[tokio::test]
async fn milestone_2_sources_search_stream_seek_and_disabled_exit_test() {
    let audius_mock = MockServer::start().await;
    let jamendo_mock = MockServer::start().await;
    let archive_mock = MockServer::start().await;
    let range_stream_mock = MockServer::start().await;
    let non_range_stream_mock = MockServer::start().await;

    let wav_bytes = build_silent_wav(4);
    let range_hits = Arc::new(AtomicUsize::new(0));

    // Range-capable stream host (used by Audius mock).
    Mock::given(method("GET"))
        .and(path("/v1/tracks/au-1/stream"))
        .and(query_param("app_name", "riff"))
        .respond_with(RangeWavResponder {
            data: wav_bytes.clone(),
            range_hits: Arc::clone(&range_hits),
        })
        .mount(&audius_mock)
        .await;

    // Also allow a separate Range stream host if redirected, or direct stream from Audius mock.
    Mock::given(method("GET"))
        .and(path("/v1/tracks/search"))
        .and(query_param("app_name", "riff"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {
                    "id": "au-1",
                    "title": "Midnight Echo",
                    "duration": 4,
                    "user": { "name": "Audius Artist" }
                }
            ]
        })))
        .mount(&audius_mock)
        .await;

    // Jamendo mock.
    Mock::given(method("GET"))
        .and(path("/v3.0/tracks/"))
        .and(query_param("client_id", "test-client-id"))
        .and(query_param("search", "Midnight Echo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "headers": { "status": "success", "code": 0 },
            "results": [
                {
                    "id": "jm-7",
                    "name": "Echoes in Passing",
                    "duration": 4,
                    "artist_name": "Jamendo Artist",
                    "album_name": "Open Skies",
                    "audio": format!("{}/jamendo.wav", range_stream_mock.uri())
                }
            ]
        })))
        .mount(&jamendo_mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/v3.0/tracks/"))
        .and(query_param("client_id", "test-client-id"))
        .and(query_param("id", "jm-7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "headers": { "status": "success", "code": 0 },
            "results": [
                {
                    "id": "jm-7",
                    "name": "Echoes in Passing",
                    "duration": 4,
                    "artist_name": "Jamendo Artist",
                    "album_name": "Open Skies",
                    "audio": format!("{}/jamendo.wav", range_stream_mock.uri())
                }
            ]
        })))
        .mount(&jamendo_mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/jamendo.wav"))
        .respond_with(RangeWavResponder {
            data: wav_bytes.clone(),
            range_hits: Arc::clone(&range_hits),
        })
        .mount(&range_stream_mock)
        .await;

    // Internet Archive mock (resolves to non-Range host to test clean degradation).
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {
                "docs": [
                    {
                        "identifier": "ia-item-1",
                        "title": "Midnight Echoes Archive",
                        "creator": "Archive Ensemble"
                    }
                ]
            }
        })))
        .mount(&archive_mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/metadata/ia-item-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {
                "title": "Midnight Echoes Archive",
                "creator": "Archive Ensemble"
            },
            "files": [
                { "name": "session.wav", "source": "original", "format": "WAVE", "length": "4" }
            ]
        })))
        .mount(&archive_mock)
        .await;

    // Note: Archive download URL points back to archive_mock/download/ia-item-1/session.wav;
    // serve that without Range support (200 OK) to verify clean fallback.
    Mock::given(method("GET"))
        .and(path("/download/ia-item-1/session.wav"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "audio/wav")
                .set_body_bytes(wav_bytes.clone()),
        )
        .mount(&archive_mock)
        .await;
    let local_servers: Vec<_> = [
        &audius_mock,
        &jamendo_mock,
        &archive_mock,
        &range_stream_mock,
        &non_range_stream_mock,
    ]
    .iter()
    .map(|server| *server.address())
    .collect();
    drop(non_range_stream_mock);

    // Phase 1: Jamendo without client_id -> disabled with "no client id" and zero requests.
    let dir = tempdir().unwrap();
    let sock_disabled = dir.path().join("disabled.sock");
    let mut cfg_no_key = SourcesConfig::default();
    #[cfg(feature = "source-ytdlp")]
    {
        cfg_no_key.ytdlp.youtube_music_enabled = false;
        cfg_no_key.ytdlp.soundcloud_enabled = false;
    }
    cfg_no_key.audius.base_url = Some(audius_mock.uri());
    cfg_no_key.jamendo.base_url = jamendo_mock.uri();
    cfg_no_key.jamendo.client_id = None;
    cfg_no_key.archive.base_url = archive_mock.uri();

    let state_no_key = Arc::new(DaemonState::new(
        Arc::new(Player::new(Arc::new(NullSink::new()))),
        Arc::new(SourceRegistry::from_config(&cfg_no_key).unwrap()),
    ));
    let listener1 = bind_unix_socket(&sock_disabled).unwrap();
    let (tx1, rx1) = watch::channel(false);
    let srv1 = tokio::spawn(serve_unix_listener_with_state(
        listener1,
        sock_disabled.clone(),
        state_no_key,
        rx1,
    ));

    let stream1 = UnixStream::connect(&sock_disabled).await.unwrap();
    let (r1, mut w1) = stream1.into_split();
    let mut reader1 = BufReader::new(r1);

    let sources_resp = send_cmd(&mut w1, &mut reader1, r#"{"cmd":"sources"}"#).await;
    assert_eq!(sources_resp["ok"], true);
    let sources = sources_resp["sources"].as_array().unwrap();
    let jamendo_entry = sources.iter().find(|s| s["name"] == "jamendo").unwrap();
    assert_eq!(jamendo_entry["enabled"], false);
    assert_eq!(jamendo_entry["reason"], "no client id");

    let disabled_search = send_cmd(
        &mut w1,
        &mut reader1,
        r#"{"cmd":"search","query":"Midnight Echo","source":"jamendo"}"#,
    )
    .await;
    assert_eq!(disabled_search["ok"], false);
    assert_eq!(disabled_search["error"]["code"], "source_disabled");

    let disabled_play = send_cmd(
        &mut w1,
        &mut reader1,
        r#"{"cmd":"play","track_id":"jamendo:jm-7"}"#,
    )
    .await;
    assert_eq!(disabled_play["ok"], false);
    assert_eq!(disabled_play["error"]["code"], "source_disabled");

    let unknown_play = send_cmd(
        &mut w1,
        &mut reader1,
        r#"{"cmd":"play","track_id":"unknown:42"}"#,
    )
    .await;
    assert_eq!(unknown_play["ok"], false);
    assert_eq!(unknown_play["error"]["code"], "unknown_source");

    assert!(
        jamendo_mock.received_requests().await.unwrap().is_empty(),
        "disabled Jamendo must receive zero HTTP requests"
    );

    drop(w1);
    drop(reader1);
    let _ = tx1.send(true);
    srv1.await.unwrap().unwrap();

    // Phase 2: All three open sources enabled; search, stream, position_ms, and seek.
    let sock_enabled = dir.path().join("enabled.sock");
    let mut cfg = cfg_no_key;
    cfg.jamendo.client_id = Some("test-client-id".to_string());

    let player = Player::with_config(
        Arc::new(NullSink::new()),
        Arc::new(SystemClock::new()),
        vec![Arc::new(LocalSource::new())],
        HttpSourceConfig {
            allow_addrs: local_servers,
            ..HttpSourceConfig::default()
        },
    );
    let state = Arc::new(DaemonState::new(
        Arc::new(player),
        Arc::new(SourceRegistry::from_config(&cfg).unwrap()),
    ));
    let listener2 = bind_unix_socket(&sock_enabled).unwrap();
    let (tx2, rx2) = watch::channel(false);
    let srv2 = tokio::spawn(serve_unix_listener_with_state(
        listener2,
        sock_enabled.clone(),
        state,
        rx2,
    ));

    let stream2 = UnixStream::connect(&sock_enabled).await.unwrap();
    let (r2, mut w2) = stream2.into_split();
    let mut reader2 = BufReader::new(r2);

    // Search across all enabled sources -> ranked and tagged per source.
    let search_resp = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"search","query":"Midnight Echo","limit":10}"#,
    )
    .await;
    assert_eq!(search_resp["ok"], true);
    let hits = search_resp["results"].as_array().unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0]["id"], "audius:au-1");
    assert_eq!(hits[0]["source"], "audius");

    // Play by track_id (Audius -> Range-capable WAV stream through Symphonia -> NullSink).
    let play_audius = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"play","track_id":"audius:au-1"}"#,
    )
    .await;
    assert_eq!(play_audius["ok"], true);
    assert_eq!(play_audius["state"], "playing");
    assert_eq!(play_audius["source"], "audius");
    assert_eq!(play_audius["title"], "Midnight Echo");
    assert_eq!(play_audius["duration_ms"], 4000);

    tokio::time::sleep(Duration::from_millis(80)).await;
    let np1 = send_cmd(&mut w2, &mut reader2, r#"{"cmd":"now-playing"}"#).await;
    let pos1 = np1["position_ms"].as_u64().unwrap();
    assert!(pos1 > 0, "expected position_ms to advance while streaming");

    // Seek works against Range-capable host.
    let seek_ok = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"seek","position_ms":2000}"#,
    )
    .await;
    assert_eq!(seek_ok["ok"], true);
    assert!(seek_ok["position_ms"].as_u64().unwrap() >= 1950);
    assert!(range_hits.load(Ordering::SeqCst) >= 2);

    // Play Jamendo track by track_id.
    let play_jamendo = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"play","track_id":"jamendo:jm-7"}"#,
    )
    .await;
    assert_eq!(play_jamendo["ok"], true);
    assert_eq!(play_jamendo["source"], "jamendo");
    assert_eq!(play_jamendo["title"], "Echoes in Passing");

    // Play Archive track by track_id (non-Range host) -> streams cleanly, seek degrades cleanly.
    let play_archive = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"play","track_id":"archive:ia-item-1"}"#,
    )
    .await;
    assert_eq!(play_archive["ok"], true);
    assert_eq!(play_archive["source"], "archive");

    tokio::time::sleep(Duration::from_millis(60)).await;
    let seek_unseekable = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"seek","position_ms":1500}"#,
    )
    .await;
    assert_eq!(seek_unseekable["ok"], false);
    assert_eq!(seek_unseekable["error"]["code"], "unseekable");

    // Playback continues cleanly after unseekable error.
    let np_archive = send_cmd(&mut w2, &mut reader2, r#"{"cmd":"now-playing"}"#).await;
    assert_eq!(np_archive["state"], "playing");
    assert!(np_archive["position_ms"].as_u64().unwrap() > 0);

    // Play by query picks the highest-ranked match and streams it.
    let play_query = send_cmd(
        &mut w2,
        &mut reader2,
        r#"{"cmd":"play","query":"Midnight Echo"}"#,
    )
    .await;
    assert_eq!(play_query["ok"], true);
    assert_eq!(play_query["state"], "playing");
    assert_eq!(play_query["source"], "audius");

    drop(w2);
    drop(reader2);
    let _ = tx2.send(true);
    srv2.await.unwrap().unwrap();
}

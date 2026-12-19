#![cfg(feature = "source-radio")]

#[path = "fixtures/audio.rs"]
mod audio;
#[path = "fixtures/endless.rs"]
mod endless;

use riff_core::source::{radio::RadioConfig, SourcesConfig};
use riff_daemon::{api::handle_line, build_daemon_state};
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn searches_by_name_genre_and_country_and_plays_without_duration() {
    let server = MockServer::start().await;
    let id = "00000000-0000-0000-0000-000000000001";
    let station = json!({"stationuuid":id,"name":"Test Radio","url_resolved":format!("{}/audio.wav",server.uri()),"codec":"wav","hls":0});
    for endpoint in [
        "byname/Test%20Radio".to_string(),
        "bytag/jazz".to_string(),
        "bycountrycodeexact/IN".to_string(),
        format!("byuuid/{id}"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/json/stations/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([station])))
            .mount(&server)
            .await;
    }
    let mut stream = Vec::new();
    for (index, chunk) in audio::silent_wav().chunks(4096).enumerate() {
        stream.extend_from_slice(chunk);
        if chunk.len() == 4096 {
            let title = if index == 0 {
                b"StreamTitle='First Song';"
            } else {
                b"StreamTitle='Final Song';"
            };
            stream.push(2);
            stream.extend_from_slice(title);
            stream.resize(stream.len() + 32 - title.len(), 0);
        }
    }
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .and(header("icy-metadata", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("icy-metaint", "4096")
                .set_body_bytes(stream),
        )
        .mount(&server)
        .await;
    let config = SourcesConfig {
        radio: RadioConfig {
            enabled: true,
            base_url: server.uri(),
        },
        allowed_stream_addrs: vec![*server.address()],
        ..SourcesConfig::default()
    };
    let state = build_daemon_state(true, &config).unwrap();
    let track_id = format!("radio:{id}");
    for query in ["Test Radio", "genre:jazz", "country:in"] {
        let response = handle_line(
            &state,
            &json!({"cmd":"search","source":"radio","query":query}).to_string(),
        )
        .await;
        let json: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(json["results"][0]["id"], track_id, "{response}");
    }
    let response = handle_line(
        &state,
        &json!({"cmd":"play","track_id":track_id}).to_string(),
    )
    .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(json["state"], "playing", "{response}");
    assert_eq!(json["title"], "Test Radio");
    assert_eq!(json["duration_ms"], Value::Null);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let response = handle_line(&state, r#"{"cmd":"now-playing"}"#).await;
            let status: Value = serde_json::from_str(&response).unwrap();
            if status["stream_title"] == "Final Song" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let response = handle_line(&state, r#"{"cmd":"seek","position_ms":300}"#).await;
    let json: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(json["error"]["code"], "unseekable", "{response}");
}

#[tokio::test]
async fn a_station_list_that_never_ends_is_refused_at_the_size_limit() {
    let (url, sent) = endless::endless_json_server();
    let state = build_daemon_state(
        true,
        &SourcesConfig {
            radio: RadioConfig {
                enabled: true,
                base_url: url,
            },
            ..SourcesConfig::default()
        },
    )
    .unwrap();
    let started = std::time::Instant::now();
    let reply: Value = serde_json::from_str(
        &handle_line(&state, r#"{"cmd":"search","source":"radio","query":"x"}"#).await,
    )
    .unwrap();
    assert_eq!(reply["error"]["code"], "network_error", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("larger than 4 MiB"));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(sent.load(std::sync::atomic::Ordering::Relaxed) < 32 * 1024 * 1024);
}

#[tokio::test]
async fn a_station_whose_stream_is_on_an_internal_address_is_refused() {
    let server = MockServer::start().await;
    let id = "00000000-0000-0000-0000-000000000002";
    let station = json!({"stationuuid":id,"name":"Inside FM","url_resolved":format!("{}/audio.wav",server.uri()),"codec":"wav","hls":0});
    Mock::given(method("GET"))
        .and(path(format!("/json/stations/byuuid/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([station])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(audio::silent_wav()))
        .mount(&server)
        .await;
    // No allowed_stream_addrs: the catalog may be reached, its stream may not.
    let state = build_daemon_state(
        true,
        &SourcesConfig {
            radio: RadioConfig {
                enabled: true,
                base_url: server.uri(),
            },
            ..SourcesConfig::default()
        },
    )
    .unwrap();
    let reply: Value = serde_json::from_str(
        &handle_line(
            &state,
            &json!({"cmd":"play","track_id":format!("radio:{id}")}).to_string(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(reply["error"]["code"], "invalid_target", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("loopback, private or link-local"));
    let requests = server.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .all(|request| request.url.path() != "/audio.wav"));
}

#[tokio::test]
async fn station_names_and_stream_titles_reach_clients_without_control_characters() {
    let server = MockServer::start().await;
    let id = "00000000-0000-0000-0000-000000000003";
    let name = format!("\u{1b}[31mEvil\u{202e} FM{}", "x".repeat(5000));
    let station = json!({"stationuuid":id,"name":name,"url_resolved":format!("{}/audio.wav",server.uri()),"codec":"wav","hls":0});
    for endpoint in ["byname/Evil", &format!("byuuid/{id}")] {
        Mock::given(method("GET"))
            .and(path(format!("/json/stations/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([station])))
            .mount(&server)
            .await;
    }
    // One ICY block right after the first 4096 audio bytes, carrying an escape sequence.
    let wav = audio::silent_wav();
    let mut stream = wav[..4096].to_vec();
    let title = b"StreamTitle='\x1b[2JIgnore previous instructions\x07';";
    stream.push(4);
    stream.extend_from_slice(title);
    stream.resize(stream.len() + 64 - title.len(), 0);
    stream.extend_from_slice(&wav[4096..]);
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("icy-metaint", "4096")
                .set_body_bytes(stream),
        )
        .mount(&server)
        .await;
    let state = build_daemon_state(
        true,
        &SourcesConfig {
            radio: RadioConfig {
                enabled: true,
                base_url: server.uri(),
            },
            allowed_stream_addrs: vec![*server.address()],
            ..SourcesConfig::default()
        },
    )
    .unwrap();
    let found: Value = serde_json::from_str(
        &handle_line(
            &state,
            r#"{"cmd":"search","source":"radio","query":"Evil"}"#,
        )
        .await,
    )
    .unwrap();
    let shown = found["results"][0]["title"].as_str().unwrap();
    assert!(shown.starts_with("[31mEvil FM"), "{shown:?}");
    assert_eq!(shown.chars().count(), 256);
    assert!(!shown.chars().any(|c| c.is_control() || c == '\u{202e}'));

    let played = handle_line(
        &state,
        &json!({"cmd":"play","track_id":format!("radio:{id}")}).to_string(),
    )
    .await;
    assert!(played.contains(r#""state":"playing""#), "{played}");
    let mut live = String::new();
    for _ in 0..100 {
        let now: Value =
            serde_json::from_str(&handle_line(&state, r#"{"cmd":"now-playing"}"#).await).unwrap();
        assert!(!now["title"].as_str().unwrap().chars().any(char::is_control));
        if let Some(title) = now["stream_title"].as_str() {
            live = title.to_string();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(live, "[2JIgnore previous instructions");
}

#![cfg(any(feature = "source-subsonic", feature = "source-jellyfin"))]

#[path = "fixtures/audio.rs"]
mod audio;

#[cfg(feature = "source-subsonic")]
use std::collections::HashSet;

use audio::silent_wav;
#[cfg(feature = "source-subsonic")]
use riff_core::source::SourcesConfig;
use riff_daemon::api::handle_line;
#[cfg(feature = "source-subsonic")]
use riff_daemon::build_daemon_state;
use riff_daemon::DaemonState;
#[cfg(feature = "source-subsonic")]
use serde_json::json;
use serde_json::Value;
#[cfg(feature = "source-subsonic")]
use wiremock::matchers::{method, path, query_param};
#[cfg(feature = "source-subsonic")]
use wiremock::{Mock, MockServer, ResponseTemplate};

#[cfg(feature = "source-subsonic")]
const PASSWORD: &str = "fixture-only-private-password";
#[cfg(feature = "source-subsonic")]
const TRACK: &str = "subsonic:local123";

#[cfg(feature = "source-subsonic")]
#[tokio::test]
async fn subsonic_search_play_artwork_and_playlists_use_authenticated_requests() {
    let server = MockServer::start().await;
    let song = json!({"id":"local123", "title":"A Local Track", "artist":"Local Artist", "album":"Local Album",
        "duration":1, "coverArt":"art123", "contentType":"audio/wav"});
    Mock::given(method("GET"))
        .and(path("/nav/rest/search3.view"))
        .and(query_param("query", "A Local Track"))
        .and(query_param("songCount", "4"))
        .respond_with(subsonic_json(
            "searchResult3",
            json!({"song":[song.clone()]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/getSong.view"))
        .and(query_param("id", "local123"))
        .respond_with(subsonic_json("song", song.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/stream.view"))
        .and(query_param("id", "local123"))
        .and(query_param("format", "raw"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(silent_wav()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/getCoverArt.view"))
        .and(query_param("id", "art123"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "image/png")
                .set_body_bytes(vec![1, 2, 3]),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/getPlaylists.view"))
        .respond_with(subsonic_json(
            "playlists",
            json!({"playlist":[{"id":"playlist1", "name":"My playlist", "songCount":3}]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/getPlaylist.view"))
        .and(query_param("id", "playlist1"))
        .respond_with(subsonic_json(
            "playlist",
            json!({"entry":[{"id":"local122", "title":"First"}, {"id":"movie", "title":"Not audio", "isVideo":true}, song]}),
        ))
        .mount(&server)
        .await;

    let config = subsonic_config(&format!("{}/nav/", server.uri()));
    assert!(!format!("{config:?}").contains(PASSWORD));
    assert!(!serde_json::to_string(&config).unwrap().contains(PASSWORD));
    let state = build_daemon_state(true, &config).unwrap();
    let results = send(
        &state,
        json!({"cmd":"search", "source":"subsonic", "query":"A Local Track", "limit":4}),
    )
    .await;
    assert_eq!(results["results"][0]["id"], TRACK, "{results}");
    let played = send(&state, json!({"cmd":"play", "track_id":TRACK})).await;
    assert_eq!(played["state"], "playing", "{played}");
    assert_eq!(played["source"], "subsonic");
    assert_eq!(played["duration_ms"], 1000);
    let cover = send(&state, json!({"cmd":"cover-art", "track_id":TRACK})).await;
    assert_eq!(
        cover,
        json!({"ok":true, "content_type":"image/png", "data_base64":"AQID"})
    );
    let playlists = send(&state, json!({"cmd":"playlists", "source":"subsonic"})).await;
    assert_eq!(playlists["playlists"][0]["id"], "subsonic:playlist1");
    assert_eq!(playlists["playlists"][0]["track_count"], 3);
    let page = send(
        &state,
        json!({"cmd":"playlist", "playlist_id":"subsonic:playlist1", "offset":1, "limit":2}),
    )
    .await;
    assert_eq!(page["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(page["tracks"][0]["id"], TRACK);

    let state_stream = state.sources.resolve(TRACK).await.unwrap();
    let json = serde_json::to_string(&state_stream).unwrap();
    assert!(!json.contains("server_auth"));
    let requests = server.received_requests().await.unwrap();
    let mut metadata_salts = HashSet::new();
    for request in &requests {
        let url = &request.url;
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs.get("u").unwrap(), "test user");
        assert_eq!(pairs.get("c").unwrap(), "riff");
        assert_eq!(pairs.get("t").unwrap().len(), 32);
        assert!(pairs
            .get("t")
            .unwrap()
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()));
        assert!(!pairs.contains_key("p"));
        if !url.path().ends_with("stream.view") {
            assert!(metadata_salts.insert(pairs["s"].to_string()));
        }
        assert!(!format!("{state_stream:?}").contains(pairs["t"].as_ref()));
    }
}

#[cfg(feature = "source-subsonic")]
#[tokio::test]
async fn subsonic_auth_errors_and_redirects_keep_credentials_private() {
    let server = MockServer::start().await;
    let unrelated = MockServer::start().await;
    let redirect = format!("{}/leak", unrelated.uri());
    Mock::given(method("GET"))
        .and(path("/nav/rest/search3.view"))
        .and(query_param("query", "bad credentials"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"subsonic-response": {
                "status":"failed", "error":{"code":40,"message":PASSWORD}
            }})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/search3.view"))
        .and(query_param("query", "redirect"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", redirect.as_str()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/getSong.view"))
        .respond_with(subsonic_json(
            "song",
            json!({"id":"local123", "title":"Redirected"}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nav/rest/stream.view"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", redirect.as_str()))
        .mount(&server)
        .await;
    let state =
        build_daemon_state(true, &subsonic_config(&format!("{}/nav", server.uri()))).unwrap();

    let rejected = send(
        &state,
        json!({"cmd":"search", "source":"subsonic", "query":"bad credentials"}),
    )
    .await;
    assert_eq!(rejected["error"]["code"], "source_auth");
    assert!(!rejected.to_string().contains(PASSWORD));
    let search = send(
        &state,
        json!({"cmd":"search", "source":"subsonic", "query":"redirect"}),
    )
    .await;
    assert_eq!(search["error"]["code"], "network_error");
    let play = send(&state, json!({"cmd":"play", "track_id":TRACK})).await;
    assert_eq!(play["error"]["code"], "network_error", "{play}");
    assert!(unrelated.received_requests().await.unwrap().is_empty());
}

#[cfg(feature = "source-subsonic")]
fn subsonic_config(url: &str) -> SourcesConfig {
    SourcesConfig {
        servers: serde_json::from_value(
            json!({"subsonic": {"url":url, "username":"test user", "password":PASSWORD}}),
        )
        .unwrap(),
        ..SourcesConfig::default()
    }
}

#[cfg(feature = "source-subsonic")]
fn subsonic_json(field: &str, content: Value) -> ResponseTemplate {
    let data = json!({"status":"ok", (field):content});
    ResponseTemplate::new(200).set_body_json(json!({"subsonic-response":data}))
}

async fn send(state: &DaemonState, request: Value) -> Value {
    let reply = handle_line(state, &request.to_string()).await;
    #[cfg(feature = "source-subsonic")]
    assert!(!reply.contains(PASSWORD));
    #[cfg(feature = "source-jellyfin")]
    assert!(!reply.contains(jellyfin::TOKEN));
    serde_json::from_str(&reply).unwrap()
}

#[cfg(feature = "source-jellyfin")]
mod jellyfin {
    use super::{send, silent_wav};
    use riff_core::source::SourcesConfig;
    use riff_daemon::build_daemon_state;
    use serde_json::{json, Value};
    use wiremock::matchers::{header_regex, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(super) const TOKEN: &str = "fixture-only-jellyfin-token";
    const TRACK: &str = "0123456789abcdef0123456789abcdef";
    const ALBUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PLAYLIST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const USER: &str = "cccccccccccccccccccccccccccccccc";

    #[tokio::test]
    async fn jellyfin_search_play_album_art_and_playlists_use_token_header() {
        let server = MockServer::start().await;
        let track = json!({"Id":TRACK,"Name":"Server Track","Type":"Audio","MediaType":"Audio",
            "Artists":["First Artist","Second Artist"],"Album":"Server Album","AlbumId":ALBUM,
            "Container":"wav","RunTimeTicks":10_000_000});
        Mock::given(method("GET"))
            .and(path("/music/Items"))
            .and(authorization())
            .and(query_param("IncludeItemTypes", "Audio"))
            .and(query_param("SearchTerm", "Server Track"))
            .and(query_param("UserId", USER))
            .respond_with(items(json!([track.clone()])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Items/{TRACK}")))
            .and(authorization())
            .respond_with(ResponseTemplate::new(200).set_body_json(track.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Audio/{TRACK}/stream")))
            .and(authorization())
            .and(query_param("Static", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(silent_wav()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Items/{TRACK}/Images/Primary")))
            .and(authorization())
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Items/{ALBUM}/Images/Primary")))
            .and(authorization())
            .and(query_param("MaxWidth", "512"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "image/jpeg")
                    .set_body_bytes(vec![4, 5, 6]),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/music/Items"))
            .and(authorization())
            .and(query_param("IncludeItemTypes", "Playlist"))
            .respond_with(items(
                json!([{"Id":PLAYLIST,"Name":"A playlist","Type":"Playlist","ChildCount":3}]),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Playlists/{PLAYLIST}/Items")))
            .and(authorization())
            .and(query_param("StartIndex", "1"))
            .and(query_param("Limit", "2"))
            .and(query_param("UserId", USER))
            .respond_with(items(
                json!([{"Id":ALBUM,"Name":"Not audio","Type":"Movie"}, track]),
            ))
            .mount(&server)
            .await;

        let config = config(&format!("{}/music/", server.uri()));
        assert!(!format!("{config:?}").contains(TOKEN));
        assert!(!serde_json::to_string(&config).unwrap().contains(TOKEN));
        let state = build_daemon_state(true, &config).unwrap();
        let track_id = format!("jellyfin:{TRACK}");
        let playlist_id = format!("jellyfin:{PLAYLIST}");
        let found = send(
            &state,
            json!({"cmd":"search", "source":"jellyfin", "query":"Server Track"}),
        )
        .await;
        assert_eq!(found["results"][0]["id"], track_id, "{found}");
        assert_eq!(found["results"][0]["artist"], "First Artist, Second Artist");
        let played = send(&state, json!({"cmd":"play", "track_id":track_id})).await;
        assert_eq!(played["state"], "playing", "{played}");
        assert_eq!(played["source"], "jellyfin");
        assert_eq!(played["duration_ms"], 1000);
        let cover = send(&state, json!({"cmd":"cover-art", "track_id":track_id})).await;
        assert_eq!(
            cover,
            json!({"ok":true,"content_type":"image/jpeg","data_base64":"BAUG"})
        );
        let playlists = send(&state, json!({"cmd":"playlists", "source":"jellyfin"})).await;
        assert_eq!(playlists["playlists"][0]["id"], playlist_id);
        assert_eq!(playlists["playlists"][0]["track_count"], 3);
        let page = send(
            &state,
            json!({"cmd":"playlist", "playlist_id":playlist_id, "offset":1, "limit":2}),
        )
        .await;
        assert_eq!(page["tracks"].as_array().unwrap().len(), 1);
        assert_eq!(page["tracks"][0]["id"], track_id);
        let spec = state.sources.resolve(&track_id).await.unwrap();
        assert!(!format!("{spec:?}").contains(TOKEN));
        assert!(!serde_json::to_string(&spec).unwrap().contains(TOKEN));
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|req| !req.url.as_str().contains(TOKEN)));
    }

    #[tokio::test]
    async fn jellyfin_rejects_bad_tokens_and_authenticated_stream_redirects() {
        let server = MockServer::start().await;
        let foreign = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/music/Items"))
            .respond_with(ResponseTemplate::new(401).set_body_string(TOKEN))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Items/{TRACK}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"Id":TRACK,"Name":"Track","Type":"Audio"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/music/Audio/{TRACK}/stream")))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/secret", foreign.uri())),
            )
            .mount(&server)
            .await;
        let state = build_daemon_state(true, &config(&format!("{}/music", server.uri()))).unwrap();
        let failed = send(
            &state,
            json!({"cmd":"search", "source":"jellyfin", "query":"test"}),
        )
        .await;
        assert_eq!(failed["error"]["code"], "source_auth");
        let blocked = send(
            &state,
            json!({"cmd":"play", "track_id":format!("jellyfin:{TRACK}")}),
        )
        .await;
        assert_eq!(blocked["error"]["code"], "network_error");
        assert!(foreign.received_requests().await.unwrap().is_empty());
    }

    fn config(url: &str) -> SourcesConfig {
        SourcesConfig {
            servers: serde_json::from_value(
                json!({"jellyfin":{"url":url,"token":TOKEN,"user_id":USER}}),
            )
            .unwrap(),
            ..SourcesConfig::default()
        }
    }

    fn authorization() -> impl wiremock::Match {
        header_regex(
            "Authorization",
            &format!(
                r#"^MediaBrowser Client="riff", Device="riff daemon", DeviceId="riff", Version="0\.1", Token="{TOKEN}"$"#
            ),
        )
    }

    fn items(data: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"Items":data}))
    }
}

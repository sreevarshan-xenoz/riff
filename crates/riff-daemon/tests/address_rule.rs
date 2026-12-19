mod fixtures {
    pub mod audio;
}

use std::time::{Duration, Instant};

use riff_core::source::SourcesConfig;
use riff_daemon::{api::handle_line, build_daemon_state};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn play(state: &riff_daemon::DaemonState, uri: &str) -> Value {
    let request = json!({"cmd":"play","uri":uri}).to_string();
    serde_json::from_str(&handle_line(state, &request).await).unwrap()
}

fn assert_refused(reply: &Value, what: &str) {
    assert_eq!(reply["ok"], false, "{what}: {reply}");
    assert_eq!(reply["error"]["code"], "invalid_target", "{what}: {reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("loopback, private or link-local"),
        "{what}: {reply}"
    );
}

#[tokio::test]
async fn streams_never_follow_a_redirect_or_a_link_to_an_internal_address() {
    // `source` stands in for a public catalog host and is the only address allowed; `internal`
    // is another loopback server that must never be reached.
    let source = MockServer::start().await;
    let internal = MockServer::start().await;
    let wav =
        || ResponseTemplate::new(200).set_body_raw(fixtures::audio::silent_wav(), "audio/wav");
    Mock::given(method("GET"))
        .and(path("/hit.wav"))
        .respond_with(wav())
        .mount(&internal)
        .await;
    Mock::given(method("GET"))
        .and(path("/ok.wav"))
        .respond_with(wav())
        .mount(&source)
        .await;
    let redirects = [
        ("/to-loopback", format!("{}/hit.wav", internal.uri())),
        (
            "/to-name",
            format!("http://localhost:{}/hit.wav", internal.address().port()),
        ),
        (
            "/to-mapped",
            format!(
                "http://[::ffff:127.0.0.1]:{}/hit.wav",
                internal.address().port()
            ),
        ),
        (
            "/to-metadata",
            "http://169.254.169.254/latest/meta-data/".into(),
        ),
        ("/to-private", "http://192.168.1.1/hit.wav".into()),
        ("/to-v6", "http://[fd00::1]/hit.wav".into()),
        ("/to-tailnet", "http://100.100.100.200/hit.wav".into()),
        ("/to-benchmark", "http://198.18.0.1/hit.wav".into()),
        ("/to-multicast", "http://224.0.0.1/hit.wav".into()),
        ("/to-compat", "http://[::127.0.0.1]/hit.wav".into()),
        ("/to-nat64", "http://[64:ff9b::a9fe:a9fe]/hit.wav".into()),
        ("/to-6to4", "http://[2002:7f00:1::]/hit.wav".into()),
        (
            "/to-teredo",
            "http://[2001:0:4136:e378:8000:63bf:3fff:fdd2]/hit.wav".into(),
        ),
        ("/to-decimal", "http://2130706433/hit.wav".into()),
        ("/to-file", "file:///etc/passwd".into()),
    ];
    for (from, to) in &redirects {
        Mock::given(method("GET"))
            .and(path(*from))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", to.as_str()))
            .mount(&source)
            .await;
    }
    let state = build_daemon_state(
        true,
        &SourcesConfig {
            allowed_stream_addrs: vec![*source.address()],
            ..SourcesConfig::default()
        },
    )
    .unwrap();

    let started = Instant::now();
    for (from, to) in &redirects {
        let reply = play(&state, &format!("{}{from}", source.uri())).await;
        if to.starts_with("file:") {
            // reqwest does not follow a redirect to another scheme at all: the 302 is the failure.
            assert_eq!(reply["ok"], false, "{reply}");
            continue;
        }
        assert_refused(&reply, &format!("redirect to {to}"));
    }
    for direct in [
        format!("{}/hit.wav", internal.uri()),
        format!("http://localhost:{}/hit.wav", internal.address().port()),
        "http://[::1]:1/hit.wav".into(),
        "http://10.0.0.5/hit.wav".into(),
        "http://169.254.169.254/latest/meta-data/".into(),
        "http://0.0.0.0/hit.wav".into(),
        "http://100.64.0.1/hit.wav".into(),
        "http://[::ffff:100.64.0.1]/hit.wav".into(),
        "http://0x7f.1/hit.wav".into(),
    ] {
        assert_refused(&play(&state, &direct).await, &direct);
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "refusals must not wait for a connection"
    );
    assert!(
        internal.received_requests().await.unwrap().is_empty(),
        "an internal address was contacted"
    );

    let fine = play(&state, &format!("{}/ok.wav", source.uri())).await;
    assert_eq!(fine["state"], "playing", "{fine}");
}

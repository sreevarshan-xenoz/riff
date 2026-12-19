#![cfg(feature = "source-archive")]

use std::io::{Read, Write};
use std::net::TcpListener;

#[path = "fixtures/endless.rs"]
mod endless;

use riff_core::source::SourcesConfig;
use riff_daemon::{api::handle_line, build_daemon_state};
use serde_json::Value;

#[tokio::test]
async fn a_catalog_answer_that_never_ends_is_refused_at_the_size_limit() {
    let (url, sent) = endless::endless_json_server();
    let mut config = SourcesConfig::default();
    config.archive.enabled = true;
    config.archive.base_url = url;
    let state = build_daemon_state(true, &config).unwrap();
    let started = std::time::Instant::now();
    let reply: Value = serde_json::from_str(
        &handle_line(&state, r#"{"cmd":"search","source":"archive","query":"x"}"#).await,
    )
    .unwrap();
    assert_eq!(reply["error"]["code"], "network_error", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("larger than 4 MiB"));
    assert!(started.elapsed() < std::time::Duration::from_secs(15));
    assert!(sent.load(std::sync::atomic::Ordering::Relaxed) < 32 * 1024 * 1024);
}

/// A server that answers one request with `head` (and `body`), then holds the connection open.
fn raw_server(head: &'static str, body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    });
    url
}

async fn archive_search(url: String) -> (Value, std::time::Duration) {
    let mut config = SourcesConfig::default();
    config.archive.enabled = true;
    config.archive.base_url = url;
    let state = build_daemon_state(true, &config).unwrap();
    let started = std::time::Instant::now();
    let reply: Value = serde_json::from_str(
        &handle_line(&state, r#"{"cmd":"search","source":"archive","query":"x"}"#).await,
    )
    .unwrap();
    (reply, started.elapsed())
}

#[tokio::test]
async fn a_declared_length_over_the_limit_is_refused_without_reading_the_body() {
    let url = raw_server(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 104857600\r\n\r\n",
        b"[1,",
    );
    let (reply, took) = archive_search(url).await;
    assert_eq!(reply["error"]["code"], "network_error", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("larger than 4 MiB"));
    // The server holds the connection for 30 s: refusing at the header means not waiting for it.
    assert!(took < std::time::Duration::from_secs(15), "{took:?}");
}

#[tokio::test]
async fn a_length_that_lies_is_an_error_not_a_hang_or_a_panic() {
    // Promises 1000 bytes, sends 3 and closes the connection.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n[1,",
            );
        }
    });
    let (reply, took) = archive_search(url).await;
    assert_eq!(reply["error"]["code"], "network_error", "{reply}");
    assert!(took < std::time::Duration::from_secs(15), "{took:?}");
}

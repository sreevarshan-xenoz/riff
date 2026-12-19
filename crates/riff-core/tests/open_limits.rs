//! An open that waits on a slow server ends at its deadline or when cancelled, and its
//! connection (and with it the fetcher thread) is released.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use riff_core::audio::{Cancel, HttpSourceConfig, SymphoniaDecoder};
use riff_core::source::StreamSpec;

/// Answers every request with `behaviour`, and sets `closed` once the client hangs up.
fn server(trickle: bool) -> (std::net::SocketAddr, Arc<AtomicBool>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&closed);
    let requested = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&requested);
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        seen.store(true, Ordering::SeqCst);
        if trickle {
            // Headers, then one byte at a time: the probe never completes.
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n\r\n");
            while stream.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(100));
            }
        } else {
            // Never answers; ends when the client closes.
            let mut buffer = [0u8; 64];
            while stream.read(&mut buffer).is_ok_and(|read| read > 0) {}
        }
        flag.store(true, Ordering::SeqCst);
    });
    (addr, closed, requested)
}

fn spec(addr: std::net::SocketAddr) -> StreamSpec {
    StreamSpec {
        source: "http".into(),
        url: format!("http://{addr}/a.wav"),
        headers: Default::default(),
        server_auth: None,
        expiry: None,
        content_type: None,
        metadata: None,
        duration_ms: None,
    }
}

fn wait_for(flag: &AtomicBool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn a_trickling_server_cannot_hold_the_probe_past_the_open_timeout() {
    let (addr, closed, _) = server(true);
    let config = HttpSourceConfig {
        allow_addrs: vec![addr],
        open_timeout: Duration::from_millis(600),
        ..HttpSourceConfig::default()
    };
    let started = Instant::now();
    assert!(SymphoniaDecoder::open_spec(&spec(addr), config, None, None).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(wait_for(&closed), "the connection was left open");
}

#[test]
fn a_server_that_never_answers_is_dropped_when_the_play_is_cancelled() {
    let (addr, closed, requested) = server(false);
    let config = HttpSourceConfig {
        allow_addrs: vec![addr],
        open_cancel: Some(cancel_after_request(requested)),
        ..HttpSourceConfig::default()
    };
    let started = Instant::now();
    assert!(SymphoniaDecoder::open_spec(&spec(addr), config, None, None).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(wait_for(&closed), "the connection was left open");
}

/// A server that answers the first request's headers with `head` and then sends nothing.
fn stalling(head: &'static str) -> (std::net::SocketAddr, Arc<AtomicBool>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&closed);
    let requested = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&requested);
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        seen.store(true, Ordering::SeqCst);
        let _ = stream.write_all(head.as_bytes());
        let mut buffer = [0u8; 64];
        while stream.read(&mut buffer).is_ok_and(|read| read > 0) {}
        flag.store(true, Ordering::SeqCst);
    });
    (addr, closed, requested)
}

/// Cancels shortly after the server has received the request, so the cancel always lands in the
/// wait the test is about, however slow the machine is.
fn cancel_after_request(requested: Arc<AtomicBool>) -> Cancel {
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    std::thread::spawn(move || {
        let _ = wait_for(&requested);
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::SeqCst);
    });
    Cancel::new(move || cancelled.load(Ordering::SeqCst))
}

#[test]
fn a_stalled_first_range_chunk_does_not_hold_a_cancelled_open() {
    // 206 headers promising a chunk that never comes. The read timeout is long on purpose.
    let (addr, closed, requested) = stalling(
        "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nContent-Range: bytes 0-65535/100000\r\nContent-Length: 65536\r\n\r\n",
    );
    let config = HttpSourceConfig {
        allow_addrs: vec![addr],
        read_timeout: Duration::from_secs(30),
        open_cancel: Some(cancel_after_request(requested)),
        ..HttpSourceConfig::default()
    };
    let started = Instant::now();
    assert!(SymphoniaDecoder::open_spec(&spec(addr), config, None, None).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(wait_for(&closed), "the connection was left open");
}

#[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
#[test]
fn an_hls_open_stops_fetching_its_playlist_when_cancelled() {
    let (addr, closed, requested) = stalling("");
    let mut hls = spec(addr);
    hls.url = format!("http://{addr}/live.m3u8");
    hls.content_type = Some("application/vnd.apple.mpegurl".into());
    let config = HttpSourceConfig {
        allow_addrs: vec![addr],
        read_timeout: Duration::from_secs(30),
        open_cancel: Some(cancel_after_request(requested)),
        ..HttpSourceConfig::default()
    };
    let started = Instant::now();
    assert!(SymphoniaDecoder::open_spec(&hls, config, None, None).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(wait_for(&closed), "the playlist connection was left open");
}

#[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
#[test]
fn an_hls_open_gives_up_at_the_open_timeout() {
    let (addr, closed, _) = stalling("");
    let mut hls = spec(addr);
    hls.url = format!("http://{addr}/live.m3u8");
    hls.content_type = Some("application/vnd.apple.mpegurl".into());
    let config = HttpSourceConfig {
        allow_addrs: vec![addr],
        read_timeout: Duration::from_secs(30),
        open_timeout: Duration::from_millis(500),
        ..HttpSourceConfig::default()
    };
    let started = Instant::now();
    assert!(SymphoniaDecoder::open_spec(&hls, config, None, None).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(wait_for(&closed));
}

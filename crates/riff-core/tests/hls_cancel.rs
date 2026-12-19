//! Cancelling an HLS open after FFmpeg has started kills FFmpeg. A shim stands in for it.
#![cfg(all(unix, any(feature = "source-ytdlp", feature = "source-radio")))]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use riff_core::audio::{Cancel, HttpSourceConfig, SymphoniaDecoder};
use riff_core::source::StreamSpec;

#[test]
fn cancelling_an_hls_open_kills_the_ffmpeg_that_was_started() {
    let directory = tempfile::tempdir().unwrap();
    // A stand-in for ffmpeg that records its pid and then produces nothing, forever.
    let pid_file = directory.path().join("ffmpeg.pid");
    let shim = directory.path().join("ffmpeg");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 300\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    // This test binary has only this test, so the variable affects nothing else.
    std::env::set_var("RIFF_FFMPEG_PATH", &shim);

    // A playlist server that answers at once, so the open gets as far as starting ffmpeg.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.read(&mut [0u8; 4096]);
            let body = "#EXTM3U\n#EXTINF:4,\nseg.ts\n";
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });

    // Cancel once ffmpeg has really been started, however slow the machine is.
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    let started_marker = pid_file.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started_marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    });
    let spec = StreamSpec {
        source: "radio".into(),
        url: format!("http://{addr}/live.m3u8"),
        headers: Default::default(),
        server_auth: None,
        expiry: None,
        content_type: Some("application/vnd.apple.mpegurl".into()),
        metadata: None,
        duration_ms: None,
    };
    let config = HttpSourceConfig {
        allow_addrs: vec![addr],
        read_timeout: Duration::from_secs(60),
        open_cancel: Some(Cancel::new(move || cancelled.load(Ordering::SeqCst))),
        ..HttpSourceConfig::default()
    };
    let started = Instant::now();
    assert!(SymphoniaDecoder::open_spec(&spec, config, None, None).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );

    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("ffmpeg was never started")
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            Instant::now() < deadline,
            "ffmpeg (pid {pid}) is still running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

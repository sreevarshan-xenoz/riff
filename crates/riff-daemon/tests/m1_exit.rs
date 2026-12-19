#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{NullSink, Player};
use riff_daemon::ipc::{bind_unix_socket, serve_unix_listener};
use serde_json::Value;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

fn write_silent_wav(dir: &Path, filename: &str, duration_secs: u32) -> PathBuf {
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

    let path = dir.join(filename);
    fs::write(&path, &bytes).expect("failed to write WAV fixture");
    path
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
async fn milestone_1_headless_socket_exit_test() {
    let dir = tempdir().unwrap();
    let wav_path = write_silent_wav(dir.path(), "exit-fixture.wav", 3);
    let socket_path = dir.path().join("riff.sock");

    let player = Arc::new(Player::new(Arc::new(NullSink::new())));
    let listener = bind_unix_socket(&socket_path).unwrap();

    let mode = fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "Unix socket must be mode 0600");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server_task = tokio::spawn(serve_unix_listener(
        listener,
        socket_path.clone(),
        Arc::clone(&player),
        shutdown_rx,
    ));

    let stream = UnixStream::connect(&socket_path).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // 1. Initial state is stopped.
    let initial = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"now-playing"}"#).await;
    assert_eq!(initial["ok"], true);
    assert_eq!(initial["state"], "stopped");
    assert_eq!(initial["position_ms"], 0);

    // 2. Send play with fixture path.
    let play_req = serde_json::json!({
        "cmd": "play",
        "path": wav_path.to_str().unwrap(),
    })
    .to_string();
    let play_resp = send_cmd(&mut write_half, &mut reader, &play_req).await;
    assert_eq!(play_resp["ok"], true);
    assert_eq!(play_resp["state"], "playing");
    assert_eq!(play_resp["title"], "exit-fixture.wav");
    assert_eq!(play_resp["source"], "local");
    assert_eq!(play_resp["duration_ms"], 3000);

    // 3. Poll now-playing until position_ms advances.
    let mut first_pos = None;
    let mut advanced_pos = 0u64;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let np = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"now-playing"}"#).await;
        assert_eq!(np["ok"], true);
        assert_eq!(np["state"], "playing");
        let pos = np["position_ms"].as_u64().unwrap();
        if let Some(prev) = first_pos {
            if pos > prev {
                advanced_pos = pos;
                break;
            }
        } else if pos > 0 {
            first_pos = Some(pos);
        }
    }
    assert!(
        advanced_pos > 0,
        "expected position_ms to advance while playing"
    );

    // 4. Pause and check position stops advancing.
    let pause_resp = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"pause"}"#).await;
    assert_eq!(
        pause_resp,
        serde_json::json!({ "ok": true, "state": "paused" })
    );

    let paused_snap = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"now-playing"}"#).await;
    assert_eq!(paused_snap["state"], "paused");
    let paused_pos = paused_snap["position_ms"].as_u64().unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;
    let paused_snap_later =
        send_cmd(&mut write_half, &mut reader, r#"{"cmd":"now-playing"}"#).await;
    assert_eq!(paused_snap_later["state"], "paused");
    assert_eq!(
        paused_snap_later["position_ms"].as_u64().unwrap(),
        paused_pos,
        "position_ms must not advance while paused"
    );

    // 5. Resume with no target.
    let resume_resp = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"play"}"#).await;
    assert_eq!(resume_resp["ok"], true);
    assert_eq!(resume_resp["state"], "playing");

    tokio::time::sleep(Duration::from_millis(60)).await;
    let resumed_snap = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"now-playing"}"#).await;
    assert_eq!(resumed_snap["state"], "playing");
    assert!(
        resumed_snap["position_ms"].as_u64().unwrap() > paused_pos,
        "position_ms should resume advancing after play with no target"
    );

    // 6. Missing file produces uniform error shape.
    let missing = dir.path().join("missing-audio.wav");
    let missing_req = serde_json::json!({
        "cmd": "play",
        "uri": missing.to_str().unwrap(),
    })
    .to_string();
    let err_resp = send_cmd(&mut write_half, &mut reader, &missing_req).await;
    assert_eq!(err_resp["ok"], false);
    assert_eq!(err_resp["error"]["code"], "not_found");
    assert!(err_resp["error"]["message"]
        .as_str()
        .is_some_and(|m| !m.is_empty()));

    // 7. Invalid JSON and unknown commands return uniform error shape.
    let bad_json = send_cmd(&mut write_half, &mut reader, "{not-json").await;
    assert_eq!(bad_json["ok"], false);
    assert_eq!(bad_json["error"]["code"], "invalid_request");

    let unknown_cmd = send_cmd(&mut write_half, &mut reader, r#"{"cmd":"bogus"}"#).await;
    assert_eq!(unknown_cmd["ok"], false);
    assert_eq!(unknown_cmd["error"]["code"], "unknown_command");

    drop(write_half);
    drop(reader);
    let _ = shutdown_tx.send(true);
    server_task.await.unwrap().unwrap();
    assert!(!socket_path.exists(), "socket file should be cleaned up");
}

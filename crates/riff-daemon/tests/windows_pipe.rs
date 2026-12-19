#![cfg(windows)]

mod fixtures {
    pub mod audio;
}

use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{NullSink, Player};
use riff_daemon::{ipc, DaemonState};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::watch;

async fn request(client: &mut BufReader<NamedPipeClient>, message: Value) -> Value {
    client
        .get_mut()
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    client.read_line(&mut reply).await.unwrap();
    serde_json::from_str(&reply).unwrap()
}

#[tokio::test]
async fn windows_named_pipe_dispatches_multiple_clients_and_releases_its_name() {
    let directory = tempfile::tempdir().unwrap();
    let audio = directory.path().join("test.wav");
    std::fs::write(&audio, fixtures::audio::silent_wav()).unwrap();
    let name = format!(r"\\.\pipe\riff-test-{}", std::process::id());
    let pending = ipc::bind_named_pipe(OsStr::new(&name)).unwrap();
    assert!(ipc::bind_named_pipe(OsStr::new(&name)).is_err());
    let (shutdown, rx) = watch::channel(false);
    let state = Arc::new(DaemonState::from_player(Arc::new(Player::new(Arc::new(
        NullSink::new(),
    )))));
    let server_name = name.clone();
    let server = tokio::spawn(async move {
        ipc::serve_named_pipe(pending, OsStr::new(&server_name), state, rx).await
    });
    let mut client = BufReader::new(ClientOptions::new().open(&name).unwrap());
    let response = request(&mut client, json!({"cmd":"play","path":audio})).await;
    assert_eq!(response["state"], "playing", "{response}");
    let mut second = BufReader::new(ClientOptions::new().open(&name).unwrap());
    let response = request(&mut second, json!({"cmd":"pause"})).await;
    assert_eq!(response["state"], "paused", "{response}");
    let response = request(&mut client, json!({"cmd":"now-playing"})).await;
    assert_eq!(response["state"], "paused", "{response}");
    drop(client);
    drop(second);
    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(ipc::bind_named_pipe(OsStr::new(&name)).is_ok());
}

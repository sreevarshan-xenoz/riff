mod fixtures {
    pub mod audio;
}

use std::sync::Arc;

use riff_core::audio::{NullSink, Player};
use riff_daemon::{api::handle_line, DaemonState};
use serde_json::{json, Value};

#[tokio::test]
async fn file_import_preserves_rows_and_keeps_playback_stopped() {
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let directory = tempfile::tempdir().unwrap();
    let csv = directory.path().join("list.csv");
    std::fs::write(
        &csv,
        "title,artist\r\n\"One, Two\",The Artist\r\nMissing,\r\n",
    )
    .unwrap();
    let text = directory.path().join("list.txt");
    std::fs::write(&text, "The Artist - One\nMissing\n").unwrap();
    let m3u = directory.path().join("list.m3u8");
    std::fs::write(
        &m3u,
        "#EXTM3U\n#EXTINF:1,The Artist - One\naudio.wav\nmissing.wav\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("audio.wav"),
        fixtures::audio::silent_wav(),
    )
    .unwrap();
    for (path, title, confidence) in [
        (csv, "One, Two", "not_found"),
        (text, "One", "not_found"),
        (m3u, "One", "matched"),
    ] {
        let reply = handle_line(
            &state,
            &json!({"cmd": "playlist-import", "path": path}).to_string(),
        )
        .await;
        let report: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(report["matches"].as_array().unwrap().len(), 2, "{reply}");
        assert_eq!(report["matches"][0]["title"], title);
        assert_eq!(report["matches"][0]["artist"], "The Artist");
        assert_eq!(report["matches"][0]["confidence"], confidence);
        assert_eq!(report["matches"][1]["confidence"], "not_found");
        if confidence == "matched" {
            let track_id = report["matches"][0]["track"]["id"].as_str().unwrap();
            assert!(state.sources.resolve(track_id).await.is_ok());
        }
    }
    let reply = handle_line(&state, r#"{"cmd":"now-playing"}"#).await;
    let playback: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(playback["state"], "stopped");
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_to_some_other_file_is_not_a_playlist_and_nothing_is_echoed() {
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let directory = tempfile::tempdir().unwrap();
    let secret = directory.path().join("secret.conf");
    std::fs::write(&secret, "PRIVATE-LINE-ONE\nPRIVATE-LINE-TWO\n").unwrap();
    let link = directory.path().join("playlist.txt");
    std::os::unix::fs::symlink(&secret, &link).unwrap();
    let real = directory.path().join("real.txt");
    std::fs::write(&real, "The Artist - One\n").unwrap();
    let to_real = directory.path().join("to-real.txt");
    std::os::unix::fs::symlink(&real, &to_real).unwrap();

    let reply = handle_line(
        &state,
        &json!({"cmd": "playlist-import", "path": link}).to_string(),
    )
    .await;
    let refused: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(refused["error"]["code"], "invalid_target", "{reply}");
    assert!(!reply.contains("PRIVATE"), "{reply}");

    // A link to a real playlist is still a playlist.
    let reply = handle_line(
        &state,
        &json!({"cmd": "playlist-import", "path": to_real}).to_string(),
    )
    .await;
    let report: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(report["matches"][0]["title"], "One", "{reply}");
}

#[tokio::test]
async fn imported_rows_are_cleaned_like_other_titles() {
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let directory = tempfile::tempdir().unwrap();
    let text = directory.path().join("list.txt");
    let long = "t".repeat(1000);
    std::fs::write(
        &text,
        format!("\u{1b}[31mArtist\u{202e} - Song\u{61c}\nPlain - {long}\n"),
    )
    .unwrap();
    let reply = handle_line(
        &state,
        &json!({"cmd": "playlist-import", "path": text}).to_string(),
    )
    .await;
    let report: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(report["matches"][0]["artist"], "[31mArtist", "{reply}");
    assert_eq!(report["matches"][0]["title"], "Song", "{reply}");
    assert_eq!(
        report["matches"][1]["title"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        256
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_pipe_at_a_playlist_path_is_refused_without_hanging() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("list.txt");
    let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        handle_line(
            &state,
            &json!({"cmd": "playlist-import", "path": fifo}).to_string(),
        ),
    )
    .await
    .expect("the import hung on a pipe");
    let refused: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(refused["error"]["code"], "invalid_target", "{reply}");
}

#[tokio::test]
async fn a_file_cut_inside_a_multibyte_character_is_reported_as_too_large() {
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let directory = tempfile::tempdir().unwrap();
    let big = directory.path().join("big.txt");
    // Valid UTF-8 whose 1 MiB + 1 byte limit falls inside the three-byte euro sign.
    std::fs::write(&big, format!("{}\u{20ac}", "a".repeat(1024 * 1024 - 1))).unwrap();
    let reply = handle_line(
        &state,
        &json!({"cmd": "playlist-import", "path": big}).to_string(),
    )
    .await;
    let refused: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(refused["error"]["code"], "invalid_target", "{reply}");
    assert!(reply.contains("exceeds 1 MiB"), "{reply}");
}

#[tokio::test]
async fn an_artist_that_is_only_unsafe_characters_is_absent_not_empty() {
    let state = DaemonState::from_player(Arc::new(Player::new(Arc::new(NullSink::new()))));
    let directory = tempfile::tempdir().unwrap();
    let text = directory.path().join("list.txt");
    std::fs::write(&text, "\u{200b}\u{202e} - Song\n").unwrap();
    let reply = handle_line(
        &state,
        &json!({"cmd": "playlist-import", "path": text}).to_string(),
    )
    .await;
    let report: Value = serde_json::from_str(&reply).unwrap();
    assert!(report["matches"][0]["artist"].is_null(), "{reply}");
    assert_eq!(report["matches"][0]["title"], "Song", "{reply}");
}

//! How long queue writes take against a real file. Ignored by default because it measures a
//! disk: run it on the disk the daemon's state lives on.
//!
//!     RIFF_BENCH_DIR=$HOME/.cache cargo test -p riff-daemon --test queue_bench -- --ignored --nocapture

use std::time::Instant;

use riff_daemon::{api::handle_line, DaemonState};
use serde_json::json;

#[tokio::test]
#[ignore = "benchmark: needs a real disk (set RIFF_BENCH_DIR) and prints timings"]
async fn queue_writes_do_not_wait_for_the_disk_three_times() {
    let directory = match std::env::var_os("RIFF_BENCH_DIR") {
        Some(root) => tempfile::tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let state = DaemonState::from_player(std::sync::Arc::new(riff_core::audio::Player::new(
        std::sync::Arc::new(riff_core::audio::NullSink::new()),
    )));
    state
        .load_queue(&directory.path().join("queue.sqlite3"))
        .await
        .unwrap();

    let operations = 100;
    let started = Instant::now();
    for number in 0..operations {
        let reply = handle_line(
            &state,
            &json!({"cmd":"queue","action":"add","track_id":format!("local:/music/{number}.wav")})
                .to_string(),
        )
        .await;
        assert!(reply.contains("\"ok\":true"), "{reply}");
    }
    let each = started.elapsed() / operations;
    println!("queue add: {each:?} per operation over {operations}");
    // A synchronous commit with a rollback journal costs about three disk syncs per write
    // (hundreds of milliseconds on a slow disk); WAL with synchronous=NORMAL costs none.
    assert!(each.as_millis() < 20, "{each:?} per queue write");
}

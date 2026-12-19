//! An Opus file gets a plain refusal, not "unsupported codec": Symphonia 0.5 has no Opus.
//! Needs FFmpeg with libopus to make the file; the test passes without it.

use std::process::Command;

use riff_core::audio::SymphoniaDecoder;
use riff_core::CoreError;

#[test]
fn an_opus_file_says_this_build_cannot_play_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tone.opus");
    let made = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("sine=frequency=440:duration=0.5")
        .args(["-c:a", "libopus"])
        .arg(&path)
        .output();
    if !made.is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: no ffmpeg with libopus");
        return;
    }
    let error = SymphoniaDecoder::open(&path)
        .err()
        .expect("opened an Opus file");
    assert!(matches!(&error, CoreError::Decode(_)), "{error:?}");
    assert!(error.to_string().contains("can't play Opus"), "{error}");
}

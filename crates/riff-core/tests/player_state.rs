use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use riff_core::audio::{Clock, NullSink, PlaybackState, Player, Sink};
use riff_core::source::{LocalSource, SourceProvider};
use riff_core::CoreError;
use tempfile::tempdir;

#[derive(Debug, Default)]
struct FakeClock {
    now: Mutex<Duration>,
}

impl FakeClock {
    fn new() -> Self {
        Self::default()
    }

    fn advance(&self, delta: Duration) {
        let mut guard = self.now.lock().unwrap();
        *guard += delta;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap()
    }
}

fn push_info_subchunk(buf: &mut Vec<u8>, tag: &[u8; 4], value: &str) {
    let mut text = value.as_bytes().to_vec();
    text.push(0);
    buf.extend_from_slice(tag);
    buf.extend_from_slice(&(text.len() as u32).to_le_bytes());
    buf.extend_from_slice(&text);
    if text.len() % 2 == 1 {
        buf.push(0);
    }
}

#[test]
fn synced_lyrics_follow_seek_with_sidecar_and_embedded_frames() {
    use lofty::config::WriteOptions;
    use lofty::id3::v2::{
        BinaryFrame, Frame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame,
        TimestampFormat,
    };
    use lofty::tag::TagExt;
    use lofty::TextEncoding;

    let temp = tempdir().unwrap();
    let path = write_wav_fixture(temp.path(), "lyrics.wav", 4, None);
    let frame = SynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"eng",
        TimestampFormat::MS,
        SyncTextContentType::Lyrics,
        None,
        vec![
            (0, "Embedded opening".into()),
            (1_000, "Embedded verse".into()),
        ],
    );
    let mut tag = Id3v2Tag::new();
    tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("SYLT".into()),
        frame.as_bytes(WriteOptions::default()).unwrap(),
    )));
    tag.save_to_path(&path, WriteOptions::default()).unwrap();
    let player = Player::with_clock(Arc::new(NullSink::new()), Arc::new(FakeClock::new()));
    let embedded = player.play(path.to_str()).unwrap();
    assert_eq!(embedded.lyric_line.as_deref(), Some("Embedded opening"));
    let embedded = player.seek(1_500).unwrap();
    assert_eq!(embedded.lyric_line.as_deref(), Some("Embedded verse"));

    fs::write(
        path.with_extension("lrc"),
        "[offset:-100]\n[00:00.10]Sidecar opening\n[00:01.0][00:03.0]Sidecar verse\n",
    )
    .unwrap();
    let sidecar = player.play(path.to_str()).unwrap();
    assert_eq!(sidecar.lyric_line.as_deref(), Some("Sidecar opening"));
    let sidecar = player.seek(1_500).unwrap();
    assert_eq!(sidecar.lyric_line.as_deref(), Some("Sidecar verse"));
}

#[tokio::test]
async fn online_lyrics_use_track_metadata_and_ignore_stale_results() {
    use riff_core::audio::LyricsClient;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let temp = tempdir().unwrap();
    let audio = write_wav_fixture(
        temp.path(),
        "song.wav",
        2,
        Some(("Song", "Artist", "Album")),
    );
    let player = Player::with_clock(Arc::new(NullSink::new()), Arc::new(FakeClock::new()));
    player.play(audio.to_str()).unwrap();
    let (generation, metadata) = player.lyrics_lookup_target().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/get"))
        .and(query_param("track_name", "Song"))
        .and(query_param("artist_name", "Artist"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "syncedLyrics": "[00:00.000]Online opening"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let lyrics = LyricsClient::new(&server.uri())
        .unwrap()
        .lookup(&metadata)
        .await
        .unwrap();
    player.play(audio.to_str()).unwrap();
    assert_eq!(player.now_playing().lyric_line, None);
    player.install_lyrics(generation, lyrics);
    assert_eq!(player.now_playing().lyric_line, None);
}

#[tokio::test]
async fn local_library_search_restores_tags_and_art_and_rescan_removes_deleted_tracks() {
    use lofty::config::WriteOptions;
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::tag::{Accessor, Tag, TagExt, TagType};
    use riff_core::source::{SourceRegistry, SourcesConfig};

    let temp = tempdir().unwrap();
    let library = temp.path().join("music").join("artist");
    fs::create_dir_all(&library).unwrap();
    let path = write_wav_fixture(&library, "fixture.wav", 1, None);
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Midnight Lullaby".into());
    tag.set_artist("Test Artist".into());
    let image = b"\x89PNG\r\n\x1a\n".to_vec();
    tag.push_picture(
        Picture::unchecked(image.clone())
            .mime_type(MimeType::Png)
            .pic_type(PictureType::CoverFront)
            .build(),
    );
    tag.save_to_path(&path, WriteOptions::default()).unwrap();
    let config = SourcesConfig {
        local_database: Some(temp.path().join("library.sqlite3")),
        ..SourcesConfig::default()
    };
    let registry = SourceRegistry::from_config(&config).unwrap();
    assert_eq!(registry.scan_local(&library).await.unwrap(), 1);
    drop(registry);
    let registry = SourceRegistry::from_config(&config).unwrap();
    let hits = registry
        .search("Test Artist Lullaby", 5, Some("local"))
        .await
        .unwrap();
    assert_eq!(hits[0].title, "Midnight Lullaby");
    let stream = registry.resolve(&hits[0].id).await.unwrap();
    assert_eq!(
        stream.metadata.unwrap().artist.as_deref(),
        Some("Test Artist")
    );
    let art = registry.cover_art(&hits[0].id).await.unwrap();
    assert_eq!(art.content_type, "image/png");
    assert_eq!(art.data, image);
    fs::remove_file(path).unwrap();
    assert_eq!(registry.scan_local(&library).await.unwrap(), 0);
    assert!(registry
        .search("Lullaby", 5, Some("local"))
        .await
        .unwrap()
        .is_empty());
}

fn write_wav_fixture(
    dir: &Path,
    filename: &str,
    duration_secs: u32,
    tags: Option<(&str, &str, &str)>,
) -> PathBuf {
    let sample_rate: u32 = 44_100;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let num_samples = sample_rate * duration_secs;
    let data_len = num_samples * (bits_per_sample as u32 / 8) * channels as u32;
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);

    let mut list_chunk = Vec::new();
    if let Some((title, artist, album)) = tags {
        let mut info_body = Vec::new();
        info_body.extend_from_slice(b"INFO");
        push_info_subchunk(&mut info_body, b"INAM", title);
        push_info_subchunk(&mut info_body, b"IART", artist);
        push_info_subchunk(&mut info_body, b"IPRD", album);

        list_chunk.extend_from_slice(b"LIST");
        list_chunk.extend_from_slice(&(info_body.len() as u32).to_le_bytes());
        list_chunk.extend_from_slice(&info_body);
    }

    let riff_size = 4 + (8 + 16) + (8 + data_len) + list_chunk.len() as u32;
    let mut bytes = Vec::with_capacity((riff_size + 8) as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");

    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&bits_per_sample.to_le_bytes());

    bytes.extend_from_slice(&list_chunk);

    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(bytes.len() + data_len as usize, 0);

    let path = dir.join(filename);
    fs::write(&path, &bytes).expect("failed to write WAV fixture");
    path
}

#[test]
fn player_state_machine_and_fake_clock_position() {
    let dir = tempdir().unwrap();
    let wav_path = write_wav_fixture(dir.path(), "fixture.wav", 2, None);

    let clock = Arc::new(FakeClock::new());
    let sink = Arc::new(NullSink::new());
    let player = Player::with_clock(sink, clock.clone());

    let initial = player.now_playing();
    assert_eq!(initial.state, PlaybackState::Stopped);
    assert_eq!(initial.position_ms, 0);
    assert_eq!(initial.title, None);
    assert_eq!(initial.duration_ms, None);

    assert!(matches!(player.play(None), Err(CoreError::NoTrack)));

    let missing = dir.path().join("does-not-exist.wav");
    assert!(matches!(
        player.play(Some(missing.to_str().unwrap())),
        Err(CoreError::NotFound(_))
    ));

    let started = player.play(Some(wav_path.to_str().unwrap())).unwrap();
    assert_eq!(started.state, PlaybackState::Playing);
    assert_eq!(started.title.as_deref(), Some("fixture.wav"));
    assert_eq!(started.artist, None);
    assert_eq!(started.album, None);
    assert_eq!(started.source.as_deref(), Some("local"));
    assert_eq!(started.duration_ms, Some(2000));
    assert_eq!(started.position_ms, 0);

    clock.advance(Duration::from_millis(450));
    let playing = player.now_playing();
    assert_eq!(playing.state, PlaybackState::Playing);
    assert_eq!(playing.position_ms, 450);

    assert_eq!(player.pause(), PlaybackState::Paused);
    assert_eq!(player.pause(), PlaybackState::Paused); // idempotent

    clock.advance(Duration::from_millis(600));
    let paused = player.now_playing();
    assert_eq!(paused.state, PlaybackState::Paused);
    assert_eq!(paused.position_ms, 450);

    let resumed = player.play(None).unwrap();
    assert_eq!(resumed.state, PlaybackState::Playing);
    assert_eq!(resumed.position_ms, 450);

    clock.advance(Duration::from_millis(300));
    assert_eq!(player.now_playing().position_ms, 750);

    clock.advance(Duration::from_millis(5000));
    assert_eq!(player.now_playing().position_ms, 2000);

    player.stop();
    let stopped = player.now_playing();
    assert_eq!(stopped.state, PlaybackState::Stopped);
    assert_eq!(stopped.position_ms, 0);
    assert_eq!(stopped.title, None);
    assert_eq!(stopped.duration_ms, None);
}

#[test]
fn player_reads_wav_info_tags_and_file_uri() {
    let dir = tempdir().unwrap();
    let wav_path = write_wav_fixture(
        dir.path(),
        "tagged # track.wav",
        2,
        Some(("Morning Light", "Test Artist", "Test Album")),
    );
    let encoded_uri = url::Url::from_file_path(&wav_path).unwrap();

    let clock = Arc::new(FakeClock::new());
    let sink = Arc::new(NullSink::new());
    let player = Player::with_clock(sink, clock);

    let np = player.play(Some(encoded_uri.as_str())).unwrap();
    assert_eq!(np.state, PlaybackState::Playing);
    assert_eq!(np.source.as_deref(), Some("local"));
    assert_eq!(np.title.as_deref(), Some("Morning Light"));
    assert_eq!(np.artist.as_deref(), Some("Test Artist"));
    assert_eq!(np.album.as_deref(), Some("Test Album"));
    assert_eq!(np.duration_ms, Some(2000));
}

#[cfg(windows)]
#[test]
fn windows_file_uris_accept_drive_paths_and_reject_network_shares() {
    use riff_core::source::local::parse_local_target;

    for uri in [
        "file:///C:/music/track%20name.wav",
        "file://localhost/C:/music/track%20name.wav",
    ] {
        assert_eq!(
            parse_local_target(uri).unwrap(),
            Path::new(r"C:\music\track name.wav")
        );
    }
    for uri in [
        "file://server/share/song.wav",
        "file://///server/share/song.wav",
        "file:///C:relative.wav",
    ] {
        assert!(
            matches!(parse_local_target(uri), Err(CoreError::InvalidTarget(_))),
            "{uri}"
        );
    }
}

#[test]
fn local_source_rejects_unsupported_schemes() {
    let source = LocalSource::new();
    assert!(!source.supports("https://example.com/track.mp3"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    assert!(matches!(
        rt.block_on(source.resolve("https://example.com/track.mp3")),
        Err(CoreError::InvalidTarget(_))
    ));
}

/// A sink whose write blocks until `stop`, as a device's does when its queue is full: the worker
/// is then inside the write, not at the point where it looks for a seek.
#[derive(Default)]
struct BlockingSink {
    state: Mutex<(bool, u64)>,
    cond: Condvar,
}

impl BlockingSink {
    fn wait_for_write(&self) {
        let mut guard = self.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !guard.0 {
            let left = deadline
                .checked_duration_since(Instant::now())
                .expect("the worker never wrote");
            guard = self.cond.wait_timeout(guard, left).unwrap().0;
        }
    }
}

impl Sink for BlockingSink {
    fn configure(&self, _sample_rate: u32, _channels: u16) -> Result<(), CoreError> {
        Ok(())
    }

    fn write_samples(&self, _: &[f32], _: u32, _: u16) -> Result<(), CoreError> {
        let mut guard = self.state.lock().unwrap();
        guard.0 = true;
        let stops = guard.1;
        self.cond.notify_all();
        while guard.1 == stops {
            guard = self.cond.wait(guard).unwrap();
        }
        Ok(())
    }

    fn pause(&self) {}

    fn resume(&self) {}

    fn stop(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.1 += 1;
        self.cond.notify_all();
    }
}

#[test]
fn a_seek_while_paused_is_answered_though_the_worker_is_inside_a_write() {
    let dir = tempdir().unwrap();
    let wav_path = write_wav_fixture(dir.path(), "fixture.wav", 2, None);
    let sink = Arc::new(BlockingSink::default());
    let player = Player::new(sink.clone());

    player.play(Some(wav_path.to_str().unwrap())).unwrap();
    sink.wait_for_write();
    assert_eq!(player.pause(), PlaybackState::Paused);

    let started = Instant::now();
    let reply = player.seek(500);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?} {reply:?}",
        started.elapsed()
    );
    let now = reply.expect("the seek was not answered");
    // The decoder lands on a packet boundary, a few ms before the target.
    assert_eq!(now.state, PlaybackState::Paused);
    assert!(now.position_ms.abs_diff(500) <= 50, "{}", now.position_ms);
}

#[test]
fn a_seek_on_a_track_that_has_ended_is_answered_at_once() {
    let dir = tempdir().unwrap();
    let wav_path = write_wav_fixture(dir.path(), "fixture.wav", 1, None);
    let player = Player::new(Arc::new(NullSink::unpaced()));

    player.play(Some(wav_path.to_str().unwrap())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while player.now_playing().state != PlaybackState::Stopped {
        assert!(Instant::now() < deadline, "the track never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    assert!(matches!(player.seek(100), Err(CoreError::NoTrack)));
    assert!(started.elapsed() < Duration::from_secs(1));
}

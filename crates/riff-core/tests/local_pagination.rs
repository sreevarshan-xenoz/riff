//! `library-list` totals count only what can be returned.

use riff_core::source::{SourceRegistry, SourcesConfig};

fn silent_wav() -> Vec<u8> {
    let data_len = 8000u32 * 2;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8000u32.to_le_bytes());
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(bytes.len() + data_len as usize, 0);
    bytes
}

#[tokio::test]
async fn a_track_left_out_for_its_id_is_left_out_of_the_total_too() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("short.wav"), silent_wav()).unwrap();
    // A path long enough that the track's id is over 512 bytes.
    let mut deep = root.path().to_path_buf();
    for _ in 0..3 {
        deep.push("d".repeat(200));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("long.wav"), silent_wav()).unwrap();

    let registry = SourceRegistry::from_config(&SourcesConfig::default()).unwrap();
    assert_eq!(registry.scan_local(root.path()).await.unwrap(), 2);
    let (tracks, total) = registry.list_local(None, 0, 100).await.unwrap();
    assert_eq!(tracks.len(), 1, "{tracks:?}");
    assert_eq!(total, 1);
    assert!(tracks[0].id.ends_with("short.wav"));
}

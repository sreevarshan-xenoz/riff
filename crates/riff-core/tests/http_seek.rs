//! Seeking in an mp3 over HTTP, the way a CDN serves it: a first host answers with a redirect
//! to a second one that honours `Range` (and never says `Accept-Ranges`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{HttpSourceConfig, SymphoniaDecoder};
use riff_core::source::StreamSpec;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Silent constant-bitrate mp3 (MPEG-1 layer III, 128 kbit/s, 44.1 kHz, stereo, no padding):
/// 417-byte frames of 26.1 ms, with no Xing header, as a plain CDN file has.
fn silent_mp3(frames: usize) -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    frame.repeat(frames)
}

struct Ranges {
    data: Vec<u8>,
    requests: Arc<AtomicUsize>,
}

impl Respond for Ranges {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let total = self.data.len();
        let range = request
            .headers
            .get("range")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("bytes="))
            .and_then(|value| value.split_once('-'));
        let Some((start, end)) = range else {
            return ResponseTemplate::new(200).set_body_bytes(self.data.clone());
        };
        let start: usize = start.parse().unwrap_or(0);
        let end = end
            .parse::<usize>()
            .unwrap_or(total - 1)
            .min(total.saturating_sub(1));
        if start > end {
            return ResponseTemplate::new(416)
                .insert_header("content-range", format!("bytes */{total}"));
        }
        // A CDN's latency: every request costs a round trip.
        ResponseTemplate::new(206)
            .insert_header("content-range", format!("bytes {start}-{end}/{total}"))
            .set_delay(Duration::from_millis(20))
            .set_body_bytes(self.data[start..=end].to_vec())
    }
}

#[test]
fn seeking_a_cdn_mp3_asks_for_a_few_ranges_not_the_whole_way_there() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (front, storage) =
        runtime.block_on(async { (MockServer::start().await, MockServer::start().await) });
    let stored = Arc::new(AtomicUsize::new(0));
    // 60 seconds, about 940 KiB.
    runtime.block_on(async {
        Mock::given(method("GET"))
            .respond_with(Ranges {
                data: silent_mp3(2297),
                requests: Arc::clone(&stored),
            })
            .mount(&storage)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/track.mp3", storage.uri())),
            )
            .mount(&front)
            .await;
    });

    let spec = StreamSpec {
        source: "http".to_string(),
        url: format!("{}/stream", front.uri()),
        headers: Default::default(),
        server_auth: None,
        expiry: None,
        content_type: None,
        metadata: None,
        duration_ms: None,
    };
    // Both servers are on this machine, which the address rule refuses unless it is told.
    let config = HttpSourceConfig {
        allow_addrs: vec![*front.address(), *storage.address()],
        ..HttpSourceConfig::default()
    };
    let mut decoder = SymphoniaDecoder::open_spec(&spec, config, None, None).unwrap();
    assert!(decoder.is_seekable());
    assert!(decoder.next_chunk().unwrap().is_some());

    let before = stored.load(Ordering::SeqCst);
    let actual = decoder.seek_ms(40_000).unwrap();
    assert!(
        (39_900..=40_100).contains(&actual),
        "seeked to {actual} ms instead of 40000"
    );
    assert!(decoder.next_chunk().unwrap().is_some());
    let asked = stored.load(Ordering::SeqCst) - before;
    // Reading the 40 seconds in between, 64 KiB at a time, would take ten or more.
    assert!(asked <= 4, "the seek took {asked} requests");
}

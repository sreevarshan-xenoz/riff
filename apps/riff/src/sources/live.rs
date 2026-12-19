//! Live radio over Icecast and Shoutcast: an endless stream, read as it comes, with the
//! song titles the station sends along with it (ICY metadata).
//!
//! A station isn't a buffer of blocks like a song, so the player's buffer (`stream::Shared`)
//! for one is empty, and `stream::decoder` asks [`decoder_for`] first: each decoder it is
//! asked for connects again, so a seek to the start (or a failed one) is a reconnect.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::stream::Shared;

/// How long a station has to answer, and how long it may go quiet before the stream is
/// taken for dead.
const CONNECT: Duration = Duration::from_secs(15);
const QUIET: Duration = Duration::from_secs(20);
/// Chunks held between the network and the decoder: a few seconds of audio.
const AHEAD: usize = 16;
/// The largest ICY metadata block is 255 x 16 bytes; the interval is at most this.
const MAX_INTERVAL: usize = 1 << 20;

/// Where a station is and how to ask for it.
pub struct Station {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub client: reqwest::Client,
    /// The runtime that fetches it: decoders are built on threads that aren't on one.
    pub runtime: Handle,
}

static STATIONS: Mutex<Vec<(Weak<Shared>, Arc<Station>)>> = Mutex::new(Vec::new());

/// A player buffer for `station`, which `stream::decoder` will connect to.
pub fn shared(station: Station) -> Arc<Shared> {
    let shared = Shared::live();
    let mut all = STATIONS.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(s, _)| s.strong_count() > 0);
    all.push((Arc::downgrade(&shared), Arc::new(station)));
    shared
}

/// The decoder for `shared`, when it is a station's. Blocks until the station answers.
pub fn decoder_for(shared: &Arc<Shared>) -> Option<anyhow::Result<rodio::Decoder<LiveRead>>> {
    let station = {
        let all = STATIONS.lock().unwrap_or_else(|e| e.into_inner());
        all.iter().find(|(s, _)| std::ptr::eq(s.as_ptr(), Arc::as_ptr(shared))).map(|(_, station)| station.clone())
    }?;
    Some(connect(&station).and_then(|read| {
        rodio::Decoder::builder().with_data(read).with_seekable(false).with_gapless(false).build().map_err(|e| anyhow::anyhow!("this station's audio can't be played: {e}"))
    }))
}

/// The title the station says is playing, as of its last announcement.
pub fn stream_title() -> Option<String> {
    TITLE.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
}

/// (the connection that may set it, the title)
static TITLE: Mutex<(u64, Option<String>)> = Mutex::new((0, None));

fn begin_title() -> u64 {
    let mut t = TITLE.lock().unwrap_or_else(|e| e.into_inner());
    t.0 += 1;
    t.1 = None;
    t.0
}

fn set_title(connection: u64, title: String) {
    let mut t = TITLE.lock().unwrap_or_else(|e| e.into_inner());
    if t.0 == connection {
        t.1 = Some(title);
    }
}

enum Msg {
    Head { interval: usize },
    Data(Bytes),
}

fn connect(station: &Station) -> anyhow::Result<LiveRead> {
    let (tx, mut rx) = mpsc::channel(AHEAD);
    let (client, url, headers) = (station.client.clone(), station.url.clone(), station.headers.clone());
    station.runtime.spawn(pump(client, url, headers, tx));
    // Blocks for the answer: this runs on a thread of its own, never on the runtime's.
    let interval = match rx.blocking_recv() {
        Some(Ok(Msg::Head { interval })) => interval,
        Some(Ok(Msg::Data(_))) => 0,
        Some(Err(e)) => return Err(e.into()),
        None => anyhow::bail!("the station closed the connection"),
    };
    let connection = begin_title();
    Ok(LiveRead { icy: Icy::new(ChannelRead { rx, chunk: Bytes::new() }, interval, move |title| set_title(connection, title)) })
}

async fn pump(client: reqwest::Client, url: String, headers: Vec<(String, String)>, tx: mpsc::Sender<io::Result<Msg>>) {
    let mut request = client.get(&url).header("Icy-MetaData", "1").header("User-Agent", "Riff");
    for (name, value) in headers.iter().filter(|(n, _)| !n.eq_ignore_ascii_case("icy-metadata")) {
        request = request.header(name.as_str(), value.as_str());
    }
    let failed = |what: String| io::Error::other(what);
    let mut response = match tokio::time::timeout(CONNECT, request.send()).await {
        Ok(Ok(r)) if r.status().is_success() => r,
        Ok(Ok(r)) => return drop(tx.send(Err(failed(format!("the station answered {}", r.status())))).await),
        Ok(Err(e)) => return drop(tx.send(Err(failed(format!("the station can't be reached: {}", e.without_url())))).await),
        Err(_) => return drop(tx.send(Err(failed("the station didn't answer".into()))).await),
    };
    let interval = response.headers().get("icy-metaint").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n <= MAX_INTERVAL).unwrap_or(0);
    if tx.send(Ok(Msg::Head { interval })).await.is_err() {
        return;
    }
    loop {
        let chunk = match tokio::time::timeout(QUIET, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            // The station ended it.
            Ok(Ok(None)) => return,
            Ok(Err(e)) => return drop(tx.send(Err(failed(format!("the stream broke: {}", e.without_url())))).await),
            Err(_) => return drop(tx.send(Err(failed("the station went quiet".into()))).await),
        };
        if tx.send(Ok(Msg::Data(chunk))).await.is_err() {
            return;
        }
    }
}

/// The bytes the network task sends, as a `Read`.
struct ChannelRead {
    rx: mpsc::Receiver<io::Result<Msg>>,
    chunk: Bytes,
}

impl Read for ChannelRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(Msg::Data(chunk))) => self.chunk = chunk,
                Some(Ok(Msg::Head { .. })) => {}
                Some(Err(e)) => return Err(e),
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.chunk.len());
        out[..n].copy_from_slice(&self.chunk[..n]);
        self.chunk = self.chunk.slice(n..);
        Ok(n)
    }
}

/// The audio of a station, with its metadata taken out. It can't seek.
pub struct LiveRead {
    icy: Icy<ChannelRead>,
}

impl Read for LiveRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.icy.read(out)
    }
}

impl Seek for LiveRead {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            // Where it is isn't known and isn't asked: a stream has no places.
            SeekFrom::Current(0) => Ok(0),
            _ => Err(io::Error::new(io::ErrorKind::Unsupported, "a live stream can't seek")),
        }
    }
}

/// Takes the metadata blocks out of a stream that has one after every `interval` bytes of
/// audio (`icy-metaint`), and says what title each announces. An interval of 0 is a
/// stream with none.
pub struct Icy<R> {
    inner: R,
    interval: usize,
    left: usize,
    on_title: Box<dyn FnMut(String) + Send + Sync>,
}

impl<R: Read> Icy<R> {
    pub fn new(inner: R, interval: usize, on_title: impl FnMut(String) + Send + Sync + 'static) -> Self {
        Self { inner, interval, left: interval, on_title: Box::new(on_title) }
    }

    fn metadata(&mut self) -> io::Result<bool> {
        let mut len = [0u8; 1];
        if !fill(&mut self.inner, &mut len)? {
            return Ok(false);
        }
        let n = usize::from(len[0]) * 16;
        if n > 0 {
            let mut block = vec![0u8; n];
            if !fill(&mut self.inner, &mut block)? {
                return Ok(false);
            }
            if let Some(title) = stream_title_of(&block) {
                (self.on_title)(title);
            }
        }
        Ok(true)
    }
}

impl<R: Read> Read for Icy<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.interval == 0 {
            return self.inner.read(out);
        }
        if self.left == 0 {
            if !self.metadata()? {
                return Ok(0);
            }
            self.left = self.interval;
        }
        let want = out.len().min(self.left);
        let got = self.inner.read(&mut out[..want])?;
        self.left -= got;
        Ok(got)
    }
}

/// Reads all of `buf`; false if the stream ended first.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    match r.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// The title in a metadata block: `StreamTitle='Artist - Song';StreamUrl='';`, padded with zeros.
pub fn stream_title_of(block: &[u8]) -> Option<String> {
    let text = match std::str::from_utf8(block) {
        Ok(text) => text.to_owned(),
        // Older stations send Latin-1.
        Err(_) => block.iter().map(|&b| b as char).collect(),
    };
    let text = text.trim_end_matches('\0');
    let rest = text.split_once("StreamTitle='")?.1;
    // A title may hold a quote; it ends at the quote that a `;` or the block's end follows.
    let end = rest.find("';").or_else(|| rest.strip_suffix('\'').map(str::len))?;
    let title = rest[..end].trim();
    (!title.is_empty()).then(|| title.chars().filter(|c| !c.is_control()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_read_from_its_block() {
        assert_eq!(stream_title_of(b"StreamTitle='An Artist - A Song';StreamUrl='';\0\0\0"), Some("An Artist - A Song".into()));
        assert_eq!(stream_title_of(b"StreamTitle='It's Fine - Don't';\0\0"), Some("It's Fine - Don't".into()));
        assert_eq!(stream_title_of(b"StreamTitle='Last one'"), Some("Last one".into()));
        assert_eq!(stream_title_of(b"StreamTitle='';\0\0"), None);
        assert_eq!(stream_title_of(b"\0\0\0\0"), None);
        assert_eq!(stream_title_of(b"StreamTitle='Caf\xe9 del Mar';"), Some("Caf\u{e9} del Mar".into()));
    }

    /// `audio` with a metadata block after every `interval` bytes, as a station sends it.
    fn framed(audio: &[u8], interval: usize, blocks: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, chunk) in audio.chunks(interval).enumerate() {
            out.extend_from_slice(chunk);
            if chunk.len() == interval {
                match blocks.get(i).filter(|b| !b.is_empty()) {
                    Some(block) => {
                        let padded = block.len().div_ceil(16) * 16;
                        out.push((padded / 16) as u8);
                        out.extend_from_slice(block.as_bytes());
                        out.resize(out.len() + padded - block.len(), 0);
                    }
                    None => out.push(0),
                }
            }
        }
        out
    }

    #[test]
    fn metadata_is_taken_out_and_the_audio_comes_through_whole() {
        let audio: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let wire = framed(&audio, 100, &["StreamTitle='First';", "", "StreamTitle='Second - Two';StreamUrl='x';"]);
        assert!(wire.len() > audio.len());
        let titles = Arc::new(Mutex::new(Vec::new()));
        let seen = titles.clone();
        let mut icy = Icy::new(io::Cursor::new(wire), 100, move |t| seen.lock().unwrap().push(t));
        let mut out = Vec::new();
        // In odd-sized reads, so a block can fall between them.
        let mut buf = [0u8; 37];
        loop {
            let n = icy.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out, audio);
        assert_eq!(*titles.lock().unwrap(), ["First", "Second - Two"]);
    }

    #[test]
    fn a_stream_without_metadata_passes_through() {
        let mut icy = Icy::new(io::Cursor::new(vec![1u8, 2, 3, 4]), 0, |_| panic!("no title"));
        let mut out = Vec::new();
        icy.read_to_end(&mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4]);
    }

    #[test]
    fn a_stream_cut_inside_a_block_ends_cleanly() {
        let mut wire = framed(&[7u8; 100], 100, &["StreamTitle='Cut';"]);
        wire.truncate(wire.len() - 5);
        let mut icy = Icy::new(io::Cursor::new(wire), 100, |_| {});
        let mut out = Vec::new();
        icy.read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), 100);
    }

    #[test]
    fn a_live_stream_does_not_seek() {
        let (_tx, rx) = mpsc::channel(1);
        let mut read = LiveRead { icy: Icy::new(ChannelRead { rx, chunk: Bytes::new() }, 0, |_| {}) };
        assert!(read.seek(SeekFrom::Start(5)).is_err());
        assert!(read.stream_position().is_ok());
    }
}

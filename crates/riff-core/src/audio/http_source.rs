use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_RANGE, RANGE};
use reqwest::StatusCode;
use symphonia::core::io::MediaSource;
use tokio::sync::{watch, Notify};

use crate::CoreError;

const DEFAULT_BUFFER_CAPACITY: usize = 256 * 1024;
const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How often an open that is waiting on the network looks at its deadline and cancel check.
const OPEN_POLL: Duration = Duration::from_millis(50);

/// A check, made while a stream is being opened, for a play that has been replaced.
#[derive(Clone)]
pub struct Cancel(Arc<dyn Fn() -> bool + Send + Sync>);

impl Cancel {
    pub fn new(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    /// A check that never cancels.
    pub fn never() -> Self {
        Self::new(|| false)
    }

    pub fn is_cancelled(&self) -> bool {
        (self.0)()
    }
}

impl std::fmt::Debug for Cancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancel")
    }
}

/// Configuration for [`HttpMediaSource`].
#[derive(Debug, Clone)]
pub struct HttpSourceConfig {
    /// Maximum number of unread bytes kept in the in-memory ring/deque buffer.
    pub buffer_capacity: usize,
    /// Byte size per Range request when the server supports Range reads.
    pub chunk_size: usize,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Per-read / per-chunk HTTP timeout.
    pub read_timeout: Duration,
    /// Loopback, private or link-local addresses (with port) a stream may still reach. Streams
    /// from public sources never go there; this is empty except where a test serves audio locally.
    pub allow_addrs: Vec<SocketAddr>,
    /// The most time opening and probing a stream may take altogether. A server that trickles
    /// bytes would otherwise hold the open (and its thread) for as long as it likes.
    pub open_timeout: Duration,
    /// Ends the open early when it says so (the play was replaced).
    pub open_cancel: Option<Cancel>,
}

impl Default for HttpSourceConfig {
    fn default() -> Self {
        Self {
            buffer_capacity: DEFAULT_BUFFER_CAPACITY,
            chunk_size: DEFAULT_CHUNK_SIZE,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            allow_addrs: Vec::new(),
            open_timeout: DEFAULT_OPEN_TIMEOUT,
            open_cancel: None,
        }
    }
}

struct BufferState {
    data: VecDeque<u8>,
    buf_start: u64,
    cursor: u64,
    eof: bool,
    error: Option<String>,
    generation: u64,
    closed: bool,
}

/// While set, a read that has to wait gives up at the deadline or when cancelled.
struct OpenLimit {
    deadline: std::time::Instant,
    cancel: Option<Cancel>,
}

impl OpenLimit {
    fn exceeded(&self) -> bool {
        std::time::Instant::now() >= self.deadline
            || self.cancel.as_ref().is_some_and(Cancel::is_cancelled)
    }
}

struct StreamShared {
    limit: Mutex<Option<OpenLimit>>,
    state: Mutex<BufferState>,
    title: LiveTitle,
    condvar: Condvar,
    space_notify: Notify,
}

pub(super) type LiveTitle = Arc<Mutex<Option<String>>>;

/// Lifts the open limit of a stream that is now playing.
pub(super) struct OpenFinished(Arc<StreamShared>);

impl OpenFinished {
    pub(super) fn lift(&self) {
        *self.0.limit.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Streaming HTTP [`MediaSource`] for `symphonia`.
///
/// Uses bounded HTTP `Range` chunk requests when the upstream supports `206 Partial Content`,
/// enabling seeking without loading the whole file into memory. Falls back to forward-only
/// bounded buffering over a single streaming `200 OK` response when `Range` is unsupported.
pub struct HttpMediaSource {
    shared: Arc<StreamShared>,
    seekable: bool,
    total_len: Option<u64>,
    seek_tx: watch::Sender<(u64, u64, bool)>,
    worker: Option<JoinHandle<()>>,
    /// Peak observed buffer length (used to verify bounded memory in tests).
    #[cfg(test)]
    max_observed_buffer: Arc<std::sync::atomic::AtomicUsize>,
}

impl HttpMediaSource {
    /// Opens an HTTP/HTTPS stream URL with optional headers and bounded buffering config.
    pub fn open(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: HttpSourceConfig,
    ) -> Result<Self, CoreError> {
        Self::open_with_policy(url, headers, config, false, None)
    }

    pub(crate) fn open_authenticated(
        url: &str,
        headers: &BTreeMap<String, String>,
        authorization: Option<&HeaderValue>,
        config: HttpSourceConfig,
    ) -> Result<Self, CoreError> {
        Self::open_with_policy(url, headers, config, true, authorization)
    }

    fn open_with_policy(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: HttpSourceConfig,
        authenticated: bool,
        authorization: Option<&HeaderValue>,
    ) -> Result<Self, CoreError> {
        let parsed = url::Url::parse(url)
            .map_err(|err| CoreError::InvalidTarget(format!("invalid stream URL: {err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::InvalidTarget(format!(
                "unsupported stream scheme '{}'",
                parsed.scheme()
            )));
        }

        if !authenticated {
            crate::netrule::check_url(&parsed, &config.allow_addrs)?;
        }

        let buffer_capacity = config.buffer_capacity.max(1024);
        let chunk_size = config.chunk_size.clamp(512, buffer_capacity);
        let mut custom_headers = build_header_map(headers)?;
        if let Some(authorization) = authorization {
            custom_headers.insert(AUTHORIZATION, authorization.clone());
        }

        let limit = OpenLimit {
            deadline: std::time::Instant::now() + config.open_timeout,
            cancel: config.open_cancel.clone(),
        };
        let shared = Arc::new(StreamShared {
            limit: Mutex::new(Some(limit)),
            state: Mutex::new(BufferState {
                data: VecDeque::with_capacity(buffer_capacity.min(chunk_size * 2)),
                buf_start: 0,
                cursor: 0,
                eof: false,
                error: None,
                generation: 0,
                closed: false,
            }),
            condvar: Condvar::new(),
            space_notify: Notify::new(),
            title: Arc::new(Mutex::new(None)),
        });

        let (seek_tx, seek_rx) = watch::channel((0u64, 0u64, false));
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<InitInfo, CoreError>>(1);
        let worker_shared = Arc::clone(&shared);

        let url_owned = url.to_string();
        let worker = thread::Builder::new()
            .name("riff-http-stream".to_string())
            .spawn(move || {
                run_fetcher_thread(
                    url_owned,
                    custom_headers,
                    authenticated,
                    buffer_capacity,
                    chunk_size,
                    config.connect_timeout,
                    config.read_timeout,
                    config.allow_addrs,
                    worker_shared,
                    seek_rx,
                    init_tx,
                );
            })
            .map_err(|err| CoreError::Network(format!("failed to spawn stream thread: {err}")))?;

        let init = loop {
            match init_rx.recv_timeout(OPEN_POLL) {
                Ok(Ok(info)) => break info,
                Ok(Err(err)) => {
                    let _ = seek_tx.send((0, 0, true));
                    let _ = worker.join();
                    return Err(err);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let exceeded = shared
                        .limit
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .is_some_and(OpenLimit::exceeded);
                    if exceeded {
                        // The fetcher is waiting on the server: tell it to stop, then reap it.
                        let _ = seek_tx.send((0, 0, true));
                        let _ = worker.join();
                        return Err(CoreError::Network(
                            "timed out opening the HTTP stream".to_string(),
                        ));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = worker.join();
                    return Err(CoreError::Network(
                        "HTTP stream worker exited during open".to_string(),
                    ));
                }
            }
        };

        Ok(Self {
            shared,
            seekable: init.seekable,
            total_len: init.total_len,
            seek_tx,
            worker: Some(worker),
            #[cfg(test)]
            max_observed_buffer: init.max_observed_buffer,
        })
    }

    /// Returns the currently known byte position.
    pub fn position(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cursor
    }

    pub(super) fn live_title(&self) -> LiveTitle {
        Arc::clone(&self.shared.title)
    }

    /// Ends the open limit: called once the stream has been opened and probed.
    pub(super) fn open_finished(&self) -> OpenFinished {
        OpenFinished(Arc::clone(&self.shared))
    }
}

impl Drop for HttpMediaSource {
    fn drop(&mut self) {
        {
            let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.generation = guard.generation.wrapping_add(1);
            self.shared.condvar.notify_all();
        }
        let _ = self.seek_tx.send((u64::MAX, 0, true));
        self.shared.space_notify.notify_waiters();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl MediaSource for HttpMediaSource {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.total_len
    }
}

impl Read for HttpMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let unread_start = guard.cursor.saturating_sub(guard.buf_start) as usize;
            let available = guard.data.len().saturating_sub(unread_start);
            if available > 0 {
                let to_copy = available.min(buf.len());
                copy_from_deque(&guard.data, unread_start, &mut buf[..to_copy]);
                guard.cursor += to_copy as u64;

                let drain_count = guard.cursor.saturating_sub(guard.buf_start) as usize;
                if drain_count > 0 {
                    let drain_actual = drain_count.min(guard.data.len());
                    guard.data.drain(..drain_actual);
                    guard.buf_start += drain_actual as u64;
                }

                self.shared.space_notify.notify_one();
                return Ok(to_copy);
            }

            if let Some(ref err) = guard.error {
                return Err(io::Error::other(err.clone()));
            }

            if guard.eof || guard.closed {
                return Ok(0);
            }

            let limited = self
                .shared
                .limit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(OpenLimit::exceeded);
            match limited {
                Some(true) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "opening the HTTP stream took too long or was cancelled",
                    ));
                }
                Some(false) => {
                    guard = self
                        .shared
                        .condvar
                        .wait_timeout(guard, OPEN_POLL)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                None => {
                    guard = self
                        .shared
                        .condvar
                        .wait(guard)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

impl Seek for HttpMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = match pos {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(delta) => guard
                .cursor
                .checked_add_signed(delta)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?,
            SeekFrom::End(delta) => {
                let len = self.total_len.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "cannot seek from end when stream length is unknown",
                    )
                })?;
                len.checked_add_signed(delta).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "seek before start")
                })?
            }
        };

        if target == guard.cursor {
            return Ok(target);
        }

        let buf_end = guard.buf_start + guard.data.len() as u64;
        if target >= guard.buf_start && target < buf_end {
            guard.cursor = target;
            return Ok(target);
        }

        if !self.seekable {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "HTTP server does not support Range requests",
            ));
        }

        guard.generation = guard.generation.wrapping_add(1);
        let new_gen = guard.generation;
        guard.data.clear();
        guard.buf_start = target;
        guard.cursor = target;
        guard.error = None;
        guard.eof = self.total_len.is_some_and(|len| target >= len);
        self.shared.condvar.notify_all();
        drop(guard);

        let _ = self.seek_tx.send((new_gen, target, false));
        Ok(target)
    }
}

struct InitInfo {
    seekable: bool,
    total_len: Option<u64>,
    #[cfg(test)]
    max_observed_buffer: Arc<std::sync::atomic::AtomicUsize>,
}

#[allow(clippy::too_many_arguments)]
fn run_fetcher_thread(
    url: String,
    headers: HeaderMap,
    authenticated: bool,
    buffer_capacity: usize,
    chunk_size: usize,
    connect_timeout: Duration,
    read_timeout: Duration,
    allow_addrs: Vec<SocketAddr>,
    shared: Arc<StreamShared>,
    mut seek_rx: watch::Receiver<(u64, u64, bool)>,
    init_tx: mpsc::SyncSender<Result<InitInfo, CoreError>>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = init_tx.send(Err(CoreError::Network(format!(
                "failed to create HTTP stream runtime: {err}"
            ))));
            return;
        }
    };

    rt.block_on(async move {
        let mut client = reqwest::Client::builder()
            .user_agent("riff/0.1")
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout);
        if authenticated {
            client = client
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy();
        } else {
            client = crate::netrule::guard(client, allow_addrs);
        }
        let client = match client.build() {
            Ok(c) => c,
            Err(err) => {
                let _ = init_tx.send(Err(CoreError::Network(format!(
                    "failed to build HTTP stream client: {err}"
                ))));
                return;
            }
        };

        #[cfg(test)]
        let max_observed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // Initial probe with Range: bytes=0-<chunk_size-1>.
        let range_val = format!("bytes=0-{}", chunk_size - 1);
        let live = headers.contains_key("icy-metadata");
        let mut request = client.get(&url).headers(headers.clone());
        if !live {
            request = request.header(RANGE, range_val);
        }
        // A closed source (an open that gave up, or a dropped player) stops a request that is
        // still waiting for the server.
        let sent = tokio::select! {
            sent = request.send() => sent,
            _ = seek_rx.changed() => return,
        };
        let initial_resp = match sent {
            Ok(resp) => resp,
            Err(err) => {
                let _ = init_tx.send(Err(map_reqwest_error(err)));
                return;
            }
        };

        let status = initial_resp.status();
        if status == StatusCode::NOT_FOUND {
            let _ = init_tx.send(Err(CoreError::NotFound(
                "HTTP stream returned 404".to_string(),
            )));
            return;
        }

        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            let total_len = parse_content_range_total(initial_resp.headers().get(CONTENT_RANGE));
            if total_len == Some(0) {
                {
                    let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.eof = true;
                    shared.condvar.notify_all();
                }
                let _ = init_tx.send(Ok(InitInfo {
                    seekable: true,
                    total_len: Some(0),
                    #[cfg(test)]
                    max_observed_buffer: max_observed,
                }));
                return;
            }
            let _ = init_tx.send(Err(CoreError::Network(
                "HTTP stream returned 416".to_string(),
            )));
            return;
        }

        if !status.is_success() {
            let _ = init_tx.send(Err(stream_status_error(status)));
            return;
        }

        if status == StatusCode::PARTIAL_CONTENT && !live {
            let total_len = parse_content_range_total(initial_resp.headers().get(CONTENT_RANGE));
            // A closed source stops a first chunk the server is sitting on.
            let first = tokio::select! {
                first = tokio::time::timeout(read_timeout, initial_resp.bytes()) => first,
                _ = seek_rx.changed() => return,
            };
            let first_bytes = match first {
                Ok(Ok(b)) => b,
                Ok(Err(err)) => {
                    let _ = init_tx.send(Err(map_reqwest_error(err)));
                    return;
                }
                Err(_) => {
                    let _ = init_tx.send(Err(CoreError::Network(
                        "timed out reading the first HTTP stream chunk".to_string(),
                    )));
                    return;
                }
            };

            let first_len = first_bytes.len() as u64;
            let is_eof =
                first_bytes.is_empty() || total_len.is_some_and(|total| first_len >= total);

            {
                let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let push_len = first_bytes.len().min(buffer_capacity);
                guard.data.extend(&first_bytes[..push_len]);
                #[cfg(test)]
                record_max(&max_observed, guard.data.len());
                if is_eof {
                    guard.eof = true;
                }
                shared.condvar.notify_all();
            }

            if init_tx
                .send(Ok(InitInfo {
                    seekable: true,
                    total_len,
                    #[cfg(test)]
                    max_observed_buffer: Arc::clone(&max_observed),
                }))
                .is_err()
            {
                return;
            }

            range_fetch_loop(
                &client,
                &url,
                &headers,
                buffer_capacity,
                chunk_size,
                read_timeout,
                total_len,
                first_len,
                is_eof,
                &shared,
                &mut seek_rx,
                #[cfg(test)]
                &max_observed,
            )
            .await;
        } else {
            // Server ignored Range and returned 200 OK -> forward-only bounded stream.
            let total_len = if live {
                None
            } else {
                initial_resp.content_length()
            };
            let icy = live
                .then(|| {
                    initial_resp
                        .headers()
                        .get("icy-metaint")?
                        .to_str()
                        .ok()?
                        .parse::<usize>()
                        .ok()
                })
                .flatten()
                .filter(|interval| *interval > 0)
                .map(Icy::new);
            if init_tx
                .send(Ok(InitInfo {
                    seekable: false,
                    total_len,
                    #[cfg(test)]
                    max_observed_buffer: Arc::clone(&max_observed),
                }))
                .is_err()
            {
                return;
            }

            forward_stream_loop(
                initial_resp,
                icy,
                buffer_capacity,
                &shared,
                &mut seek_rx,
                #[cfg(test)]
                &max_observed,
            )
            .await;
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn range_fetch_loop(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    buffer_capacity: usize,
    chunk_size: usize,
    read_timeout: Duration,
    total_len: Option<u64>,
    initial_next_offset: u64,
    initial_eof: bool,
    shared: &Arc<StreamShared>,
    seek_rx: &mut watch::Receiver<(u64, u64, bool)>,
    #[cfg(test)] max_observed: &Arc<std::sync::atomic::AtomicUsize>,
) {
    let mut current_gen: u64 = 0;
    let mut next_offset: u64 = initial_next_offset;
    let mut reached_eof: bool = initial_eof;

    loop {
        if let Some((gen, offset, closed)) = take_latest_watch(seek_rx, current_gen) {
            if closed {
                return;
            }
            current_gen = gen;
            next_offset = offset;
            reached_eof = total_len.is_some_and(|t| next_offset >= t);
        }

        if is_closed(shared) {
            return;
        }

        if reached_eof {
            if seek_rx.changed().await.is_err() {
                return;
            }
            let (gen, offset, closed) = *seek_rx.borrow_and_update();
            if closed {
                return;
            }
            current_gen = gen;
            next_offset = offset;
            reached_eof = total_len.is_some_and(|t| next_offset >= t);
            continue;
        }

        let buffered_len = {
            let guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return;
            }
            if guard.generation != current_gen {
                0
            } else {
                guard.data.len()
            }
        };

        let free_space = buffer_capacity.saturating_sub(buffered_len);
        if free_space == 0 || (free_space < chunk_size && buffered_len > 0) {
            tokio::select! {
                _ = shared.space_notify.notified() => continue,
                res = seek_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                    let (gen, offset, closed) = *seek_rx.borrow_and_update();
                    if closed {
                        return;
                    }
                    current_gen = gen;
                    next_offset = offset;
                    reached_eof = total_len.is_some_and(|t| next_offset >= t);
                    continue;
                }
            }
        }

        let req_len = free_space.min(chunk_size) as u64;
        let end = match total_len {
            Some(total) => {
                if next_offset >= total {
                    reached_eof = true;
                    continue;
                }
                (next_offset + req_len - 1).min(total - 1)
            }
            None => next_offset + req_len - 1,
        };
        let range_header = format!("bytes={next_offset}-{end}");

        let fetch_fut = async {
            let resp = client
                .get(url)
                .headers(headers.clone())
                .header(RANGE, range_header)
                .timeout(read_timeout)
                .send()
                .await
                .map_err(map_reqwest_error)?;

            let status = resp.status();
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                return Ok(None);
            }
            if status != StatusCode::PARTIAL_CONTENT && !status.is_success() {
                return Err(stream_status_error(status));
            }
            let bytes = resp.bytes().await.map_err(map_reqwest_error)?;
            Ok(Some(bytes))
        };

        let chunk_res = tokio::select! {
            res = fetch_fut => res,
            changed = seek_rx.changed() => {
                if changed.is_err() {
                    return;
                }
                let (gen, offset, closed) = *seek_rx.borrow_and_update();
                if closed {
                    return;
                }
                current_gen = gen;
                next_offset = offset;
                reached_eof = total_len.is_some_and(|t| next_offset >= t);
                continue;
            }
        };

        match chunk_res {
            Ok(None) => {
                let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.generation == current_gen {
                    guard.eof = true;
                    shared.condvar.notify_all();
                }
                reached_eof = true;
            }
            Ok(Some(bytes)) => {
                if bytes.is_empty() {
                    let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.generation == current_gen {
                        guard.eof = true;
                        shared.condvar.notify_all();
                    }
                    reached_eof = true;
                    continue;
                }

                let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.closed {
                    return;
                }
                if guard.generation != current_gen {
                    continue;
                }
                let room = buffer_capacity.saturating_sub(guard.data.len());
                let take = bytes.len().min(room);
                guard.data.extend(&bytes[..take]);
                #[cfg(test)]
                record_max(max_observed, guard.data.len());
                next_offset += take as u64;
                if total_len.is_some_and(|t| next_offset >= t) {
                    guard.eof = true;
                    reached_eof = true;
                }
                shared.condvar.notify_all();
            }
            Err(err) => {
                let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.generation == current_gen {
                    guard.error = Some(err.to_string());
                    shared.condvar.notify_all();
                }
                reached_eof = true;
            }
        }
    }
}

async fn forward_stream_loop(
    mut resp: reqwest::Response,
    mut icy: Option<Icy>,
    buffer_capacity: usize,
    shared: &Arc<StreamShared>,
    seek_rx: &mut watch::Receiver<(u64, u64, bool)>,
    #[cfg(test)] max_observed: &Arc<std::sync::atomic::AtomicUsize>,
) {
    loop {
        if is_closed(shared) {
            return;
        }

        let buffered_len = shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .data
            .len();

        if buffered_len >= buffer_capacity {
            tokio::select! {
                _ = shared.space_notify.notified() => continue,
                res = seek_rx.changed() => {
                    if res.is_err() || seek_rx.borrow_and_update().2 {
                        return;
                    }
                    continue;
                }
            }
        }

        let next_chunk = tokio::select! {
            chunk = resp.chunk() => chunk,
            res = seek_rx.changed() => {
                if res.is_err() || seek_rx.borrow_and_update().2 {
                    return;
                }
                continue;
            }
        };

        match next_chunk {
            Ok(Some(bytes)) => {
                let audio;
                let bytes = if let Some(icy) = &mut icy {
                    audio = icy.audio(&bytes, &shared.title);
                    audio.as_slice()
                } else {
                    bytes.as_ref()
                };
                let mut offset = 0;
                while offset < bytes.len() {
                    let pushed = {
                        let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.closed {
                            return;
                        }
                        let room = buffer_capacity.saturating_sub(guard.data.len());
                        if room > 0 {
                            let take = (bytes.len() - offset).min(room);
                            guard.data.extend(&bytes[offset..offset + take]);
                            #[cfg(test)]
                            record_max(max_observed, guard.data.len());
                            offset += take;
                            shared.condvar.notify_all();
                            true
                        } else {
                            false
                        }
                    };
                    if !pushed {
                        tokio::select! {
                            _ = shared.space_notify.notified() => {}
                            res = seek_rx.changed() => {
                                if res.is_err() || seek_rx.borrow_and_update().2 {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.eof = true;
                shared.condvar.notify_all();
                return;
            }
            Err(err) => {
                let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.error = Some(err.to_string());
                shared.condvar.notify_all();
                return;
            }
        }
    }
}

struct Icy {
    interval: usize,
    audio_left: usize,
    metadata_left: usize,
    metadata: Vec<u8>,
}

impl Icy {
    fn new(interval: usize) -> Self {
        Self {
            interval,
            audio_left: interval,
            metadata_left: 0,
            metadata: Vec::new(),
        }
    }

    fn audio(&mut self, mut bytes: &[u8], title: &LiveTitle) -> Vec<u8> {
        let mut audio = Vec::with_capacity(bytes.len());
        while !bytes.is_empty() {
            if self.audio_left > 0 {
                let take = bytes.len().min(self.audio_left);
                audio.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
                self.audio_left -= take;
            } else if self.metadata_left > 0 {
                let take = bytes.len().min(self.metadata_left);
                self.metadata.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
                self.metadata_left -= take;
                if self.metadata_left == 0 {
                    let metadata = String::from_utf8_lossy(&self.metadata);
                    if let Some((_, value)) = metadata.split_once("StreamTitle='") {
                        if let Some((value, _)) = value.split_once("';") {
                            let value = crate::text::clean_text(value);
                            *title.lock().unwrap_or_else(|err| err.into_inner()) =
                                (!value.is_empty()).then_some(value);
                        }
                    }
                    self.metadata.clear();
                    self.audio_left = self.interval;
                }
            } else {
                self.metadata_left = usize::from(bytes[0]) * 16;
                bytes = &bytes[1..];
                if self.metadata_left == 0 {
                    self.audio_left = self.interval;
                }
            }
        }
        audio
    }
}

#[cfg(test)]
#[test]
fn icy_metadata_can_span_arbitrary_http_chunks() {
    let mut icy = Icy::new(2);
    let title = Arc::new(Mutex::new(None));
    let wire = *b"ab\x01StreamTitle='x';cd\x00ef";
    let audio: Vec<_> = wire
        .into_iter()
        .flat_map(|byte| icy.audio(&[byte], &title))
        .collect();
    assert_eq!(audio, b"abcdef");
    assert_eq!(title.lock().unwrap().as_deref(), Some("x"));
}

fn take_latest_watch(
    seek_rx: &mut watch::Receiver<(u64, u64, bool)>,
    current_gen: u64,
) -> Option<(u64, u64, bool)> {
    if seek_rx.has_changed().unwrap_or(false) {
        let val = *seek_rx.borrow_and_update();
        if val.2 || val.0 != current_gen {
            return Some(val);
        }
    }
    None
}

fn is_closed(shared: &Arc<StreamShared>) -> bool {
    shared
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .closed
}

fn copy_from_deque(deque: &VecDeque<u8>, start: usize, dst: &mut [u8]) {
    let (front, back) = deque.as_slices();
    let mut needed = dst.len();
    let mut dst_pos = 0;

    if start < front.len() {
        let take = (front.len() - start).min(needed);
        dst[..take].copy_from_slice(&front[start..start + take]);
        dst_pos += take;
        needed -= take;
        if needed > 0 {
            dst[dst_pos..dst_pos + needed].copy_from_slice(&back[..needed]);
        }
    } else {
        let back_start = start - front.len();
        dst[..needed].copy_from_slice(&back[back_start..back_start + needed]);
    }
}

fn build_header_map(headers: &BTreeMap<String, String>) -> Result<HeaderMap, CoreError> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
            CoreError::InvalidTarget(format!("invalid HTTP header name '{k}': {err}"))
        })?;
        let value = HeaderValue::from_str(v).map_err(|err| {
            CoreError::InvalidTarget(format!("invalid HTTP header value for '{k}': {err}"))
        })?;
        map.insert(name, value);
    }
    Ok(map)
}

/// Parses the total byte length from an HTTP `Content-Range` header (e.g. `bytes 0-10/1024`).
fn parse_content_range_total(header: Option<&HeaderValue>) -> Option<u64> {
    let raw = header?.to_str().ok()?.trim();
    let (_, range_spec) = raw.split_once(' ')?;
    let (_, total_part) = range_spec.trim().split_once('/')?;
    let total_str = total_part.trim();
    if total_str == "*" {
        None
    } else {
        total_str.parse::<u64>().ok()
    }
}

fn stream_status_error(status: StatusCode) -> CoreError {
    CoreError::Network(format!("HTTP stream returned {status}"))
}

fn map_reqwest_error(err: reqwest::Error) -> CoreError {
    if crate::netrule::was_refused(&err) {
        CoreError::InvalidTarget(crate::netrule::Refused.to_string())
    } else if err.is_timeout() {
        CoreError::Network("HTTP stream timed out".to_string())
    } else {
        CoreError::Network(format!("HTTP stream error: {}", err.without_url()))
    }
}

#[cfg(test)]
fn record_max(max_observed: &std::sync::atomic::AtomicUsize, current: usize) {
    max_observed.fetch_max(current, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use reqwest::header::CONTENT_RANGE;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    struct RangeResponder {
        data: Vec<u8>,
        request_count: Arc<AtomicUsize>,
    }

    impl Respond for RangeResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            self.request_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let total = self.data.len();
            if let Some(range_hdr) = request.headers.get("range").and_then(|v| v.to_str().ok()) {
                if let Some(spec) = range_hdr.strip_prefix("bytes=") {
                    if let Some((start_s, end_s)) = spec.split_once('-') {
                        let start: usize = start_s.parse().unwrap_or(0);
                        let end: usize = if end_s.is_empty() {
                            total.saturating_sub(1)
                        } else {
                            end_s.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                        };
                        if start >= total || start > end {
                            return ResponseTemplate::new(416)
                                .insert_header(CONTENT_RANGE, format!("bytes */{total}"));
                        }
                        return ResponseTemplate::new(206)
                            .insert_header("Accept-Ranges", "bytes")
                            .insert_header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                            .set_body_bytes(self.data[start..=end].to_vec());
                    }
                }
            }
            ResponseTemplate::new(200).set_body_bytes(self.data.clone())
        }
    }

    #[test]
    fn http_media_source_bounds_buffer_and_supports_range_seek() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        // 256 KiB synthetic pattern payload, larger than the 8 KiB buffer capacity.
        let total_size = 256 * 1024usize;
        let payload: Vec<u8> = (0..total_size).map(|i| (i % 251) as u8).collect();
        let req_count = Arc::new(AtomicUsize::new(0));

        rt.block_on(async {
            Mock::given(method("GET"))
                .and(path("/audio.bin"))
                .respond_with(RangeResponder {
                    data: payload.clone(),
                    request_count: Arc::clone(&req_count),
                })
                .mount(&server)
                .await;
        });

        let config = HttpSourceConfig {
            buffer_capacity: 8 * 1024,
            chunk_size: 4 * 1024,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(5),
            allow_addrs: vec![*server.address()],
            ..HttpSourceConfig::default()
        };

        let url = format!("{}/audio.bin", server.uri());
        let mut source = HttpMediaSource::open(&url, &BTreeMap::new(), config).unwrap();
        assert!(source.is_seekable());
        assert_eq!(source.byte_len(), Some(total_size as u64));

        let mut head = [0u8; 512];
        source.read_exact(&mut head).unwrap();
        assert_eq!(&head[..], &payload[..512]);

        // Seek far forward to 200 KiB.
        let pos = source.seek(SeekFrom::Start(200 * 1024)).unwrap();
        assert_eq!(pos, 200 * 1024);

        let mut tail_slice = [0u8; 1024];
        source.read_exact(&mut tail_slice).unwrap();
        assert_eq!(&tail_slice[..], &payload[200 * 1024..200 * 1024 + 1024]);

        // Seek backward to 10 KiB.
        let pos_back = source.seek(SeekFrom::Start(10 * 1024)).unwrap();
        assert_eq!(pos_back, 10 * 1024);
        let mut mid = [0u8; 256];
        source.read_exact(&mut mid).unwrap();
        assert_eq!(&mid[..], &payload[10 * 1024..10 * 1024 + 256]);

        let peak = source
            .max_observed_buffer
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(peak <= 8 * 1024, "buffer exceeded capacity: {peak} > 8192");
    }

    #[test]
    fn http_media_source_falls_back_to_forward_only_without_range() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let total_size = 64 * 1024usize;
        let payload: Vec<u8> = (0..total_size).map(|i| (i % 199) as u8).collect();

        rt.block_on(async {
            Mock::given(method("GET"))
                .and(path("/stream.bin"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
                .mount(&server)
                .await;
        });

        let config = HttpSourceConfig {
            buffer_capacity: 8 * 1024,
            chunk_size: 4 * 1024,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(5),
            allow_addrs: vec![*server.address()],
            ..HttpSourceConfig::default()
        };

        let url = format!("{}/stream.bin", server.uri());
        let mut source = HttpMediaSource::open(&url, &BTreeMap::new(), config).unwrap();
        assert!(!source.is_seekable());
        assert_eq!(source.byte_len(), Some(total_size as u64));

        // Seeking beyond the buffer fails cleanly with Unsupported.
        let err = source.seek(SeekFrom::Start(50 * 1024)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);

        // Sequential reading still reads all bytes completely while bounding buffer.
        let mut read_all = Vec::new();
        source.read_to_end(&mut read_all).unwrap();
        assert_eq!(read_all, payload);

        let peak = source
            .max_observed_buffer
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            peak <= 8 * 1024,
            "forward-only buffer exceeded capacity: {peak} > 8192"
        );
    }
}

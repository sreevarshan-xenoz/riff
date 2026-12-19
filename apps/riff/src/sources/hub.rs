//! The other sources as one thing: which are ready and why one isn't, searching them
//! together or one at a time, and resolving a song to where its audio is.
//!
//! The catalogs themselves are `riff-core`'s. This holds the app's side: settings and
//! secrets in, a registry built from them, and a verdict per source that is either
//! ready or a reason a listener can act on. A source that isn't set up isn't an error.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use riff_core::CoreError;
use riff_core::source::{CoverArt, JellyfinConfig, Partial, ServerConfig, SourceRegistry, SourcesConfig, StreamSpec, SubsonicConfig, TrackRef, YtDlpConfig};

use super::settings::{self, SecretStore, Secrets, Settings};
use super::{ALL, ARCHIVE, AUDIUS, BANDCAMP, CCMIXTER, JAMENDO, JELLYFIN, LOCAL, PODCAST, RADIO, SOUNDCLOUD, SUBSONIC, YTDLP};

pub type Spawn = Arc<dyn Fn(Pin<Box<dyn Future<Output = ()> + Send>>) + Send + Sync>;

/// How the other sources' requests are limited: one that is slower leaves the rest of its
/// shelf out, not YouTube Music's results.
pub const SEARCH_WITHIN: Duration = Duration::from_secs(6);

/// Why a source can't be used now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    /// The listener turned it off.
    Off,
    /// The app's own proxy isn't used by these sources yet, so they stay off rather than
    /// reach the network around it.
    Proxy,
    /// Local music: no folder was added.
    NoFolders,
    /// A server: no address, or no login, was given.
    NoServer,
    /// Jamendo: no client id was given.
    NoClientId,
    /// This source runs yt-dlp, which isn't installed.
    NoYtDlp,
    /// What the catalog itself says.
    Other(String),
}

impl Why {
    /// The reason as the control API gives it, in English.
    pub fn english(&self) -> String {
        match self {
            Self::Off => "turned off in Riff's settings".into(),
            Self::Proxy => "Riff's own proxy setting isn't used by this source yet; set the proxy to the system's to use it".into(),
            Self::NoFolders => "no music folder is added in Riff's settings".into(),
            Self::NoServer => "no server is set up in Riff's settings".into(),
            Self::NoClientId => "needs a Jamendo client id in Riff's settings".into(),
            Self::NoYtDlp => "needs yt-dlp, which isn't installed (put it on the PATH, or set RIFF_YTDLP_PATH to it)".into(),
            Self::Other(reason) => reason.clone(),
        }
    }
}

/// What a source's entry in `sources` and in Settings shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub name: &'static str,
    pub why: Option<Why>,
}

/// A failure, with the control API's error code for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn from_core(e: &CoreError) -> Self {
        let code = match e {
            CoreError::NotFound(_) => "not_found",
            CoreError::InvalidTarget(_) => "invalid_target",
            CoreError::SourceDisabled { .. } => "source_disabled",
            CoreError::SourceAuth { .. } => "source_auth",
            CoreError::UnknownSource(_) => "unknown_source",
            CoreError::Network(_) => "network_error",
            CoreError::Unseekable(_) => "unseekable",
            CoreError::NoTrack => "no_track",
            CoreError::Decode(_) => "decode_error",
            CoreError::Sink(_) => "sink_error",
            CoreError::Io(_) => "io_error",
        };
        // The catalogs' own messages don't carry addresses or credentials.
        Self::new(code, e.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// What one source answered to a search.
#[derive(Debug)]
pub struct Shelf {
    pub source: &'static str,
    pub state: ShelfState,
}

#[derive(Debug)]
pub enum ShelfState {
    Found(Vec<TrackRef>),
    /// What arrived, when some of the places the source asked (a show's feed) didn't:
    /// `missed` is how many.
    Partial { found: Vec<TrackRef>, missed: usize },
    /// Not ready (`why_not` says why): that isn't an error.
    Off,
    TimedOut,
    Failed(Error),
}

/// A folder's scan for the local index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scan {
    Running,
    Done(usize),
    Failed(String),
}

/// What to change of the secrets: `None` leaves one as it is, an empty text takes it away.
#[derive(Clone, Debug, Default)]
pub struct SecretsEdit {
    pub subsonic_password: Option<String>,
    pub jellyfin_token: Option<String>,
}

/// What the app can tell the hub about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Env {
    /// Requests go through a proxy of the app's own.
    pub proxied: bool,
    /// The yt-dlp `RIFF_YTDLP_PATH` names, else the one in the app's data folder, if there is one. Otherwise the PATH is tried.
    pub ytdlp: Option<PathBuf>,
}

/// Where the services are, for tests. Left empty, the real ones.
#[derive(Clone, Debug, Default)]
pub struct Endpoints {
    pub audius: Option<String>,
    pub archive: Option<String>,
    pub ccmixter: Option<String>,
    pub radio: Option<String>,
    pub podcast: Option<String>,
    pub jamendo: Option<String>,
}

impl Endpoints {
    /// The addresses (with port) these point at, which the sources' address rule would refuse
    /// when they are a local fake. Empty when none is set, as in the app.
    fn addrs(&self) -> Vec<std::net::SocketAddr> {
        [&self.audius, &self.archive, &self.ccmixter, &self.radio, &self.podcast, &self.jamendo]
            .into_iter()
            .flatten()
            .filter_map(|url| url::Url::parse(url).ok())
            .filter_map(|url| Some(std::net::SocketAddr::new(url.host_str()?.parse().ok()?, url.port_or_known_default()?)))
            .collect()
    }
}

pub type EnvFn = Arc<dyn Fn() -> Env + Send + Sync>;

/// The app's environment: its proxy, and the yt-dlp it uses.
pub fn app_env(dir: PathBuf) -> EnvFn {
    Arc::new(move || Env { proxied: !matches!(crate::proxy::active(), crate::proxy::Setting::System), ytdlp: ytdlp_path(&dir, std::env::var_os("RIFF_YTDLP_PATH")) })
}

/// The yt-dlp to run: the file `RIFF_YTDLP_PATH` names (the daemon reads it too, and the
/// README says it works), else the one the app keeps in its data folder. Neither: None,
/// and the PATH is tried.
pub fn ytdlp_path(dir: &Path, named: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let named = named.filter(|path| !path.is_empty()).map(PathBuf::from).filter(|path| path.is_file());
    named.or_else(|| Some(dir.join(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" })).filter(|bin| bin.is_file()))
}

struct State {
    settings: Settings,
    secrets: Secrets,
    env: Env,
    registry: Result<Arc<SourceRegistry>, String>,
}

pub struct Hub {
    dir: PathBuf,
    store: Arc<dyn SecretStore>,
    env: EnvFn,
    spawn: Spawn,
    wake: Arc<dyn Fn() + Send + Sync>,
    endpoints: Endpoints,
    state: RwLock<State>,
    /// Counts the registries built, so a scan of an old one doesn't report on the new.
    built: Arc<AtomicU64>,
    scans: Arc<Mutex<BTreeMap<String, Scan>>>,
}

impl Hub {
    pub fn new(dir: PathBuf, store: Arc<dyn SecretStore>, env: EnvFn, spawn: Spawn, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_endpoints(dir, store, env, spawn, wake, Endpoints::default())
    }

    pub fn with_endpoints(dir: PathBuf, store: Arc<dyn SecretStore>, env: EnvFn, spawn: Spawn, wake: Arc<dyn Fn() + Send + Sync>, endpoints: Endpoints) -> Self {
        let settings = settings::load(&dir);
        let secrets = store.load();
        let now = env();
        let registry = build(&dir, &settings, &secrets, &now, &endpoints);
        let hub = Self { dir, store, env, spawn, wake, endpoints, state: RwLock::new(State { settings, secrets, env: now, registry }), built: Arc::new(AtomicU64::new(1)), scans: Arc::default() };
        hub.rescan();
        hub
    }

    pub fn settings(&self) -> Settings {
        self.read().settings.clone()
    }

    /// Whether a password and a token are stored, for the window to say so without showing them.
    pub fn has_secrets(&self) -> (bool, bool) {
        let s = &self.read().secrets;
        (!s.subsonic_password.is_empty(), !s.jellyfin_token.is_empty())
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Use new settings: save them (and the secrets that changed), build the sources again,
    /// and scan the folders again if they are other ones.
    pub fn apply(&self, settings: Settings, edit: SecretsEdit) -> anyhow::Result<()> {
        let settings = settings.trimmed();
        let secrets = {
            let mut secrets = self.read().secrets.clone();
            if let Some(password) = edit.subsonic_password {
                secrets.subsonic_password = password.trim().to_owned();
            }
            if let Some(token) = edit.jellyfin_token {
                secrets.jellyfin_token = token.trim().to_owned();
            }
            secrets
        };
        if secrets != self.read().secrets {
            self.store.save(&secrets)?;
        }
        settings::save(&self.dir, &settings)?;
        let folders_changed = {
            let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
            let changed = state.settings.folders != settings.folders;
            state.env = (self.env)();
            state.registry = build(&self.dir, &settings, &secrets, &state.env, &self.endpoints);
            state.settings = settings;
            state.secrets = secrets;
            self.built.fetch_add(1, Ordering::Relaxed);
            changed
        };
        if folders_changed {
            self.rescan();
        }
        (self.wake)();
        Ok(())
    }

    /// Build the sources again if the app's surroundings changed: its proxy, or yt-dlp turning up.
    fn refresh(&self) {
        let now = (self.env)();
        if self.read().env == now {
            return;
        }
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.env != now {
            state.registry = build(&self.dir, &state.settings, &state.secrets, &now, &self.endpoints);
            state.env = now;
            self.built.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn registry(&self) -> Result<Arc<SourceRegistry>, Error> {
        self.refresh();
        self.read().registry.clone().map_err(|e| Error::new("source_disabled", e))
    }

    /// Scan the folders for the local index, each on its own in the background.
    fn rescan(&self) {
        let (folders, registry) = {
            let s = self.read();
            (s.settings.folders.clone(), s.registry.clone())
        };
        let built = self.built.load(Ordering::Relaxed);
        let mut scans = self.scans.lock().unwrap_or_else(|e| e.into_inner());
        scans.retain(|folder, _| folders.contains(folder));
        let Ok(registry) = registry else { return };
        for folder in folders {
            scans.insert(folder.clone(), Scan::Running);
            let (scans, registry, wake) = (self.scans.clone(), registry.clone(), self.wake.clone());
            let current = self.built.clone();
            (self.spawn)(Box::pin(async move {
                let result = registry.scan_local(std::path::Path::new(&folder)).await;
                // A newer build has its own scan going.
                if current.load(Ordering::Relaxed) != built {
                    return;
                }
                let scan = match result {
                    Ok(n) => {
                        log::info!("sources: {n} tracks in a music folder");
                        Scan::Done(n)
                    }
                    Err(e) => {
                        log::warn!("sources: a music folder can't be scanned: {e}");
                        Scan::Failed(e.to_string())
                    }
                };
                scans.lock().unwrap_or_else(|e| e.into_inner()).insert(folder, scan);
                wake();
            }));
        }
    }

    /// The folders' scans so far.
    pub fn scans(&self) -> BTreeMap<String, Scan> {
        self.scans.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether `name` can be used now, and why not if it can't.
    pub fn why_not(&self, name: &str) -> Option<Why> {
        self.refresh();
        let s = self.read();
        why_not(&s.settings, &s.secrets, &s.env, &s.registry, name)
    }

    pub fn statuses(&self) -> Vec<Status> {
        ALL.iter().map(|name| Status { name, why: self.why_not(name) }).collect()
    }

    /// A notice a source has for the listener the first time it is used.
    pub fn notice(&self, name: &str) -> Option<String> {
        let registry = self.registry().ok()?;
        registry.get(name)?.take_first_use_notice().map(str::to_owned)
    }

    /// Search one source. Not one that is ready: an error with the reason.
    pub async fn search(&self, name: &str, query: &str, limit: usize) -> Result<Vec<TrackRef>, Error> {
        Ok(self.search_partial(name, query, limit).await?.tracks)
    }

    /// [`search`](Self::search), also saying how many of the places the source asked had nothing to give.
    async fn search_partial(&self, name: &str, query: &str, limit: usize) -> Result<Partial, Error> {
        if let Some(why) = self.why_not(name) {
            return Err(Error::new("source_disabled", format!("source {name} is disabled: {}", why.english())));
        }
        let registry = self.registry()?;
        let provider = registry.get(name).ok_or_else(|| Error::new("unknown_source", format!("unknown source: {name}")))?;
        let mut found = provider.search_partial(query.trim(), limit).await.map_err(|e| Error::from_core(&e))?;
        found.tracks.truncate(limit);
        Ok(found)
    }

    /// Search every source that can be searched, at once, each given `within` to answer.
    /// A source that isn't ready is in the answer with why, not left out.
    pub async fn search_each(self: &Arc<Self>, query: &str, limit: usize, within: Duration) -> Vec<Shelf> {
        let mut shelves = Vec::new();
        let mut asked = tokio::task::JoinSet::new();
        for name in ALL.into_iter().filter(|name| super::searchable(name)) {
            if self.why_not(name).is_some() {
                shelves.push((name, ShelfState::Off));
                continue;
            }
            let (hub, query) = (self.clone(), query.to_owned());
            asked.spawn(async move {
                let state = match tokio::time::timeout(within, hub.search_partial(name, &query, limit)).await {
                    Ok(Ok(Partial { tracks, missed: 0 })) => ShelfState::Found(tracks),
                    Ok(Ok(Partial { tracks, missed })) => ShelfState::Partial { found: tracks, missed },
                    Ok(Err(e)) => ShelfState::Failed(e),
                    Err(_) => ShelfState::TimedOut,
                };
                (name, state)
            });
        }
        while let Some(done) = asked.join_next().await {
            if let Ok(done) = done {
                shelves.push(done);
            }
        }
        shelves.sort_by_key(|(name, _)| ALL.iter().position(|n| n == name));
        shelves.into_iter().map(|(source, state)| Shelf { source, state }).collect()
    }

    /// Where a song's audio is.
    pub async fn resolve(&self, track_id: &str) -> Result<StreamSpec, Error> {
        let track_id = track_id.trim();
        let name = super::source_of(track_id).ok_or_else(|| Error::new("invalid_target", "a track id is '<source>:<id>', as search returns it"))?;
        if let Some(why) = self.why_not(name) {
            return Err(Error::new("source_disabled", format!("source {name} is disabled: {}", why.english())));
        }
        let rest = &track_id[name.len() + 1..];
        // A page of a site yt-dlp reads: `bandcamp:https://…`, `soundcloud:https://…`, `ytdlp:https://…`.
        if matches!(name, BANDCAMP | SOUNDCLOUD | YTDLP) && (rest.starts_with("https://") || rest.starts_with("http://")) {
            return self.resolve_link(rest).await;
        }
        let spec = self.registry()?.resolve(track_id).await.map_err(|e| Error::from_core(&e))?;
        if name == LOCAL {
            self.ensure_in_folders(&spec.url)?;
        }
        Ok(spec)
    }

    /// A local file the player is asked for must be in a folder the listener added: the
    /// control API names songs by id, and no id is a way to any file on the computer.
    fn ensure_in_folders(&self, url: &str) -> Result<(), Error> {
        let outside = || Error::new("invalid_target", "that file is not in one of the music folders added in Riff's settings");
        let path = url::Url::parse(url).ok().and_then(|u| u.to_file_path().ok()).ok_or_else(outside)?;
        let path = std::fs::canonicalize(path).map_err(|_| Error::new("not_found", "that file isn't there"))?;
        let inside = self.read().settings.folders.iter().filter_map(|f| std::fs::canonicalize(f).ok()).any(|folder| path.starts_with(folder));
        if inside { Ok(()) } else { Err(outside()) }
    }

    /// A page of a streaming site, by its address: Bandcamp, SoundCloud and the other
    /// sites yt-dlp knows. Only what was named, never an address of a file or a folder.
    pub async fn resolve_link(&self, link: &str) -> Result<StreamSpec, Error> {
        if self.read().env.proxied {
            return Err(Error::new("source_disabled", format!("links are disabled: {}", Why::Proxy.english())));
        }
        self.registry()?.resolve_link(link).await.map_err(|e| Error::from_core(&e))
    }

    pub async fn cover_art(&self, track_id: &str) -> Result<CoverArt, Error> {
        let name = super::source_of(track_id).ok_or_else(|| Error::new("invalid_target", "a track id is '<source>:<id>', as search returns it"))?;
        if let Some(why) = self.why_not(name) {
            return Err(Error::new("source_disabled", format!("source {name} is disabled: {}", why.english())));
        }
        self.registry()?.cover_art(track_id).await.map_err(|e| Error::from_core(&e))
    }
}

fn why_not(settings: &Settings, secrets: &Secrets, env: &Env, registry: &Result<Arc<SourceRegistry>, String>, name: &str) -> Option<Why> {
    if !settings.is_on(name) {
        return Some(Why::Off);
    }
    // Their own clients don't take the app's proxy: a local folder needs no network.
    if env.proxied && name != LOCAL {
        return Some(Why::Proxy);
    }
    match name {
        LOCAL if settings.folders.is_empty() => return Some(Why::NoFolders),
        SUBSONIC if settings.subsonic_url.is_empty() || settings.subsonic_user.is_empty() || secrets.subsonic_password.is_empty() => return Some(Why::NoServer),
        JELLYFIN if settings.jellyfin_url.is_empty() || secrets.jellyfin_token.is_empty() => return Some(Why::NoServer),
        JAMENDO if settings.jamendo_client_id.is_empty() => return Some(Why::NoClientId),
        _ => {}
    }
    let registry = match registry {
        Ok(registry) => registry,
        Err(e) => return Some(Why::Other(e.clone())),
    };
    match registry.get(name) {
        None => Some(Why::Other("not in this build of Riff".into())),
        Some(provider) => provider.disabled_reason().map(|reason| if reason.contains("yt-dlp") { Why::NoYtDlp } else { Why::Other(reason) }),
    }
}

/// A short stable name for a list of folders, so each list has an index of its own and
/// one that was removed from the list leaves no tracks behind.
fn fingerprint(folders: &[String]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in folders.iter().flat_map(|f| f.bytes().chain(std::iter::once(0))) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn build(dir: &std::path::Path, settings: &Settings, secrets: &Secrets, env: &Env, endpoints: &Endpoints) -> Result<Arc<SourceRegistry>, String> {
    let mut config = SourcesConfig::default();
    let on = |name: &str| settings.is_on(name);
    let name = format!("sources-local-{}.sqlite3", fingerprint(&settings.folders));
    // The index of a folder list that is gone isn't kept.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.starts_with("sources-local-") && !file.starts_with(&name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    config.local_database = Some(dir.join(&name));
    config.allowed_stream_addrs = endpoints.addrs();
    config.audius.enabled = on(AUDIUS);
    if let Some(url) = &endpoints.audius {
        config.audius.base_url = Some(url.clone());
    }
    config.jamendo.enabled = on(JAMENDO);
    config.jamendo.client_id = Some(settings.jamendo_client_id.clone()).filter(|id| !id.is_empty());
    if let Some(url) = &endpoints.jamendo {
        config.jamendo.base_url = url.clone();
    }
    config.archive.enabled = on(ARCHIVE);
    if let Some(url) = &endpoints.archive {
        config.archive.base_url = url.clone();
    }
    // YouTube Music is the app's own, not yt-dlp's.
    config.ytdlp = YtDlpConfig { bandcamp_enabled: on(BANDCAMP), youtube_music_enabled: false, soundcloud_enabled: on(SOUNDCLOUD), links_enabled: on(YTDLP), executable: env.ytdlp.clone() };
    config.servers = ServerConfig {
        subsonic: (!settings.subsonic_url.is_empty()).then(|| SubsonicConfig { url: settings.subsonic_url.clone(), username: settings.subsonic_user.clone(), password: secrets.subsonic_password.clone(), enabled: on(SUBSONIC) }),
        jellyfin: (!settings.jellyfin_url.is_empty()).then(|| JellyfinConfig { url: settings.jellyfin_url.clone(), token: secrets.jellyfin_token.clone(), user_id: Some(settings.jellyfin_user_id.clone()).filter(|id| !id.is_empty()), enabled: on(JELLYFIN) }),
    };
    // These three are off until asked for in the daemon; here, the listener's switch is.
    config.radio.enabled = on(RADIO);
    if let Some(url) = &endpoints.radio {
        config.radio.base_url = url.clone();
    }
    config.podcast.enabled = on(PODCAST);
    if let Some(url) = &endpoints.podcast {
        config.podcast.directory_url = url.clone();
    }
    config.ccmixter.enabled = on(CCMIXTER);
    if let Some(url) = &endpoints.ccmixter {
        config.ccmixter.query_url = url.clone();
    }
    SourceRegistry::from_config(&config).map(Arc::new).map_err(|e| e.to_string())
}

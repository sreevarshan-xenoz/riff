//! Riff's own part of the updater (`update.rs` is upstream's): who an update is from.
//!
//! Every file the updater downloads has a detached Ed25519 signature beside it in the
//! same release, `<asset>.sig`: 64 raw bytes over the file's bytes, made with Riff's
//! release key (`scripts/riff-release-sign.mjs`, see docs/RELEASING.md). The public half
//! is built into the app from `assets/update-key.hex`. A download is unpacked, staged or
//! run only after its signature verifies ([`Source::authenticate`]); one with no
//! signature, a signature of the wrong length or one no built-in key made is deleted and
//! the update fails, saying so ([`Rejected`]). The SHA-256 GitHub gives is still checked
//! first: that says the download is what the release holds, the signature says the
//! release is Riff's.
//!
//! The key file may list several keys, so a new one can ship in the app before the old
//! one stops signing releases.
//!
//! Also here: whether a check was asked for by hand ([`Source::ask`]), since a check the
//! app makes on its own stays quiet when GitHub can't be reached.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use ed25519_dalek::{Signature, VerifyingKey};

/// The public keys built into this copy, as `scripts/riff-release-sign.mjs keygen` prints them.
const KEY_FILE: &str = include_str!("../assets/update-key.hex");

/// What a signature's asset is named after the file it signs.
pub const SIG_SUFFIX: &str = ".sig";
/// An Ed25519 signature's length.
pub const SIG_LEN: usize = 64;

/// Why a download was turned away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// The release has no `<asset>.sig`.
    Unsigned { asset: String },
    /// The signature isn't 64 bytes.
    Malformed { asset: String, len: u64 },
    /// No trusted key made this signature for these bytes.
    Forged { asset: String },
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Unsigned { asset } => write!(f, "{asset} has no signature in its release, so it wasn't installed"),
            Self::Malformed { asset, len } => write!(f, "{asset}'s signature is {len} bytes instead of {SIG_LEN}, so it wasn't installed"),
            Self::Forged { asset } => write!(f, "{asset} isn't signed with one of Riff's release keys, so it wasn't installed"),
        }
    }
}

impl std::error::Error for Rejected {}

/// One public key from 64 hex characters.
fn parse_key(hex: &str) -> Option<VerifyingKey> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    VerifyingKey::from_bytes(&bytes).ok()
}

/// The keys in a key file: one per line, `#` starts a comment. An error names the line
/// that isn't a key.
pub fn parse_keys(text: &str) -> Result<Vec<VerifyingKey>, String> {
    let mut keys = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        keys.push(parse_key(line).ok_or_else(|| format!("line {} isn't an Ed25519 public key in hex", number + 1))?);
    }
    Ok(keys)
}

/// The keys built into this copy. None if the file is broken: then nothing verifies, and
/// nothing installs (a test fails the build's tests first).
pub fn built_in() -> Vec<VerifyingKey> {
    parse_keys(KEY_FILE).unwrap_or_else(|e| {
        log::error!("update: the built-in key list is broken ({e}): no update will install");
        Vec::new()
    })
}

/// Whether `signature` is one of `keys`' over `data`. Strict: none of the weak keys or
/// non-canonical forms Ed25519 otherwise lets through.
pub fn verify(asset: &str, data: &[u8], signature: &[u8], keys: &[VerifyingKey]) -> Result<(), Rejected> {
    let Ok(bytes) = <[u8; SIG_LEN]>::try_from(signature) else {
        return Err(Rejected::Malformed { asset: asset.to_owned(), len: signature.len() as u64 });
    };
    let signature = Signature::from_bytes(&bytes);
    if keys.iter().any(|key| key.verify_strict(data, &signature).is_ok()) { Ok(()) } else { Err(Rejected::Forged { asset: asset.to_owned() }) }
}

/// [`verify`] for a file on disk.
pub fn verify_file(path: &Path, signature: &[u8], keys: &[VerifyingKey]) -> anyhow::Result<()> {
    let asset = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    // An Ed25519 signature is over the whole message: there's no streaming it.
    let data = std::fs::read(path)?;
    Ok(verify(&asset, &data, signature, keys)?)
}

/// The release's signature asset for `asset`, and its address.
fn signature_url<'a>(release: &'a serde_json::Value, asset: &str) -> Result<&'a str, Rejected> {
    let name = format!("{asset}{SIG_SUFFIX}");
    let unsigned = || Rejected::Unsigned { asset: asset.to_owned() };
    let sig = release["assets"].as_array().and_then(|all| all.iter().find(|a| a["name"] == name.as_str())).ok_or_else(unsigned)?;
    // The size the release gives, before anything is fetched.
    if let Some(len) = sig["size"].as_u64().filter(|len| *len != SIG_LEN as u64) {
        return Err(Rejected::Malformed { asset: asset.to_owned(), len });
    }
    sig["browser_download_url"].as_str().ok_or_else(unsigned)
}

/// Where releases are read from and whose signature they need: GitHub and the built-in
/// keys, but for tests.
pub struct Source {
    /// Another feed than Riff's releases on GitHub (tests; `YTM_UPDATE_FEED` goes first).
    feed: Option<String>,
    keys: Vec<VerifyingKey>,
    /// The check under way was asked for by hand.
    asked: AtomicBool,
    /// The download that verified, with its signature: checked again before it installs.
    verified: Mutex<Option<(PathBuf, Vec<u8>)>>,
}

impl Default for Source {
    fn default() -> Self {
        Self::new(None, built_in())
    }
}

impl Source {
    pub fn new(feed: Option<String>, keys: Vec<VerifyingKey>) -> Self {
        Self { feed, keys, asked: AtomicBool::new(false), verified: Mutex::new(None) }
    }

    /// The feed to read: the dev hook's, a test's, else `default`.
    pub fn feed(&self, default: &str) -> String {
        std::env::var("YTM_UPDATE_FEED").ok().or_else(|| self.feed.clone()).unwrap_or_else(|| default.to_owned())
    }

    /// The next check is one the user asked for: it says why it failed.
    pub fn ask(&self) {
        self.asked.store(true, Relaxed);
    }

    /// Whether the check that just ended was asked for by hand (once).
    pub fn take_asked(&self) -> bool {
        self.asked.swap(false, Relaxed)
    }

    /// Whether a failed check should say so: one asked for by hand always does, one the
    /// app made on its own only when it's more than the network (a download that isn't
    /// Riff's, say). Not reaching GitHub is no news.
    pub fn loud(asked: bool, error: &anyhow::Error) -> bool {
        asked || !error.chain().any(|cause| cause.downcast_ref::<reqwest::Error>().is_some())
    }

    /// Check the download at `path` (the release's asset `asset`) against its signature in
    /// `release`. One that's unsigned, or signed by someone else, is deleted.
    pub async fn authenticate(&self, http: &reqwest::Client, release: &serde_json::Value, asset: &str, path: &Path) -> anyhow::Result<()> {
        *self.verified.lock().unwrap() = None;
        let checked = async {
            let url = signature_url(release, asset)?;
            let signature = fetch_signature(http, url, asset).await?;
            verify_file(path, &signature, &self.keys)?;
            anyhow::Ok(signature)
        };
        match checked.await {
            Ok(signature) => {
                log::info!("update: {asset} is signed with one of Riff's release keys");
                *self.verified.lock().unwrap() = Some((path.to_owned(), signature));
                Ok(())
            }
            Err(e) => {
                // Not for a signature that couldn't be fetched: the next check asks again.
                if e.downcast_ref::<Rejected>().is_some() {
                    let _ = std::fs::remove_file(path);
                }
                Err(e)
            }
        }
    }

    /// Before installing: the download that verified is still there, and still verifies.
    pub fn still_authentic(&self) -> bool {
        let verified = self.verified.lock().unwrap();
        let Some((path, signature)) = verified.as_ref() else { return false };
        match verify_file(path, signature, &self.keys) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("update: not installing, the download changed since it was checked: {e:#}");
                false
            }
        }
    }
}

/// The signature at `url`: 64 bytes, and not a byte more is read.
async fn fetch_signature(http: &reqwest::Client, url: &str, asset: &str) -> anyhow::Result<Vec<u8>> {
    let mut resp = http.get(url).timeout(std::time::Duration::from_secs(60)).send().await?.error_for_status()?;
    let mut signature = Vec::with_capacity(SIG_LEN);
    while let Some(chunk) = resp.chunk().await? {
        signature.extend_from_slice(&chunk);
        if signature.len() > SIG_LEN {
            break;
        }
    }
    if signature.len() != SIG_LEN {
        return Err(Rejected::Malformed { asset: asset.to_owned(), len: signature.len() as u64 }.into());
    }
    Ok(signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{State, Updater};
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// Test keys, made from fixed seeds: nothing to do with the release key.
    fn signer(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn keys(seeds: &[u8]) -> Vec<VerifyingKey> {
        seeds.iter().map(|s| signer(*s).verifying_key()).collect()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_signature_from_a_trusted_key_is_accepted() {
        let data = b"riff-setup-1.2.3.exe's bytes";
        let sig = signer(1).sign(data).to_bytes();
        assert_eq!(verify("a", data, &sig, &keys(&[1])), Ok(()));
    }

    #[test]
    fn a_signature_from_another_key_is_rejected() {
        let data = b"riff-setup-1.2.3.exe's bytes";
        let sig = signer(2).sign(data).to_bytes();
        assert_eq!(verify("a", data, &sig, &keys(&[1])), Err(Rejected::Forged { asset: "a".into() }));
        // And with no keys at all, nothing is trusted.
        assert_eq!(verify("a", data, &signer(1).sign(data).to_bytes(), &[]), Err(Rejected::Forged { asset: "a".into() }));
    }

    #[test]
    fn changed_bytes_are_rejected() {
        let data = b"riff-setup-1.2.3.exe's bytes".to_vec();
        let sig = signer(1).sign(&data).to_bytes();
        for i in 0..data.len() {
            let mut changed = data.clone();
            changed[i] ^= 1;
            assert_eq!(verify("a", &changed, &sig, &keys(&[1])), Err(Rejected::Forged { asset: "a".into() }), "byte {i}");
        }
        let mut longer = data.clone();
        longer.push(0);
        assert!(verify("a", &longer, &sig, &keys(&[1])).is_err());
        assert!(verify("a", &data[..data.len() - 1], &sig, &keys(&[1])).is_err());
        // A changed signature too.
        let mut bad = sig;
        bad[10] ^= 0x40;
        assert!(verify("a", &data, &bad, &keys(&[1])).is_err());
    }

    #[test]
    fn a_short_or_long_signature_is_rejected() {
        let data = b"bytes";
        let sig = signer(1).sign(data).to_bytes();
        for len in [0, 1, 32, 63] {
            assert_eq!(verify("a", data, &sig[..len], &keys(&[1])), Err(Rejected::Malformed { asset: "a".into(), len: len as u64 }));
        }
        let mut long = sig.to_vec();
        long.push(0);
        assert_eq!(verify("a", data, &long, &keys(&[1])), Err(Rejected::Malformed { asset: "a".into(), len: 65 }));
    }

    #[test]
    fn a_release_without_the_signature_is_rejected() {
        let release = json!({ "assets": [
            { "name": "riff-setup-1.2.3.exe", "browser_download_url": "http://192.0.2.1/a", "size": 10 },
            { "name": "riff-portable-1.2.3.zip.sig", "browser_download_url": "http://192.0.2.1/b", "size": 64 },
        ]});
        assert_eq!(signature_url(&release, "riff-setup-1.2.3.exe"), Err(Rejected::Unsigned { asset: "riff-setup-1.2.3.exe".into() }));
        assert_eq!(signature_url(&release, "riff-portable-1.2.3.zip"), Ok("http://192.0.2.1/b"));
        assert_eq!(signature_url(&json!({}), "x"), Err(Rejected::Unsigned { asset: "x".into() }));
        // One the release says is the wrong size isn't even fetched.
        let short = json!({ "assets": [{ "name": "x.sig", "browser_download_url": "http://192.0.2.1/x", "size": 12 }]});
        assert_eq!(signature_url(&short, "x"), Err(Rejected::Malformed { asset: "x".into(), len: 12 }));
    }

    #[test]
    fn any_key_in_the_list_is_trusted() {
        let data = b"bytes";
        let (old, new) = (signer(1).sign(data).to_bytes(), signer(2).sign(data).to_bytes());
        // While a key is being replaced the app trusts both.
        assert_eq!(verify("a", data, &old, &keys(&[1, 2])), Ok(()));
        assert_eq!(verify("a", data, &new, &keys(&[1, 2])), Ok(()));
        // Once the old one is taken out, only the new one.
        assert!(verify("a", data, &old, &keys(&[2])).is_err());
        assert_eq!(verify("a", data, &new, &keys(&[2])), Ok(()));
    }

    #[test]
    fn a_key_file_lists_keys_and_comments() {
        let (a, b) = (hex(keys(&[1])[0].as_bytes()), hex(keys(&[2])[0].as_bytes()));
        let text = format!("# the keys\n\n{a}\n  {}  # the next one\r\n", b.to_uppercase());
        assert_eq!(parse_keys(&text).unwrap(), keys(&[1, 2]));
        assert_eq!(parse_keys("# nothing\n").unwrap(), []);
        // Not hex, too short, too long: the line is named, the file isn't half read.
        assert_eq!(parse_keys(&format!("{a}\nnot a key\n")).unwrap_err(), "line 2 isn't an Ed25519 public key in hex");
        assert!(parse_keys(&a[..62]).is_err());
        assert!(parse_keys(&format!("{a}00")).is_err());
        assert!(parse_keys(&"é".repeat(32)).is_err());
    }

    /// The key file that ships: every line a key, at least one, none twice, and none of
    /// them a test key.
    #[test]
    fn the_built_in_keys_are_real() {
        let built_in = parse_keys(KEY_FILE).expect("assets/update-key.hex");
        assert!(!built_in.is_empty(), "no release key is built in: no update could install");
        for (i, key) in built_in.iter().enumerate() {
            assert!(!built_in[..i].contains(key), "a key is listed twice");
            assert!(!(0..=255u8).any(|seed| signer(seed).verifying_key() == *key), "a test key is built in");
        }
        assert_eq!(built_in, super::built_in());
    }

    /// What `scripts/riff-release-sign.mjs` signs with the release key, the app accepts:
    /// the same signature format, and the built-in key is that key's public half. The
    /// file was signed once, by hand; a key change needs it signed again.
    #[test]
    fn the_release_tools_signature_verifies_with_the_built_in_key() {
        let data = include_bytes!("testdata/release-signing.txt");
        let signature = include_bytes!("testdata/release-signing.txt.sig");
        assert_eq!(verify("release-signing.txt", data, signature, &super::built_in()), Ok(()));
        // And it's a signature of exactly those bytes.
        assert!(verify("release-signing.txt", &data[1..], signature, &super::built_in()).is_err());
        assert!(verify("release-signing.txt", data, signature, &keys(&[1])).is_err());
    }

    /// Only the public half is in the repository: a key file holds nothing but public
    /// keys and comments, and a private key's seed would read as one. This can't tell
    /// them apart, so it checks the next best thing: the file says what it holds.
    #[test]
    fn the_key_file_says_it_holds_public_keys() {
        assert!(KEY_FILE.lines().next().is_some_and(|l| l.starts_with('#') && l.contains("public keys")));
    }

    #[test]
    fn a_check_made_unasked_is_quiet_about_the_network() {
        let rejected = anyhow::Error::from(Rejected::Forged { asset: "a".into() });
        assert!(Source::loud(false, &rejected));
        assert!(Source::loud(true, &rejected));
        assert!(Source::loud(false, &anyhow::anyhow!("a's SHA-256 is 00, not 11")));
        let source = Source::new(None, Vec::new());
        assert!(!source.take_asked());
        source.ask();
        assert!(source.take_asked());
        assert!(!source.take_asked());
    }

    /// The asset a copy asks for is the one the release workflow publishes under that
    /// name (`.github/workflows/riff-release.yml`), and its signature is that plus `.sig`.
    /// The test binary is neither portable nor from a package: it asks for what the
    /// installed app does.
    #[test]
    fn the_asset_is_named_as_the_release_names_it() {
        let name = crate::update::asset_name("1.2.3");
        let arch = std::env::consts::ARCH;
        if cfg!(windows) {
            let suffix = if cfg!(target_arch = "aarch64") { "-arm64" } else { "" };
            assert_eq!(name, format!("riff-setup-1.2.3{suffix}.exe"));
        } else if cfg!(target_os = "linux") {
            assert_eq!(name, format!("riff-1.2.3-linux-{arch}.tar.gz"));
        } else {
            assert_eq!(name, format!("riff-setup-1.2.3-macos-{arch}.dmg"));
        }
        assert!(name.starts_with("riff-") && !name.contains("ytm"));
        let release = json!({ "assets": [{ "name": format!("{name}{SIG_SUFFIX}"), "browser_download_url": "http://192.0.2.1/s", "size": SIG_LEN }]});
        assert_eq!(signature_url(&release, &name), Ok("http://192.0.2.1/s"));
    }

    /// A web server on this machine standing in for GitHub: a path's bytes, or 404. It
    /// keeps the paths it was asked for.
    struct Server {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    }

    impl Server {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Default::default();
            let (seen2, files2) = (seen.clone(), files.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let (seen, files) = (seen2.clone(), files2.clone());
                    std::thread::spawn(move || {
                        let mut request = Vec::new();
                        let mut buf = [0u8; 1024];
                        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut buf) {
                                Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                                _ => return,
                            }
                        }
                        let request = String::from_utf8_lossy(&request).into_owned();
                        let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        seen.lock().unwrap().push(path.clone());
                        let body = files.lock().unwrap().get(&path).cloned();
                        let head = match &body {
                            Some(b) => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()),
                            None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                        };
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body.unwrap_or_default());
                    });
                }
            });
            Self { base, seen, files }
        }

        fn put(&self, path: &str, bytes: &[u8]) {
            self.files.lock().unwrap().insert(path.to_owned(), bytes.to_vec());
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// What the update for this kind of copy is: any bytes for an installer, and where
    /// the app unpacks its download (the tarball on Linux), an archive with the binary.
    fn package(version: &str) -> Vec<u8> {
        if cfg!(windows) {
            return format!("not really an installer, {version}").into_bytes();
        }
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        let binary = b"#!/bin/sh\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive.append_data(&mut header, format!("riff-{version}-linux/riff"), &binary[..]).unwrap();
        archive.into_inner().unwrap().finish().unwrap()
    }

    /// What's wrong with a release, if anything.
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        /// The file was changed after it was signed (GitHub's hash is the changed file's).
        Tampered,
        NoSignature,
        ShortSignature,
        /// Signed, but not by a key the app trusts.
        OtherKey,
        /// The hash GitHub gives isn't the file's.
        WrongHash,
    }

    const NEW: &str = "999.0.0";

    /// A release of version [`NEW`] on `server`, signed with test key 1 unless `fault`
    /// says otherwise. Returns the feed's address and the asset's name.
    fn publish(server: &Server, fault: Fault) -> (String, String) {
        let name = crate::update::asset_name(NEW);
        let signed = package(NEW);
        let key = signer(if fault == Fault::OtherKey { 7 } else { 1 });
        let mut signature = key.sign(&signed).to_bytes().to_vec();
        if fault == Fault::ShortSignature {
            signature.truncate(40);
        }
        let mut served = signed.clone();
        if fault == Fault::Tampered {
            let last = served.len() - 1;
            served[last] ^= 0xff;
        }
        let digest = if fault == Fault::WrongHash { "00".repeat(32) } else { hex(&Sha256::digest(&served)) };
        let asset = |name: &str, len: usize| json!({ "name": name, "size": len, "browser_download_url": format!("{}/download/{name}", server.base) });
        let mut main = asset(&name, served.len());
        main["digest"] = json!(format!("sha256:{digest}"));
        let mut assets = vec![main];
        server.put(&format!("/download/{name}"), &served);
        if fault != Fault::NoSignature {
            // The size the release gives is right even for the short one: the bytes fetched are what's short.
            let mut sig = asset(&format!("{name}.sig"), signature.len());
            sig["size"] = json!(64);
            assets.push(sig);
            server.put(&format!("/download/{name}.sig"), &signature);
        }
        let feed = json!([{ "tag_name": format!("v{NEW}"), "draft": false, "prerelease": false, "body": "Notes.", "assets": assets }]);
        server.put("/releases", feed.to_string().as_bytes());
        (format!("{}/releases", server.base), name)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("riff-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Check for an update the way the app does, and wait for how it ends.
    fn check(data_dir: &Path, feed: &str, asked: bool) -> (Updater, State) {
        let updater = Updater::with_source(data_dir, false, Source::new(Some(feed.to_owned()), keys(&[1])), || {});
        if asked {
            updater.check_now();
        } else {
            updater.check();
        }
        let started = Instant::now();
        loop {
            match updater.state() {
                State::Checking | State::Downloading { .. } => {
                    assert!(started.elapsed() < Duration::from_secs(60), "the check didn't end");
                    std::thread::sleep(Duration::from_millis(20));
                }
                state => return (updater, state),
            }
        }
    }

    /// The feed is only read from this machine in these tests.
    fn local_only() -> bool {
        std::env::var_os("YTM_UPDATE_FEED").is_none() && std::env::var_os("YTM_UPDATE_AS").is_none()
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_signed_release_is_downloaded_verified_and_staged() {
        assert!(local_only());
        let server = Server::start();
        let (feed, name) = publish(&server, Fault::None);
        let dir = scratch("good");
        let (updater, state) = check(&dir, &feed, false);
        let State::Ready { version, installer } = state else { panic!("{state:?}") };
        assert_eq!(version, NEW);
        assert!(installer.is_file(), "{}", installer.display());
        assert!(installer.starts_with(dir.join("updates")));
        assert!(dir.join("updates").join(&name).is_file());
        // The feed, the file, its signature: nothing else was asked for, and nothing twice.
        assert_eq!(server.seen(), ["/releases".to_owned(), format!("/download/{name}"), format!("/download/{name}.sig")]);
        // Still the file that verified when it's time to install.
        assert!(updater.source().still_authentic());
        // Changed on disk after the check: it doesn't install.
        std::fs::write(dir.join("updates").join(&name), b"something else").unwrap();
        assert!(!updater.source().still_authentic());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A release that fails `fault`'s way: the check fails saying `why`, even unasked,
    /// and the download is gone.
    fn rejected(fault: Fault, tag: &str, why: &str) {
        assert!(local_only());
        let server = Server::start();
        let (feed, name) = publish(&server, fault);
        let dir = scratch(tag);
        let (updater, state) = check(&dir, &feed, false);
        let State::Failed(error) = state else { panic!("{tag}: {state:?}") };
        assert!(error.contains(why), "{tag}: {error}");
        assert!(error.contains(&name), "{tag}: {error}");
        assert!(!dir.join("updates").join(&name).exists(), "{tag}: the download was kept");
        // Nothing was unpacked or staged from it, and nothing would install.
        let left: Vec<_> = std::fs::read_dir(dir.join("updates")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(left.is_empty(), "{tag}: {left:?}");
        assert!(!updater.source().still_authentic());
        updater.install(false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tampered_release_is_rejected() {
        rejected(Fault::Tampered, "tampered", "isn't signed with one of Riff's release keys");
    }

    #[test]
    fn a_release_signed_by_someone_else_is_rejected() {
        rejected(Fault::OtherKey, "other-key", "isn't signed with one of Riff's release keys");
    }

    #[test]
    fn an_unsigned_release_is_rejected() {
        rejected(Fault::NoSignature, "unsigned", "has no signature");
    }

    #[test]
    fn a_release_with_a_cut_off_signature_is_rejected() {
        rejected(Fault::ShortSignature, "short", "signature is 40 bytes instead of 64");
    }

    #[test]
    fn a_download_that_isnt_the_releases_file_is_rejected() {
        rejected(Fault::WrongHash, "hash", "SHA-256");
    }

    #[test]
    fn a_feed_that_cant_be_reached_is_quiet_unless_asked() {
        assert!(local_only());
        // A server with nothing on it: every request is a 404.
        let server = Server::start();
        let feed = format!("{}/releases", server.base);
        let dir = scratch("unreachable");
        assert_eq!(check(&dir, &feed, false).1, State::Idle);
        assert!(matches!(check(&dir, &feed, true).1, State::Failed(_)));
        // A port nothing listens on.
        let gone = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/releases", listener.local_addr().unwrap())
        };
        assert_eq!(check(&dir, &gone, false).1, State::Idle);
        assert!(matches!(check(&dir, &gone, true).1, State::Failed(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_releases_yet_is_up_to_date() {
        assert!(local_only());
        let server = Server::start();
        server.put("/releases", b"[]");
        let dir = scratch("none");
        assert_eq!(check(&dir, &format!("{}/releases", server.base), true).1, State::UpToDate);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

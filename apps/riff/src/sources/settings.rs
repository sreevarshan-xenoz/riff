//! What the listener set for the other sources: which are off, their folders and servers.
//! Kept in `sources.json` in the data folder. Passwords and tokens are not in it: they
//! are in the credential store (`vault`), under names of their own.

use std::collections::BTreeSet;
use std::path::Path;
#[cfg(test)]
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const FILE: &str = "sources.json";
const SUBSONIC_PASSWORD: &str = "sources-subsonic-password";
const JELLYFIN_TOKEN: &str = "sources-jellyfin-token";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Sources turned off, by name. Every other one is on: those that need setup say so
    /// until it is done.
    pub off: BTreeSet<String>,
    /// Folders of music on this computer.
    pub folders: Vec<String>,
    /// Jamendo's client id: the app's identity with that service, not a secret.
    pub jamendo_client_id: String,
    pub subsonic_url: String,
    pub subsonic_user: String,
    pub jellyfin_url: String,
    pub jellyfin_user_id: String,
}

/// The secrets of the servers, as the listener typed them. Never printed or logged.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secrets {
    pub subsonic_password: String,
    pub jellyfin_token: String,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets").finish_non_exhaustive()
    }
}

impl Settings {
    pub fn is_on(&self, source: &str) -> bool {
        !self.off.contains(source)
    }

    /// The text the listener typed, without blanks around it.
    pub fn trimmed(mut self) -> Self {
        for text in [&mut self.jamendo_client_id, &mut self.subsonic_url, &mut self.subsonic_user, &mut self.jellyfin_url, &mut self.jellyfin_user_id] {
            *text = text.trim().to_owned();
        }
        self.folders = self.folders.iter().map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()).collect();
        self.folders.dedup();
        self
    }
}

pub fn load(dir: &Path) -> Settings {
    match std::fs::read(dir.join(FILE)) {
        Ok(bytes) => serde_json::from_slice::<Settings>(&bytes).unwrap_or_else(|e| {
            log::warn!("sources: {FILE} can't be read ({e}); using the defaults");
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

pub fn save(dir: &Path, settings: &Settings) -> anyhow::Result<()> {
    let text = serde_json::to_vec_pretty(settings)?;
    let temp = dir.join(format!("{FILE}.new"));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, dir.join(FILE))?;
    Ok(())
}

/// Where the secrets are kept. The app's is the credential store; tests keep them in memory.
pub trait SecretStore: Send + Sync {
    fn load(&self) -> Secrets;
    fn save(&self, secrets: &Secrets) -> anyhow::Result<()>;
}

/// The app's credential store (`vault`).
pub struct Vault {
    dir: std::path::PathBuf,
}

impl Vault {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_owned() }
    }

    fn read(&self, name: &str) -> String {
        crate::vault::get(name, &self.dir).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
    }

    fn write(&self, name: &str, secret: &str) -> anyhow::Result<()> {
        if secret.is_empty() {
            crate::vault::delete(name, &self.dir);
            Ok(())
        } else {
            crate::vault::set(name, &self.dir, secret.as_bytes())
        }
    }
}

impl SecretStore for Vault {
    fn load(&self) -> Secrets {
        Secrets { subsonic_password: self.read(SUBSONIC_PASSWORD), jellyfin_token: self.read(JELLYFIN_TOKEN) }
    }

    fn save(&self, secrets: &Secrets) -> anyhow::Result<()> {
        self.write(SUBSONIC_PASSWORD, &secrets.subsonic_password)?;
        self.write(JELLYFIN_TOKEN, &secrets.jellyfin_token)
    }
}

/// Secrets held in memory.
#[cfg(test)]
#[derive(Default)]
pub struct Memory(pub Mutex<Secrets>);

#[cfg(test)]
impl SecretStore for Memory {
    fn load(&self) -> Secrets {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn save(&self, secrets: &Secrets) -> anyhow::Result<()> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = secrets.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_without_any_secret_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings { folders: vec!["/music".into()], subsonic_url: "https://music.example.com".into(), subsonic_user: "me".into(), ..Settings::default() };
        s.off.insert("radio".into());
        save(dir.path(), &s).unwrap();
        assert_eq!(load(dir.path()), s);
        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("password") && !text.contains("token"), "{text}");
        assert!(!s.is_on("radio") && s.is_on("audius"));
    }

    #[test]
    fn a_missing_or_broken_file_is_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), Settings::default());
        std::fs::write(dir.path().join(FILE), "{not json").unwrap();
        assert_eq!(load(dir.path()), Settings::default());
        // A file from an older or newer Riff with other fields still loads what it can.
        std::fs::write(dir.path().join(FILE), r#"{"folders":["/a"],"future":1}"#).unwrap();
        assert_eq!(load(dir.path()).folders, ["/a"]);
    }

    #[test]
    fn typed_text_loses_its_blanks_and_empty_folders() {
        let s = Settings { folders: vec![" /a ".into(), "  ".into()], subsonic_url: " https://x.example.com ".into(), ..Settings::default() }.trimmed();
        assert_eq!((s.folders, s.subsonic_url.as_str()), (vec!["/a".to_owned()], "https://x.example.com"));
    }

    #[test]
    fn secrets_are_never_printed() {
        let s = Secrets { subsonic_password: "hunter2".into(), jellyfin_token: "tok".into() };
        let shown = format!("{s:?}");
        assert!(!shown.contains("hunter2") && !shown.contains("tok"), "{shown}");
    }
}

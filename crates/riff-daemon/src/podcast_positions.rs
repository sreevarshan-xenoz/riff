use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};

use riff_core::audio::{PlaybackState, Player};

#[derive(Default)]
pub(crate) struct PodcastPositions {
    path: Option<PathBuf>,
    positions: BTreeMap<String, u64>,
    pub(crate) active: Option<String>,
    dirty: bool,
}

impl PodcastPositions {
    pub(crate) fn load(path: PathBuf) -> io::Result<Self> {
        let positions = match fs::File::open(&path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file)).map_err(io::Error::other)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err),
        };
        Ok(Self {
            path: Some(path),
            positions,
            ..Self::default()
        })
    }

    pub(crate) fn offset(&self, id: &str) -> u64 {
        self.positions.get(id).copied().unwrap_or(0)
    }

    pub(crate) fn checkpoint(&mut self, player: &Player) {
        if let Some(id) = &self.active {
            let playing = player.now_playing();
            if playing.state == PlaybackState::Stopped || playing.position_ms == 0 {
                self.dirty |= self.positions.remove(id).is_some();
            } else if self.positions.get(id) != Some(&playing.position_ms) {
                self.positions.insert(id.clone(), playing.position_ms);
                self.dirty = true;
            }
        }
        if self.dirty {
            if let Some(path) = &self.path {
                match save(path, &self.positions) {
                    Ok(()) => self.dirty = false,
                    Err(err) => eprintln!(
                        "riff-daemon: could not save podcast positions ({})",
                        err.kind()
                    ),
                }
            }
        }
    }
}

fn save(path: &Path, positions: &BTreeMap<String, u64>) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::private::create_dir(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, positions).map_err(io::Error::other)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(feature = "source-podcast")]
pub(crate) fn default_path() -> Option<PathBuf> {
    let path = |name| {
        std::env::var_os(name)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    };
    path("RIFF_PODCAST_POSITIONS").or_else(|| {
        let root = if cfg!(windows) {
            path("LOCALAPPDATA")
        } else {
            path("XDG_STATE_HOME").or_else(|| path("HOME").map(|home| home.join(".local/state")))
        }?;
        Some(root.join("riff").join("podcast-positions.json"))
    })
}

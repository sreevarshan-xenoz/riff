//! Keeps riff's state private to the account that runs it.
//!
//! On Unix the folders riff creates are owner-only (0700) and its files 0600; at startup the
//! ones an older version (or the umask) left open are tightened, and a count is logged.
//! Windows keeps the access rules of the user's own profile folder, so nothing is done there.

use std::io;
use std::path::{Path, PathBuf};

/// Creates `directory` and any missing parents, owner-only.
pub(crate) fn create_dir(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(directory)
    }
}

/// Creates an empty file, owner-only, unless it exists. An existing file is left as it is.
pub(crate) fn create_file(path: &Path) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map(drop)
}

/// Makes the state private before anything opens it: creates the database folder and file
/// owner-only when missing (the local index opens the same file before the queue does, and
/// whoever creates it sets its mode), then tightens what exists. Returns how many items changed.
pub(crate) fn prepare(database: Option<&Path>, files: &[PathBuf]) -> usize {
    if let Some(database) = database {
        if let Some(folder) = database
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            // A failure here comes back again, with its reason, when the queue opens the file.
            let _ = create_dir(folder);
        }
        let _ = create_file(database);
    }
    restrict_state(database, files)
}

/// Tightens what a previous run or the umask left open and returns how many items changed.
///
/// `database` is the SQLite file (with its journal files); `files` are other private files
/// (the server configuration, the ListenBrainz token, the podcast positions). The folder
/// holding a file is tightened only when it is riff's own (named `riff`), never a shared one.
pub(crate) fn restrict_state(database: Option<&Path>, files: &[PathBuf]) -> usize {
    #[cfg(unix)]
    {
        let mut paths: Vec<PathBuf> = files.to_vec();
        if let Some(database) = database {
            paths.push(database.to_path_buf());
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sibling = database.as_os_str().to_os_string();
                sibling.push(suffix);
                paths.push(sibling.into());
            }
        }
        let mut folders: Vec<&Path> = paths
            .iter()
            .filter_map(|path| path.parent())
            .filter(|folder| folder.file_name().is_some_and(|name| name == "riff"))
            .collect();
        folders.sort();
        folders.dedup();
        let files = paths
            .iter()
            .filter(|path| restrict(path, false).unwrap_or(false))
            .count();
        let folders = folders
            .into_iter()
            .filter(|folder| restrict(folder, true).unwrap_or(false))
            .count();
        files + folders
    }
    #[cfg(not(unix))]
    {
        let _ = (database, files);
        0
    }
}

/// Removes the group and other permissions of a file or folder. A symbolic link, or anything
/// else that is not a plain file (or folder), is left alone. Returns whether the mode changed.
#[cfg(unix)]
fn restrict(path: &Path, directory: bool) -> io::Result<bool> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    // O_NOFOLLOW makes the open fail on a symlink, so the chmod below cannot land on its
    // target; O_NONBLOCK keeps a named pipe from hanging the open.
    let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    if directory {
        flags |= libc::O_DIRECTORY;
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
            return Ok(false)
        }
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Ok(false);
    }
    let mode = metadata.mode() & 0o777;
    let tightened = mode & 0o700;
    if tightened == mode {
        return Ok(false);
    }
    file.set_permissions(std::fs::Permissions::from_mode(tightened))?;
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn set(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn new_folders_and_files_are_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("state/riff");
        create_dir(&folder).unwrap();
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(folder.parent().unwrap()), 0o700);
        let file = folder.join("riff.sqlite3");
        create_file(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        // An existing file keeps its content and mode.
        std::fs::write(&file, b"data").unwrap();
        create_file(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"data");
    }

    #[test]
    fn a_fresh_state_folder_is_owner_only_whoever_opens_it_first() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("riff/riff.sqlite3");
        assert_eq!(prepare(Some(&database), &[]), 0);
        // The local index opens the database first, then the queue.
        let config = riff_core::source::SourcesConfig {
            local_database: Some(database.clone()),
            ..Default::default()
        };
        let _registry = riff_core::source::SourceRegistry::from_config(&config).unwrap();
        let mut queue = crate::queue::Queue::open(&database).unwrap();
        queue.add("local:/music/a.wav", None, false).unwrap();
        assert_eq!(mode(database.parent().unwrap()), 0o700);
        for entry in std::fs::read_dir(database.parent().unwrap()).unwrap() {
            let entry = entry.unwrap().path();
            assert_eq!(mode(&entry), 0o600, "{}", entry.display());
        }
    }

    #[test]
    fn old_open_files_are_tightened_once() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("riff");
        std::fs::create_dir(&folder).unwrap();
        let database = folder.join("riff.sqlite3");
        let token = folder.join("token");
        let config = root.path().join("servers.json");
        for file in [&database, &token, &config] {
            std::fs::write(file, b"x").unwrap();
            set(file, 0o644);
        }
        set(&folder, 0o755);

        // The database and the token sit in riff's own folder; the config is elsewhere.
        let changed = restrict_state(Some(&database), &[token.clone(), config.clone()]);
        assert_eq!(changed, 4);
        assert_eq!(mode(&folder), 0o700);
        for file in [&database, &token, &config] {
            assert_eq!(mode(file), 0o600);
        }
        assert_eq!(restrict_state(Some(&database), &[token, config]), 0);
    }

    #[test]
    fn a_folder_that_is_not_riffs_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        set(&shared, 0o755);
        let database = shared.join("music.db");
        std::fs::write(&database, b"x").unwrap();
        assert_eq!(restrict_state(Some(&database), &[]), 1);
        assert_eq!(mode(&shared), 0o755);
        assert_eq!(mode(&database), 0o600);
    }

    #[test]
    fn symbolic_links_are_never_followed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::write(&target, b"x").unwrap();
        set(&target, 0o644);
        let link = root.path().join("token");
        symlink(&target, &link).unwrap();
        assert_eq!(restrict_state(None, &[link]), 0);
        assert_eq!(mode(&target), 0o644);

        // A link named riff that points at a folder is not tightened either.
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        set(&real, 0o755);
        std::fs::create_dir(root.path().join("elsewhere")).unwrap();
        let riff_link = root.path().join("elsewhere/riff");
        symlink(&real, &riff_link).unwrap();
        assert_eq!(restrict_state(None, &[riff_link.join("token")]), 0);
        assert_eq!(mode(&real), 0o755);
    }
}

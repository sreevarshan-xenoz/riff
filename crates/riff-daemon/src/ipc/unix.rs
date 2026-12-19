use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use riff_core::audio::Player;
use tokio::net::UnixListener;
use tokio::sync::watch;

use super::{handle_connection, ACCEPT_BACKOFF};
use crate::{DaemonError, DaemonState};

/// Returns the default Unix domain socket path:
/// `$XDG_RUNTIME_DIR/riff/riff.sock`, or `/tmp/riff-$UID.sock` if `XDG_RUNTIME_DIR` is unset.
pub fn default_socket_path() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            return PathBuf::from(runtime_dir).join("riff").join("riff.sock");
        }
    }
    let uid = current_uid().unwrap_or(0);
    PathBuf::from(format!("/tmp/riff-{uid}.sock"))
}

fn current_uid() -> Option<u32> {
    fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

/// Creates parent directories if needed, clears stale sockets, binds the Unix domain socket,
/// and enforces mode `0600` on the socket file.
pub fn bind_unix_socket(path: &Path) -> Result<UnixListener, DaemonError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(parent)?;
        }
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(DaemonError::Ipc(format!(
                    "refusing to overwrite non-socket path: {}",
                    path.display()
                )));
            }
            match StdUnixStream::connect(path) {
                Ok(_) => {
                    return Err(DaemonError::Ipc(format!(
                        "socket is already in use: {}",
                        path.display()
                    )));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    fs::remove_file(path)?;
                }
                Err(err) => return Err(DaemonError::Io(err)),
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(DaemonError::Io(err)),
    }

    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves NDJSON commands on a bound [`UnixListener`] with default local-only sources.
/// Removes the socket file upon clean exit.
pub async fn serve_unix_listener(
    listener: UnixListener,
    socket_path: PathBuf,
    player: Arc<Player>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    let state = Arc::new(DaemonState::from_player(player));
    serve_unix_listener_with_state(listener, socket_path, state, shutdown).await
}

/// Serves NDJSON commands on a bound [`UnixListener`] with a full [`DaemonState`].
/// Removes the socket file upon clean exit.
pub async fn serve_unix_listener_with_state(
    listener: UnixListener,
    socket_path: PathBuf,
    state: Arc<DaemonState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    let mut failing = false;
    while !*shutdown.borrow() {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        failing = false;
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, state).await;
                        });
                    }
                    Err(err) => {
                        // Out of descriptors and aborted connections pass; keep serving.
                        if !failing {
                            eprintln!("riff-daemon: accept failed ({}); retrying", err.kind());
                            failing = true;
                        }
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                }
            }
        }
    }

    let _ = fs::remove_file(&socket_path);
    Ok(())
}

use std::ffi::OsStr;
use std::io;
use std::ptr;
use std::sync::Arc;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::watch;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

use super::{handle_connection, ACCEPT_BACKOFF};
use crate::{DaemonError, DaemonState};

/// Default per-machine name for the caller-owned local endpoint.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\riff";

struct PipeSecurity(PSECURITY_DESCRIPTOR);

impl PipeSecurity {
    fn new() -> io::Result<Self> {
        let sddl: Vec<u16> = "D:P(A;;GA;;;SY)(A;;GA;;;OW)"
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor = ptr::null_mut();
        // The converter allocates a descriptor independent of the UTF-16 input.
        let result = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // ConvertStringSecurityDescriptorToSecurityDescriptorW transfers this allocation.
        unsafe { LocalFree(self.0) };
    }
}

fn create(name: &OsStr, first: bool) -> io::Result<NamedPipeServer> {
    let security = PipeSecurity::new()?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    // CreateNamedPipeW consumes the attributes during the call. The handle is non-inheritable.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, ptr::from_mut(&mut attributes).cast())
    }
}

/// Reserves a local named pipe and rejects an existing server using the same name.
pub fn bind_named_pipe(name: &OsStr) -> Result<NamedPipeServer, DaemonError> {
    let value = name.to_string_lossy();
    let valid = value
        .strip_prefix(r"\\.\pipe\")
        .is_some_and(|tail| !tail.is_empty() && !tail.contains('\0'));
    if !valid {
        return Err(DaemonError::Ipc(
            "expected a local \\\\.\\pipe\\ name".into(),
        ));
    }
    Ok(create(name, true)?)
}

/// Creates the next pipe instance, retrying after a pause. `None` when shutdown was requested.
async fn next_pipe(name: &OsStr, shutdown: &watch::Receiver<bool>) -> Option<NamedPipeServer> {
    let mut failing = false;
    while !*shutdown.borrow() {
        match create(name, false) {
            Ok(pipe) => return Some(pipe),
            Err(err) => {
                if !failing {
                    eprintln!("riff-daemon: pipe create failed ({}); retrying", err.kind());
                    failing = true;
                }
                tokio::time::sleep(ACCEPT_BACKOFF).await;
            }
        }
    }
    None
}

/// Accepts NDJSON clients until the shutdown signal is set or closed.
pub async fn serve_named_pipe(
    mut pending: NamedPipeServer,
    name: &OsStr,
    state: Arc<DaemonState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    let mut clients = tokio::task::JoinSet::new();
    let mut failing = false;
    while !*shutdown.borrow() {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() { break; }
            }
            connected = pending.connect() => {
                // A failed connect or create does not end the service: log, pause, carry on.
                if let Err(err) = connected {
                    if !failing {
                        eprintln!("riff-daemon: pipe connect failed ({}); retrying", err.kind());
                        failing = true;
                    }
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    match next_pipe(name, &shutdown).await {
                        Some(next) => pending = next,
                        None => break,
                    }
                    continue;
                }
                failing = false;
                let Some(next) = next_pipe(name, &shutdown).await else { break };
                let client = std::mem::replace(&mut pending, next);
                let state = Arc::clone(&state);
                clients.spawn(async move {
                    let _ = handle_connection(client, state).await;
                });
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
    clients.shutdown().await;
    Ok(())
}

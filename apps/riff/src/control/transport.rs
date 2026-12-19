//! Where the control API listens: the named pipe `\\.\pipe\riff` on Windows, the socket
//! `$XDG_RUNTIME_DIR/riff/riff.sock` elsewhere. Both are the old daemon's, so what talked
//! to it finds the app in the same place.
//!
//! Only this user can connect. Windows: the pipe is made with an access list of its own
//! (the default one lets every user of the PC open it for reading) and refuses clients
//! from the network. Unix: the socket is 0600 in a 0700 directory, and a client running
//! as someone else is turned away.

use std::ffi::OsString;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

use super::{MAX_LINE, Server};

/// Connections served at once. One more is closed as soon as it opens.
const MAX_CLIENTS: usize = 32;

/// Where to listen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// A full `\\.\pipe\…` name.
    #[cfg_attr(not(windows), allow(dead_code))]
    Pipe(String),
    #[cfg_attr(not(unix), allow(dead_code))]
    Socket(std::path::PathBuf),
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pipe(name) => f.write_str(name),
            Self::Socket(path) => write!(f, "{}", path.display()),
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub const DEFAULT_PIPE: &str = r"\\.\pipe\riff";
#[cfg_attr(not(windows), allow(dead_code))]
const PIPE_PREFIX: &str = r"\\.\pipe\";

/// The value after `--name` (or in `--name=value`) among `args`.
fn flag(args: &[OsString], name: &str) -> Option<OsString> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next().cloned();
        }
        if let Some(value) = arg.to_str().and_then(|a| a.strip_prefix(name)).and_then(|rest| rest.strip_prefix('=')) {
            return Some(value.into());
        }
    }
    None
}

/// A pipe name as given: `\\.\pipe\name`, or just `name`. Only a pipe on this computer.
#[cfg_attr(not(windows), allow(dead_code))]
fn pipe_name(given: &str) -> Result<String, String> {
    let tail = given.strip_prefix(PIPE_PREFIX).unwrap_or(given);
    if tail.is_empty() || tail.len() > 200 || tail.contains(['\\', '/', '\0']) {
        return Err(format!("not a local pipe name (\\\\.\\pipe\\<name>): {given}"));
    }
    Ok(format!("{PIPE_PREFIX}{tail}"))
}

/// The endpoint for this run: `--pipe` / `--socket` on the command line, else `RIFF_PIPE` /
/// `RIFF_SOCKET`, else the default.
pub fn endpoint() -> Result<Endpoint, String> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    endpoint_from(&args, |name| std::env::var_os(name).filter(|v| !v.is_empty()))
}

/// Whether this run names its endpoint itself rather than taking the default.
pub fn named() -> bool {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let given = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    flag(&args, "--pipe").is_some() || flag(&args, "--socket").is_some() || given("RIFF_PIPE") || given("RIFF_SOCKET")
}

#[cfg(windows)]
pub fn endpoint_from(args: &[OsString], env: impl Fn(&str) -> Option<OsString>) -> Result<Endpoint, String> {
    match flag(args, "--pipe").or_else(|| env("RIFF_PIPE")) {
        Some(name) => pipe_name(&name.to_string_lossy()).map(Endpoint::Pipe),
        None => Ok(Endpoint::Pipe(DEFAULT_PIPE.to_owned())),
    }
}

#[cfg(unix)]
pub fn endpoint_from(args: &[OsString], env: impl Fn(&str) -> Option<OsString>) -> Result<Endpoint, String> {
    if let Some(path) = flag(args, "--socket").or_else(|| env("RIFF_SOCKET")) {
        return Ok(Endpoint::Socket(path.into()));
    }
    // The daemon's own fallback, so its clients look in the same place.
    Ok(Endpoint::Socket(match env("XDG_RUNTIME_DIR") {
        Some(dir) => std::path::PathBuf::from(dir).join("riff").join("riff.sock"),
        // SAFETY: getuid takes nothing and cannot fail.
        None => std::path::PathBuf::from(format!("/tmp/riff-{}.sock", unsafe { libc::getuid() })),
    }))
}

#[cfg(not(any(windows, unix)))]
pub fn endpoint_from(_: &[OsString], _: impl Fn(&str) -> Option<OsString>) -> Result<Endpoint, String> {
    Err("the control API needs named pipes or Unix sockets".to_owned())
}

/// One request line, read into `buf`.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// The client hung up.
    End,
    Text,
    /// Longer than [`MAX_LINE`]: read to its end and dropped, without keeping it.
    TooLong,
}

/// Read up to the next newline. `buf` gets the line without it, and never more than
/// [`MAX_LINE`] bytes: the rest of a longer line is read and thrown away as it comes.
async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<Line> {
    buf.clear();
    let mut too_long = false;
    let mut any = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            // The last line may come without its newline.
            return Ok(match (any, too_long) {
                (false, _) => Line::End,
                (true, true) => Line::TooLong,
                (true, false) => Line::Text,
            });
        }
        any = true;
        let newline = chunk.iter().position(|b| *b == b'\n');
        let part = &chunk[..newline.unwrap_or(chunk.len())];
        if !too_long {
            if buf.len() + part.len() > MAX_LINE {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(part);
            }
        }
        let used = newline.map_or(chunk.len(), |i| i + 1);
        reader.consume(used);
        if newline.is_some() {
            return Ok(if too_long { Line::TooLong } else { Line::Text });
        }
    }
}

/// Serve one client until it hangs up: a reply for every line, in order.
pub async fn handle_connection<S: AsyncRead + AsyncWrite>(stream: S, server: Arc<Server>) -> io::Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    loop {
        let reply = match read_line(&mut reader, &mut buf).await? {
            Line::End => return Ok(()),
            Line::TooLong => super::too_long_line(),
            Line::Text => match std::str::from_utf8(&buf) {
                Ok(line) if line.trim().is_empty() => continue,
                Ok(line) => server.handle_line(line).await,
                Err(_) => super::not_text_line(),
            },
        };
        write.write_all(reply.as_bytes()).await?;
        write.write_all(b"\n").await?;
        write.flush().await?;
    }
}

/// Serve `client` on a task of its own, unless [`MAX_CLIENTS`] are being served already.
fn spawn_client<S: AsyncRead + AsyncWrite + Send + 'static>(client: S, server: &Arc<Server>, limit: &Arc<Semaphore>) {
    let Ok(permit) = limit.clone().try_acquire_owned() else {
        log::debug!("control: too many clients; one turned away");
        return;
    };
    let server = server.clone();
    tokio::spawn(async move {
        let _permit = permit;
        // A client that hangs up mid-line ends here too. What it sent is never logged.
        if let Err(e) = handle_connection(client, server).await {
            log::debug!("control client: {}", e.kind());
        }
    });
}

#[cfg(windows)]
pub use windows::{bind, serve};

#[cfg(unix)]
pub use unix::{bind, serve};

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::sync::Arc;

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio::sync::Semaphore;

    use super::{Duration, Endpoint, MAX_CLIENTS, Server, spawn_client};

    /// Everything to the pipe's owner (the user this app runs as) and to the system, and
    /// nothing to anyone else. Without it Windows gives a pipe its default access list,
    /// which also lets Everyone and anonymous logons open it to read. The daemon used the
    /// same list.
    const ACCESS: &str = "D:P(A;;GA;;;SY)(A;;GA;;;OW)";
    const SDDL_REVISION_1: u32 = 1;

    // Declared here so Cargo.toml's `windows` features stay as upstream has them.
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl: *const u16, revision: u32, descriptor: *mut *mut c_void, size: *mut u32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    /// Win32's `SECURITY_ATTRIBUTES`.
    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    /// The access list above as Windows wants it, freed when dropped.
    struct Security(*mut c_void);

    impl Security {
        fn new() -> io::Result<Self> {
            let sddl: Vec<u16> = ACCESS.encode_utf16().chain([0]).collect();
            let mut descriptor = std::ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated and outlives the call; Windows allocates
            // the descriptor it writes to `descriptor`.
            let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor, std::ptr::null_mut()) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(descriptor))
        }
    }

    impl Drop for Security {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW,
            // which says to free it with LocalFree; not used after this.
            unsafe { LocalFree(self.0) };
        }
    }

    /// One more instance of the pipe, waiting for a client. `first`: fail if the name is
    /// taken, so another program's pipe is never joined.
    fn instance(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let security = Security::new()?;
        let mut attributes = SecurityAttributes { length: std::mem::size_of::<SecurityAttributes>() as u32, descriptor: security.0, inherit: 0 };
        // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES for the length of the call,
        // which copies what it needs; the handle is not inherited by child processes.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, std::ptr::from_mut(&mut attributes).cast())
        }
    }

    pub struct Listener {
        name: String,
        waiting: NamedPipeServer,
    }

    /// Take the pipe's name. Fails if something else has it (the old daemon, another Riff).
    /// Inside a Tokio runtime.
    pub fn bind(endpoint: &Endpoint) -> io::Result<Listener> {
        let Endpoint::Pipe(name) = endpoint else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a pipe name"));
        };
        Ok(Listener { name: name.clone(), waiting: instance(name, true)? })
    }

    /// Instances kept waiting for a client. A client that finds none waiting is told the
    /// pipe is busy and has to try again, which two connecting at the same moment
    /// otherwise would be.
    const WAITING: usize = 4;

    /// Serve clients for as long as the task runs.
    pub async fn serve(listener: Listener, server: Arc<Server>) {
        let limit = Arc::new(Semaphore::new(MAX_CLIENTS));
        let Listener { name, waiting } = listener;
        // Ended with this task: a `JoinSet` stops its tasks when dropped.
        let mut accepting = tokio::task::JoinSet::new();
        accepting.spawn(accept(name.clone(), waiting, server.clone(), limit.clone()));
        for _ in 1..WAITING {
            match instance(&name, false) {
                Ok(waiting) => drop(accepting.spawn(accept(name.clone(), waiting, server.clone(), limit.clone()))),
                Err(e) => log::warn!("control pipe: {e}"),
            }
        }
        while accepting.join_next().await.is_some() {}
    }

    /// Hand each client that connects to `waiting` on, and wait for the next on a new instance.
    async fn accept(name: String, mut waiting: NamedPipeServer, server: Arc<Server>, limit: Arc<Semaphore>) {
        loop {
            let connected = waiting.connect().await;
            // The next instance before this one is handed on, so the name is never free.
            let next = loop {
                match instance(&name, false) {
                    Ok(next) => break next,
                    Err(e) => {
                        log::warn!("control pipe: {e}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            };
            let client = std::mem::replace(&mut waiting, next);
            match connected {
                Ok(()) => spawn_client(client, &server, &limit),
                Err(e) => log::debug!("control pipe: {e}"),
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use tokio::net::UnixListener;
    use tokio::sync::Semaphore;

    use super::{Duration, Endpoint, MAX_CLIENTS, Server, spawn_client};

    pub struct Listener {
        listener: UnixListener,
        path: PathBuf,
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Whether `path` is the socket's default place under `$XDG_RUNTIME_DIR`, whose
    /// directory is the app's own.
    fn own_dir(path: &Path) -> bool {
        std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).is_some_and(|d| path == Path::new(&d).join("riff").join("riff.sock"))
    }

    /// Make the socket. Fails if something else is listening there (the old daemon,
    /// another Riff) or the path is some other kind of file; a socket nobody answers on
    /// is one a crash left, and is replaced. Inside a Tokio runtime.
    pub fn bind(endpoint: &Endpoint) -> io::Result<Listener> {
        let Endpoint::Socket(path) = endpoint else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a socket path"));
        };
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
            // Made earlier with other rights, say. Only the app's own directory: one named
            // with --socket (/tmp, a home folder) keeps the rights it has.
            if own_dir(path) {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_socket() => {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "something that isn't a socket is in the way"));
            }
            Ok(_) => match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "another program is listening there")),
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => std::fs::remove_file(path)?,
                Err(e) => return Err(e),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        let made = Listener { listener, path: path.clone() };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(made)
    }

    /// Serve clients for as long as the task runs. The socket's file goes with it.
    pub async fn serve(listener: Listener, server: Arc<Server>) {
        let limit = Arc::new(Semaphore::new(MAX_CLIENTS));
        // SAFETY: getuid takes nothing and cannot fail.
        let me = unsafe { libc::getuid() };
        loop {
            match listener.listener.accept().await {
                // The socket's rights already keep other users out; this is the same rule
                // asked of the client itself.
                Ok((client, _)) => match client.peer_cred() {
                    Ok(cred) if cred.uid() == me => spawn_client(client, &server, &limit),
                    Ok(_) => log::warn!("control socket: a client of another user was turned away"),
                    Err(e) => log::debug!("control socket: {e}"),
                },
                Err(e) => {
                    log::warn!("control socket: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_flag_is_read_in_both_spellings() {
        assert_eq!(flag(&args(&["--pipe", "a"]), "--pipe"), Some("a".into()));
        assert_eq!(flag(&args(&["x", "--pipe=b", "y"]), "--pipe"), Some("b".into()));
        assert_eq!(flag(&args(&["--pipes", "a"]), "--pipe"), None);
        assert_eq!(flag(&args(&["--pipe"]), "--pipe"), None);
    }

    #[test]
    fn a_pipe_is_named_in_full_or_by_its_last_part_and_is_always_local() {
        assert_eq!(pipe_name("riff-test").as_deref(), Ok(r"\\.\pipe\riff-test"));
        assert_eq!(pipe_name(r"\\.\pipe\riff-test").as_deref(), Ok(r"\\.\pipe\riff-test"));
        // Another computer's pipe, a path, nothing.
        assert!(pipe_name(r"\\server\pipe\riff").is_err());
        assert!(pipe_name(r"\\.\pipe\a\b").is_err());
        assert!(pipe_name("a/b").is_err());
        assert!(pipe_name("").is_err());
        assert!(pipe_name(r"\\.\pipe\").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_pipe_is_the_daemons_unless_told_otherwise() {
        let none = |_: &str| None;
        assert_eq!(endpoint_from(&[], none), Ok(Endpoint::Pipe(r"\\.\pipe\riff".into())));
        let env = |name: &str| (name == "RIFF_PIPE").then(|| OsString::from("from-env"));
        assert_eq!(endpoint_from(&[], env), Ok(Endpoint::Pipe(r"\\.\pipe\from-env".into())));
        // The command line wins.
        assert_eq!(endpoint_from(&args(&["--pipe", r"\\.\pipe\from-arg"]), env), Ok(Endpoint::Pipe(r"\\.\pipe\from-arg".into())));
        assert!(endpoint_from(&args(&["--pipe", r"\\elsewhere\pipe\x"]), none).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_is_the_daemons_unless_told_otherwise() {
        let runtime = |name: &str| (name == "XDG_RUNTIME_DIR").then(|| OsString::from("/run/user/1000"));
        assert_eq!(endpoint_from(&[], runtime), Ok(Endpoint::Socket("/run/user/1000/riff/riff.sock".into())));
        let env = |name: &str| (name == "RIFF_SOCKET").then(|| OsString::from("/tmp/from-env.sock"));
        assert_eq!(endpoint_from(&[], env), Ok(Endpoint::Socket("/tmp/from-env.sock".into())));
        assert_eq!(endpoint_from(&args(&["--socket", "/tmp/from-arg.sock"]), env), Ok(Endpoint::Socket("/tmp/from-arg.sock".into())));
        let Ok(Endpoint::Socket(fallback)) = endpoint_from(&[], |_| None) else { panic!("no fallback") };
        assert!(fallback.to_string_lossy().starts_with("/tmp/riff-"), "{}", fallback.display());
    }

    async fn lines(input: &[u8]) -> Vec<(Line, usize)> {
        // A small buffer, so lines arrive in pieces as they do from a pipe.
        let mut reader = BufReader::with_capacity(7, input);
        let mut buf = Vec::new();
        let mut out = Vec::new();
        loop {
            let line = read_line(&mut reader, &mut buf).await.unwrap();
            if line == Line::End {
                return out;
            }
            out.push((line, buf.len()));
        }
    }

    #[tokio::test]
    async fn lines_are_split_at_newlines_and_the_last_needs_none() {
        assert_eq!(lines(b"{\"cmd\":\"a\"}\n\n{}").await, [(Line::Text, 11), (Line::Text, 0), (Line::Text, 2)]);
        assert_eq!(lines(b"").await, []);
    }

    #[tokio::test]
    async fn a_line_over_the_limit_is_dropped_whole_and_the_next_one_is_read() {
        let mut input = vec![b'x'; MAX_LINE];
        input.push(b'\n');
        input.extend(vec![b'y'; MAX_LINE + 1]);
        input.extend(b"\nok\n");
        input.extend(vec![b'z'; MAX_LINE * 3]);
        assert_eq!(lines(&input).await, [(Line::Text, MAX_LINE), (Line::TooLong, 0), (Line::Text, 2), (Line::TooLong, 0)]);
    }
}

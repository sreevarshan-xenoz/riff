use std::path::PathBuf;
use std::process::ExitCode;

use riff_daemon::{build_daemon_state_from_env, DaemonError};

#[cfg(all(target_os = "linux", feature = "mpris"))]
mod media_controls;

#[derive(Debug)]
struct CliArgs {
    headless: bool,
    socket: Option<PathBuf>,
    help: bool,
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, DaemonError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut headless = false;
    let mut socket = None;
    let mut help = false;

    let mut iter = args.into_iter().map(Into::into);
    let _program = iter.next();

    while let Some(arg) = iter.next() {
        if arg == "--headless" {
            headless = true;
        } else if arg == "--help" || arg == "-h" {
            help = true;
        } else if matches!(arg.as_str(), "--socket" | "--pipe") {
            let value = iter
                .next()
                .ok_or_else(|| DaemonError::Args(format!("{arg} requires a path argument")))?;
            socket = Some(PathBuf::from(value));
        } else if let Some(value) = arg
            .strip_prefix("--socket=")
            .or_else(|| arg.strip_prefix("--pipe="))
        {
            if value.is_empty() {
                return Err(DaemonError::Args(
                    "the endpoint path must be non-empty".to_string(),
                ));
            }
            socket = Some(PathBuf::from(value));
        } else {
            return Err(DaemonError::Args(format!("unknown argument: {arg}")));
        }
    }

    Ok(CliArgs {
        headless,
        socket,
        help,
    })
}

fn print_usage() {
    println!(
        "riff-daemon — local music player daemon\n\n\
         USAGE:\n    \
         riff-daemon [--headless] [--socket <PATH> | --pipe <NAME>]\n\n\
         OPTIONS:\n    \
         --headless         Use silent NullSink (no audio device opened)\n    \
         --socket <PATH>    Unix domain socket path (default: $XDG_RUNTIME_DIR/riff/riff.sock)\n    \
         --pipe <NAME>      Windows named pipe (default: \\\\.\\pipe\\riff)\n    \
         -h, --help         Show this help message"
    );
}

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("riff-daemon: {err}");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("riff-daemon: {err}");
            ExitCode::FAILURE
        }
    };
    // A track still opening on a slow server must not keep the daemon from exiting.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    code
}

async fn run() -> Result<(), DaemonError> {
    let args = parse_args(std::env::args())?;
    if args.help {
        print_usage();
        return Ok(());
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        return Err(DaemonError::UnsupportedPlatform(
            riff_daemon::ipc::unsupported_platform_error(),
        ));
    }

    #[cfg(any(unix, windows))]
    {
        use riff_daemon::ipc;
        use tokio::sync::watch;

        #[cfg(unix)]
        let endpoint = args.socket.unwrap_or_else(ipc::default_socket_path);
        #[cfg(windows)]
        let endpoint = args
            .socket
            .unwrap_or_else(|| PathBuf::from(ipc::DEFAULT_PIPE_NAME));
        let state = build_daemon_state_from_env(args.headless)?;
        #[cfg(unix)]
        let listener = ipc::bind_unix_socket(&endpoint)?;
        #[cfg(windows)]
        let listener = ipc::bind_named_pipe(endpoint.as_os_str())?;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        #[cfg(all(target_os = "linux", feature = "mpris"))]
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            && !std::env::var("RIFF_MPRIS_ENABLED").is_ok_and(|value| value == "0")
        {
            let state = std::sync::Arc::clone(&state);
            let shutdown_tx = shutdown_tx.clone();
            tokio::spawn(async move {
                if let Err(error) = media_controls::run(state, shutdown_tx).await {
                    eprintln!("riff-daemon: MPRIS unavailable ({error:?})");
                }
            });
        }
        #[cfg(feature = "source-podcast")]
        let checkpoint = {
            let state = std::sync::Arc::downgrade(&state);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                    let Some(state) = state.upgrade() else { break };
                    if tokio::task::spawn_blocking(move || state.checkpoint_podcast())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };
        let advance = riff_daemon::spawn_queue_advance(&state, std::time::Duration::from_secs(5));
        let scrobble = riff_daemon::spawn_scrobbler(&state);
        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = signal_tx.send(true);
        });

        #[cfg(unix)]
        let result = ipc::serve_unix_listener_with_state(
            listener,
            endpoint,
            std::sync::Arc::clone(&state),
            shutdown_rx,
        )
        .await;
        #[cfg(windows)]
        let result = ipc::serve_named_pipe(
            listener,
            endpoint.as_os_str(),
            std::sync::Arc::clone(&state),
            shutdown_rx,
        )
        .await;
        let _ = shutdown_tx.send(true);
        #[cfg(feature = "source-podcast")]
        checkpoint.abort();
        advance.abort();
        if let Some(scrobble) = scrobble {
            scrobble.abort();
        }
        state.checkpoint_podcast();
        result
    }
}

#[cfg(windows)]
async fn wait_for_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut sigterm) => {
            tokio::select! {
                _ = ctrl_c => {}
                _ = sigterm.recv() => {}
            }
        }
        Err(_) => {
            let _ = ctrl_c.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::parse_args;

    #[test]
    fn cli_arg_parsing() {
        let parsed = parse_args(["riff-daemon", "--headless", "--socket", "/tmp/r.sock"]).unwrap();
        assert!(parsed.headless);
        assert_eq!(parsed.socket, Some(PathBuf::from("/tmp/r.sock")));
        assert!(!parsed.help);

        let eq_parsed = parse_args(["riff-daemon", "--socket=/tmp/eq.sock"]).unwrap();
        assert!(!eq_parsed.headless);
        assert_eq!(eq_parsed.socket, Some(PathBuf::from("/tmp/eq.sock")));

        assert!(parse_args(["riff-daemon", "--socket"]).is_err());
        assert!(parse_args(["riff-daemon", "--bogus"]).is_err());
    }
}

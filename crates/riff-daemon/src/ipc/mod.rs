#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{
    bind_unix_socket, default_socket_path, serve_unix_listener, serve_unix_listener_with_state,
};

#[cfg(windows)]
pub use windows::{bind_named_pipe, serve_named_pipe, DEFAULT_PIPE_NAME};

#[cfg(not(any(unix, windows)))]
/// Explains which local IPC transports this binary supports.
pub fn unsupported_platform_error() -> &'static str {
    "local IPC is available through Unix sockets and Windows named pipes"
}

/// Pause after a failed `accept` (out of descriptors, aborted connection) before trying again.
#[cfg(any(unix, windows))]
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Longest request line accepted, the same limit the Riff app's control API applies.
#[cfg(any(unix, windows))]
const MAX_REQUEST_BYTES: usize = 64 * 1024;

#[cfg(any(unix, windows))]
enum Request {
    Line,
    TooLong,
    Closed,
}

/// Reads one line into `line` (without its newline), refusing to buffer more than
/// [`MAX_REQUEST_BYTES`]. A final line without a newline still counts.
#[cfg(any(unix, windows))]
async fn read_request<R>(reader: &mut R, line: &mut Vec<u8>) -> std::io::Result<Request>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if line.is_empty() {
                Request::Closed
            } else {
                Request::Line
            });
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if line.len() + take > MAX_REQUEST_BYTES {
            return Ok(Request::TooLong);
        }
        line.extend_from_slice(&chunk[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Request::Line);
        }
    }
}

#[cfg(any(unix, windows))]
async fn handle_connection<S>(
    stream: S,
    state: std::sync::Arc<crate::DaemonState>,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite,
{
    use tokio::io::{split, AsyncReadExt, AsyncWriteExt, BufReader};
    let (read_half, mut write_half) = split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line = Vec::new();
    loop {
        line.clear();
        let reply = match read_request(&mut reader, &mut line).await? {
            Request::Closed => return Ok(()),
            Request::Line => match std::str::from_utf8(&line) {
                Ok(text) if text.trim().is_empty() => continue,
                Ok(text) => crate::api::handle_line(&state, text).await,
                Err(_) => crate::api::error_line("invalid_request", "request is not valid UTF-8"),
            },
            Request::TooLong => {
                let reply = crate::api::error_line(
                    "invalid_request",
                    format!("request line exceeds {} KiB", MAX_REQUEST_BYTES / 1024),
                );
                write_half.write_all(reply.as_bytes()).await?;
                write_half.write_all(b"\n").await?;
                write_half.flush().await?;
                // Discard a little of what is still coming (not buffering it) so that closing
                // does not reset the connection before the sender has read the reply.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    tokio::io::copy(&mut (&mut reader).take(1 << 20), &mut tokio::io::sink()),
                )
                .await;
                return Ok(());
            }
        };
        write_half.write_all(reply.as_bytes()).await?;
        write_half.write_all(b"\n").await?;
        write_half.flush().await?;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use riff_core::audio::{NullSink, Player};
    use serde_json::Value;
    use tokio::io::{duplex, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    use super::{handle_connection, MAX_REQUEST_BYTES};
    use crate::DaemonState;

    fn state() -> Arc<DaemonState> {
        Arc::new(DaemonState::from_player(Arc::new(Player::new(Arc::new(
            NullSink::new(),
        )))))
    }

    #[tokio::test]
    async fn a_request_line_over_64_kib_gets_an_error_and_the_connection_closes() {
        let (client, server) = duplex(16 * 1024);
        let task = tokio::spawn(handle_connection(server, state()));
        let (read, mut write) = tokio::io::split(client);
        let sender = tokio::spawn(async move {
            // No newline, 4 MiB: far more than the daemon may buffer. Writes fail once it closes.
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..64 {
                if write.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let mut reply = String::new();
        BufReader::new(read).read_line(&mut reply).await.unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "invalid_request");
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("64 KiB"));
        task.await.unwrap().unwrap();
        sender.abort();
    }

    #[tokio::test]
    async fn a_line_of_exactly_the_limit_is_still_answered() {
        let (mut client, server) = duplex(1 << 20);
        let task = tokio::spawn(handle_connection(server, state()));
        let mut request = br#"{"cmd":"sources","query":""#.to_vec();
        request.resize(MAX_REQUEST_BYTES - 2, b'a');
        request.extend_from_slice(br#""}"#);
        assert_eq!(request.len(), MAX_REQUEST_BYTES);
        request.push(b'\n');
        client.write_all(&request).await.unwrap();
        let mut reply = String::new();
        BufReader::new(&mut client)
            .read_line(&mut reply)
            .await
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["ok"], true);
        drop(client);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn invalid_utf8_gets_a_plain_error_and_the_connection_keeps_working() {
        let (client, server) = duplex(16 * 1024);
        let task = tokio::spawn(handle_connection(server, state()));
        let (read, mut write) = tokio::io::split(client);
        write
            .write_all(b"{\"cmd\":\"\xff\xfe\"}\n{\"cmd\":\"sources\"}\n")
            .await
            .unwrap();
        write.shutdown().await.unwrap();
        let mut replies = String::new();
        BufReader::new(read)
            .read_to_string(&mut replies)
            .await
            .unwrap();
        let mut replies = replies
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        let first = replies.next().unwrap();
        assert_eq!(first["error"]["code"], "invalid_request");
        assert!(first["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UTF-8"));
        assert_eq!(replies.next().unwrap()["ok"], true);
        assert!(replies.next().is_none());
        task.await.unwrap().unwrap();
    }
}

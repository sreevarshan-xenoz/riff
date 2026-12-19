use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A 127.0.0.1 server with two bad habits. `/trickle` answers with headers and then one byte
/// every 200 ms, forever. `/hold` waits 1.5 s before it answers with `audio`. Stops when the
/// returned flag is set.
#[allow(dead_code)] // each test crate that includes this file uses one of the two
pub fn slow_server(audio: Vec<u8>) -> (SocketAddr, Arc<AtomicBool>) {
    let (addr, stop, _, _) = slow_server_counting(audio);
    (addr, stop)
}

/// Like [`slow_server`], also counting the connections currently open on the server side, and
/// (last) how many it has accepted in all, which shows that a client has reached it. A
/// trickling connection ends when the client hangs up, so the count shows a client thread that
/// was released.
pub fn slow_server_counting(
    audio: Vec<u8>,
) -> (
    SocketAddr,
    Arc<AtomicBool>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let live = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&live);
    let accepted = Arc::new(AtomicUsize::new(0));
    let total = Arc::clone(&accepted);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (flag, audio) = (Arc::clone(&flag), audio.clone());
            let counter = Arc::clone(&counter);
            counter.fetch_add(1, Ordering::SeqCst);
            total.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                struct Open(Arc<AtomicUsize>);
                impl Drop for Open {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _open = Open(counter);
                let mut request = [0u8; 4096];
                let read = stream.read(&mut request).unwrap_or(0);
                let first_line = String::from_utf8_lossy(&request[..read]).to_string();
                if first_line.starts_with("GET /hold") {
                    std::thread::sleep(Duration::from_millis(1500));
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\r\n",
                        audio.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&audio);
                    return;
                }
                let head = b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n\r\n";
                if stream.write_all(head).is_err() {
                    return;
                }
                while !flag.load(Ordering::Relaxed) && stream.write_all(b"x").is_ok() {
                    std::thread::sleep(Duration::from_millis(200));
                }
            });
        }
    });
    (addr, stop, live, accepted)
}

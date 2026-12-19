#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Running out of file descriptors makes `accept` fail. The daemon must log it, back off and keep
/// its socket, then serve again once descriptors are free.
#[test]
fn running_out_of_descriptors_does_not_stop_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("riff.sock");
    let mut daemon = Daemon(
        Command::new("sh")
            .args(["-c", r#"ulimit -n 40; exec "$0" --headless --socket "$1""#])
            .arg(env!("CARGO_BIN_EXE_riff-daemon"))
            .arg(&socket)
            .env_clear()
            .env("HOME", dir.path())
            .env("RIFF_DB", dir.path().join("riff.sqlite3"))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.path().join("stderr.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < deadline, "daemon did not start");
        std::thread::sleep(Duration::from_millis(20));
    }

    let held: Vec<_> = (0..100)
        .filter_map(|_| UnixStream::connect(&socket).ok())
        .collect();
    assert!(
        held.len() > 40,
        "expected to exhaust the daemon's descriptors"
    );
    // Two seconds of failing accepts. The failure is logged once per streak, not once per
    // attempt: a streak can end (a descriptor frees up as a client drops) and another begin, so
    // a handful of lines is fine, but nothing like one for every 100 ms back-off tick.
    let wakeups_before = wakeups(daemon.0.id());
    let observing = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    let ticks = observing.elapsed().as_millis() as usize / 100;
    assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
    assert!(socket.exists(), "socket was removed");
    let log = std::fs::read_to_string(dir.path().join("stderr.log")).unwrap();
    let failures = log
        .lines()
        .filter(|line| line.contains("accept failed"))
        .count();
    assert!(
        (1..=5).contains(&failures),
        "accept failures are logged once per streak, not per attempt ({failures} lines):\n{log}"
    );
    assert!(
        failures * 3 <= ticks,
        "{failures} log lines for {ticks} back-off ticks:\n{log}"
    );
    // With the 100 ms back-off that is about 20 wakeups; a loop without it makes thousands.
    if let (Some(before), Some(after)) = (wakeups_before, wakeups(daemon.0.id())) {
        assert!(
            after - before < 500,
            "the accept loop is spinning: {} wakeups",
            after - before
        );
    }
    drop(held);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = UnixStream::connect(&socket).ok().and_then(|mut stream| {
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            stream.write_all(b"{\"cmd\":\"sources\"}\n").ok()?;
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).ok()?;
            Some(line)
        });
        if reply.is_some_and(|line| line.contains(r#""ok":true"#)) {
            break;
        }
        assert!(Instant::now() < deadline, "daemon did not recover");
    }
}

/// Voluntary context switches of all threads of a process (about one per wakeup), from /proc.
fn wakeups(pid: u32) -> Option<u64> {
    let mut total = 0;
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).ok()? {
        let status = std::fs::read_to_string(task.ok()?.path().join("status")).ok()?;
        total += status
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))?
            .trim()
            .parse::<u64>()
            .ok()?;
    }
    Some(total)
}

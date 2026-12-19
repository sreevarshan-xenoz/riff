//! Riff must not talk to services the upstream project (ytm-rs) runs: its relay, its
//! lyrics proxy, its website or its release feed (see RIFF-CHANGES.md). This reads the
//! app's own source and packaging and fails if any of those addresses comes back, as a
//! merge from upstream could bring them.

use std::path::{Path, PathBuf};

/// Hosts and feeds that belong to upstream.
const FORBIDDEN: [&str; 3] = ["grapedjuice.workers.dev", "grapedjuice.github.io", "api.github.com/repos/grapedjuice"];

/// What ships or builds into the app. UPSTREAM.md, RIFF-CHANGES.md and LICENSE, which
/// may name upstream's addresses, are outside these, as is this test.
const SCANNED: [&str; 7] = ["src", "locales", "installer", "linux", "macos", "build.rs", "Cargo.toml"];

/// The forbidden addresses in `text`, with the line each is on (from 1), whatever their case.
fn hits(text: &str) -> Vec<(usize, &'static str)> {
    let mut found = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.to_lowercase();
        found.extend(FORBIDDEN.iter().filter(|host| line.contains(**host)).map(|host| (number + 1, *host)));
    }
    found
}

fn files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())).flatten() {
            files(&entry.path(), out);
        }
    } else {
        out.push(path.to_owned());
    }
}

#[test]
fn nothing_names_a_service_upstream_runs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut all = Vec::new();
    for part in SCANNED {
        let path = root.join(part);
        assert!(path.exists(), "{} is gone: update the list this test scans", path.display());
        files(&path, &mut all);
    }
    assert!(all.len() > 100, "only {} files found: the scan isn't reading the tree", all.len());
    let mut found = Vec::new();
    for file in &all {
        // Fonts, pictures and audio fixtures aren't text; lossy is enough to find an address.
        let bytes = std::fs::read(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        for (line, host) in hits(&String::from_utf8_lossy(&bytes)) {
            found.push(format!("{}:{line}: {host}", file.strip_prefix(root).unwrap_or(file).display()));
        }
    }
    assert!(found.is_empty(), "upstream-owned services are named in:\n{}", found.join("\n"));
}

#[test]
fn the_scan_finds_each_address_and_nothing_else() {
    let relay = "const SERVER: &str = \"wss://ytm-rs-jam.GrapedJuice.workers.dev\";";
    let feed = "\n\nlet url = \"https://api.github.com/repos/grapedjuice/ytm-rs/releases\";";
    assert_eq!(hits(relay), [(1, FORBIDDEN[0])]);
    assert_eq!(hits("// https://grapedjuice.github.io/ytm-rs/jam/?c=CODE"), [(1, FORBIDDEN[1])]);
    assert_eq!(hits(feed), [(3, FORBIDDEN[2])]);
    // The credit names the author, and other projects' releases are fine.
    assert!(hits("Riff is based on ytm-rs by grapedjuice, GPL-3.0").is_empty());
    assert!(hits("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest").is_empty());
}

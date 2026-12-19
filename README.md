# riff

A music player in Rust: search, play, lyrics and playlists. It runs on its own
and plugs into [FRIDAY](https://github.com/sreevarshan-xenoz/project-friday)
("play something calm", "pause").

Local playback, catalog and personal-server streaming, internet radio, podcasts, and file playlist import are available through a Unix socket or Windows named pipe. See `docs/DESIGN.md` for the roadmap.

## Install

Download riff from the [Releases](https://github.com/sreevarshan-xenoz/riff/releases) page.
Every file there has a `.sig` beside it and is listed in `SHA256SUMS`.

| Where | File | Updates itself |
|---|---|---|
| Windows | `riff-setup-X.Y.Z.exe`, or `riff-portable-X.Y.Z.zip` | yes |
| Linux, any distribution | `riff-portable-X.Y.Z-linux-x86_64.tar.gz` (unpack it somewhere you can write to), or the `.AppImage` | yes |
| Debian, Ubuntu | `riff_X.Y.Z_amd64.deb` | no: it tells you a new version is out and links to it |
| Fedora, openSUSE | `riff-X.Y.Z-1.x86_64.rpm` | no, same |

Every network destination the app uses is listed in `apps/riff/PRIVACY.md`.

**Updates.** The app asks GitHub for the newest release (on by default; Settings, Updates).
It downloads the file for its kind of install, and installs it only if the file's SHA-256
matches the one GitHub reports and the release has a `.sig` that verifies against the public
key built into the app (`apps/riff/assets/update-key.hex`). A file with no valid signature is
deleted and the update fails with a message saying why. `docs/RELEASING.md` has the details.

To check a download yourself:

```sh
sha256sum -c SHA256SUMS --ignore-missing
node scripts/riff-release-sign.mjs verify <file> --pub apps/riff/assets/update-key.hex
```

**With FRIDAY.** riff plugs into [FRIDAY](https://github.com/sreevarshan-xenoz/project-friday)
("play something calm", "pause the music") through its local socket. FRIDAY never starts riff
by itself and says plainly when it is not running; in private mode FRIDAY keeps riff local-only.
To have riff open when you sign in, use Settings, Open when you sign in (off, in a window,
minimized or in the tray).

FRIDAY OS releases after 0.32.2 offer riff in the installer's Apps step, ticked by default,
with its own "start in the tray at login" line. The installer downloads this release's
portable build and checks it against a checksum FRIDAY pins; riff then updates itself as above.

## Running headless

Start the daemon with the silent `NullSink` on a Unix domain socket (default `$XDG_RUNTIME_DIR/riff/riff.sock`, mode `0600`; on Windows the daemon serves the named pipe `\\.\pipe\riff` instead, or the one named by `--pipe`):

```sh
cargo run -p riff-daemon -- --headless --socket /tmp/riff.sock
```

Send newline-delimited JSON commands (one JSON object per line):

```sh
# List compiled-in sources and whether each is enabled
printf '{"cmd":"sources"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock

# Search across all enabled sources (or pass "source":"audius" / "limit":10)
printf '{"cmd":"search","query":"ambient","limit":10}\n' | socat - UNIX-CONNECT:/tmp/riff.sock

# Play a resolved track_id from any enabled source, a search query, or a local file path
printf '{"cmd":"play","track_id":"audius:123"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
printf '{"cmd":"play","query":"ambient"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
printf '{"cmd":"play","path":"/path/to/track.wav"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock

# Seek within Range-capable streams or local files (milliseconds)
printf '{"cmd":"seek","position_ms":15000}\n' | socat - UNIX-CONNECT:/tmp/riff.sock

# Inspect current state, metadata, source, position_ms, and duration_ms
printf '{"cmd":"now-playing"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock

# Pause playback (idempotent), or send {"cmd":"play"} to resume
printf '{"cmd":"pause"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
```

To enable real audio device output via `rodio`, build with `--features device` and omit `--headless`.

## Sources

Three open public-API sources are included behind Cargo features (all three enabled by default):

- **`audius`** (`source-audius`): searches and streams via the public Audius API (`app_name=riff`, using host discovery via `https://api.audius.co` or a configured base URL).
- **`jamendo`** (`source-jamendo`): searches and streams via the public Jamendo v3.0 API. **Requires your own Jamendo `client_id`** — `riff` does not bundle any key. Without a key, `sources` reports `jamendo` as disabled with reason `"no client id"`, and requests to it return `source_disabled` without making network calls.
- **`archive`** (`source-archive`): searches audio items via Internet Archive `advancedsearch.php`, inspects `/metadata/<id>` to select the best playable audio file (e.g. original lossless/audio or VBR MP3), and streams from `/download/<id>/<file>`.

To build the daemon for local playback only, run `cargo build -p riff-daemon --no-default-features`. Add `--features source-archive` to build with Internet Archive as the only online provider.

### Enabling Jamendo

Register an application on the Jamendo developer portal to obtain a `client_id`, then export `RIFF_JAMENDO_CLIENT_ID` before starting `riff-daemon`:

```sh
RIFF_JAMENDO_CLIENT_ID=your_client_id cargo run -p riff-daemon -- --headless --socket /tmp/riff.sock
```

### Bandcamp, YouTube Music, and SoundCloud

Install `yt-dlp` on `PATH` or set `RIFF_YTDLP_PATH` to its executable before starting the daemon. For YouTube Music, follow the upstream setup for YouTube support, including a supported JavaScript runtime. [yt-dlp setup](https://github.com/yt-dlp/yt-dlp#dependencies)

```sh
printf '{"cmd":"play","uri":"https://artist.bandcamp.com/track/title"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
printf '{"cmd":"search","source":"youtube-music","query":"ambient","limit":5}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
printf '{"cmd":"play","source":"soundcloud","query":"ambient"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
```

Play a search result using its returned `track_id`, or pass a public YouTube Music or SoundCloud track page in `uri`. Bandcamp currently accepts track links only. SoundCloud HLS playback requires FFmpeg on `PATH` or `RIFF_FFMPEG_PATH` and plays forward-only. The `sources` command reports extractor availability. The first successful `play` or search with results per site and daemon run includes a `notice` or `notices` field.

The `source-ytdlp` feature is included in default builds. Set `RIFF_BANDCAMP_ENABLED=0`, `RIFF_YOUTUBE_MUSIC_ENABLED=0`, or `RIFF_SOUNDCLOUD_ENABLED=0` to turn off a site. This command builds with the open catalogs and omits `yt-dlp` support.

```sh
cargo build -p riff-daemon --no-default-features --features source-audius,source-jamendo,source-archive
```

### Playing other supported links

Set `source` to `ytdlp` on a `play` request to resolve a public HTTPS link using a supported site extractor. Playback needs a compatible audio stream, and HLS requires FFmpeg. [Supported extractors](https://github.com/yt-dlp/yt-dlp/blob/master/supportedsites.md)

```sh
printf '{"cmd":"play","source":"ytdlp","uri":"https://vimeo.com/123456"}\n' | socat - UNIX-CONNECT:/tmp/riff.sock
```

The named site toggles also apply to these requests. Set `RIFF_YTDLP_LINKS_ENABLED=0` to turn off the `ytdlp` link provider. Direct audio URLs still play through `uri` without a `source` field.

### Internet radio

Build with `source-radio` and set `RIFF_RADIO_ENABLED=1` before starting the daemon. Set `RIFF_RADIO_URL` to use a different Radio Browser mirror.

```sh
RIFF_RADIO_ENABLED=1 cargo run -p riff-daemon --features source-radio -- --headless --socket /tmp/riff.sock
```

Send `search` with `source: "radio"` and a station name, `genre:jazz`, or `country:IN`. Pass a returned `radio:` track ID to `play`. Radio supports direct HTTP audio and HLS via FFmpeg on `PATH` or `RIFF_FFMPEG_PATH`. Stations have no reported duration or seeking. Direct streams with ICY metadata provide `stream_title` alongside the station name in `now-playing`.

### Podcasts

Build with `source-podcast` and set `RIFF_PODCAST_ENABLED=1`. Search with `source: "podcast"` and a show name, then pass a returned `podcast:` ID to `play`. Search returns recent playable episodes from up to three matching shows. Playback uses the publisher's RSS enclosure. Riff resumes seekable episodes from their last saved position and stores offsets in the user's state directory. Set `RIFF_PODCAST_POSITIONS` to use a different file. [Apple Search API](https://performance-partners.apple.com/search-api)

```sh
RIFF_PODCAST_ENABLED=1 cargo run -p riff-daemon --features source-podcast -- --headless --socket /tmp/riff.sock
```

### ccMixter

Build with `source-ccmixter` and set `RIFF_CCMIXTER_ENABLED=1`. Search with `source: "ccmixter"` and play a returned `ccmixter:` ID. Search includes each track's license and source page under `license`. Check that license before reusing the recording. [ccMixter attribution guide](https://ccmixter.org/about/attributionGenerator)

### Import a playlist file

Send `{"cmd":"playlist-import","path":"/path/to/playlist.csv"}`. Use UTF-8 CSV with a `title` header and optional `artist` header, M3U or M3U8 with optional `#EXTINF` labels, or TXT with one `Artist - Title` or `Title` per line. Relative M3U audio paths resolve from the playlist directory. The path must lead to a regular file named `.csv`, `.m3u`, `.m3u8` or `.txt`: links are resolved first, so a link to some other file is refused, and no reply quotes a file's content except the rows of a playlist you asked for. The report preserves order and marks each row `matched`, `uncertain`, or `not_found`. Importing leaves playback untouched. Supply `source` to search one catalog, or omit it to search enabled providers. The file limit is 1 MiB or 500 tracks.

### Playback queue

Send `{"cmd":"queue","action":"add","track_id":"ccmixter:42"}` to append a track or use `play_next` to put it first. Send `{"cmd":"next"}` to start the queue. When an entry finishes, the daemon starts the next one. Use `queue` without an action to list upcoming entries, or use `clear` to remove them. Use `{"cmd":"queue","action":"mode","repeat":"all","shuffle":true}` to change the session's playback mode. Repeat accepts `off`, `one`, or `all`. Upcoming entries persist across restarts in the SQLite state database. Set `RIFF_DB` to choose its location. On Linux and macOS the daemon creates the database, its folder (when the folder is named `riff`) and the podcast positions owner-only, and at startup tightens older ones and the files named by `RIFF_SERVER_CONFIG` and `RIFF_LISTENBRAINZ_TOKEN_FILE` to your account, logging how many it changed. It never follows a symbolic link to do so. Windows keeps the access rules of your profile folder. The database uses SQLite's write-ahead log with `synchronous=NORMAL`, so a queue change does not wait for the disk: if the daemon crashes nothing is lost, and if the machine loses power the last few queue changes can be, but the database is never corrupted.

### Saved playlists

Use `{"cmd":"saved-playlist","action":"create","playlist_id":"Focus"}` to create a named playlist. Use `add` with a `track_id`, `remove` with an `entry_id`, `show` to list its entries, or `enqueue` to append its tracks to the queue. The default action lists names. Use `export` with `"format":"csv"` or `"format":"m3u"` to receive the file text. Catalog entries retain Riff track IDs so the export can retain references across application restarts.

### Local library

Send `{"cmd":"library-scan","path":"/path/to/music"}` to index a local music folder and its subfolders. Search with `"source":"local"`, play the returned ID, and use `cover-art` to read embedded artwork. Rescan a folder to update its indexed tracks after files change. The index uses the same SQLite database as the playback queue.

### Synced lyrics

Place a UTF-8 `.lrc` file beside a local track with the same basename, or use embedded synced lyrics. The `now-playing` and `seek` responses include `lyric_line` when a line is active. Set `RIFF_ONLINE_LYRICS=1` to send track metadata to LRCLIB for tracks without offline lyrics. [LRCLIB API](https://lrclib.net/docs)

### ListenBrainz

Set `RIFF_LISTENBRAINZ_TOKEN_FILE` to a private file containing your token, or set `RIFF_LISTENBRAINZ_TOKEN`. Riff submits a now-playing event and records a listen after half the track or four minutes of playback, whichever comes first. Radio and podcasts are excluded. Send `{"cmd":"listen-history","user":"your-name","limit":20}` to read recent listens. [ListenBrainz API](https://listenbrainz.readthedocs.io/en/latest/users/api/core.html)

### Linux media controls

Build with `--features mpris` and run the daemon in a desktop D-Bus session. Riff appears as `org.mpris.MediaPlayer2.riff` and accepts play, pause, next, and other media-control commands through Souvlaki. Set `RIFF_MPRIS_ENABLED=0` to disable the integration.

See [FRIDAY Playback Contract](docs/FRIDAY.md) for connection details and an end-to-end smoke test for both transports.

### Personal servers

Save a JSON file outside the repository, readable only by your account. Set `RIFF_SERVER_CONFIG` to its path before starting the daemon. Configure either server or both. Use each server's base URL, including any reverse-proxy path, and use HTTPS when the connection leaves your trusted network.

```json
{
  "subsonic": {
    "url": "https://music.example.org/navidrome",
    "username": "your-user",
    "password": "your-password"
  },
  "jellyfin": {
    "url": "https://media.example.org/jellyfin",
    "token": "your-jellyfin-token",
    "user_id": "0123456789abcdef0123456789abcdef"
  }
}
```

Use `source: "subsonic"` for Subsonic or Navidrome and `source: "jellyfin"` for Jellyfin. Search and then play a returned `track_id`. Jellyfin accepts an API key or user access token, with an optional `user_id` to select a library context. Authenticated requests use the configured server URL and do not follow redirects. Streams from every other source are refused when they point, or redirect, to a loopback, private or link-local address (127.0.0.0/8, 10/8, 172.16/12, 192.168/16, 169.254/16, ::1, fc00::/7, fe80::/10, including names that resolve to them): a radio station or catalog entry cannot make riff reach into your network. Only the server address you configured is exempt, and only for that server. HLS streams are played by FFmpeg, which follows redirects and playlist URLs itself, so riff first reads the playlist through the same guarded client (sending the headers FFmpeg will send) and refuses it unless every URL in it, and in the playlists it lists down to three levels and sixteen playlists, is public; anything it cannot parse, or any nesting beyond those limits, is refused. FFmpeg is then given the final URL. Opening an HLS stream stops, and its FFmpeg process is killed, when the play is replaced or after 30 seconds. Still open: FFmpeg's own requests are not under riff's control, so a server that answers riff's check with a public address and FFmpeg's own connection a moment later with an internal one (DNS rebinding), that redirects a segment or key request after the check, or that serves FFmpeg a different playlist than it served riff (by timing or by headers other than User-Agent, Referer and Origin), is not stopped.

```json
{"cmd":"search","source":"jellyfin","query":"ambient"}
{"cmd":"play","track_id":"jellyfin:0123456789abcdef0123456789abcdef"}
{"cmd":"cover-art","track_id":"jellyfin:0123456789abcdef0123456789abcdef"}
{"cmd":"playlists","source":"subsonic"}
{"cmd":"playlist","playlist_id":"subsonic:playlist-id","offset":0,"limit":50}
```

`cover-art` returns `content_type` and `data_base64`. Playlist requests are read-only and return playable audio tracks. Set `enabled: false` in a server's block to disable it, or build without the `source-subsonic` or `source-jellyfin` Cargo feature.

## Credits and licence

riff is licensed `GPL-3.0-only AND AGPL-3.0-only`: the desktop app (`apps/riff`) is
GPL-3.0-only (a fork of ytm-rs), and `riff-core` and the daemon are AGPL-3.0-only (see
`LICENSE` and `apps/riff/LICENSE`; the Linux builds also have OpenSSL, Apache-2.0, built in).
It is inspired by [Mochy Music](https://github.com/realidkroo/Mochy-Music) (GPL-3.0, Android,
Kotlin). Any code ported from it stays GPL-3.0-compatible and is credited in
the file header and in `CREDITS.md`.

## What it will not do

riff will not include third-party servers that hand out paid-catalog lossless
audio. Sources must be ones you are allowed to use.

## Desktop app

`apps/riff` is the Riff desktop app: a native Rust window (egui, no web view) for Windows and Linux, made from [ytm-rs](https://github.com/grapedjuice/ytm-rs) by grapedjuice and licensed GPL-3.0-only (see `apps/riff/UPSTREAM.md` and `apps/riff/RIFF-CHANGES.md` for what was changed and why). YouTube Music is the default source. The other sources in this repository (local folders, Audius, Internet Archive, ccMixter, radio, podcasts, Bandcamp, SoundCloud, yt-dlp links, Jellyfin, Subsonic, Jamendo) show up under "From your sources" in search, and Settings lists each one's state.

It is a separate Cargo workspace, so `cargo test --workspace` does not build it.

```sh
cd apps/riff
cargo build --release
cargo test --locked
```

On Linux the build needs the development files for ALSA, GTK 3, WebKitGTK 4.1 (the sign-in and lyrics-check windows), libxdo, the Ayatana appindicator and D-Bus: on Ubuntu `libasound2-dev libgtk-3-dev libwebkit2gtk-4.1-dev libxdo-dev libayatana-appindicator3-dev libdbus-1-dev`, on Arch `alsa-lib gtk3 webkit2gtk-4.1 xdotool libayatana-appindicator dbus`. The built binary links WebKitGTK, so it will not start on a machine without `libwebkit2gtk-4.1`. The `.deb` and `.rpm` depend on them, `install.sh` (in the installer tarball) installs what is missing, and the AppImage and the portable tarball need them on the system (`docs/RELEASING.md`). Closing the window quits the app on Linux (and stops the music) unless Settings, Close to tray is on; with it on under Wayland the app opens through XWayland after a restart. On a desktop with no system tray (no StatusNotifier host), × minimizes the window instead of hiding it, so the music plays on and the taskbar brings it back.

The app serves the same control commands as the daemon (see `docs/FRIDAY.md`, "Riff app"): on `\\.\pipe\riff` on Windows, or `$XDG_RUNTIME_DIR/riff/riff.sock` on Linux, for the current user only. Set `RIFF_CONTROL=0` to turn that off. The app can keep playing from the tray when its window is closed. The app updates itself from this repository's signed releases (`docs/RELEASING.md`).

On Arch, `packaging/arch/PKGBUILD` builds the `riff` package from a tagged source tarball (`docs/RELEASING.md` has the dry run that tests it; nothing is published to the AUR from here).

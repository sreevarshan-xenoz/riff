# FRIDAY Playback Contract

Connect to the daemon over a local stream. On Unix, use the socket passed to `--socket` or the default `$XDG_RUNTIME_DIR/riff/riff.sock`. On Windows, use `\\.\pipe\riff` or the name passed to `--pipe`. Launch with `--headless` to test without an audio device. Production device output requires the `device` Cargo feature.

Send one UTF-8 JSON object followed by a newline. Read one JSON response per request in order. The connection can stay open across commands. Every reply includes `ok`. A failure includes `error.code` and `error.message`. A request line over 64 KiB, or one that is not valid UTF-8, is answered with `invalid_request`; the over-long line also closes the connection (the Riff app applies the same limit).

For “play something by An Artist,” send `search` using the artist name. Use the returned title and artist to choose a result. If the match is ambiguous, present a choice before playing. Pass the selected result’s `id` to `play` as `track_id`.

```json
{"cmd":"search","query":"An Artist","limit":5}
{"cmd":"play","track_id":"ccmixter:42"}
{"cmd":"now-playing"}
```

`now-playing` reports `state`, `title`, `artist`, `album`, `source`, `position_ms`, and `duration_ms`. Live radio can include `stream_title`. Titles, artists, albums, licence and playlist names, lyric lines, `stream_title`, playlist-import rows and ListenBrainz history from stations, catalogs, feeds, files and tags reach clients cleaned: control characters (including escape sequences), bidi, zero-width and invisible tag characters are removed and each is cut to 256 characters (leading spaces do not count against the cap). Tracks with synchronized lyrics can include `lyric_line`. Send `pause`, targetless `play` to resume, `stop`, or `next` as needed. Forward first-use provider `notice` or search `notices` to the listener. A `play` that is still opening a track (a slow or stalled server) does not block other commands: `now-playing`, `queue`, `seek` and the rest answer at once. A newer `play`, `next`, `pause` or `stop` replaces it (so does `queue` `clear`, or `remove` of the entry being opened, for a `next` that is opening it), and the open itself gives up and releases its connection when it is replaced or after the 30 seconds, and the replaced `play` answers with the error code `superseded`; one that has not opened after 30 seconds fails with `network_error`. `play` refuses a stream (a `uri`, a radio station, a catalog entry, a yt-dlp result, or any redirect on the way) that points to a loopback, private or link-local address, including a name that resolves to one, with `invalid_target`; only the server URL the listener configured for Subsonic or Jellyfin is exempt.

Run the headless smoke test from the repository root with Node.js. It creates its own local WAV files and SQLite database and verifies the search-to-play flow over the real transport.

```sh
cargo build -p riff-daemon --locked
node scripts/friday-smoke.mjs
```

On Linux, install `gdbus` and `dbus-run-session` to also verify that desktop Play, Pause, and Next stay in step with IPC.

```sh
cargo build -p riff-daemon --features mpris --locked
dbus-run-session -- node scripts/friday-smoke.mjs --mpris
```

## Library, lyrics, and queue editing

These commands back the desktop interface and are available to any client.

```json
{"cmd":"library-list","query":"optional words","offset":0,"limit":50}
{"cmd":"lyrics"}
{"cmd":"queue","action":"remove","entry_id":7}
{"cmd":"queue","action":"move","entry_id":7,"to":0}
```

- `library-list` pages indexed local tracks by artist, album, then title. It returns `tracks` and the `total` that match `query`. `limit` is capped at 100. A track whose id is over 512 bytes or has control or bidi characters is left out of both `tracks` and `total`, so a page can hold fewer than `limit` tracks without being the last: page by `offset += limit`, not by the number of tracks returned. (`playlist` pages the same way and has no total.) Without a configured index it returns `source_disabled`.
- `lyrics` returns `lines` as `{time_ms, text}` in playback order for the current track. The list is empty when nothing is playing or no synchronized lyrics were found. A line with empty `text` is an instrumental gap.
- `queue` `add` and `play_next`, and `saved-playlist` `add`, take a `track_id` shaped `<source>:<id>` (at most 512 bytes, no control or bidi characters); anything else is `invalid_request`.
- `next`, and the queue when a song ends, skip an entry that cannot be played (a missing file, a source that is off or down): it stays listed, `next` says in `notice` how many it skipped, and when nothing in the queue plays `next` answers with the last error. Skipped entries are tried again after `queue` `clear` or a restart, or when `next` finds nothing else left.
- `queue` `remove` deletes one entry by the `id` from `queue` listings. `move` places it at the zero-based index `to`, clamped to the end. Both return the updated queue, `not_found` for an unknown entry, and `invalid_request` when `entry_id` (or `to`) is missing.

`playlist-import` reads only a regular file with a `.csv`, `.m3u`, `.m3u8` or `.txt` extension after links are resolved (up to 1 MiB, 500 entries); anything else is `invalid_target` and no error quotes file content. The final path component is opened without following a link; a directory earlier in the path that is swapped between resolving and opening is still followed (closing that needs `openat2`, which is not used). The daemon has no list of library folders: `play` with a `path` and `library-scan` take any path the client names, which is why the daemon's socket is private to the user (the Riff app restricts `local:` plays to the folders the listener added).

## Riff app

The Riff app (`apps/riff`) owns playback and serves this contract itself, at the daemon's own endpoint, so a client written for the daemon needs no change. On a machine that runs the app, the app replaces the daemon: run one or the other. If the endpoint is already taken when the app starts (the daemon is still running, or another copy of Riff), the app says so in its log and runs without the control API.

- Windows: the named pipe `\\.\pipe\riff`. Start the app with `--pipe <name>`, or set `RIFF_PIPE`, to use another name.
- Linux and macOS: the socket `$XDG_RUNTIME_DIR/riff/riff.sock` (`/tmp/riff-$UID.sock` without `XDG_RUNTIME_DIR`). Start the app with `--socket <path>`, or set `RIFF_SOCKET`, to use another path.
- Only the user the app runs as can connect. It is not a network port, and a request line over 64 KiB is refused with `invalid_request`.
- `RIFF_CONTROL=0` turns the control API off. A profile started with `YTM_DATA_DIR` leaves the default endpoint alone unless it names its own.

The app answers `search`, `play`, `pause`, `stop`, `next`, `seek`, `now-playing`, `queue`, `lyrics`, `sources` and `cover-art` as above, with the same fields and error codes, and works with its window open, minimized or in the tray. It adds two commands:

```json
{"cmd":"previous"}
{"cmd":"volume"}
{"cmd":"volume","volume":0.5}
```

- `previous` goes back to the start of the song when it is more than a few seconds in, and to the song before otherwise, as the app's own button does. It answers like `now-playing`, and with `no_track` when nothing is loaded.
- `volume` answers `{"ok":true,"volume":0.8}`: the app's volume slider, from 0.0 to 1.0. With a `volume` field it sets it first. A value outside 0.0 to 1.0 is `invalid_request`.

What differs from the daemon:

- `sources` lists `youtube-music` first, then the other sources the app brings: `local`, `subsonic`, `jellyfin`, `audius`, `jamendo`, `archive`, `ccmixter`, `soundcloud`, `podcast`, `radio`, `bandcamp` and `ytdlp`. Each has `enabled` and, when it is false, a `reason`: no music folder added, no server set up, no Jamendo client id, yt-dlp not installed (the app never installs it), turned off in Settings, or Riff's own proxy setting in use (the other sources don't take it yet, so they stay off rather than go around it). A source that isn't set up is listed like that, never answered as an error. The listener sets them up under Settings, Connections, Music sources. Track ids are `<source>:<id>` as `search` returns them (`youtube-music:<videoId>`, `audius:<id>`, `local:file:///...`).
- `search` without `source` asks every source that is `enabled` at once and takes results from each in turn, so one catalog's first results don't fill all of `limit`. A source that takes more than a few seconds is left out of that answer, and one that fails only fails the search when none answered. With `source`, only that source is asked: `source_disabled` (with its reason) if it isn't ready, `unknown_source` for a name the app doesn't have. `notices` and `now-playing`'s `notice` carry what a source asks to be told the first time (SoundCloud's, for yt-dlp). `bandcamp` and `ytdlp` are for links and search nothing.
- `play` takes a `track_id` of any listed source, a `query` (the first result of a search of everything plays), or a `uri` that is a YouTube Music or YouTube song link, or a page of Bandcamp or SoundCloud (those need yt-dlp). A `local:` id plays only a file inside a folder the listener added in Settings; any other file, a `path`, and any other address is `invalid_target`. A song from another source plays alone: the app's autoplay doesn't queue YouTube songs after it. Live radio (`radio:<id>`) plays as it comes: `now-playing` can carry `stream_title`, `seek` answers `unseekable`, and a station that only offers HLS can't be played.
- `cover-art` answers from the source when it has a picture (a local file's embedded one); otherwise `not_found`. Liking, downloads and adding to YouTube Music playlists are for YouTube Music songs only.
- `play` with a `track_id` plays the song now, as a song clicked in the app does, so the app's autoplay may fill the queue after it. Searches are sent signed out, so they stay out of the account's search history.
- `queue` lists the songs to come after the one playing. `add` and `play_next` on an empty queue start the song, as Add to queue does in the app. `move` counts `to` among the songs to come.
- `stop` leaves the song loaded at its start: `now-playing` says `stopped`, and a targetless `play` starts it again.
- The commands that read files or folders (`library-scan`, `library-list`, `playlist-import`, `saved-playlist`) and `playlists`, `playlist` and `listen-history` are not served: they answer `unknown_command`.
- No reply names the signed-in account.

To check a running app (it only reads, unless `--play <query>` is given):

```sh
node scripts/friday-smoke-riff.mjs
node scripts/friday-smoke-riff.mjs --pipe riff-test --play "a song"
```

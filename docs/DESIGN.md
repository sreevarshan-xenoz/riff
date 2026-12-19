# riff — Architecture and Design (Draft)

> Status: The implemented roadmap includes radio, podcasts, ccMixter, file playlist import, SQLite queue and playlists, local indexing, synced lyrics, ListenBrainz, Windows named pipes, and Linux MPRIS. See Milestones 5 and 6 for the limits on third-party sources and playlist links.
> Licence: `GPL-3.0-only AND AGPL-3.0-only` (the app is GPL-3.0-only, `riff-core` and the daemon AGPL-3.0; `LICENSE`, `apps/riff/LICENSE`). Inspired by [Mochy Music](https://github.com/realidkroo/Mochy-Music) (GPL-3.0); see `CREDITS.md`.

## 1. Goals

`riff` is a Rust music player that **searches and streams online like Mochy Music** (no account needed to listen), plays local files, shows synced lyrics, and keeps playlists. Streaming is a core goal, not an add-on; every online source is still an optional, switchable module. It is designed to:

1. **Run standalone** (headless daemon + future CLI/UI frontends) with a local SQLite library, queue, and playlist store.
2. **Plug into FRIDAY** (`project-friday`) via a small, stable local JSON control API over a Unix domain socket (Linux/macOS) or named pipe (Windows).
3. **Search and stream out of the box, and stay legally clean**: open and authorized sources, your own server, and local audio files all work without relying on unauthorized lossless relays or DRM/paywall circumvention. Online sources are modules you can turn on or off.
4. **Separate core logic from transport and sources**: audio decoding, queue state, lyrics parsing/sync, and persistence live in a pure library crate (`riff-core`) behind explicit source traits; IPC, OS media integration, and process lifecycle live in `riff-daemon`.

Non-goals for the initial design: audio DSP/FX pipelines, Discord rich presence, cloud backup sync, or mobile/Android Auto targets.

---

## 2. Workspace Layout

```text
riff/
├── Cargo.toml                  # Cargo workspace (AGPL-3.0)
├── docs/
│   └── DESIGN.md               # This document
└── crates/
    ├── riff-core/              # Library crate: playback, library, queue, lyrics, storage, source traits
    │   └── src/
    │       ├── lib.rs
    │       ├── audio/          # Decoder (symphonia) + output sink (cpal/rodio) + headless null sink
    │       ├── db/             # SQLite schema & queries (tracks, albums, artists, playlists, queue)
    │       ├── library/        # Local folder scanner + tag/artwork/sidecar reader (lofty)
    │       ├── lyrics/         # Embedded tag lyrics, LRC parser, active-line lookup, LRCLIB client
    │       ├── queue/          # Playback queue, play-next, shuffle/repeat, persistence
    │       └── source/         # SourceProvider trait, registry, local and online providers
    └── riff-daemon/            # Binary crate: runtime daemon, local JSON API, MPRIS2
        └── src/
            ├── main.rs
            ├── ipc/            # Unix domain socket / Windows named pipe server (NDJSON)
            ├── api.rs          # Command dispatch: play, pause, next, queue, now-playing, search
            └── mpris.rs        # Optional Linux MPRIS2 D-Bus server (mpris-server)
```

### Crate Responsibilities

- **`riff-core`** (no IPC/D-Bus dependencies; testable in-process and headless):
  - Owns the `Player` state machine, audio decode/output thread, SQLite store, local file scanner, LRC/embedded lyrics engine, and `SourceProvider` trait.
  - Provides a deterministic/headless audio sink trait so playback state transitions, queue advancement, and `now-playing` reporting can be tested in CI without audio hardware.
- **`riff-daemon`**:
  - Instantiates `riff-core`, exposes the local JSON API to FRIDAY and local CLI/UI clients, and bridges OS media controls (MPRIS2 on Linux).

---

## 3. Local JSON API (FRIDAY Integration)

### Transport

- **Linux / macOS**: Unix domain socket at `$XDG_RUNTIME_DIR/riff/riff.sock` (fallback `/tmp/riff-$UID.sock`), permissions `0600`.
- **Windows**: Named pipe `\\.\pipe\riff`.
- **Framing**: Newline-delimited JSON (NDJSON) — one JSON request object per line, one JSON response object per line. No network listener is opened by default.

### Commands

Minimum surface for FRIDAY:

| Command | Request fields | Behaviour & response |
| --- | --- | --- |
| `play` | `query?: string`, `track_id?: string`, `uri?: string`, `path?: string`, `source?: string` | Accepts one target. With no target, resumes playback. `track_id` resolves through the registry. `path` and `file://` URIs play local files. HTTP media URLs play directly. Supported track pages resolve through their named provider, and `source: "ytdlp"` enables other supported HTTPS pages. A `query` plays the top match, optionally restricted to `source`. Returns updated `now-playing` state and an optional provider `notice` on first successful use. |
| `pause` | — | Pauses playback (idempotent). Returns `{ "ok": true, "state": "paused" }`. |
| `next` | — | Advances the queue and returns updated `now-playing` state. |
| `queue` | `action?: "list" \| "add" \| "play_next" \| "clear" \| "mode"`, `track_id?: string`, `repeat?: string`, `shuffle?: boolean` | Lists, appends, inserts, or clears upcoming items and updates playback modes. |
| `now-playing` | — | Returns playback state (`playing \| paused \| stopped`), `title`, `artist`, `album`, `source`, `position_ms`, and `duration_ms`. When present, `stream_title` identifies the current radio item and `lyric_line` holds the active lyric. |
| `search` | `query: string`, `limit?: number`, `source?: string` | Returns ranked tracks from enabled providers, including indexed local tracks, plus optional `notices` for newly used sites that contributed results. |
| `seek` | `position_ms: number` | Seeks within a local file or a seekable stream. Returns updated `now-playing` state. |
| `sources` | — | Lists registered providers, their availability, and the reason when a provider is disabled. |
| `cover-art` | `track_id: string` | Returns `content_type` and `data_base64` for an indexed local track or a track on a configured personal server. |
| `playlists` | `source: string` | Lists a configured server's playlists with provider-prefixed IDs. |
| `playlist` | `playlist_id: string`, `offset?: number`, `limit?: number` | Returns tracks in server order. Defaults to offset 0 and 50 tracks, with a maximum of 100 tracks per response. |

Error responses use a uniform shape: `{ "ok": false, "error": { "code": "...", "message": "..." } }`.

---

## 4. Milestones and Exit Tests (streaming first)

Milestones are ordered so every stage produces a working, testable increment, and so riff is usable like Mochy (search, press play, hear it) as early as possible.

### Milestone 1 — Local file playback & `now-playing` (headless testable) — built
- **Scope**: `riff-core` audio decode (`symphonia` plus a rodio device sink behind the `device` feature, and a headless `NullSink` for CI) and `riff-daemon` Unix socket server handling `play` (by local file path or `file://` URI), `pause`, and `now-playing`.
- **Exit test**: start the daemon in-process with `NullSink`, connect over a temp socket, `play` a generated WAV, see `position_ms` advance, `pause` and see it stop, resume, and get a `not_found` error for a missing file. All in `cargo test`, no sound card.

### Milestone 2 — Sources, search and streaming (open sources first) — built
- **Scope**: the `SourceProvider` trait made real: `search(query)` returns tracks with a source id, and `resolve(track)` returns a playable stream URL (with headers and expiry). A streaming input for `riff-core` (HTTP range reads through `symphonia`, buffered, seekable where the server allows it). First providers, each its own cargo feature and runtime switch: **Audius**, **Jamendo** and the **Internet Archive** (public APIs that allow third-party players). `search` and `play` by `track_id` work across sources; a `sources` command lists what is on and why anything is off.
- **Exit test**: with mocked HTTP servers standing in for each provider, `search` returns ranked results tagged by source, `play` resolves and streams a fixture file through the real decoder into `NullSink`, `position_ms` advances, a seek works, and a disabled source returns a clear `source_disabled` error without any network call.

### Milestone 3 — The `yt-dlp` sources: YouTube Music, SoundCloud, Bandcamp and "anything yt-dlp supports" (all on by default)
- **Scope**: one `source-ytdlp` module, **compiled in and switched on by default** (decided 2026-12-07), with a cargo feature to build without it and a runtime switch per site: **YouTube Music**, **SoundCloud**, **Bandcamp**, and a generic **any-site** source (give it a link from any site `yt-dlp` knows). It searches and resolves audio stream URLs by calling the user's own `yt-dlp` as an external program (a documented optional dependency), so riff itself carries no stream-signature or cipher code and any breakage is fixed by updating `yt-dlp`. No login is needed to search and play. Optional later: sign in through a service's own login page to read the user's own library, keeping only the session in the user's private storage. The first time a site is used, riff shows a one-line notice that this goes against that site's terms and can break when the site changes, and how to turn it off.
- **Exit test**: build with and without the feature. Use a fake `yt-dlp` to verify each supported search and resolve path, confirm that disabled or excluded sites return `source_disabled`, and check that missing tools produce an installation hint. Other sources keep working, the first-use notice appears once per site, and a disabled site stays disabled during fallback.

#### Implementation order

1. **Fix the Cargo feature boundary (done).** The daemon selects `riff-core` providers through its own Cargo features. Its default build includes the original providers, `--no-default-features` selects local playback alone, and `--features source-archive` can add Internet Archive individually. This gives `source-ytdlp` a working compile-time off switch when it is added.
2. **Resolve one direct track link (done).** `play` with a Bandcamp track page in `uri` resolves progressive HTTP audio through the registry and uses the existing player. Set `RIFF_BANDCAMP_ENABLED=0` to disable the source. The `sources` response reports dependency availability, and the first successful Bandcamp `play` response in each daemon run includes a `notice`. Tests use a fake executable and a generated WAV served by a local mock. They cover missing tools, disabled sources, invalid URLs, extractor failures, output limits, timeouts, and cancellation.
3. **Add site search and resolution (done).** YouTube Music and SoundCloud use the upstream search extractors and return stable provider-prefixed IDs. Playback resolves a fresh URL each time. Each site has a runtime switch and a notice shared by search and playback. Bandcamp stays link-based. SoundCloud HLS uses optional FFmpeg with HTTP(S) input and forward-only FLAC output. The adapter selects public full-length formats and excludes encrypted formats and previews. Fixtures keep the catalog tests offline. [Upstream extractor list](https://github.com/yt-dlp/yt-dlp/blob/master/supportedsites.md)
4. **Add generic link support (done).** `play` with `source: "ytdlp"` and a public HTTPS URI uses an installed site extractor for compatible streams. Named routes run first and honor their switches. Other link extraction excludes the named extractor families and checks the resolved page and extractor before playback. This mode uses registered site extractors, with `RIFF_YTDLP_LINKS_ENABLED=0` as its runtime switch. Direct HTTP media playback remains available through `uri`.

Extractor execution runs in `riff-core`. It passes arguments directly, ignores external `yt-dlp` configuration and plugins, shares a process limit across sites, and accepts one item per resolve request. Extraction has time and output limits and terminates the child on timeout or cancellation. Playback validates HTTP audio URLs and keeps signed URLs and child stderr out of client errors. [yt-dlp CLI reference](https://github.com/yt-dlp/yt-dlp#usage-and-options)

### Milestone 4 — Your own server (Subsonic / Navidrome / Jellyfin) — built
- **Scope**: add Subsonic-compatible servers and Jellyfin to the source registry for search, streaming, cover art, and read-only playlists. The daemon loads server URLs and credentials from the local JSON file named by `RIFF_SERVER_CONFIG`. It sends authentication only to the configured server and omits credentials from API replies, stream specifications serialized for clients, and diagnostics. Authenticated requests do not follow redirects.
- **Subsonic (done)**: use `search3`, `getSong`, `stream`, `getCoverArt`, `getPlaylists`, and `getPlaylist` with salted token authentication. Stream original audio and retain cover and playlist requests inside the provider. [OpenSubsonic API](https://opensubsonic.github.io/docs/opensubsonic-api/)
- **Jellyfin (done)**: use item search, static audio streaming, and playlist endpoints with a MediaBrowser authorization header. Fall back from track cover art to the album's primary image. [Jellyfin API](https://api.jellyfin.org/)
- **Exit test**: use mock servers to search and play a fixture, fetch cover art, page through a playlist, and reject bad credentials and redirects without exposing credentials.

### Milestone 5 — Radio, podcasts, DJ sets and more free catalogs
- **ccMixter** uses the public Query API for search and download URLs. Search results include the license name, license URL, artist, and track page for attribution. [ccMixter Query API](https://ccmixter.org/query-api)
- **Podcasts**: the opt-in `source-podcast` provider finds shows through Apple and plays episodes from publisher RSS feeds. Stable episode IDs support restoring positions across daemon restarts for seekable streams. Positions are saved on pause, seek, track change, and periodic checkpoints.
- **Radio Browser**: the `source-radio` feature adds opt-in station search by name, genre, and country code. Direct HTTP audio and HLS through FFmpeg play with no reported duration or seeking. Direct streams that publish ICY titles expose the latest title in `stream_title`. [Radio Browser API](https://docs.radio-browser.info/)
- **Catalog availability**: Mixcloud's public API does not expose audio streams. Free Music Archive retired its developer API. Musopen's official Internet Archive releases provide bulk images and archives without individual audio files in their metadata. Requests for these catalog providers return `source_disabled`. [Mixcloud API](https://www.mixcloud.com/developers/) · [Free Music Archive for developers](https://freemusicarchive.org/app-developers) · [Musopen release announcement](https://musopen.org/uk/blog/musopen-kickstarter-project-1-complete/)
- **Scope**: separate switchable sources, all on public interfaces: **Internet radio** through the community Radio Browser directory (search by name, genre or country; live streams, so `now-playing` shows the station and the stream's own title text and no duration); **Podcasts** through the open Podcast Index or Apple's public search, streaming episodes from each show's own feed (resume position remembered per episode); **Mixcloud** through its public API; and the free and public-domain catalogs **ccMixter** and **Free Music Archive** (Creative Commons tracks, licence shown per track) and **Musopen** (public-domain classical). *Check before building*: each of the free catalogs must still offer a public, permissive interface; any that does not is dropped from the list instead of scraped.
- **Exit test**: search and play a station, a podcast episode, and a licensed ccMixter track with headless fixtures. Verify live title changes, saved podcast positions, license attribution, and explicit unavailable responses for the other planned catalogs.

### Milestone 6 — Playlist import and matching
- **File import** accepts CSV, M3U, M3U8, or TXT and reports each entry as `matched`, `uncertain`, or `not_found`. Import preserves order and makes no playback changes.
- **Public link import** requires a supported interface. Spotify and Apple prohibit collecting track lists by scraping their public pages. Their documented playlist APIs require authorization. [Spotify Developer Policy](https://developer.spotify.com/policy) · [Apple Media Services Terms](https://www.apple.com/legal/internet-services/itunes/)

### Milestone 7 — Queue, playlists and the local library
- `library-scan` indexes recursive directory contents in SQLite and reads track tags with Lofty. The local source supports search, playback by stable file ID, and embedded cover art.
- Saved playlists persist in the same database. The `saved-playlist` command can enqueue all entries in order or export them as CSV or M3U.
- The SQLite queue supports `list`, `add`, `play_next`, `clear`, `next`, automatic advance, session repeat, and shuffle. Upcoming entries restore on restart.
- **Scope**: persistent queue and playlists in SQLite (streamed, radio, podcast and local tracks), `next`, `queue` (`list`, `add`, `play_next`, `clear`), repeat and shuffle, M3U and CSV export, plus the local folder scanner, tag and cover extraction (`lofty`) and local `search`.
- **Exit test**: queue tracks from two sources, check ordering and automatic advance in headless mode, restart the daemon on the same database and verify the queue and playlists restore; scan a temp folder and find its tracks by `search`.

### Milestone 8 — Synced lyrics and ListenBrainz scrobbling
- ListenBrainz submissions are enabled by a local token. The playback clock excludes paused time and seek jumps. The `listen-history` command fetches recent listens for a supplied username.
- Synced lyrics appear in `lyric_line` in playback snapshots. Local sidecars take precedence over embedded timestamps. Set `RIFF_ONLINE_LYRICS=1` to allow LRCLIB lookups on tracks without offline lyrics.
- **Scope**: embedded lyrics tags, sidecar `.lrc` files, and an optional LRCLIB client (open lyrics service, behind an online-lyrics switch); the active line is part of `now-playing`. **ListenBrainz scrobbling**: with the user's own token (stored locally, never logged, off until a token is set), riff submits a "now playing" and a "listened" record when a track has played for half its length or four minutes, whichever comes first, and can read the user's history back. Radio and podcast plays are not scrobbled.
- **Exit test**: lyrics: play fixtures with an `.lrc` file and with embedded synced lyrics in headless mode; seeking returns the expected active line, and offline falls back cleanly. Scrobbling: against a mocked ListenBrainz, a track played past the threshold produces exactly one listen with the right fields; skipping early produces none; with no token nothing is sent; the token never appears in logs.

### Milestone 9 — OS media integration & FRIDAY end-to-end
- [FRIDAY Playback Contract](FRIDAY.md) documents IPC and the search-to-play flow. The smoke script uses temporary tagged WAV files and checks IPC on both transports. Its Linux option also checks MPRIS status and controls.
- The Linux `mpris` feature registers `org.mpris.MediaPlayer2.riff` on the desktop session bus through Souvlaki. The integration publishes the daemon's playback state and routes media controls through the same request dispatcher as IPC.
- Windows uses a local named pipe with the same NDJSON commands as Unix. The default endpoint is `\\.\pipe\riff` and can be overridden with `--pipe`.
- **Scope**: Linux MPRIS2 service (and media keys through `souvlaki`), the Windows named pipe, and a documented FRIDAY client contract with a smoke script ("play something by <artist>" from FRIDAY reaches `search` then `play`).
- **Exit test**: under `dbus-run-session`, the MPRIS properties and `Play`, `Pause` and `Next` stay in step with the socket's `now-playing`.

Not planned for now (decided 2026-12-07): 30-second preview sources, "similar tracks" discovery, and Last.fm scrobbling.

Downloads (keeping a copy for offline) are left out of this plan for now: they depend on each source's terms and will be decided per source.

---

## 5. Sources and Legality

`riff` enforces explicit boundaries on where catalog metadata, lyrics, and audio streams come from:

### Allowed
- **Local files**: User-owned audio files on disk (FLAC, MP3, Vorbis, AAC/M4A, WAV, ALAC; Opus is not supported by the daemon yet, because Symphonia 0.5 has no Opus decoder, and a `.opus` file is refused with a plain message. The desktop app decodes it with `rusty-opus`), their embedded metadata/lyrics tags, and local `.lrc`/cover sidecar files.
- **Sources with a public API and permissive terms**: Services whose published APIs and Terms of Service allow third-party open-source music/metadata clients (e.g., LRCLIB for open lyrics, MusicBrainz / ListenBrainz for metadata and scrobbling).
- **User's own account via official flows**: Integrations that authenticate the user's own account through official OAuth / documented developer flows, within the scope permitted by that provider's terms (e.g., importing the user's own playlists or playing streams only where officially authorized).

### Excluded
- **Third-party servers distributing paid-catalog lossless audio**: `riff` will not ship, connect to, or support third-party relays/streamers that redistribute paid streaming catalogs (such as the Monochrome servers supported in Mochy Music). This is the one Mochy feature riff does not copy; everything else it does (search, streaming, playlist import, lyrics) is planned.
- **DRM or paywall bypass**: No Widevine/PlayReady/FairPlay circumvention, no ClearKey key extraction, no ad-blocking/paywall bypass against commercial streaming services, and no bundling of proprietary/leaked API secrets.

### YouTube Streaming (Terms-of-Service Risk & Isolation)
- **Terms-of-Service risk**: YouTube / YouTube Music does not offer an official public API for third-party audio-only streaming players. Accessing playback streams via unofficial InnerTube APIs or stream-signature extraction conflicts with YouTube's Terms of Service (restrictions on automated access and non-approved clients) and carries operational risks: IP/account rate-limiting, `poToken`/signature breakage, and potential account suspension when signed in.
- **Design constraint**: YouTube Music is **on by default** (decided 2026-12-07) under the shared `source-ytdlp` Cargo feature. It has its own runtime switch and uses the user's `yt-dlp`. Local playback, the open catalog providers, and FRIDAY integration must work when YouTube Music is compiled out, turned off, or `yt-dlp` is missing. Show the terms-of-service notice once on first use.

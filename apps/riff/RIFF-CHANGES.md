# What Riff changes from ytm-rs

Riff is made from ytm-rs (see `UPSTREAM.md` for the commit and the license). This file
records what was changed on purpose and why, so a later merge from upstream doesn't undo
it by accident. `tests/upstream_services.rs` fails the build's tests if an address of a
service upstream runs comes back into the source or the packaging.

Each service below belongs to the upstream project. Riff must not depend on them: they
aren't Riff's to rely on, their owner didn't agree to serve Riff's users, and what a
user plays shouldn't reach a server the user never chose.

## The name

The product, the package and the binary are Riff (`riff`, `riff.exe`). The app id is
`dev.riff.Riff` (the window class, the Linux menu entry `dev.riff.Riff.desktop`, the
macOS bundle id and launch agent). Settings live in the `riff` data folder, links use
`riff://`, the log is `riff.log`, the Windows autostart value is `Riff`.

Why: it is a different product from the one it is made from, and the two must be able to
sit side by side without sharing settings, a single-instance pipe or an installer entry.
The Windows installer has its own AppId for the same reason.

Kept as they were: the license (GPL-3.0-only), every copyright notice, the `YTM_*`
environment variables (they name YouTube Music, not the product), the notes in
`vendor/` that mark upstream's changes to the vendored crates, and the default theme's
credit (`creators`, `source`).

## The updater reads Riff's releases, and checks who signed them

`src/update.rs` is upstream's updater. As imported it checked
`api.github.com/repos/grapedjuice/ytm-rs/releases` and installed what it found, silently
on exit: in Riff that would have replaced Riff with upstream's app. It now reads Riff's own
releases (`sreevarshan-xenoz/riff`), whose files are named `riff-…`.

A download is installed only if it is Riff's. Each release file has a detached Ed25519
signature beside it (`<file>.sig`), made in the release workflow with Riff's release key;
the app has the public half (`assets/update-key.hex`, which may list several for a key
change) and verifies the download against it before unpacking, staging or running
anything, and once more just before installing. No signature, a cut-off one or one from
another key: the download is deleted and the check fails saying so. The SHA-256 GitHub
gives for the file is still checked first. This is `src/update_sig.rs`, a file of Riff's
own, so upstream's changes to `update.rs` keep merging; `docs/RELEASING.md` has the rest.
The dependency it adds is `ed25519-dalek` (verification only, no default features).

Also changed in `update.rs`, each marked `Riff:` there:

- No nightly channel: Riff publishes none, so the setting is hidden and every copy is on
  stable (`NIGHTLY_CHANNEL`). Upstream's channel code is left in place.
- A check the app makes on its own says nothing when GitHub can't be reached; **Check
  now** does. A download that fails its hash or its signature always says so.
- A repository with no releases yet is "up to date", not an error.
- Versions are what they say. Upstream reads its own 2.0.x as 0.3.4.x (a joke release of
  its); that is gone from the updater and from `linux/deb.sh`, `rpm.sh` and `arch.sh`,
  where every version now has the package epoch.
- The installed copy is found under Riff's installer id, not upstream's.

Not brought back: the download count in Settings (the last line there says where Riff
comes from instead), so the app asks GitHub for nothing but the release list, one
release's notes, and the files of an update.

What isn't Riff's to update stays as upstream has it: a copy from the .deb, the .rpm, the
Arch package or a Flatpak only says a new version is out.

`linux/install.sh` no longer downloads a release when run on its own: it installs the
files beside it.

## Listen together is off

`src/jam.rs` connected to upstream's relay (`ytm-rs-jam.grapedjuice.workers.dev`) and
shared rooms through upstream's website (`grapedjuice.github.io/ytm-rs/jam`).

Riff has no relay, so there is no built-in address. With none, `jam::available()` is
false: the sidebar entry, the command palette entries, the page and the Discord button
choice are hidden, jam links open nothing, and no connection is made. Website links are
no longer read as jam links; `riff://jam/CODE` is the only form.

The code is kept rather than deleted (playback, the queue and the palette are woven
through with it). `YTM_JAM_SERVER`, which upstream already read as an override, now
turns the feature on with a relay of your own choosing.

## Lyrics: no proxy in front of Better Lyrics

`src/lyrics.rs` sent each song's YouTube id, title, artist, album and length to
upstream's caching proxy (`ytm-rs-lyrics.grapedjuice.workers.dev`), which passed them to
the Better Lyrics API. Only that one stream went through it: Better Lyrics' own TTML,
BiniLyrics, and the LRCLIB, KuGou and QQ results the API gathers.

The API (`lyrics.api.dacubeking.com`) also answers directly, the way the Better Lyrics
browser extension asks it: with a token from a Cloudflare Turnstile check, which
`src/turnstile.rs` already ran and which upstream kept behind `YTM_LYRICS_DIRECT=1`. Riff
asks the API directly by default. The check runs about once a day and normally passes
unseen; if Cloudflare wants a click, its small window is shown. `YTM_LYRICS_DIRECT=0`
switches the API off; `YTM_LYRICS_SERVER` can name a proxy of your own, asked first.

Unchanged, and always direct: Unison, LRCLIB by name, NetEase, YouTube Music's own lyrics
and the translations.

## Pictures from upstream's website

`src/appicon.rs` and `src/discord.rs` pointed Discord at pictures on
`grapedjuice.github.io` (a badge of the chosen app icon, and the icon as the example
artwork in Settings).

The app-icon badge on Discord's card is removed: Discord only shows pictures from a web
address, and Riff has no website to serve them. A saved choice of it reads as no badge.
The artist's picture is still offered. The example artwork in the Settings preview is
the icon built into the app, and is never sent anywhere.

## Discord starts off

The card on Discord is shown under an application registered with Discord (its id is
`CLIENT_ID` in `src/discord.rs`), and that one is upstream's. Nothing is sent to
upstream through it, but it isn't Riff's, so the setting is off until switched on.
Register an application for Riff and replace the id before turning it on by default.

## Icons

The classic icon is the Riff logo (the executable, the window, the installer, the Linux
and macOS packages). In the tray the classic icon is the mark alone: white on a dark
taskbar, dark on a light one on Windows; tinted by the menu bar on macOS; the whole icon
on Linux, where the panel doesn't say what colour it is. The other app icons upstream
offers in Settings are still there, unchanged.

## The control API (FRIDAY)

Riff's old daemon served a local control API that FRIDAY, the assistant Riff plugs into, drives: one JSON
object per line over the named pipe `\\.\pipe\riff`, or the socket
`$XDG_RUNTIME_DIR/riff/riff.sock`. The app plays the music now, so it serves the same
contract at the same endpoint. `docs/FRIDAY.md` has the commands.

It is all in files of Riff's own, so upstream's changes keep merging:

- `src/control.rs`: the protocol (requests, replies, error codes), a `Host` trait for the
  player and a `Source` trait and registry for catalogs. It knows nothing of the window,
  and its tests run it against a made-up player.
- `src/control/transport.rs`: the pipe and the socket, open to this user only, with the
  64 KiB limit on a request line.
- `src/control/app.rs`: the app as the `Host` (commands cross to the window's thread and
  are answered from there) and YouTube Music as the one `Source`.
- `src/ui/control.rs`: each command applied to the app, the way the window does the same
  thing.

In upstream's files there are four hooks, each marked `Riff:`: `mod control;` in
`src/main.rs` and in `src/ui/mod.rs`, the `control` field of `App` and its start in
`App::new`, and the call to `pump_control` in `pump` (`src/ui/responses.rs`), beside the
Stream Deck remote's. `pump` runs in `logic`, so commands are applied with the window in
the tray, where no frame is drawn.

Why it is a pipe and not a port like the Stream Deck remote: a web page can open a
connection to `127.0.0.1`, and can't open a pipe. The pipe is made with an access list
that names its owner and the system only (Windows' default for a pipe also lets every
user of the PC open it to read), and refuses clients from the network.

No command reads or writes a file or runs a program, no reply names the account, and
request lines aren't logged.

## Music from other sources

YouTube Music stays the app's own and the default. Beside it the app now brings the
sources the old daemon had, so a search can find music in more places and it all plays
through the same player: Audius, the Internet Archive, ccMixter, live radio (Radio
Browser), podcasts (Apple's directory), SoundCloud, Bandcamp and other sites through
`yt-dlp`, and, once the listener sets them up, music folders, a Subsonic or Navidrome
server, a Jellyfin server and Jamendo. YouTube Music is not among `riff-core`'s `yt-dlp`
providers here: the app has its own.

**How: a path dependency on `crates/riff-core`**, with only the source features, not a
port of the code. A port would be a second copy of eleven providers to keep in step with
the daemon's; the dependency is one line and the providers stay in one place. The cost is
build time (rusqlite, lofty, rustls, quick-xml, md5 and wiremock for the tests: about forty
packages, and four small version bumps in `Cargo.lock` that the resolver made) and one
visibility change in `crates/`: `ServerStreamAuth::apply` and `authorization` are `pub`
(they were `pub(crate)`), so the app can put a Subsonic login or a Jellyfin token into a
stream address, where its player has no header to put it in. Nothing else under `crates/`
changed.

**Licence.** `riff-core` is AGPL-3.0-only, the app GPL-3.0-only. GPL-3.0 section 13 lets the
two be combined, as `UPSTREAM.md` says, and the result is conveyed under the terms of both:
the app's source is this directory and `crates/riff-core`, public together in this
repository, which also satisfies the AGPL's offer of source for users of the app over a
network (it serves none).

**What is where.** New files, so syncing upstream stays cheap:

- `src/sources/`: the app's side of the sources. `hub.rs` builds `riff-core`'s registry
  from settings and says per source whether it is ready and why not (a reason, not an
  error); searches them at once, each with its own time limit, so a slow one never holds
  back YouTube Music's results; and resolves a song to where its audio is. `settings.rs` is
  `sources.json` in the data folder, with the passwords and tokens in the credential store
  (`vault`), never in the file. `play.rs` decides how an address is played. `live.rs` is
  Icecast and Shoutcast radio: the stream read as it comes, with its ICY song titles taken
  out of the audio. `catalog.rs` makes each source one of the control API's.
- `src/backend/external.rs`: how a song of another source reaches the player (by range
  through the podcast feed path, whole when the server doesn't serve ranges, a file from
  disk, or a live station), and the answers to YouTube-only requests (comments, related,
  likes, ratings, SponsorBlock, downloads...) for such a song, so YouTube is never asked
  about an id it has never heard of.
- `src/stream/ext.rs`: the two player buffers they need (a station's, which holds no blocks,
  and a whole file's).
- `src/ui/sources.rs`: "From your sources" under a search's results, and the Settings
  section (Connections) that lists each source with ready or the reason it isn't, and its
  settings. `locales/en-US/sources.ftl`: its strings; other languages fall back to English.

In upstream's files the hooks are each marked `Riff:` or are one line: `mod sources;` in
`src/main.rs` and `src/ui/mod.rs`; `mod ext;` and the `TrackDecoder::Live` variant in
`src/stream.rs`, and a first line of `stream::decoder` that connects a station; in
`src/backend.rs`, `mod external;`, `Source::External`, one branch each in `find_stream` and
`resolve_from`, one early answer in `handle`, and a guard in `spawn_report_play` so YouTube
isn't told what else is played; in `src/ui/actions.rs`, one arm that plays such a song alone
(YouTube Music has no radio for it); in `src/ui/pages.rs`, a call after the search page and
one in Settings; and in the control API, the changes below. `rodio` and `symphonia` also
gain FLAC, WAV, Vorbis, PCM and ALAC, which the other sources' files use.

**Control API.** `sources` lists them all with `enabled` and `reason`; `search` takes
`source` and, without it, asks every ready source at once (a few seconds each at most) and
interleaves the results; `play` takes any listed id, and a Bandcamp or SoundCloud page in
`uri`; `notices`, `notice` and `stream_title` are the daemon's. `docs/FRIDAY.md` has it. A
`local:` id plays only a file inside a folder the listener added: ids are the client's to
make up, and none may be a way to read any file on the computer.

**Not done, on purpose.**

- Their requests don't go through the app's own proxy (`riff-core` builds its own clients).
  Until they do, a proxy other than the system's leaves every source but the music folders
  *not ready*, with that reason, rather than let them go around it.
- HLS streams (some radio stations) aren't played: the player reads them only for YouTube.
  Such a station says so when played.
- Their songs have no pictures (the catalogs give none to `riff-core`'s `TrackRef`); the
  covers show the app's empty cover.
- Shoutcast v1 servers that answer `ICY 200 OK` instead of HTTP aren't understood by the
  HTTP client.
- `yt-dlp` is never installed for them. SoundCloud, Bandcamp and other sites are ready
  only when it is on the `PATH` or already in the app's data folder (the app puts it there
  for the age-restricted songs of Premium-less accounts).
- The Internet Archive's search also lists lending-library and other restricted items,
  which the Archive refuses to stream (HTTP 401 or 403): playing one shows an error. In a
  live check of 20 results for one query, 17 were refused, 2 had no audio file Riff plays,
  and the 20th played. `riff-core` doesn't
  filter them (the daemon has the same behaviour), and filtering belongs there.
- Downloads, likes, ratings and YouTube Music playlists are for YouTube Music songs; for
  these the request is answered at once.

## Packaging

The scripts in `installer/`, `linux/` and `macos/` use the new names. They were renamed
together but not built: only the Windows build was run. `linux/deb.sh` takes the
maintainer from `RIFF_MAINTAINER`. The marker files (`deb.txt`, `rpm.txt`, `pacman.txt`)
tell the updater a package manager owns the copy, as upstream has it.

`.github/workflows/riff-release.yml` builds, signs and publishes a release from a `v*`
tag (Windows installer and portable zip, Linux tarballs, .deb, .rpm and AppImage); it has
not run yet. macOS and the Arch package are not built. `installer/riff.iss` also ships
`WebView2Loader.dll` when the build leaves one beside the exe.

## Standalone workspace

`Cargo.toml` has an empty `[workspace]`, so this app builds on its own inside the
repository, like the desktop app beside it.

## Closing the window keeps Riff playing from the tray

Upstream's "Close to tray" is off by default, so × quit the app and stopped the music.
Riff turns it on (Windows and macOS; Linux keeps upstream's default because of the
Wayland limits described in the setting), and the tray menu has a "Mini player" entry
next to the song, previous, play and next items.

Profiles from before this change all saved "off" without the user choosing it, so the
first run of this version turns it on once. `close_to_tray_default` in the saved
settings marks that this happened; after that the toggle in Settings is the user's.
The code is a few lines in `src/ui/mod.rs` and `src/tray.rs` (new `Cmd::Mini`).

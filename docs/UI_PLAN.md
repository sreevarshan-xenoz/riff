# Riff Desktop UI Plan

## Product direction

Build Riff as a desktop listening app for Windows and Linux first, with a layout that can extend to macOS. The core promise is one player for local files, public catalogs, personal servers, radio, and podcasts. Make source identity and availability understandable at every step. Keep the experience local-first and account-free unless a provider itself needs configuration.

## Open-source references

- [Mochy Music](https://github.com/realidkroo/Mochy-Music) is an Android reference for a personal-feeling player, multi-source discovery, and lyrics close to playback. Borrow the focus and flexibility, not its mobile Liquid Glass styling.
- [Feishin](https://github.com/jeffvli/feishin) is the closest desktop reference for a persistent player, queue/lyrics views, and self-hosted libraries. Keep its strong desktop information hierarchy while making Riff's many source types easier to understand.
- [Harmonoid](https://github.com/harmonoid/harmonoid) demonstrates consistent library navigation, fast indexing feedback, and platform-aware media controls. Keep Riff's own visual language and avoid copying its Material layout.

## Visual system

- **Palette:** ink `#11151C`, raised surface `#1A202A`, soft surface `#242C38`, primary text `#F3F5F8`, secondary text `#AAB4C3`, signal blue `#91B5FF`.
- **Typography:** Manrope for page and track titles; system UI sans-serif for controls, tables, and dense metadata. Use sentence case and readable 14–16 px body text.
- **Layout:** quiet, left-aligned desktop workspace. Let album art supply most color; use blue for selected controls and playback progress. Avoid glass blur, gradients behind every card, and decorative visualizers by default.
- **Motion:** short 150–250 ms transitions for panel changes and playback feedback; respect reduced-motion settings.

## Main window

```text
┌───────────────┬──────────────────────────────┬──────────────────┐
│ Home          │ Search / page title          │ Queue | Lyrics   │
│ Search        │                              │                  │
│ Library       │ Main content                  │ Current queue    │
│ Playlists     │ results, albums, or setup     │ or synced lyrics │
│ Radio         │                              │                  │
│ Podcasts      │                              │                  │
│ Sources       │                              │                  │
├───────────────┴──────────────────────────────┴──────────────────┤
│ Artwork  Track / source       Previous  Play  Next  Progress  Vol│
└─────────────────────────────────────────────────────────────────┘
```

Use a compact 216 px navigation rail, a flexible content column, and an optional 300 px context panel. The bottom player remains visible across pages. Let users collapse the rail and context panel; on narrow windows, show the queue and lyrics as one panel at a time.

## Key screens and behavior

1. **First run:** explain that Riff plays local files and configured sources. Offer “Choose music folder,” “Connect a server,” and “Start with online sources.” Show scan progress and a useful empty state; no account prompt.
2. **Home:** resume the current item, show saved playlists and recently used sources when available, and provide a prominent search field. Do not fabricate recommendations; the daemon has no recommendation feed.
3. **Search:** search enabled sources together, with source filters, loading and partial-failure states, and visible provider badges. Results offer Play, Add to queue, and Play next. Show ccMixter license details and source notices inline.
4. **Library and playlists:** browse local music and saved playlists with table/grid choice, sort, and search. Keep imported or server playlists visibly distinct from editable local playlists.
5. **Now playing:** persistent compact controls plus an expanded art-led view with track/source, lyrics, and queue. Radio shows live station/title without a fake duration; podcasts show resume position.
6. **Sources and settings:** list each provider as ready, needs setup, disabled, or unavailable, with a short reason and a direct setup action. Include audio output, library folders, theme, and privacy controls.

## Interaction and accessibility

Support keyboard navigation throughout, with `Space` play/pause, arrow-key seeking when seekable, `Ctrl/Cmd+K` search, and visible focus rings. Give icon buttons accessible names and at least 40 px hit areas. Preserve queue and page state when panels open. Use explicit labels for loading, no results, unavailable sources, and recoverable errors. Do not present seek controls for live radio or other unseekable streams.

## App architecture and delivery

When this plan was written the repository had only `riff-core` and `riff-daemon`, with no GUI framework. The shell it recommended was Tauri 2 with React and TypeScript, with the Tauri Rust host launching or reconnecting to `riff-daemon` and forwarding commands through its existing local named pipe or Unix socket. Keep the API transport inside the native host; do not expose a localhost HTTP port. The daemon remains the owner of playback and SQLite state.

Deliver in slices: (1) host, connection status, first-run setup, shell, and player controls; (2) cross-source search and queue; (3) library, saved playlists, lyrics, radio, and podcasts; (4) source configuration, accessibility, packaging, and platform media-key polish. Each slice should work with the daemon and show honest empty/error states.

Before UI implementation, extend the daemon contract for full synchronized-lyrics retrieval, browsing/pagination of indexed library items, and individual queue removal/reordering. Today `now-playing` exposes only the active lyric line; library scan returns a count while search is the only library listing route; queue supports list/add/play-next/clear/mode but not editing individual rows. These gaps would otherwise force a limited or misleading interface.

## Implementation status

This plan was first built as a Slint app in `apps/desktop`. That app has been removed. The desktop app is now `apps/riff`, made from ytm-rs, which brings its own interface; this document remains as the record of the screens and the daemon contract additions that FRIDAY and the app rely on.

Daemon contract additions (`library-list`, `lyrics`, queue `remove` and `move`) are documented in `docs/FRIDAY.md`.

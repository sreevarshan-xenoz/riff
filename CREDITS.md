# Credits

The product is `GPL-3.0-only AND AGPL-3.0-only`: the app in `apps/riff` is GPL-3.0-only, `riff-core`
and the daemon are AGPL-3.0-only. Linux builds also contain OpenSSL (Apache-2.0).

- Mochy Music (https://github.com/realidkroo/Mochy-Music), GPL-3.0: the idea and
  feature list this project follows. Ported code, when there is any, is listed
  here with its source file and commit.
- ytm-rs (https://github.com/grapedjuice/ytm-rs) by grapedjuice, GPL-3.0-only: the
  desktop app in `apps/riff` is made from it. `apps/riff/UPSTREAM.md` has the commit
  and `apps/riff/RIFF-CHANGES.md` what Riff changed.
- SongRec (https://github.com/marin-m/SongRec) by marin-m, GPL-3.0: Recognize song's
  fingerprinting in `apps/riff/src/recognize/` is ported from it (file headers name the files).

Third-party material shipped in the tree or the binary, with the licence each one has
(read from the upstream's LICENSE file or its licence declaration on 2026-12-19):

- Better Lyrics (https://github.com/better-lyrics/better-lyrics, GPL-3.0) and its
  `@braccato/core` and `@braccato/parsers` packages (https://github.com/better-lyrics/braccato,
  MIT): the synced-lyrics renderer in `apps/riff/src/ui/karaoke.rs` and the lyrics parsing in
  `apps/riff/src/lyrics.rs` follow them.
- Kawarp (https://github.com/better-lyrics/kawarp, MIT, (c) Better Lyrics): the animated
  album-art background in `apps/riff/src/art.rs` and `apps/riff/src/shader.rs` is ported from it.
- Better Lyrics themes (https://github.com/better-lyrics/themes): each file in
  `apps/riff/assets/themes/presets/` holds the numbers (colours, sizes, timings) read from
  one community theme's stylesheet, and its `source` and `creators` fields name the theme and
  its authors. The code is Riff's own; no stylesheet is copied. The themes' own licences:
  MIT (declared in the repository's licence or README): Clarity (AlFarrizi-Studio), Dynamic
  Theme (chengggit), Lyric Glow (LMatiuxXcd), Modern Player (snw-mint), Sustain and Even
  Better Lyrics Plus (better-lyrics), Colorful Vocals (adaliea), Expressive (decipher3114),
  Lucid (drago-oo), Glassy Blur (unseen-f00, MIT with attribution), Recover, Spotifont and
  YouTube TV (mukeenanyafiq), Spinning Record (Digiform-git). AGPL-3.0: Spicy for YouTube
  Music (olafix52). "Free to use and modify, credit the original author": Darky (unseen-f00).
  No licence stated upstream: ADNextGen (a-dogann), Apple Music (tposejank), Apple Music v3
  (unseen-f00), Burn, Minimal and Max Performance / Opacity Based Karaoke (ramansg), Material 3
  (adidotzip), Minimalisic Music (notacoderlols), Spotlight (better-lyrics), Equal Tweaks
  (TheJosuep), Better-YTM (WolftheE). The themes' screenshots are not bundled.
- SongRec (https://github.com/marin-m/SongRec, GPL-3.0): `apps/riff/src/recognize/`.
- AirplayKit (https://github.com/phranck/AirplayKit, MIT): `apps/riff/src/airplay/ap2.rs` was
  worked out from its notes and sender.
- yt-dlp/ejs (https://github.com/yt-dlp/ejs, Unlicense; bundles meriyah, ISC, and astring,
  MIT): `apps/riff/assets/ejs/`, run by `apps/riff/src/jsc.rs`.
- Lucide (https://github.com/lucide-icons/lucide, ISC): `apps/riff/assets/fonts/lucide.ttf` and
  the icon paths in `apps/riff/src/ui/`; licence in `apps/riff/assets/fonts/LICENSE-lucide.txt`.
- Fonts, all SIL Open Font License 1.1, texts in `apps/riff/assets/fonts/LICENSE-*.txt`: DM Sans,
  Figtree, Google Sans Flex, Instrument Sans and Inter.
- Vendored in `apps/riff/vendor/`, each with its licence files: epaint (MIT OR Apache-2.0),
  souvlaki (MIT), winit (Apache-2.0).
- OpenSSL 3 (Apache-2.0), built into the Linux binaries (`apps/riff/linux/LICENSE-openssl.txt`).

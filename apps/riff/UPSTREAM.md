# Upstream

This application is a fork of **ytm-rs** by grapedjuice, imported unmodified from
https://github.com/grapedjuice/ytm-rs at commit `6a53eb5` (2026-12-10), and licensed under the
**GNU General Public License v3.0 only** (see `LICENSE`). All upstream copyright notices stay.

Everything Riff changes after the import is in the git history of this directory; the first
commit that touches it is the diff against upstream. `RIFF-CHANGES.md` says what was changed
on purpose, and why. GPL-3.0 code may be combined with the AGPL-3.0 licensed rest of this
repository (GPL-3.0 section 13).

The line below is read and rewritten by `scripts/sync-upstream.mjs`, which brings upstream's
later changes into this directory (see `docs/RELEASING.md`). It names the upstream commit this
directory is in step with.

upstream-commit: 6a53eb50697304be11dbd6a17b5277d15aa7570a

Not imported: upstream's website (`site/`), its relay and lyrics proxy (`server/`,
`lyrics-server/`), its documentation and its release workflows.

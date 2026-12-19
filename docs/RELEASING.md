# Releasing Riff

This covers the desktop app in `apps/riff`: how a release is cut, how its files are
signed, how the signing key is kept and replaced, and how upstream's changes are brought
in.

## How updates are trusted

The app checks `https://api.github.com/repos/sreevarshan-xenoz/riff/releases` and
downloads the file for its kind of install. Before that file is unpacked, staged or run,
two things must hold:

1. Its SHA-256 is the one GitHub's API gives for the asset.
2. The release has `<file>.sig`, a detached Ed25519 signature (64 raw bytes) of the
   file's bytes, and it verifies against one of the public keys built into the app from
   `apps/riff/assets/update-key.hex`.

A file with no signature, a signature of another length, or one made with another key is
deleted and the update fails with a message saying which. The signature is checked once
more just before the update is applied. The code is `apps/riff/src/update_sig.rs`.

What the signature does not say: which version a file is. It proves a file is a Riff
release, so someone who could publish releases in the repository could re-publish an
older signed file under a newer tag. Keep release rights on the repository tight.

Copies installed from the .deb, the .rpm or as a Flatpak never download anything
themselves: they say a new version is out and link to it.

**The repository's releases must be public.** The app asks GitHub without signing in, so
if the repository is private GitHub answers 404 and no copy ever sees a release. (The
check the app makes on its own stays quiet about that; **Check now** in Settings › About
says it.)

## The signing key

- The **private key** is the 32-byte Ed25519 seed, written as 64 hex characters. It was
  generated on the owner's machine and lives outside the repository, at
  `%USERPROFILE%\.riff-release\ed25519.key` (on Linux or macOS: `~/.riff-release/ed25519.key`).
- The **public key** is in `apps/riff/assets/update-key.hex`, and is compiled into the app.

The private key must never be committed, pasted into an issue, a chat or a log, or put
in a file inside the repository. Anyone who has it can make updates every installed copy
of Riff will accept.

### Back it up

There is one copy. If it is lost, no installed copy can be updated again (see "If the key
is lost"). Copy the file to at least one place that is not this computer and that only
you can read: a password manager's secure note, or an encrypted USB drive kept
somewhere else. Do not put it in cloud storage unencrypted.

To check a backup, compare public keys; this prints only the public half:

```
node scripts/riff-release-sign.mjs public --key <path to the backup>
```

It must print the line in `apps/riff/assets/update-key.hex`.

### Give it to GitHub Actions (once, by the owner)

The release workflow signs with the repository secret `RIFF_SIGNING_KEY`. Its value is the
content of the key file: the 64 hex characters, nothing else.

In the repository on GitHub: Settings › Secrets and variables › Actions › New repository
secret, name `RIFF_SIGNING_KEY`. Or, from a terminal, without the key appearing on screen
or in shell history:

```
gh secret set RIFF_SIGNING_KEY --repo sreevarshan-xenoz/riff < "%USERPROFILE%\.riff-release\ed25519.key"
```

(In PowerShell: `Get-Content "$env:USERPROFILE\.riff-release\ed25519.key" | gh secret set RIFF_SIGNING_KEY --repo sreevarshan-xenoz/riff`.)

Also set the repository **variable** (not secret) `RIFF_MAINTAINER`, which names the
.deb's maintainer, in the form `Name <address>`: Settings › Secrets and variables ›
Actions › Variables. It is published inside the package, so use a contact you are happy
to make public.

Without the secret the release workflow stops before publishing; without the variable it
stops before building the .deb.

## Dry run (nothing is published)

Do this before the first release, and after any change to the workflow, the packaging or
the signing script. A dry run builds and packages every file exactly as a tag would, and
keeps them as the artifact `release-files` of the run for 7 days (with `SHA256SUMS`). It
signs only with a throwaway key made inside the job, to prove the signing and verifying
code works, and checks the app's own key refuses those signatures. It never reads
`RIFF_SIGNING_KEY`, creates a release or pushes anything. Only a tag push publishes.

- By hand: Actions › Riff release › Run workflow, on any branch, leave **dry_run** on.
  (Turning it off is refused; there is no other way to publish than a tag.) Or
  `gh workflow run riff-release.yml --ref <branch>`, once the workflow is on `main`.
- Automatically: a pull request that touches the release workflow, the signing script,
  `packaging/arch/`, `apps/riff/Cargo.toml`, `apps/riff/linux/` or `apps/riff/installer/`
  runs it. A version-bump pull request is therefore a dry run of that version.
- The same run builds the Arch package (`packaging/arch/PKGBUILD`) from the checkout in an
  `archlinux` container, installs it and checks its libraries. That job is allowed to
  fail (`continue-on-error`) until it has been green once; then delete that line.
  Nothing goes to the AUR.

What a dry run cannot show: the real secret and variable, the draft-release and publish
steps, and `gh release` behaviour with a draft you wrote by hand. They are exercised by
the first tag.

## What must exist before a tag (by the owner)

| Name | Kind | What for |
|---|---|---|
| `RIFF_SIGNING_KEY` | repository secret | the 64 hex characters of the Ed25519 key, "Give it to GitHub Actions" above |
| `RIFF_MAINTAINER` | repository variable | `Name <address>` in the .deb; a dry run warns when it is missing and uses a placeholder |

Also: the repository is public (the updater asks GitHub without signing in); the public
half of the secret is in `apps/riff/assets/update-key.hex` (the publish job checks it);
the private key is backed up. The Windows installer is not Authenticode-signed, so
Windows SmartScreen will warn on it. There is no macOS build in the workflow.

## Known gaps

Things a release does not do yet, so nobody assumes it does:

- **No daemon build.** The workflow builds only the desktop app. `riff-daemon`, the
  headless daemon FRIDAY talks to (README, `docs/FRIDAY.md`), is built from source:
  `cargo build --release -p riff-daemon` (add `--features device` for sound). Shipping it
  means a release build of the root workspace in the Linux and Windows jobs, a tarball and a
  zip with their own names (the updater only fetches the one asset it expects, so extra files
  are harmless), the same names in the "Check the files" step, and a dry run to prove it.
  That is a change to a workflow that cannot be run from a branch before it is merged.
- **The Arch package has no checksum.** `packaging/arch/PKGBUILD` says `sha256sums=('SKIP')`
  because the tag's tarball does not exist until the tag does (the header of the file says
  how to fill it in by hand).
- **The licence is a mix, not one.** Every package states `GPL-3.0-only AND AGPL-3.0-only`
  (the app is a GPL-3.0-only fork of ytm-rs, `riff-core` and the daemon are AGPL-3.0), as
  `apps/riff/RIFF-CHANGES.md` says, and ships both texts (`LICENSE`, `LICENSE-AGPL`; the .deb
  names them `LICENSE-GPL-3` and `LICENSE-AGPL-3`). The Linux packages add `AND Apache-2.0`
  and ship `LICENSE-openssl.txt`, because the binary has OpenSSL 3 built in (`openssl` with
  `vendored`, Cargo.toml); the Windows build carries no OpenSSL. `package.nix` builds from
  `apps/riff` only, so it cannot ship the repository's AGPL text and links nixpkgs' own
  OpenSSL: its licence metadata lists both licences, and shipping the AGPL text there is a
  known gap (closing it means building from the repository root, not a small change). The
  release workflow's "Check the licence texts" step fails a build whose zip, tarballs or .deb
  lack a text; `packaging/arch/ci-check.sh` checks the Arch package. The .rpm and Arch jobs do
  not gate the release (they are `continue-on-error`), so look at their result before tagging. Keep all of them in step when a licence changes: `packaging/arch/PKGBUILD`,
  `apps/riff/linux/{arch,deb,rpm,appimage}.sh`, `package.nix`, `installer/riff.iss`, the tarball
  and zip steps of `.github/workflows/riff-release.yml`, and the `LegalCopyright` line in
  `apps/riff/build.rs`.
- **The Windows installer is not signed** with Authenticode, and there is no macOS build
  (above).

## Cutting a release

1. On `main`, set the new version in `apps/riff/Cargo.toml` (`version = "X.Y.Z"`), run
   `cargo build` in `apps/riff` so `Cargo.lock` follows, and set the same version in
   `apps/riff/installer/riff.iss` (`#define AppVersion`) and in `packaging/arch/PKGBUILD` (`pkgver`).
   Commit and merge as usual. The
   version must be higher than the last release: the app only updates to a newer one.
2. Optionally write the release notes first: create a **draft** release on GitHub for the
   tag `vX.Y.Z` with the notes. The app shows them in its update dialog. Without a draft,
   the workflow creates the release with generated notes.
3. Run a dry run on that commit (above) and wait for it. Then tag it and push the tag
   (the owner does this; nothing else starts a release). A tag with a hyphen
   (`vX.Y.Z-rc.1`, with the same string in `Cargo.toml` and `riff.iss`) is published as a
   pre-release and not as latest: installed copies are never offered it.


   ```
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

4. `.github/workflows/riff-release.yml` then:
   - checks the tag against `Cargo.toml` and `riff.iss`, and that the tag is `vX.Y.Z` or `vX.Y.Z-pre`;
   - builds on Windows with the MSVC toolchain, and fails if `riff.exe` would need a MinGW
     runtime DLL; makes `riff-setup-X.Y.Z.exe` (Inno Setup) and `riff-portable-X.Y.Z.zip`;
   - builds on Linux and makes `riff-X.Y.Z-linux-x86_64.tar.gz`,
     `riff-portable-X.Y.Z-linux-x86_64.tar.gz`, `riff_X.Y.Z_amd64.deb`,
     `riff-X.Y.Z-1.x86_64.rpm` and `riff-X.Y.Z-linux-x86_64.AppImage`;
   - writes `SHA256SUMS` for the files;
   - signs every file (that one too) with `scripts/riff-release-sign.mjs`, then verifies each signature
     against `apps/riff/assets/update-key.hex`, so a secret that doesn't match the key in
     the app stops the release instead of shipping updates nobody can install;
   - uploads the files and their `.sig` files to a draft release and publishes it only
     when all are attached, so the app never sees a release without its files.
5. Check the published release: every file has a `.sig` beside it. An installed copy
   picks it up at its next check (at launch, then every six hours), downloads it in the
   background and installs it when the app closes.

To sign or check a file by hand:

```
node scripts/riff-release-sign.mjs sign <file> --key <path to the key file>
node scripts/riff-release-sign.mjs verify <file> --pub apps/riff/assets/update-key.hex
```

`sign` also reads the key from the environment variable `RIFF_SIGNING_KEY`.

## Replacing the key (rotation)

The app accepts a list of public keys, one per line in `apps/riff/assets/update-key.hex`,
so a key can be replaced without stranding anyone:

1. Make the new key, outside the repository. This prints only its public half:

   ```
   node scripts/riff-release-sign.mjs keygen --out <somewhere outside the repository>/ed25519-new.key
   ```

2. Add the printed public key as a **second line** in `apps/riff/assets/update-key.hex`.
   Keep the old line. Release this version, **still signed with the old key**. Every copy
   that updates to it now trusts both keys.
3. Wait until copies have had time to take that release. A copy that skips it will still
   get there: it trusts the old key, so keep signing with the old key for as long as you
   are willing to wait for stragglers.
4. Switch signing to the new key: replace the `RIFF_SIGNING_KEY` secret with the new
   key's content, and sign `apps/riff/src/testdata/release-signing.txt` again with it
   (`sign` as above; commit the new `.sig`), which the app's tests check against the
   built-in keys.
5. Only in a later release, remove the old public key's line. From then on the old key
   is worth nothing, and a copy that never took the release from step 2 can no longer
   update itself: it has to be installed again by hand.

Never ship a release signed with a key that the previous release did not already list.

### If the key leaks

Do the rotation above at once, and shorten step 3: until the old line is removed,
whoever holds the old key can sign updates. They would also need to be able to publish
releases in the repository for the app to see them.

### If the key is lost

Nothing signed with it can be made again, so installed copies cannot update themselves.
Generate a new key, put only its public key in `update-key.hex`, release, and tell users
to download and install that release by hand.

## Bringing in upstream's changes

`apps/riff` is made from ytm-rs. `apps/riff/UPSTREAM.md` records the upstream commit it is
in step with, in the line `upstream-commit: <sha>`.

- `.github/workflows/upstream-check.yml` runs every week and opens (or updates) one issue,
  "Upstream ytm-rs has N new commits", when upstream has moved on.
- To see the same by hand: `node scripts/sync-upstream.mjs --check`.
- To bring the changes in, on a new branch with a clean working tree:

  ```
  node scripts/sync-upstream.mjs --dry-run     # what would happen, changing nothing
  node scripts/sync-upstream.mjs               # apply
  ```

  It applies upstream's diff of the imported paths onto `apps/riff` as a three-way merge,
  so Riff's own changes stay. Files that conflict are listed and carry conflict markers;
  files Riff removed or replaced are listed as failed. When everything applied, the
  `upstream-commit:` line is moved forward; otherwise resolve the listed files and run it
  again with `--force-record`, or edit the line. It never commits or pushes.
- Then build and test in `apps/riff` (`cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked`). `tests/upstream_services.rs` fails if an address of a service
  upstream runs came back with the merge. Read `apps/riff/RIFF-CHANGES.md` for what must
  stay changed, commit, and open a pull request.

`node scripts/test-sync-upstream.mjs` exercises the tool on throwaway repositories.

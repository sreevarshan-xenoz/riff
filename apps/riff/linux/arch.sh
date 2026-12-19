#!/usr/bin/env bash
# Build the Arch package inside archlinux:latest, with the checkout mounted at /src:
# the app in /usr/lib/riff, a `riff` command, and a menu entry with its icon. Beside
# the app goes pacman.txt, which says where it came from (pacman owns the files). A new
# package installs over the old one.
#
#   bash linux/arch.sh <release-version>
#
# Mount the repository's LICENSE as well: -v "$PWD/../../LICENSE:/LICENSE:ro".
set -euo pipefail

version="${1:?usage: bash linux/arch.sh <version>}"
# pkgver can't have a hyphen. A nightly is named after the version it leads up to
# (0.4.1-nightly.20261126): as 0.4.1nightly.20261126, with nothing between the version
# and "nightly", pacman puts it before 0.4.1 and after the one before, as in the app's
# own updater (a letter straight after the last number sorts before the end, as in
# 1.0rc1; after a dot it would sort after). The file keeps the name copies before
# 0.4.1 look for (riff-0.4.1.nightly.20261126-1-x86_64.pkg.tar.zst): pacman goes by
# the version inside.
pkg_version="${version/-nightly./nightly.}"
file_version="${version//-/.}"

if [[ ! "$pkg_version" =~ ^[0-9][0-9A-Za-z.+_]*$ ]]; then
  echo "Invalid Arch package version: $pkg_version" >&2
  exit 1
fi
# 2.0.x was a joke: from 0.4.0 on, epoch=1 puts a version after it, as the
# app's updater does. makepkg puts it in the file's name (1:0.4.0); the release's
# copy leaves it out.
# Riff: a 2.0.x has the epoch too.
epoch=1

pacman -Syu --noconfirm --needed \
  base-devel git rust pkgconf clang cmake nasm \
  perl alsa-lib gtk3 webkit2gtk-4.1 \
  libayatana-appindicator dbus zstd

# makepkg refuses to run as root. Use the checkout's UID so its build
# products and Cargo cache remain writeable on the mounted workspace.
repo_uid="$(stat -c %u /src)"
useradd -m -u "$repo_uid" builder

runuser -u builder -- cargo build --release --locked

mkdir -p _archpkg out
# The repository's LICENSE (AGPL-3.0, for riff-core) is two folders above this app, so with
# only the app mounted at /src it has to be mounted too: -v "$PWD/../../LICENSE:/LICENSE:ro".
agpl="$(dirname "$0")/../../../LICENSE"
[ -f "$agpl" ] || { echo "the repository LICENSE (AGPL-3.0) is missing: mount it at /LICENSE (see the header)"; exit 1; }
cp "$agpl" _archpkg/LICENSE-AGPL
cat > _archpkg/PKGBUILD <<'PKGBUILD'
pkgname=riff
pkgver=0.0.0
pkgrel=1
pkgdesc='Music player for YouTube Music'
arch=('x86_64')
url='https://github.com/sreevarshan-xenoz/riff'
# The app is GPL-3.0-only and links riff-core, which is AGPL-3.0-only; the package is
# both. The OpenSSL built into the binary is Apache-2.0.
license=('GPL-3.0-only' 'AGPL-3.0-only' 'Apache-2.0')
# The libraries it links. The tray's appindicator is loaded at run time, and so are the
# window's libraries: GTK brings Wayland's, EGL and most of X11's, but not
# libxkbcommon-x11, without which the app can't open on X11 (webkit2gtk-4.1's
# GStreamer plugins happen to bring it today).
# OpenSSL is built into the app (#496), so it doesn't depend on the system's (#331).
# desktop-file-utils builds the MIME cache that `riff://` links are found through.
# WebKitGTK plays sound through GStreamer, and webkit2gtk-4.1 only suggests its good
# plugins: without them, sign-in freezes at Google's captcha (#625).
depends=('alsa-lib' 'gtk3' 'webkit2gtk-4.1' 'gst-plugins-good' 'libayatana-appindicator' 'libxkbcommon-x11' 'dbus' 'desktop-file-utils')
optdepends=('libpulse: Recognize song, through its parec')
options=('!debug')

package() {
  install -Dm755 /src/target/release/riff \
    "$pkgdir/usr/lib/riff/riff"
  echo "Installed from the Arch package." \
    > "$pkgdir/usr/lib/riff/pacman.txt"
  chmod 644 "$pkgdir/usr/lib/riff/pacman.txt"
  install -d "$pkgdir/usr/bin"
  ln -s ../lib/riff/riff "$pkgdir/usr/bin/riff"

  install -Dm644 /src/linux/dev.riff.Riff.desktop \
    "$pkgdir/usr/share/applications/dev.riff.Riff.desktop"
  install -Dm644 /src/assets/icon/icon.png \
    "$pkgdir/usr/share/icons/hicolor/256x256/apps/dev.riff.Riff.png"
  install -Dm644 /src/LICENSE \
    "$pkgdir/usr/share/licenses/riff/LICENSE"
  install -Dm644 "$startdir/LICENSE-AGPL" \
    "$pkgdir/usr/share/licenses/riff/LICENSE-AGPL"
  install -Dm644 /src/linux/LICENSE-openssl.txt \
    "$pkgdir/usr/share/licenses/riff/LICENSE-openssl.txt"
}
PKGBUILD

sed -i "s/^pkgver=.*/pkgver=$pkg_version/" _archpkg/PKGBUILD
[ -z "$epoch" ] || sed -i "s/^pkgver=/epoch=$epoch\npkgver=/" _archpkg/PKGBUILD
chown -R builder:builder _archpkg
runuser -u builder -- bash -c \
  'cd /src/_archpkg && makepkg --force --noconfirm --nodeps'

pkg="riff-$file_version-1-x86_64.pkg.tar.zst"
built="riff-${epoch:+$epoch:}$pkg_version-1-x86_64.pkg.tar.zst"
cp "_archpkg/$built" "out/$pkg"
ls -lh "out/$pkg"

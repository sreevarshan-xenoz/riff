#!/usr/bin/env bash
# Builds PKGBUILD in a clean Arch container, installs the package and checks it. Run as
# root inside archlinux:latest, with /work holding the PKGBUILD and riff-<pkgver>.tar.gz
# (git archive of the checkout, with the prefix riff-<pkgver>/): makepkg uses a source
# file that is already beside the PKGBUILD, so nothing is downloaded for it.
#
#   docker run --rm -v "$PWD/_arch:/work" -v "$PWD/packaging/arch/ci-check.sh:/ci-check.sh:ro" \
#     archlinux:latest bash /ci-check.sh <cargo-version>
set -euo pipefail

cargo_version="${1:?usage: ci-check.sh <the version in apps/riff/Cargo.toml>}"
cd /work

pkgver=$(sed -n 's/^pkgver=//p' PKGBUILD)
[ "$pkgver" = "$cargo_version" ] || { echo "PKGBUILD has pkgver $pkgver, Cargo.toml has $cargo_version"; exit 1; }
[ -f "riff-$pkgver.tar.gz" ] || { echo "no riff-$pkgver.tar.gz beside the PKGBUILD"; exit 1; }

pacman -Syu --noconfirm --needed base-devel sudo namcap
# makepkg refuses to run as root; --syncdeps installs depends and makedepends with sudo.
useradd -m builder
echo 'builder ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/builder
chown -R builder:builder /work
runuser -u builder -- makepkg --syncdeps --noconfirm

pkg=$(ls /work/riff-*.pkg.tar.zst)
echo "built $pkg"
# Hints, not failures: namcap flags things that are fine for a binary package.
namcap PKGBUILD "$pkg" || echo "namcap exited $? (not gating)"

pacman -U --noconfirm "$pkg"
for path in /usr/bin/riff /usr/lib/riff/riff /usr/lib/riff/pacman.txt \
  /usr/share/applications/dev.riff.Riff.desktop \
  /usr/share/icons/hicolor/256x256/apps/dev.riff.Riff.png \
  /usr/share/licenses/riff/LICENSE /usr/share/licenses/riff/LICENSE-AGPL; do
  [ -e "$path" ] || { echo "missing $path"; exit 1; }
done
# The binary has no --version (running it opens the window), so check what it links:
# every library it asks for must be found with only the package's dependencies installed.
libs=$(ldd /usr/lib/riff/riff)
if grep 'not found' <<< "$libs"; then
  echo "libraries the package does not depend on"
  exit 1
fi
echo "ok: riff $pkgver builds, installs and links"

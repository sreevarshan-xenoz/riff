#!/bin/sh
# Build the .deb: the app in /usr/lib/riff, a `riff` command, and a menu entry with
# its icon. Beside the app goes deb.txt, which says where it came from (apt owns the
# files). A new .deb installs over the old one.
#
# RIFF_MAINTAINER ("Name <address>") names the package's maintainer.
#
#   linux/deb.sh <binary> <version> <out dir>
#
# Needs dpkg-deb and dpkg-shlibdeps (dpkg-dev), which work out the libraries it depends on.
set -e

bin=$1
version=$2
out=$3
[ -f "$bin" ] && [ -n "$version" ] && [ -n "$out" ] || { echo "usage: $0 <binary> <version> <out dir>"; exit 1; }
root=$(cd "$(dirname "$0")/.." && pwd)
: "${RIFF_MAINTAINER:?set RIFF_MAINTAINER to the package maintainer, as \"Name <address>\"}"

# A nightly is named after the version it leads up to (0.4.1-nightly.20261126): `~` puts
# it before that version and after the one before, as in the app's own updater. The
# file keeps the name copies before 0.4.1 look for, with `+` (0.4.1+nightly.20261126):
# dpkg and apt go by the Version inside.
debver=$(echo "$version" | sed 's/-nightly\./~nightly./')
filever=$(echo "$version" | sed 's/-nightly\./+nightly./')
# Riff: every version has upstream's epoch (1:), a 2.0.x too (upstream leaves its own
# 2.0.x without one). The file's name leaves it out.
epoch=1:
case $(uname -m) in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) arch=$(uname -m) ;;
esac

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
pkg=$work/pkg

install -Dm755 "$bin" "$pkg/usr/lib/riff/riff"
echo "Installed from the .deb." > "$pkg/usr/lib/riff/deb.txt"
mkdir -p "$pkg/usr/bin"
ln -s ../lib/riff/riff "$pkg/usr/bin/riff"
install -Dm644 "$root/linux/dev.riff.Riff.desktop" "$pkg/usr/share/applications/dev.riff.Riff.desktop"
install -Dm644 "$root/assets/icon/icon.png" "$pkg/usr/share/icons/hicolor/256x256/apps/dev.riff.Riff.png"
# debian/copyright says which licences apply; the texts sit beside it.
install -Dm644 "$root/LICENSE" "$pkg/usr/share/doc/riff/LICENSE-GPL-3"
install -Dm644 "$root/../../LICENSE" "$pkg/usr/share/doc/riff/LICENSE-AGPL-3"
cat > "$pkg/usr/share/doc/riff/copyright" <<'EOF'
Riff is licensed GPL-3.0-only AND AGPL-3.0-only.

The desktop app (apps/riff) is made from ytm-rs and licensed GPL-3.0-only; see
LICENSE-GPL-3. It links riff-core, which is AGPL-3.0-only; see LICENSE-AGPL-3. The
package is conveyed under the terms of both (GPL-3.0 section 13).

The binary has OpenSSL 3 built in, which is Apache-2.0; see LICENSE-openssl.txt.

Source: https://github.com/sreevarshan-xenoz/riff
EOF
install -Dm644 "$root/linux/LICENSE-openssl.txt" "$pkg/usr/share/doc/riff/LICENSE-openssl.txt"
chmod 644 "$pkg/usr/lib/riff/deb.txt"

# The libraries it links, at the versions it was built against. The tray's
# appindicator is loaded at run time, so it's added by hand. So are the window's
# libraries: GTK and WebKitGTK bring Wayland's, EGL and most of X11's, but not
# libxkbcommon-x11, without which the app can't open on X11. desktop-file-utils
# builds the MIME cache that `riff://` links are found through. WebKitGTK plays
# sound through GStreamer's good plugins, without which sign-in freezes at Google's
# captcha (#625); libwebkit2gtk-4.1-0 depends on them today, and so does the app.
# Recognize song records with pulseaudio-utils' parec (no library linked: it's only
# recommended).
mkdir -p "$work/debian"
printf 'Source: riff\n\nPackage: riff\nArchitecture: any\n' > "$work/debian/control"
shlibs=$(cd "$work" && dpkg-shlibdeps -O "$pkg/usr/lib/riff/riff" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
[ -n "$shlibs" ] || { echo "dpkg-shlibdeps found no libraries"; exit 1; }
depends="$shlibs, libayatana-appindicator3-1 | libappindicator3-1, libxkbcommon-x11-0, gstreamer1.0-plugins-good, desktop-file-utils"

mkdir -p "$pkg/DEBIAN"
cat > "$pkg/DEBIAN/control" <<EOF
Package: riff
Version: $epoch$debver
Architecture: $arch
Maintainer: $RIFF_MAINTAINER
Installed-Size: $(du -sk "$pkg/usr" | cut -f1)
Depends: $depends
Recommends: pulseaudio-utils
Section: sound
Priority: optional
Homepage: https://github.com/sreevarshan-xenoz/riff
Description: Music player for YouTube Music
 Riff, a fast, native music player for YouTube Music. Based on ytm-rs.
EOF

mkdir -p "$out"
deb="$out/riff_${filever}_$arch.deb"
dpkg-deb --build --root-owner-group "$pkg" "$deb"
echo "Built $deb"

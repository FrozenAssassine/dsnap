#!/bin/sh
# Packs the finished Linux programs as a Debian package.
# usage: build-deb.sh <folder with dsnap and dsnap-gui> <output folder>
set -eu
bin=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -n 1)
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 755 "$root"

install -Dm755 "$bin/dsnap" "$root/usr/bin/dsnap"
install -Dm755 "$bin/dsnap-gui" "$root/usr/bin/dsnap-gui"
install -Dm644 "$here/dsnap.desktop" "$root/usr/share/applications/dsnap.desktop"
install -Dm644 "$here/dsnap.svg" "$root/usr/share/icons/hicolor/scalable/apps/dsnap.svg"
install -Dm644 "$here/../README.md" "$root/usr/share/doc/dsnap/README.md"
mkdir -p "$root/DEBIAN"
# hypotf@GLIBC_2.35 is the newest symbol the programs cannot do without. The
# libraries of the window are loaded when it opens, so nothing links to them.
cat > "$root/DEBIAN/control" <<CONTROL
Package: dsnap
Version: $version
Architecture: amd64
Maintainer: dsnap <dsnap@localhost>
Section: utils
Priority: optional
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= 2.35), libgcc-s1
Recommends: fuse3, xdg-utils, xdg-desktop-portal, libgl1, libegl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-egl1
Description: disk images of whole disks and partitions
 Backs up disks and partitions to compressed, checked image files, restores
 them, and shows the files of an image as a folder. dsnap is the command line
 program, dsnap-gui the window.
CONTROL
dpkg-deb --root-owner-group --build "$root" "$out/dsnap_${version}_amd64.deb"

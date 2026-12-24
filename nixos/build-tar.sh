#!/bin/sh
# Puts the sources and the flake into one archive: a flake takes its whole
# folder along, and the build folders here are many gigabytes.
# usage: build-tar.sh <output folder>
set -eu
out=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/dsnap/linux-paket"
cd "$here/.."
cp -r Cargo.toml Cargo.lock README.md LICENSE-MIT LICENSE-APACHE flake.nix flake.lock crates nixos "$tmp/dsnap/"
cp linux-paket/dsnap.svg "$tmp/dsnap/linux-paket/"
find "$tmp/dsnap" -type d -exec chmod 755 {} +
find "$tmp/dsnap" -type f -exec chmod 644 {} +
tar -C "$tmp" --owner=0 --group=0 --sort=name -czf "$out/dsnap-nixos.tar.gz" dsnap

#!/usr/bin/env bash
# The prebuilt Linux download, from a finished `cargo build --release` in pairly-linux.
# Usage: linux-bundle.sh VERSION OUT_DIR
set -euo pipefail
cd "$(dirname "$0")/../.."
version="$1"
mkdir -p "$2"
out="$(cd "$2" && pwd)"

bundle="pairly-$version-linux-x86_64"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$bundle/target/release"
cp pairly-linux/target/release/{pairlyd,pairly,pairly-gtk} "$stage/$bundle/target/release/"
cp -r pairly-linux/data pairly-linux/Makefile pairly-linux/README.md LICENSE "$stage/$bundle/"
# The newest C library version the programs actually use (not the build machine's).
glibc="$(objdump -T pairly-linux/target/release/{pairlyd,pairly-gtk} | grep -o 'GLIBC_[0-9.]*' |
  sort -uV | tail -1 | cut -d_ -f2)"
cat >"$stage/$bundle/INSTALL.txt" <<TXT
Pairly $version for Linux (x86_64), prebuilt on Arch Linux. Needs glibc $glibc or newer and the
GTK 4 and libadwaita of GNOME 50 or newer (Arch and other rolling distributions, Fedora 44,
Ubuntu 26.04 and later). On any other distribution, install the Flatpak instead.

Install for your user (no root), then it starts automatically:
  make install activate

Remove again:
  make uninstall-user
TXT
tar -C "$stage" --owner=0 --group=0 -czf "$out/$bundle.tar.gz" "$bundle"

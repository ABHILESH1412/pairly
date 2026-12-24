#!/usr/bin/env bash
# The version to build, as `version=X.Y.Z`: every app must say the same one, and a release's tag
# too. Usage: check-version.sh GIT_REF (refs/tags/v1.2.3 for a release, else a rehearsal)
set -euo pipefail
cd "$(dirname "$0")/../.."

toml() { sed -n 's/^version = "\(.*\)"/\1/p' "$1" | head -1; }
version="$(toml pairly-core/Cargo.toml)"
check() {
  [ "$2" = "$version" ] || { echo "error: $1 says $2, but pairly-core says $version" >&2; exit 1; }
}
check pairly-linux "$(toml pairly-linux/Cargo.toml)"
check pairly-windows "$(toml pairly-windows/src-tauri/Cargo.toml)"
check tauri.conf.json "$(python3 -c 'import json; print(json.load(open("pairly-windows/src-tauri/tauri.conf.json"))["version"])')"
check pairly-android "$(sed -n 's/^ *versionName = "\(.*\)"/\1/p' pairly-android/app/build.gradle.kts)"
check PKGBUILD "$(sed -n 's/^pkgver=//p' pairly-linux/packaging/arch/PKGBUILD)"
case "${1:-}" in refs/tags/*) check "the tag" "${1#refs/tags/v}" ;; esac
echo "version=$version"

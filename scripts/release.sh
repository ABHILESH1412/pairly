#!/usr/bin/env bash
# One-command release: bump the version, tag and push. GitHub does the rest: it tests, builds,
# signs and publishes every app (.github/workflows/release.yml). Nothing is compiled here.
#
#   scripts/release.sh            next patch version (0.1.0 -> 0.1.1)
#   scripts/release.sh minor      0.1.3 -> 0.2.0
#   scripts/release.sh major      0.4.2 -> 1.0.0
#   scripts/release.sh 0.5.0      an exact version
#   scripts/release.sh --dry-run     show what the version bump would change, then undo it
#
# Commit your own work first; this script makes one commit of its own ("Release vX.Y.Z").
# Needs the GitHub CLI, logged in (`gh auth login`), and the signing keys set up on GitHub
# once: see docs/releasing.md.
#
# If anything fails before the push, the version bump is undone and nothing leaves this PC.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

die() { echo "error: $*" >&2; exit 1; }
step() { printf '\n\033[1m==> %s\033[0m\n' "$*"; }

bump="patch"
dry_run=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) dry_run=1 ;;
    patch | minor | major) bump="$arg" ;;
    [0-9]*.[0-9]*.[0-9]*) bump="$arg" ;;
    -h | --help) sed -n '2,15p' "$0"; exit 0 ;;
    *) die "unknown argument: $arg (see --help)" ;;
  esac
done

metainfo="pairly-linux/data/io.github.abhilesh1412.Pairly.metainfo.xml"
pkgbuild="pairly-linux/packaging/arch/PKGBUILD"
gradle="pairly-android/app/build.gradle.kts"
repo_url="$(sed -n "s/^url='\(.*\)'/\1/p" "$pkgbuild")"
repo="${repo_url#https://github.com/}"
# The tool that lists the Flatpak's crates stays out of the repository.
fp_work="${PAIRLY_FLATPAK_WORK:-$HOME/.cache/pairly-flatpak}"

# The list of Rust crates the Flatpak builds from (it builds offline), from Cargo.lock.
cargo_sources() {
  local gen="$fp_work/flatpak-cargo-generator.py"
  mkdir -p "$fp_work"
  if [ ! -x "$fp_work/venv/bin/python" ]; then
    python3 -m venv "$fp_work/venv" && "$fp_work/venv/bin/pip" install --quiet aiohttp tomlkit
  fi
  [ -f "$gen" ] || curl -fsSL -o "$gen" \
    https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/master/cargo/flatpak-cargo-generator.py
  "$fp_work/venv/bin/python" "$gen" pairly-linux/Cargo.lock -o pairly-linux/flatpak/cargo-sources.json >/dev/null
}

# ----- 1. Checks: nothing is changed until all of these pass ----------------------------
step "Checking"
git diff --quiet && git diff --cached --quiet || die "commit (or stash) your changes first"
if [ "$dry_run" = 0 ]; then
  command -v gh >/dev/null || die "the GitHub CLI isn't installed: sudo pacman -S github-cli"
  gh auth status >/dev/null 2>&1 || die "the GitHub CLI isn't logged in: gh auth login"
  [ "$(git branch --show-current)" = main ] || die "switch to the main branch first"
  secrets="$(gh secret list -R "$repo" --json name -q '.[].name')" || die "can't reach GitHub"
  for name in ANDROID_RELEASE_KEY ANDROID_RELEASE_KEY_PASSWORD \
    TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD; do
    grep -qx "$name" <<<"$secrets" ||
      die "GitHub doesn't have the secret $name yet (see docs/releasing.md, step 4)"
  done
  git fetch --quiet --tags origin main
  [ "$(git rev-list --count HEAD..origin/main)" = 0 ] ||
    die "GitHub has commits you don't: git pull first"
fi

current="$(sed -n 's/^version = "\(.*\)"/\1/p' pairly-core/Cargo.toml | head -1)"
IFS=. read -r major minor patch <<<"$current"
case "$bump" in
  patch) version="$major.$minor.$((patch + 1))" ;;
  minor) version="$major.$((minor + 1)).0" ;;
  major) version="$((major + 1)).0.0" ;;
  *) version="$bump" ;;
esac
tag="v$version"
git rev-parse -q --verify "refs/tags/$tag" >/dev/null && die "$tag already exists"
previous="$(git describe --tags --abbrev=0 2>/dev/null || true)"
echo "Releasing $current -> $version (previous release: ${previous:-none})"

# What's new: docs/release-notes/X.Y.Z.md if you wrote one, else your commit messages.
changes="$(scripts/release-changes.sh "$version")"

# From here until the push, any failure (or Ctrl+C) puts every file back as it was.
pushed=0
start="$(git rev-parse HEAD)"
undo() {
  local status=$?
  if [ "$pushed" = 0 ]; then
    if [ "$dry_run" = 1 ]; then
      echo "Dry run: every file is back as it was." >&2
    else
      echo "Release stopped: undoing the version bump (nothing was pushed)." >&2
    fi
    git tag -d "$tag" >/dev/null 2>&1 || true
    git reset --quiet --hard "$start"
  fi
  exit "$status"
}
trap undo EXIT
trap 'exit 130' INT TERM

# ----- 2. Bump the version everywhere ---------------------------------------------------
step "Setting the version to $version"
for ws in pairly-core pairly-linux; do
  sed -i "0,/^version = \".*\"/s//version = \"$version\"/" "$ws/Cargo.toml"
done
# Refresh the lock files for the new version (ours and the core crates pairly-linux uses),
# without touching any other dependency.
for ws in pairly-core pairly-linux; do
  (cd "$ws" && cargo metadata --offline --format-version 1 >/dev/null)
done
# The Windows app.
sed -i "0,/^version = \".*\"/s//version = \"$version\"/" pairly-windows/src-tauri/Cargo.toml
python3 - "$version" <<'PY'
import json, sys
path = "pairly-windows/src-tauri/tauri.conf.json"
conf = json.load(open(path))
conf["version"] = sys.argv[1]
with open(path, "w") as f:
    json.dump(conf, f, indent=2)
    f.write("\n")
PY
# Online: this PC never builds the Windows app, so its Windows-only crates may not be
# downloaded yet. The lock file still keeps every other dependency as it is.
(cd pairly-windows/src-tauri && cargo metadata --format-version 1 >/dev/null)
# The Flatpak builds offline: keep its list of crates in step with Cargo.lock.
cargo_sources
code="$(sed -n 's/^ *versionCode = \([0-9]*\)/\1/p' "$gradle")"
sed -i "s/^\( *versionCode = \)[0-9]*/\1$((code + 1))/; s/^\( *versionName = \)\".*\"/\1\"$version\"/" "$gradle"
sed -i "s/^pkgver=.*/pkgver=$version/; s/^pkgrel=.*/pkgrel=1/; s/^sha256sums=.*/sha256sums=('SKIP')/" "$pkgbuild"
today="$(date +%F)"
notes_xml="$(printf '%s\n' "$changes" | sed 's/^- //; s/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g' |
  sed 's|.*|          <li>&</li>|')"
python3 - "$metainfo" "$version" "$today" "$notes_xml" <<'EOF'
import sys
path, version, date, items = sys.argv[1:]
s = open(path).read()
entry = (f'    <release version="{version}" date="{date}">\n      <description>\n'
         f'        <ul>\n{items}\n        </ul>\n      </description>\n    </release>\n')
s = s.replace("  <releases>\n", "  <releases>\n" + entry, 1)
open(path, "w").write(s)
EOF
appstreamcli validate --no-net --pedantic "$metainfo" >/dev/null 2>&1 ||
  appstreamcli validate --no-net "$metainfo" >/dev/null

if [ "$dry_run" = 1 ]; then
  step "Dry run: this is what the release would change (now undone)"
  git --no-pager diff --stat
  git --no-pager diff -- "$gradle" "$pkgbuild" "$metainfo" pairly-core/Cargo.toml
  echo
  echo "Release notes would list:"
  echo "$changes"
  exit 0
fi

# ----- 3. Commit, tag and push: GitHub builds and publishes from the tag -----------------
step "Pushing $tag"
git commit --quiet -am "Release $tag"
git tag -a "$tag" -m "Pairly $version"
# Both or neither.
git push --quiet --atomic origin main "$tag"
pushed=1

step "GitHub is building Pairly $version now"
cat <<TXT
It publishes the release by itself when every app is built and signed, and emails you if
something fails (nothing is published then). You can close this terminal.

  Progress:  $repo_url/actions/workflows/release.yml
  Release:   $repo_url/releases/tag/$tag
TXT

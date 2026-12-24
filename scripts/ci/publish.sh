#!/usr/bin/env bash
# Sign what the build jobs made, check every signature, and publish the release (with PUBLISH=1;
# else stop just before that). Usage: publish.sh VERSION DIR
#
# The keys and their passwords come in the environment, see .github/workflows/release.yml. The
# checks are against what installed apps go by, all in the repository: keys/update.pub for Linux
# and Windows, keys/android-release.sha256 for Android.
set -euo pipefail
cd "$(dirname "$0")/../.."
version="$1"
out="$(cd "$2" && pwd)"
tag="v$version"
repo_url="https://github.com/ABHILESH1412/pairly"

die() { echo "error: $*" >&2; exit 1; }
step() { printf '\n==> %s\n' "$*"; }

for name in ANDROID_RELEASE_KEY ANDROID_RELEASE_KEY_PASSWORD UPDATE_KEY UPDATE_KEY_PASSWORD; do
  [ -n "${!name:-}" ] || die "the secret for $name isn't set (see docs/releasing.md)"
done

apk="pairly-$version.apk"
bundle="pairly-$version-linux-x86_64"
flatpak="pairly-$version-x86_64.flatpak"
setup="pairly-$version-windows-x64-setup.exe"
for f in "pairly-$version-unsigned.apk" "$bundle.tar.gz" "$flatpak" "$setup"; do
  [ -s "$out/$f" ] || die "$f is missing"
done

umask 077
keys="$(mktemp -d)"
trap 'rm -rf "$keys"' EXIT
base64 -d <<<"$ANDROID_RELEASE_KEY" >"$keys/release.jks" || die "ANDROID_RELEASE_KEY isn't base64"
base64 -d <<<"$UPDATE_KEY" >"$keys/update.key" || die "the update key isn't base64"
umask 022

step "Signing the Android app"
apksigner="$(ls -d "$ANDROID_HOME"/build-tools/*/apksigner | sort -V | tail -1)"
"$apksigner" sign --ks "$keys/release.jks" --ks-key-alias pairly \
  --ks-pass env:ANDROID_RELEASE_KEY_PASSWORD --v4-signing-enabled false \
  --out "$out/$apk" "$out/pairly-$version-unsigned.apk"
rm "$out/pairly-$version-unsigned.apk"
# Phones only take an update from the key the installed app was signed with.
"$apksigner" verify --print-certs "$out/$apk" 2>/dev/null |
  grep -q "certificate SHA-256 digest: $(cat keys/android-release.sha256)$" ||
  die "the app isn't signed with Pairly's release key (keys/android-release.sha256)"

step "Signing the Linux and Windows downloads for auto-updates"
sign() { # file, signature file, comment (signed too)
  minisign -S -s "$keys/update.key" -m "$out/$1" -x "$2" -t "$3" <<<"$UPDATE_KEY_PASSWORD" >/dev/null ||
    die "can't sign $1: is the update key's password right?"
  minisign -Vq -p keys/update.pub -m "$out/$1" -x "$2" ||
    die "the signature of $1 doesn't match keys/update.pub"
}
sign "$bundle.tar.gz" "$out/$bundle.tar.gz.minisig" "Pairly $version for Linux"
sign "$flatpak" "$out/$flatpak.minisig" "Pairly $version for Linux"
# As Tauri writes it: its updater compares the version in here with the one it was offered.
sign "$setup" "$keys/setup.minisig" "$(printf 'timestamp:%s\tfile:%s\tversion:%s' "$(date +%s)" "$setup" "$version")"
base64 -w0 "$keys/setup.minisig" >"$out/$setup.sig"
python3 pairly-windows/scripts/latest_json.py "$version" "$tag" "$setup" "$out/$setup.sig" >"$out/latest.json"

(cd "$out" && sha256sum "$apk" "$bundle.tar.gz" "$flatpak" "$setup" >SHA256SUMS)

step "Preparing the Arch package files"
cp pairly-linux/packaging/arch/{PKGBUILD,pairly.install} "$out/"
if [ "${PUBLISH:-0}" = 1 ]; then
  sum="$(curl -fsSL --retry 5 --retry-delay 3 "$repo_url/archive/refs/tags/$tag.tar.gz" | sha256sum | cut -d' ' -f1)"
  sed -i "s/^sha256sums=.*/sha256sums=('$sum')/" "$out/PKGBUILD"
fi

notes="$keys/notes.md"
cat >"$notes" <<TXT
## What's new

$(scripts/release-changes.sh "$version")

## Install

**Android 8 or newer:** download \`$apk\` below and open it on your phone.

**Windows 10 or 11:** download \`$setup\` below and run it.

**Arch, EndeavourOS, Manjaro:** download \`PKGBUILD\` and \`pairly.install\` into an empty folder, then run \`makepkg -si\` there, then \`systemctl --user enable --now pairlyd\`.

**Ubuntu, Fedora, Debian, Mint, openSUSE and every other Linux:** download \`$flatpak\` below, then run \`flatpak install --user $flatpak\` (or open it with your software centre). It updates itself.

**Other Linux, without Flatpak (x86_64):** download \`$bundle.tar.gz\`, unpack it, and run \`make install activate\` inside (installs under ~/.local; needs GNOME 50's GTK and libadwaita).

Then open Pairly on the PC, choose **Pair a New Device**, and scan the code with the phone.

## Checksums (SHA-256)

\`\`\`
$(cat "$out/SHA256SUMS")
\`\`\`
TXT

ls -l "$out"
if [ "${PUBLISH:-0}" != 1 ]; then
  cat "$notes"
  step "Rehearsal: Pairly $version builds and signs correctly. Nothing was published."
  exit 0
fi

step "Publishing"
# gh uploads every file to a draft first, so nobody sees a release with files missing.
gh release create "$tag" --title "Pairly $version" --notes-file "$notes" --verify-tag "$out"/*
step "Released Pairly $version: $repo_url/releases/tag/$tag"

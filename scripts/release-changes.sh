#!/usr/bin/env bash
# What's new in a version, one "- " line each: docs/release-notes/X.Y.Z.md if it exists, else the
# commit messages since the release before. Usage: release-changes.sh VERSION
set -euo pipefail
cd "$(dirname "$0")/.."
notes="docs/release-notes/$1.md"
if [ -f "$notes" ]; then
  changes="$(grep '^- ' "$notes" || true)"
else
  previous="$(git describe --tags --abbrev=0 --match 'v[0-9]*' --exclude "v$1" 2>/dev/null || true)"
  changes="$(git log --no-merges --format='- %s' ${previous:+"$previous"..HEAD} |
    grep -v '^- Release v' || true)"
fi
echo "${changes:-- Maintenance release.}"

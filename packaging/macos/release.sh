#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
TAG="v${VERSION}"
COMMIT=$(git rev-parse HEAD)
export NIMBUS_RELEASE_TAG="$TAG"
export NIMBUS_RELEASE_COMMIT="$COMMIT"

if gh release view "$TAG" >/dev/null 2>&1; then
  echo "Release $TAG already exists: bump the version in Cargo.toml first." >&2
  exit 1
fi
if [[ -n $(git status --porcelain) ]]; then
  echo "Working tree has uncommitted changes: commit or discard them first." >&2
  exit 1
fi
git fetch --quiet origin
if [[ -z $(git branch -r --contains "$COMMIT") ]]; then
  echo "Commit ${COMMIT:0:7} isn't pushed: push it before releasing." >&2
  exit 1
fi

DMG=$(packaging/macos/dmg.sh | tail -n1)
SUMS=target/SHA256SUMS
(cd "$(dirname "$DMG")" && shasum -a 256 "$(basename "$DMG")") > "$SUMS"

gh release create "$TAG" "$DMG" "$SUMS" \
  --target "$COMMIT" \
  --title "Nimbus $VERSION" \
  --generate-notes \
  "$@"

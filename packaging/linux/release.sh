#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
if [ $# -gt 0 ]; then
  TAG="$1"
  shift
else
  BASE="v${VERSION}-deck"
  TAG="$BASE"
  N=1
  while [[ -n $(git ls-remote --tags origin "refs/tags/$TAG") ]]; do
    TAG="${BASE}.${N}"
    N=$((N + 1))
  done
fi
COMMIT=$(git rev-parse HEAD)
export NIMBUS_RELEASE_TAG="$TAG"
export NIMBUS_RELEASE_COMMIT="$COMMIT"

if gh release view "$TAG" >/dev/null 2>&1; then
  echo "Release $TAG already exists: use a new tag." >&2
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

REMOTE_TAG=$(git ls-remote --tags origin "refs/tags/$TAG" | awk '{print $1}')
if [[ -n "$REMOTE_TAG" && "$REMOTE_TAG" != "$COMMIT" ]]; then
  echo "Tag $TAG points to ${REMOTE_TAG:0:7}, not ${COMMIT:0:7}." >&2
  exit 1
fi

packaging/linux/docker-run.sh packaging/linux/build.sh

TARBALL=$(ls target/deck/nimbus-linux-*.tar.gz | head -n1)
if [[ ! -f "$TARBALL" ]]; then
  echo "Build did not produce a Linux tarball." >&2
  exit 1
fi
SUMS=target/SHA256SUMS
if command -v sha256sum >/dev/null; then
  (cd "$(dirname "$TARBALL")" && sha256sum "$(basename "$TARBALL")") > "$SUMS"
else
  (cd "$(dirname "$TARBALL")" && shasum -a 256 "$(basename "$TARBALL")") > "$SUMS"
fi

FILES=("$TARBALL" "$SUMS")
for APPIMAGE in target/deck/Nimbus-*.AppImage; do
  if [ -e "$APPIMAGE" ]; then
    FILES+=("$APPIMAGE")
  fi
done

if [[ -n "$REMOTE_TAG" ]]; then
  gh release create "$TAG" "${FILES[@]}" \
    --verify-tag \
    --title "Nimbus ${VERSION} (Steam Deck)" \
    --generate-notes \
    "$@"
else
  gh release create "$TAG" "${FILES[@]}" \
    --target "$COMMIT" \
    --title "Nimbus ${VERSION} (Steam Deck)" \
    --generate-notes \
    "$@"
fi

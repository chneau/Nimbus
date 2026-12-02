#!/usr/bin/env bash
set -euo pipefail

REPO="chneau/nimbus"
ASSET="macos-arm64.dmg"
[[ "$(uname -m)" == "arm64" ]] || { echo "Nimbus requires Apple Silicon." >&2; exit 1; }

TMP=$(mktemp -d)
MOUNT="$TMP/mount"
trap 'hdiutil detach "$MOUNT" >/dev/null 2>&1 || true; rm -rf "$TMP"' EXIT

RELEASES=$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=30") || {
    echo "Could not read GitHub releases." >&2
    exit 1
}
URL=$(printf '%s' "$RELEASES" | grep -o 'https://[^"]*Nimbus-[^"]*-macos-arm64\.dmg' | head -n 1 || true)
[[ -n "$URL" ]] || { echo "No macOS release found." >&2; exit 1; }

BASE=${URL%/*}
NAME=${URL##*/}
SUMS="$BASE/SHA256SUMS"
curl -fL --retry 3 -o "$TMP/$NAME" "$URL"
curl -fL --retry 3 -o "$TMP/SHA256SUMS" "$SUMS"
(cd "$TMP" && shasum -a 256 -c SHA256SUMS) || {
    echo "Checksum verification failed." >&2
    exit 1
}

mkdir -p "$MOUNT"
hdiutil attach -nobrowse -readonly -mountpoint "$MOUNT" "$TMP/$NAME" >/dev/null
if [ -w /Applications ]; then
    DEST="/Applications/Nimbus.app"
else
    mkdir -p "$HOME/Applications"
    DEST="$HOME/Applications/Nimbus.app"
fi
rm -rf "$DEST"
ditto "$MOUNT/Nimbus.app" "$DEST"
xattr -dr com.apple.quarantine "$DEST" 2>/dev/null || true
printf 'Installed %s\n' "$DEST"

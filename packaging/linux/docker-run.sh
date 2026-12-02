#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
exec docker run --rm --platform linux/amd64 \
  -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
  -e NIMBUS_RELEASE_TAG="${NIMBUS_RELEASE_TAG:-}" \
  -e NIMBUS_RELEASE_COMMIT="${NIMBUS_RELEASE_COMMIT:-}" \
  -v "$PWD":/src \
  -v nimbus-mise:/root/.local/share/mise \
  -v nimbus-rustup:/root/.rustup \
  -v nimbus-cargo:/root/.cargo \
  -v nimbus-build:/build \
  nimbus-build bash "$@"

#!/usr/bin/env bash
# Put CalabiRemoteAgent.app (the remote-control guard and capture processes) inside Calabi.app,
# next to CalabiRemoteFiles.app.
# Usage: bundle-macos-remote-agent.sh <Calabi.app> [target]
# Run it BEFORE the outer app is signed: bundle-macos-rdp.sh calls it and signs the app once.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
app="${1:?Pass the Calabi.app path}"
case "${2:-}" in
  universal-apple-darwin) arch=--universal ;;
  aarch64-apple-darwin) arch=--arm64 ;;
  x86_64-apple-darwin) arch=--x86_64 ;;
  "") arch=--native ;;
  *) echo "Unsupported macOS target: $2" >&2; exit 2 ;;
esac
identity="${APPLE_SIGNING_IDENTITY:--}"
dest="$app/Contents/MacOS/CalabiRemoteAgent.app"
rm -rf "$dest"
# build.sh signs both executables and the bundle with the same identity.
bash "$root/tools/mac-remote-agent/build.sh" "$dest" "$arch" "$identity"
echo "Added $dest"

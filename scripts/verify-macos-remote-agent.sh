#!/usr/bin/env bash
# Verify the remote-control agent inside Calabi.app, or inside the copy extracted from a
# release .pkg: both executables, every architecture,
# one identifier, one signing team, icon present.
# Usage: verify-macos-remote-agent.sh <Calabi.app> [arch ...]   (default: arm64 x86_64)
set -euo pipefail
app="${1:?Pass the Calabi.app path}"
shift
[[ $# -gt 0 ]] || set -- arm64 x86_64
agent="$app/Contents/MacOS/CalabiRemoteAgent.app/Contents"
[[ "$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$agent/Info.plist")" == net.calabi.remote-agent ]] || {
  echo "Wrong bundle identifier in $agent/Info.plist" >&2; exit 1; }
[[ -s "$agent/Resources/overlay-icon.png" ]] || { echo "Missing overlay icon" >&2; exit 1; }
agent_team=unset
for exe in calabi-guard calabi-capture; do
  path="$agent/MacOS/$exe"
  [[ -x "$path" ]] || { echo "Missing executable: $path" >&2; exit 1; }
  for arch in "$@"; do lipo "$path" -verify_arch "$arch"; done
  info="$(codesign -dv "$path" 2>&1)"
  grep -q '^Identifier=net.calabi.remote-agent$' <<<"$info" || {
    echo "Wrong code-signing identifier on $path" >&2; exit 1; }
  team="$(sed -n 's/^TeamIdentifier=//p' <<<"$info")"
  [[ "$agent_team" == unset ]] && agent_team="$team"
  [[ "$team" == "$agent_team" ]] || { echo "Agent executables are signed by different teams" >&2; exit 1; }
done
# A release build carries a Team ID; the daemon's signature check depends on it.
if [[ "${CALABI_REQUIRE_TEAM_ID:-}" == 1 && ( "$agent_team" == unset || "$agent_team" == "not set" || -z "$agent_team" ) ]]; then
  echo "The remote-control agent has no Team ID (release builds must be Developer ID signed)" >&2; exit 1
fi
codesign --verify --all-architectures --deep --strict "$app/Contents/MacOS/CalabiRemoteAgent.app"
echo "Verified remote-control agent ($*) team=${agent_team}: $app"

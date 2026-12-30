#!/usr/bin/env bash
# Installs the guard and capture LaunchAgents the daemon starts, pointing at a test app and
# a test socket directory, into the current user's session. `remove` takes them out again.
# Usage: install-test-agents.sh APP_DIR RUN_DIR | install-test-agents.sh remove
set -euo pipefail
uid=$(id -u); dom=gui/$uid
if [[ "${1:-}" == remove ]]; then
  launchctl bootout "$dom/net.calabi.remote-guard" 2>/dev/null || true
  launchctl bootout "$dom/net.calabi.remote-capture" 2>/dev/null || true
  launchctl bootout "$dom/net.calabi.remote-check" 2>/dev/null || true
  echo removed; exit 0
fi
app="${1:?app dir}"; run="${2:?run dir}"
mkdir -p "$run"
mk() { # label exe extra-args...
  local label="$1" exe="$2"; shift 2
  local args="<string>$exe</string>"
  for a in "$@"; do args+="<string>$a</string>"; done
  cat > "$run/$label.plist" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>$label</string>
<key>ProgramArguments</key><array>$args</array>
<key>LimitLoadToSessionType</key><string>Aqua</string><key>ThrottleInterval</key><integer>1</integer>
<key>ProcessType</key><string>Interactive</string>
<key>StandardOutPath</key><string>$run/$label.log</string><key>StandardErrorPath</key><string>$run/$label.log</string></dict></plist>
PL
  launchctl bootout "$dom/$label" 2>/dev/null || true
  launchctl bootstrap "$dom" "$run/$label.plist"
}
# --fail-action none: a test must not put the display to sleep when its guard ends abnormally
mk net.calabi.remote-guard "$app/Contents/MacOS/calabi-guard" --socket "$run/guard.sock" --fail-action none
mk net.calabi.remote-capture "$app/Contents/MacOS/calabi-capture" --socket "$run/capture.sock"
mk net.calabi.remote-check "$app/Contents/MacOS/calabi-capture" --check-socket "$run/check.sock"
echo installed

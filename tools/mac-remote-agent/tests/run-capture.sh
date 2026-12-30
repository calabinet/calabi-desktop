#!/usr/bin/env bash
# Runs calabi-capture (and optionally the guard) against the stand-in daemon, through the user's
# launchd domain so both get a window server. Usage:
#   run-capture.sh APP_DIR WORK_DIR [seconds] [--with-guard] [--input-test] [--unlock]
set -uo pipefail
app="${1:?app dir}"; work="${2:?work dir}"; secs="${3:-10}"; shift 3 || true
withGuard=0; extra=()
for a in "$@"; do case "$a" in --with-guard) withGuard=1 ;; *) extra+=("$a") ;; esac; done
mkdir -p "$work"
src="$(cd "$(dirname "$0")/.." && pwd)"
# Top-level code is only allowed in a file named main.swift.
if [[ ! -x "$work/capture-driver" ]]; then
  mkdir -p "$work/drv" && cp "$src/tests/capture-driver.swift" "$work/drv/main.swift"
  swiftc -O "$src/Common/Frame.swift" "$work/drv/main.swift" -o "$work/capture-driver" || exit 1
fi
uid=$(id -u); dom=gui/$uid
mk() { # label args...
  local label="$1"; shift
  local args=""; for a in "$@"; do args+="<string>$a</string>"; done
  cat > "$work/$label.plist" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>$label</string>
<key>ProgramArguments</key><array>$args</array>
<key>LimitLoadToSessionType</key><string>Aqua</string><key>ThrottleInterval</key><integer>1</integer>
<key>StandardOutPath</key><string>$work/$label.log</string><key>StandardErrorPath</key><string>$work/$label.log</string></dict></plist>
PL
  launchctl bootout "$dom/$label" 2>/dev/null
  rm -f "${work:?}/${label:?}.log"
  launchctl bootstrap "$dom" "$work/$label.plist"
}
cleanup() { launchctl bootout "$dom/net.calabi.test-capture" 2>/dev/null; launchctl bootout "$dom/net.calabi.test-guard" 2>/dev/null; }
trap cleanup EXIT
cleanup
csock=/tmp/capturetest.sock; gsock=/tmp/capturetest-guard.sock
drvArgs=(--capture-socket "$csock" --seconds "$secs" --out "$work" ${extra[@]+"${extra[@]}"})
[[ $withGuard == 1 ]] && drvArgs+=(--guard-socket "$gsock")
"$work/capture-driver" "${drvArgs[@]}" > "$work/driver.log" 2>&1 &
drv=$!
sleep 1
if [[ $withGuard == 1 ]]; then
  mk net.calabi.test-guard "$app/Contents/MacOS/calabi-guard" --socket "$gsock" --fail-action none
  launchctl kickstart -k "$dom/net.calabi.test-guard"; sleep 2
fi
mk net.calabi.test-capture "$app/Contents/MacOS/calabi-capture" --socket "$csock"
launchctl kickstart -k "$dom/net.calabi.test-capture"
if [[ " ${extra[*]:-} " == *" --unlock "* ]]; then ( sleep 10; pmset displaysleepnow ) & fi
if [[ " ${extra[*]:-} " == *" --expect-capture-death "* ]]; then ( sleep 8; pkill -9 -f "calabi-capture --socket $csock" ) & fi
wait $drv; rc=$?
echo "=== driver (exit $rc) ==="; cat "$work/driver.log"
echo "=== capture log ==="; cat "$work/net.calabi.test-capture.log" 2>/dev/null
if [[ $withGuard == 1 ]]; then echo "=== guard log ==="; cat "$work/net.calabi.test-guard.log" 2>/dev/null; fi
exit $rc

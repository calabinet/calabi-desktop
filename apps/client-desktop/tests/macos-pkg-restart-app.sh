#!/usr/bin/env bash
# Runs the real restart block of the pkg postinstall against a made-up process list.
# No process is signalled and nothing is opened, so it runs anywhere with bash.
set -euo pipefail
SCRIPT="${1:-$(cd "$(dirname "$0")/../../.." && pwd)/scripts/package-macos-pkg.sh}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
tr -d '\r' < "$SCRIPT" | sed -n '/^# --- desktop app restart/,/^# --- end of desktop app restart/p' > "$WORK/block.sh"
grep -q '^restart_app()' "$WORK/block.sh"
# The block only counts if postinstall calls it, after the daemon has been loaded.
tr -d '\r' < "$SCRIPT" | grep -A3 'if launchctl bootstrap system "$PLIST"; then' | grep -q 'restart_app || true'

NEW=/Applications/Calabi.app/Contents/MacOS
cat > "$WORK/run.sh" <<'SH'
set -e
ps() { cat "$TABLE"; }
sleep() { :; }
id() { case "$2" in 501) echo ann ;; 502) echo bob ;; *) return 1 ;; esac; }
kill() { # -s SIGNAL pid
  echo "kill $2 $3" >> "$LOG"
  [ "$2" = TERM ] && [ "$3" = "${STUBBORN:-}" ] && return 0
  [ "$3" = "${IMMORTAL:-}" ] && return 0
  grep -v "^ *$3 " "$TABLE" > "$TABLE.new" || true
  mv "$TABLE.new" "$TABLE"
}
launchctl() { # asuser uid sudo -H -u user open -g app
  echo "open $2 $6 $9" >> "$LOG"
  REFUSED=$((${REFUSED:-0} + 1))
  [ "$REFUSED" -le "${REFUSE:-0}" ] && return 1
  echo "  9$2 $2 $9/Contents/MacOS/${EXE:-calabi-desktop}" >> "$TABLE"
}
# On a Mac the block reads the name from the installed app; here it is the one under test.
. "$BLOCK"
APP_EXE=${EXE:-calabi-desktop}
restart_app || true
echo installed
SH
run() { # <expected log> <table> [VAR=value...]
  local want="$1" table="$2"; shift 2
  printf '%s\n' "$table" > "$WORK/table"; : > "$WORK/log"
  env TABLE="$WORK/table" LOG="$WORK/log" BLOCK="$WORK/block.sh" "$@" bash "$WORK/run.sh" > "$WORK/out" 2> "$WORK/err"
  grep -qx installed "$WORK/out"
  if [[ "$(tr '\n' ';' < "$WORK/log")" != "$want" ]]; then
    echo "expected: $want" >&2; echo "got:      $(tr '\n' ';' < "$WORK/log")" >&2; cat "$WORK/err" >&2; exit 1
  fi
}
others="    1     0 /sbin/launchd
  300   501 /Users/ann/build/Calabi.app/Contents/MacOS/calabi-desktop
  301   501 $NEW/calabi-desktop-old
  302     0 /Library/Application Support/Calabi/bin/calabi"
APP=/Applications/Calabi.app

run "" "$others"
run "kill TERM 410;kill TERM 411;open 501 ann $APP;" "$others
  410   501 $NEW/calabi-desktop
  411   501 $NEW/calabi-rdp"
# Somebody else's session window is not touched; each person gets their own app back.
run "kill TERM 410;open 501 ann $APP;kill TERM 420;open 502 bob $APP;" "$others
  410   501 $NEW/calabi-desktop
  420   502 $NEW/calabi-desktop"
run "kill TERM 410;open 501 ann $APP;" "  410   501 $NEW/Calabi" EXE=Calabi
run "" "$others
  411   501 $NEW/calabi-rdp"
run "kill TERM 410;kill KILL 410;open 501 ann $APP;" "  410   501 $NEW/calabi-desktop" STUBBORN=410
run "kill TERM 410;kill KILL 410;" "  410   501 $NEW/calabi-desktop" IMMORTAL=410
grep -q 'did not quit' "$WORK/err"
run "kill TERM 410;open 501 ann $APP;open 501 ann $APP;open 501 ann $APP;" "  410   501 $NEW/calabi-desktop" REFUSE=2
run "kill TERM 410;$(printf "open 501 ann $APP;%.0s" 1 2 3 4 5)" "  410   501 $NEW/calabi-desktop" REFUSE=9
grep -q 'open it again' "$WORK/err"
echo 'PASS: only the running /Applications app is restarted, per person; failures never fail the install'

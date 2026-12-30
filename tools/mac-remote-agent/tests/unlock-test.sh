#!/usr/bin/env bash
# Remote-unlock test, run by a person at a terminal (ssh -t): asks for the Mac account password
# on the terminal, locks the screen about 10 s into the run, and checks that the capture process
# types the password and unlocks while the guard keeps the physical screen covered.
# The password lives only in this process's environment for the length of the run.
set -u
read -rs -p "Mac account password (not shown, not stored): " CALABI_UNLOCK_PW; echo
export CALABI_UNLOCK_PW
here="$(cd "$(dirname "$0")" && pwd)"
bash "$here/run-capture.sh" "$HOME/agent-test/CalabiRemoteAgent.app" "$HOME/agent-test/cap-unlock" 40 --with-guard --unlock 2>&1 | grep -v -e warning -e '^ *[0-9]* |' -e '^ *|'
unset CALABI_UNLOCK_PW

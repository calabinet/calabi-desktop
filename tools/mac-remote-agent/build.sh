#!/usr/bin/env bash
# Build CalabiRemoteAgent.app (the guard and the capture process).
# Usage: build.sh <output .app> [--arm64|--x86_64|--universal] [signing identity]
#        build.sh --test            run the pure-logic unit tests only
set -euo pipefail
src="$(cd "$(dirname "$0")" && pwd)"

if [[ "${1:-}" == "--test" ]]; then
  work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
  swiftc -O "$src/Common/Log.swift" "$src/Common/Frame.swift" "$src/Logic/Logic.swift" "$src/Logic/CaptureLogic.swift" "$src/Capture/FinderMenu.swift" "$src/tests/main.swift" -o "$work/logic-test"
  "$work/logic-test"
  exit 0
fi

app="${1:?Pass the output CalabiRemoteAgent.app path}"
archs=()
case "${2:-}" in
  ""|--native) archs=("$(uname -m)") ;;
  --universal) archs=(arm64 x86_64) ;;
  --arm64) archs=(arm64) ;;
  --x86_64) archs=(x86_64) ;;
  *) echo "Unknown target: $2" >&2; exit 2 ;;
esac
identity="${3:--}"

bash "$0" --test >&2
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
info="$app/Contents/Info.plist"
printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict/></plist>' > "$info"
plutil -insert CFBundleIdentifier -string net.calabi.remote-agent "$info"
plutil -insert CFBundleName -string 'Calabi Remote Agent' "$info"
plutil -insert CFBundleExecutable -string calabi-guard "$info"
plutil -insert CFBundlePackageType -string APPL "$info"
plutil -insert CFBundleShortVersionString -string 0.1 "$info"
plutil -insert CFBundleVersion -string 1 "$info"
plutil -insert LSMinimumSystemVersion -string 11.0 "$info"
plutil -insert LSUIElement -bool YES "$info"

work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
# build_exe <name> <deployment target> <sources...>; builds every architecture and lipos them.
build_exe() {
  local name="$1" target="$2"; shift 2
  local parts=()
  for arch in "${archs[@]}"; do
    swiftc -O -target "$arch-apple-macos$target" "$@" -o "$work/$name-$arch"
    parts+=("$work/$name-$arch")
  done
  if [[ ${#parts[@]} -eq 1 ]]; then cp "${parts[0]}" "$app/Contents/MacOS/$name"
  else lipo -create "${parts[@]}" -output "$app/Contents/MacOS/$name"; fi
}
build_exe calabi-guard 11.0 \
  "$src/Common/Log.swift" "$src/Common/LineSocket.swift" "$src/Common/Blackout.swift" "$src/Common/LocalAudio.swift" "$src/Logic/Logic.swift" \
  "$src/Guard/Overlay.swift" "$src/Guard/InputTap.swift" "$src/Guard/main.swift"
# ScreenCaptureKit needs macOS 12.3.
# The progress window's words are the RDP helper's (rdp-p0/rdp_strings.inc), read through its header.
build_exe calabi-capture 12.3 -import-objc-header "$src/../rdp-p0/rdp_locale.h" \
  "$src/Common/Log.swift" "$src/Common/Frame.swift" "$src/Common/FrameSocket.swift" "$src/Common/LineSocket.swift" "$src/Common/Blackout.swift" "$src/Common/LocalAudio.swift" "$src/Logic/Logic.swift" \
  "$src/Logic/CaptureLogic.swift" "$src/Capture/Encoder.swift" "$src/Capture/ScreenCapturer.swift" \
  "$src/Capture/DisplayModes.swift" "$src/Capture/VirtualScreen.swift" "$src/Capture/Injector.swift" "$src/Capture/FinderFocus.swift" "$src/Capture/CursorShape.swift" "$src/Capture/Clipboard.swift" "$src/Capture/AudioCapture.swift" "$src/Capture/FileReceive.swift" "$src/Capture/FileProgress.swift" "$src/Capture/FileSend.swift" "$src/Capture/FinderMenu.swift" "$src/Capture/Unlocker.swift" "$src/Capture/Check.swift" "$src/Capture/Verify.swift" "$src/Capture/main.swift"

cp "$src/Resources/overlay-icon.png" "$app/Contents/Resources/overlay-icon.png"

sign=(--force --sign "$identity")
if [[ "$identity" != - ]]; then
  sign+=(--options runtime)
  # Development builds use a self-signed certificate: no timestamp server, and the
  # certificate may live in its own keychain (CALABI_SIGN_KEYCHAIN).
  if [[ "${CALABI_DEV_SIGNING:-}" == 1 ]]; then sign+=(--timestamp=none); else sign+=(--timestamp); fi
  if [[ -n "${CALABI_SIGN_KEYCHAIN:-}" ]]; then sign+=(--keychain "$CALABI_SIGN_KEYCHAIN"); fi
fi
# Every executable carries the bundle identifier, so the guard and the capture process
# share one entry in the system's privacy lists.
# Sign each executable on its own, outside the bundle: a universal binary only has a linker signature
# on its arm64 slice, and signing one executable inside the bundle makes codesign check its sibling,
# which then fails with "code object is not signed at all".
for exe in calabi-guard calabi-capture; do
  cp "$app/Contents/MacOS/$exe" "$work/$exe.sign"
  codesign "${sign[@]}" --identifier net.calabi.remote-agent "$work/$exe.sign"
  cp "$work/$exe.sign" "$app/Contents/MacOS/$exe"
done
codesign "${sign[@]}" "$app"
codesign --verify --deep --strict "$app"
echo "built $app"

# Changelog

## 3.8.0 — 2026-12-29

- **Fixed** — The local console showed its log, which contained the generated unlock secret, to other machines without asking for it. This concerned only computers where `CALABI_STATUS_ADDR` makes the console reachable from other machines; the default is not affected.
- **Added** — Remote control of your own Mac from Windows and macOS, with nobody at the Mac: a cover hides its screens and local input is blocked while you work, and it locks when the session ends. It is off until the owner turns it on at that Mac and grants screen recording and accessibility access. Needs macOS 12.3 or later on the controlled Mac.
- **Added** — A high frame rate connection to your own Windows computers, next to the existing remote desktop connection, with hardware video encoding and no need for a Windows edition that accepts remote desktop. It is off until turned on at that computer.
- **Added** — Both carry sound, the clipboard and copied files, and sign in from the lock screen.
- **Added** — Display scaling and fixed resolutions for remote desktop sessions. The high frame rate connection can change the resolution and scaling of the controlled computer's own screen and puts them back afterwards.
- **Added** — A remote control session notices a lost network within about 10 seconds and reconnects by itself, also while the controlled computer updates Calabi.
- **Added** — The app says so before you enter a password when Remote Desktop is turned off on the other Windows computer. That computer needs desktop 3.8.0 or core 2.16.0.
- **Changed** — The remote workspace has one bar at the side for switching sessions, display settings, full screen and minimizing. It can be tucked away at the edge of the screen.
- **Fixed** — Devices on the same local network return to the direct local path instead of staying on a route over the internet.
- **Fixed** — Switching organizations registers the device again by itself, and the app no longer stays on its loading page when the background service starts slowly.
- **Fixed** — The file receiving panel follows the language of the app.
- **Changed** — Bundles Calabi core 2.16.0.

Install over the existing application to retain identity, credentials and preferences. Windows x64 and macOS universal packages share this version.

## 3.7.0 — 2026-12-10

- **Changed** — Windows and macOS remote desktop sessions use double-buffered shared memory for local frame transport and updated native presentation.
- **Added** — The local console shows HTTPS certificate coverage and issuance status when creating and viewing endpoints.
- **Fixed** — Mesh discovery tolerates transient STUN failures and retries a stuck direct path with a new local UDP port without intentionally disrupting healthy direct peers.
- **Changed** — Bundles Calabi core 2.14.0.

Install over the existing application to retain identity, credentials and preferences. Windows x64 and macOS universal packages share this version.

## 3.6.1 — 2026-12-07

- **Added** — Remote desktop connection information is available in a dedicated panel.
- **Changed** — Initial display sizing avoids a redundant remote desktop resolution change.

## 3.6.0 — 2026-12-06

- **Added** — Device public keys are registered and proved automatically on platform sign-in, with administrator recovery for a replaced key.
- **Added** — The self-hosted client displays device suspension and reflects administrator decisions for services and subnet resources.
- **Changed** — Available subnets list individual substitute addresses separately and honor the subnet acceptance switch.
- **Changed** — Desktop windows fit the available display area and refresh safely when reopened or moved between displays.
- **Fixed** — Windows remote desktop input improves mobile UAC interaction; file transfers preserve timestamps and desktop sessions adapt to window resizing.
- **Changed** — Bundles Calabi core 2.13.0. Upgrade the self-hosted coordinator before using the new management capabilities.

Install over the existing application to retain identity, credentials and preferences. Windows x64 and macOS universal packages share this version; Windows host features remain Windows-only.

## 3.5.0 — 2026-11-30

- **Added:** A persistent update notice across the main dashboard links directly to the update settings.
- **Added:** Windows hosts receive files explicitly sent from Android 3.4.0 into Downloads/Calabi, with progress, cancellation and protection against replacing existing files.
- **Fixed:** Windows Explorer file selection no longer triggers the Android keyboard; actual text entry and file renaming continue to work.
- **Added:** Compatible Android clients can operate Windows minimize and close controls with targeted touch compatibility.
- **Changed:** Bundles Calabi core 2.12.0. Windows file-receiving and input fixes require upgrading the Windows host as well as Android.

Install over the existing application to retain identity, credentials and preferences. Windows x64 and macOS universal packages share this version; Windows host features remain Windows-only.

## 3.4.0 — 2026-11-29

- **Added:** Windows hosts verify text-input focus for the Android remote desktop client, allowing the mobile keyboard to open after a field is tapped, including fields in elevated applications. Upgrade the Android client to 3.3.0 as well.
- **Added:** Encrypted relay-assisted synchronization of mesh discovery probes helps upgraded peers establish direct connections when their probe schedules have drifted apart.
- **Fixed:** Network and NAT diagnostics isolate mapping and filtering probes, validate response sources, and handle split external routes without overwriting confirmed UDP reachability.
- **Fixed:** Devices on the same local network prioritize local direct paths and avoid switching to an external hairpin route because of a single latency spike.
- **Added:** Device details show the active connection path, transport address and measured latency, with separate local, external direct and relay labels.
- **Changed:** Bundles Calabi core 2.11.0. No coordinator or relay upgrade is required for these changes.

Install over the existing desktop application to retain device identity, credentials and preferences. Windows x64 and macOS universal packages share this product version; the text-input host helper is Windows-only.

## 3.3.0 — 2026-11-26

- **Added:** Network and NAT diagnostics in the Tools page (with a quick link from Mesh) showing NAT1–NAT4 classification, peer-to-peer hole-punching status, and local, mesh, and default-masked external IP addresses.
- **Added:** Remote Desktop audio playback and dynamic display resolution / 4K scaling on Windows.
- **Added:** Authorized cross-member remote login and file-copy support across mesh devices.
- **Fixed:** File transfers now tolerate up to ±5 minutes of clock skew between sender and receiver devices.
- **Fixed:** Sign-in window sizing adapts to Windows display text scaling and fits the login panel cleanly.
- **Fixed:** Additional remote desktop keyboard shortcuts and Excel spreadsheet clipboard paste handling.

Install over the existing desktop application to retain device identity, credentials and preferences. This release bundles Calabi core 2.10.0.

## 3.2.0 — 2026-11-21

- **Added:** Request a substitute address for a single host on an advertised subnet.
- **Changed:** The overview adapts to wide windows and shows 30-day traffic history when space allows.
- **Changed:** Take over an endpoint managed by another device before editing it locally.
- **Added:** The endpoint editor checks target reachability while you enter its address.

This release bundles Calabi core 2.9.0. Upgrade the self-hosted coordinator to use per-host substitute addresses.

## 3.1.1 — 2026-11-15

- **Fixed:** Disconnected Windows user sessions no longer accumulate file-agent processes. Duplicate agents exit before waiting for a session to reconnect.
- **Fixed:** Closing remote sessions releases their thumbnail and file-panel caches; late preview callbacks cannot restore closed-session data.
- **Added:** Bounded Windows memory and WebView failure diagnostics help investigate resource exhaustion without recording credentials or remote screen contents.
- **Changed:** Desktop registration reports the application type and version separately from the bundled core version.

Install over the existing desktop application to retain device identity, credentials and preferences. The bundled core remains 2.8.0 with an updated source commit. Windows x64 and macOS universal installers are updated; standalone core packages and their update channel are unchanged.

## 3.1.0 — 2026-11-14

- **Added:** Recent Remote cards display locally saved Windows desktop and Linux SSH terminal thumbnails. Session switching also shows current SSH terminal contents.
- **Added:** Windows fullscreen SSH sessions share the top-edge connection bar, with minimize and end-session controls.
- **Changed:** Sign-in and two-step verification use separate steps within the same compact window; the main window expands after authentication.
- **Changed:** File-transfer certificates are maintained automatically when safe. Routine certificate details and the separate Transfer Center settings panel are hidden.
- **Fixed:** Windows remote desktop uses the remote computer's input method. Physical Shift state is synchronized so shifted punctuation works when a modifier transition is missed.
- **Fixed:** Desktop thumbnails can cross the local agent channel without increasing the request limit for ordinary operations.

Install over the existing desktop application to retain device identity, credentials and preferences. The bundled core remains 2.8.0 with an updated source commit. Windows x64 and macOS universal installers are updated; standalone core packages and their update channel are unchanged.

## Unreleased

- **Added:** Self-hosted deployments can use desktop RDP to sign in to approved Windows devices in the same mesh, using Windows credentials and the existing access rules and pinned certificates. Platform user ownership is not required for this self-hosted authorization.

Upgrade the self-hosted coordinator and both desktop endpoints. Published 3.0.1 installers do not include this change.

## 3.0.1 — 2026-11-13

- **Added:** Light, dark and system appearance options, available from the account menu.
- **Added:** An auto-hiding fullscreen connection bar on Windows, with minimize and end-session controls.
- **Changed:** Redesigned tray menus and compact remote login cards, with rounded borders and improved window depth.
- **Changed:** More compact navigation and overview layouts, improved support for larger Windows text, and thin scrollbars that appear while scrolling.
- **Fixed:** Windows remote desktop sessions could stop processing input after an extended connection because of a native timer overflow.
- **Fixed:** Remote login requests could appear unresponsive while waiting for the local agent or an existing session.
- **Fixed:** Windows screenshots copied to the clipboard can be pasted into a remote Windows session.
- **Fixed:** Devices republish their remote desktop certificate after re-registering.
- **Added:** Remote session diagnostics, stall detection and logs using the client system's local date and time.

Install over the existing application to retain device identity, credentials and preferences. The desktop product is 3.0.1; the bundled core version remains 2.8.0 with an updated source commit. This release does not update Android or standalone core packages.

## 3.0.0 — 2026-11-11

## Changes

- **Changed:** Calabi Desktop now has its own public repository, product version, installer checksums and release provenance.
- **Added:** The native overview displays the desktop product version. Settings show the desktop version, running core version, bundled core version and pinned core commit separately.
- **Changed:** Native desktop update checks use the desktop package channel. Opening the daemon console in a browser shows the running core version and uses the core update interface.
- **Fixed:** macOS builds can reuse verified local OpenSSL and FreeRDP source archives across builds. Offline mode stops on a missing or mismatched archive instead of downloading it again.

## Install or upgrade

Use calabi-desktop-windows-x64-setup.exe on Windows x64, or calabi-desktop-macos-universal.pkg on macOS. The macOS package includes both Apple Silicon and Intel components, the daemon, native remote desktop runtime and Finder integration.

Install over the existing application to retain the existing application identifiers, device identity, credentials and preferences. Windows, Android and macOS upgrade acceptance was reported successful by the maintainer. Desktop remote sessions, SSH/SFTP and file transfer continue to require the installed desktop application.

The browser console reports core 2.8.0; the native application reports desktop 3.0.0. These are separate versions.

The Windows installer and macOS package are not distributed with Windows Authenticode or Apple Developer ID signing/notarization in this preparation. Operating-system publisher verification prompts may appear.

## Verify downloads

Check the installer against SHA256SUMS. build-manifest.json and its detached signature record the product source, pinned core and installer hashes.

Source repository: https://github.com/calabinet/calabi-desktop
Product source commit: `3ad929a2c57d5f2095b78f895da9ce21e037916d`.
Bundled core: **2.8.0**, commit `62012a64fbe522105216b60eaee4c7529f8c6c7f`.

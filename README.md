<p align="center">
  <img src="https://raw.githubusercontent.com/calabinet/calabi/main/docs/images/logo.svg" width="110" height="110" alt="Calabi">
</p>

<h1 align="center">Calabi Desktop</h1>

<p align="center">
  <img alt="Platforms" src="https://img.shields.io/badge/Windows%20x64%20%C2%B7%20macOS%20Universal-4c8bf5?style=flat-square">
  <img alt="Tauri 2" src="https://img.shields.io/badge/Tauri-2-FFC131?style=flat-square&logo=tauri&logoColor=black">
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/License-Apache%202.0-3da639?style=flat-square"></a>
  <a href="https://github.com/calabinet/calabi-desktop/releases"><img alt="Release" src="https://img.shields.io/github/v/release/calabinet/calabi-desktop?style=flat-square&color=22d3ee&label=release"></a>
</p>

<p align="center"><b>Native desktop application for Calabi on Windows and macOS</b></p>

<p align="center">
  English | <a href="README.zh-CN.md">中文</a>
</p>

---

Calabi Desktop wraps the Calabi daemon and local web console in a native desktop window and system tray app, bundled with a tested core daemon, native remote desktop and SSH/SFTP workspaces, and mesh file transfer helpers. It works with both self-hosted Calabi servers and [calabi.net](https://calabi.net).

<p align="center">
  <img src="apps/client-desktop/docs/images/self-hosted-mesh-dark.png" width="760" alt="Calabi Desktop self-hosted mesh in dark appearance with Remote access available">
  <br>
  <sub>Self-hosted mesh in dark appearance, rendered with example device names and addresses.</sub>
</p>

## What it includes

- **System service & tray** — installs the `calabi` daemon as a Windows service or macOS LaunchDaemon so endpoints and the WireGuard mesh stay running even when the window is closed.
- **Endpoints & private mesh** — create and inspect HTTP/TCP/UDP endpoints for local development and connect your own machines over a private WireGuard mesh from the embedded console.
- **Native Windows RDP & Linux SSH/SFTP** — start remote desktop or SSH terminal sessions (with SFTP file management) directly from a mesh device's **More** menu. Works on both self-hosted networks (with approved devices, permitted access rules, and valid credentials) and calabi.net.
- **Remote control of your own computers** — see and control your own Mac (macOS 12.3 or later), or use a high frame rate connection to your own Windows computers, with nobody at the other end. Both are off until turned on at the computer to be controlled.
- **Mesh file transfers** — send files between mesh devices from **Mesh → File transfers**, and copy files in either direction during RDP sessions where permitted.
- **Independent versioning** — the desktop version lives in `apps/client-desktop/VERSION`, while `apps/client-desktop/core-source.json` pins the shared Go core from [calabinet/calabi](https://github.com/calabinet/calabi) to a complete public commit.

See [apps/client-desktop/README.md](apps/client-desktop/README.md) for the application layout, service attachment behavior, and local development mode (`cargo tauri dev`).

## Download

Install the Windows x64 installer (`.exe`) or macOS universal package (`.pkg`) from **[GitHub Releases](https://github.com/calabinet/calabi-desktop/releases/latest)** or `download.calabi.net/desktop`. Each release includes `SHA256SUMS` and signed build provenance (`build-manifest.json` + `.sig`).

> [!NOTE]
> From 3.8.0 the macOS package is signed with an Apple Developer ID certificate and notarized. The Windows installer is not yet signed with an Authenticode certificate, so SmartScreen may show a warning on first open. Ed25519 signatures verify release integrity and update manifests.

## Calabi repositories

<!-- &nbsp; prevents GitHub from wrapping short column values across lines. -->
| Repository | What&nbsp;it&nbsp;provides |
|---|---|
| **[calabi](https://github.com/calabinet/calabi)** | Core CLI/daemon (`calabi`), edge node (`calabi-edge`), coordinator (`calabi-coord`), self-hosted administration (`calabi-manager`), and local web console |
| **[calabi-desktop](https://github.com/calabinet/calabi-desktop)** | Native Windows and macOS desktop app (this repository) |
| **[calabi-android](https://github.com/calabinet/calabi-android)** | Native Android app (mesh, file transfers, mobile RDP) |
| **[calabi-openwrt](https://github.com/calabinet/calabi-openwrt)** | OpenWrt packages and LuCI web interface (mesh, subnet routing, local services) |

## Build

Install Python 3.12+, Git, Go 1.25+, Node.js 20+, Rust with the Tauri 2 CLI (`cargo install tauri-cli --version "^2"`), and platform build tools:

- **Windows**: PowerShell 7, MSVC build tools, and WebView2. Production RDP builds additionally need Python 3.14 (for `tar.zst`), MinGW-w64 UCRT GCC, CMake, Ninja, and `curl` on `PATH` (see `tools/rdp-p0/build-windows-helper.py`).
- **macOS**: Xcode Command Line Tools, CMake, `pkg-config`, and Python 3 on `PATH`. The pinned FreeRDP/OpenSSL sources are built by `tools/rdp-p0/build-macos-sdk.sh`; no separate Homebrew installation is required.

First prepare a build directory that fetches the pinned core commit from `calabinet/calabi`:

```sh
python scripts/products/product.py prepare desktop --destination ../calabi-desktop-build
cd ../calabi-desktop-build
```

### Windows (PowerShell 7)

```powershell
pwsh -NoProfile -File scripts/build-desktop.ps1
```

### macOS (universal)

Install both Rust targets. For offline RDP source builds, place the verified `openssl-3.6.5.tar.gz` and `freerdp-3.33.0.tar.xz` archives in your download directory (unset `CALABI_RDP_OFFLINE` to allow downloading missing archives). Replace `EDGE_CA` with your deployment's **public** CA certificate for a production build:

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
export EDGE_CA="/absolute/path/to/deployment-public-ca.crt"
export CALABI_RDP_DOWNLOAD_DIR="$HOME/Downloads"
export CALABI_RDP_OFFLINE=1
bash scripts/build-desktop.sh --target universal-apple-darwin
bash scripts/package-macos-pkg.sh --daemon bin/calabi
```

Builds without `-EdgeCa` (Windows) or `EDGE_CA` (macOS) produce development builds. Keep signing keys and passwords outside the source tree.

For maintainer release staging, provenance signing/verification, and prepared source archives, see **[RELEASING.md](RELEASING.md)**.

## Contributing

Issues and patches for the desktop shell, installers, and native remote workspaces are welcome here; core daemon, edge, coordinator, and `calabi-manager` changes belong in [calabinet/calabi](https://github.com/calabinet/calabi).

Every commit requires a **DCO** sign-off ([DCO](DCO)):

```bash
git commit -s -m "your message"
```

Report security vulnerabilities privately using the [Calabi security policy](https://github.com/calabinet/calabi/blob/main/SECURITY.md).

## Acknowledgments

Calabi Desktop is built on top of many open-source projects, including:

- **[Tauri](https://v2.tauri.app/)** — cross-platform desktop application shell, system tray, and native windows
- **[FreeRDP](https://www.freerdp.com/)** & **[OpenSSL](https://www.openssl.org/)** — native Windows RDP client support and TLS cryptography
- **[Tokio](https://tokio.rs/)**, **[portable-pty](https://github.com/wezterm/wezterm/tree/main/pty)**, and **[openssh-sftp-client](https://github.com/openssh-rust/openssh-sftp-client)** — async runtime, native SSH terminal, and SFTP file management
- **[Calabi](https://github.com/calabinet/calabi#acknowledgments)** — shared data plane built on WireGuard, Wintun, yamux, gRPC, React, Ant Design, and xterm.js

## License

Open source under Apache-2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE). Bundled RDP and SSH dependencies carry their own notices and pinned build recipes under the source directories — preserve these notices in redistributions.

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

<p align="center"><b>Windows 与 macOS 原生 Calabi 桌面客户端</b></p>

<p align="center">
  <a href="README.md">English</a> | 中文
</p>

---

Calabi Desktop 为 Calabi 守护进程和本地 Web 控制台提供原生桌面窗口与系统托盘，并内置经过验证的核心守护进程、原生远程桌面（RDP）与 SSH/SFTP 工作区，以及组网文件传送组件。同时支持自建 Calabi 服务器与 [calabi.net](https://calabi.net)。

<p align="center">
  <img src="apps/client-desktop/docs/images/self-hosted-mesh-dark.png" width="760" alt="Calabi Desktop 深色主题自建组网界面（含远程访问入口）">
  <br>
  <sub>深色主题下的自建组网界面，图中使用示例设备名称与地址。</sub>
</p>

## 包含能力

- **系统服务与托盘**——将 `calabi` 守护进程安装为 Windows 服务或 macOS LaunchDaemon，关闭桌面窗口后端点与 WireGuard 组网仍持续运行。
- **端点与私有组网**——在内置控制台中创建和调试面向开发联调的 HTTP/TCP/UDP 端点，并将自己的多台设备连入私有 WireGuard 组网。
- **原生 Windows RDP 与 Linux SSH/SFTP**——从组网设备的「更多」菜单直接发起远程登录或 SSH 终端（内置 SFTP 文件管理）。自建组网与 calabi.net 均支持（自建 RDP 需设备已入网审批、访问规则放行并具备有效凭据）。
- **远程控制自己的电脑** — 查看并控制自己的 Mac（macOS 12.3 及以上），或用高帧率连接控制自己的 Windows 电脑，对方电脑前无需有人。两项默认关闭，需在被控电脑上开启。
- **组网文件传送**——通过「组网 → 文件传送」在设备间传文件，在允许的 RDP 会话中也支持双向复制文件。
- **独立版本与核心锁定**——桌面版本记录在 `apps/client-desktop/VERSION`，共享 Go 核心通过 `apps/client-desktop/core-source.json` 锁定到 [calabinet/calabi](https://github.com/calabinet/calabi) 的完整公开提交。

应用目录结构、系统服务挂载机制及本地开发模式（`cargo tauri dev`）见 [apps/client-desktop/README.md](apps/client-desktop/README.md)。

## 下载安装

前往 **[GitHub Releases](https://github.com/calabinet/calabi-desktop/releases/latest)** 或 `download.calabi.net/desktop` 获取 Windows x64 安装包（`.exe`）与 macOS 通用安装包（`.pkg`），每次发布均附 `SHA256SUMS` 与签名构建清单（`build-manifest.json` 与 `.sig`）。

> [!NOTE]
> 安装包目前尚未进行 Windows Authenticode 或 Apple Developer ID 代码签名，首次打开时 Windows SmartScreen 或 macOS Gatekeeper 可能会弹出提示。发布的 Ed25519 签名用于校验构建产物和更新清单完整性。

## Calabi 仓库导航

<!-- &#8288; 防止 GitHub 渲染表格时把短列折成一字一行。 -->
| 仓&#8288;库 | 提&#8288;供&#8288;内&#8288;容 |
|---|---|
| **[calabi](https://github.com/calabinet/calabi)** | 核心 CLI/守护进程（`calabi`）、边缘节点（`calabi-edge`）、协调器（`calabi-coord`）、自建管理台（`calabi-manager`）与本地 Web 控制台 |
| **[calabi-desktop](https://github.com/calabinet/calabi-desktop)** | Windows 与 macOS 原生桌面客户端（本仓） |
| **[calabi-android](https://github.com/calabinet/calabi-android)** | Android 原生客户端（组网、文件传送、移动端 RDP 远程桌面） |
| **[calabi-openwrt](https://github.com/calabinet/calabi-openwrt)** | OpenWrt 软件包与 LuCI 管理界面（组网、子网路由、本地服务接入） |

## 从源码编译

准备 Python 3.12+、Git、Go 1.25+、Node.js 20+、Rust 与 Tauri 2 CLI（`cargo install tauri-cli --version "^2"`），以及对应平台的原生编译工具：

- **Windows**：PowerShell 7、MSVC 构建工具与 WebView2。正式 RDP 构建另需 `PATH` 中包含 Python 3.14（支持 `tar.zst`）、MinGW-w64 UCRT GCC、CMake、Ninja 和 `curl`（见 `tools/rdp-p0/build-windows-helper.py`）。
- **macOS**：Xcode Command Line Tools、CMake、`pkg-config` 与 Python 3。锁定版本的 FreeRDP/OpenSSL 由 `tools/rdp-p0/build-macos-sdk.sh` 直接从源码编译，无需另装 Homebrew 版本。

先准备组合构建目录（会自动拉取 `calabinet/calabi` 锁定的核心提交）：

```sh
python scripts/products/product.py prepare desktop --destination ../calabi-desktop-build
cd ../calabi-desktop-build
```

### Windows（PowerShell 7）

```powershell
pwsh -NoProfile -File scripts/build-desktop.ps1
```

### macOS（通用二进制）

安装双架构 Rust target。离线编译 RDP 依赖时，将校验通过的 `openssl-3.6.5.tar.gz` 与 `freerdp-3.33.0.tar.xz` 放入本地下载目录（如需允许自动下载缺失源码包，取消设置 `CALABI_RDP_OFFLINE`）。正式构建时将 `EDGE_CA` 替换为目标部署的**公开** CA 证书路径：

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
export EDGE_CA="/absolute/path/to/deployment-public-ca.crt"
export CALABI_RDP_DOWNLOAD_DIR="$HOME/Downloads"
export CALABI_RDP_OFFLINE=1
bash scripts/build-desktop.sh --target universal-apple-darwin
bash scripts/package-macos-pkg.sh --daemon bin/calabi
```

未传入 `-EdgeCa`（Windows）或 `EDGE_CA`（macOS）时编译的是开发构建。签名私钥与口令请始终保存在源码树之外。

面向维护者的发版归集、来源签名校验及源码归档流程，见 **[RELEASING.md](RELEASING.md)**。

## 参与贡献

欢迎向本仓提交桌面壳、安装包和原生远程工作区相关的 issue 与补丁；核心守护进程、边缘节点、协调器和 `calabi-manager` 改动请提交至 [calabinet/calabi](https://github.com/calabinet/calabi)。

每次提交均需携带 **DCO** 签名（见 [DCO](DCO)）：

```bash
git commit -s -m "your message"
```

安全漏洞请按 [Calabi 安全策略](https://github.com/calabinet/calabi/blob/main/SECURITY.md) 通过私下渠道报告，请勿公开提 issue。

## 致谢

Calabi Desktop 的实现离不开众多优秀开源项目的支持，在此向以下项目及社区致谢：

- **[Tauri](https://v2.tauri.app/)** —— 跨平台桌面应用外壳、系统托盘与原生窗口
- **[FreeRDP](https://www.freerdp.com/)** 与 **[OpenSSL](https://www.openssl.org/)** —— 原生 Windows RDP 远程桌面支持与 TLS 加密层
- **[Tokio](https://tokio.rs/)**、**[portable-pty](https://github.com/wezterm/wezterm/tree/main/pty)** 与 **[openssh-sftp-client](https://github.com/openssh-rust/openssh-sftp-client)** —— 异步运行时、原生 SSH 终端与 SFTP 文件管理
- **[Calabi](https://github.com/calabinet/calabi/blob/main/README.zh-CN.md#致谢)** —— 基于 WireGuard、Wintun、yamux、gRPC、React、Ant Design 与 xterm.js 构建的共享数据面

## 许可证

按 Apache-2.0 开源，详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。内置 RDP 与 SSH 依赖在对应源码目录附有各自的许可证与锁定构建配方，再分发时请保留相关声明。

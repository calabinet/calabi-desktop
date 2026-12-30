# Calabi Virtual Display Driver (UMDF 2.0 + IddCx 1.4)

On-demand indirect display driver for Calabi native Windows remote control:

- **Zero ghost monitors**: stays unplugged (`plugged=0`) until `calabi-win-remote-host.exe` or `calabi-vdd-ctl.exe` sends `IOCTL_CALABI_VDD_PLUG_IN`.
- **Headless & portrait support**: accepts arbitrary even resolutions (`320..4096`, `<= 32M` pixels), including mobile portrait modes (e.g. `540x1170@60Hz`).
- **Privileged control**: mutating IOCTLs (`PLUG_IN` / `UNPLUG`) verify caller impersonation token membership in `LocalSystem` or `Administrators`.
- **Level-1 privacy (`idd_off`)**: `calabi-win-remote-host.exe` uses `SetDisplayConfig` to isolate output to the virtual monitor, cutting physical monitor signal completely and restoring the saved topology after workstation lock confirmation.

## Local Development & Test-Signing Workflow

Prerequisites: Visual Studio 2022 C++ x64 tools + Windows SDK `10.0.26100+` + Windows Driver Kit (WDK).

1. **Build, catalog, and test-sign**:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File tools\win-virtual-display\scripts\build-and-sign.ps1
   ```
2. **Enable Windows test-signing mode once** (requires Secure Boot disabled + one reboot):
   ```powershell
   bcdedit /set testsigning on
   shutdown /r /t 0
   ```
3. **Install & verify**:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File tools\win-virtual-display\scripts\install-test-driver.ps1
   tools\win-virtual-display\build\calabi-vdd-ctl.exe plug 1920 1080 60
   tools\win-virtual-display\build\calabi-vdd-ctl.exe status
   tools\win-virtual-display\build\calabi-vdd-ctl.exe unplug
   ```
4. **Clean uninstall**:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File tools\win-virtual-display\scripts\uninstall-test-driver.ps1
   ```

## Production Distribution

For production machines with Secure Boot enabled, submit the built driver package (`.inf` + `CalabiVirtualDisplay.dll`) as a `.cab` signed with an organization EV Code Signing Certificate to **Microsoft Partner Center Hardware Program (Attestation Signing)**, then ship the Microsoft-signed `.cat`/`.dll`/`.inf` in the Windows installer.

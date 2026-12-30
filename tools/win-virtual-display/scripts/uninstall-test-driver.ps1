#Requires -Version 5.1
<#
.SYNOPSIS
  Unplugs any active virtual monitor, removes Root\CalabiVirtualDisplay device nodes,
  and deletes the OEM driver package from the Windows driver store.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$probeExe = Join-Path $root "build\calabi-vdd-ctl.exe"

if (-not (Test-Path -LiteralPath $probeExe)) { throw "Rebuild the driver helper first." }
& $probeExe uninstall
if ($LASTEXITCODE -ne 0) { throw "Driver removal failed (exit $LASTEXITCODE)." }
Write-Host "==> Uninstall complete."

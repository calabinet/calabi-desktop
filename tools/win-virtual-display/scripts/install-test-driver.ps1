#Requires -Version 5.1
<#
.SYNOPSIS
  Installs the local test-signed CalabiVirtualDisplay driver on a test-signing machine.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$pkgDir = Join-Path $root "build\package"
$probeExe = Join-Path $root "build\calabi-vdd-ctl.exe"
$infPath = Join-Path $pkgDir "CalabiVirtualDisplay.inf"
$cerPath = Join-Path $pkgDir "CalabiLocalTest.cer"

if (-not (Test-Path $infPath) -or -not (Test-Path $probeExe) -or -not (Test-Path $cerPath)) {
    throw "Driver package not built yet. Run scripts\build-and-sign.ps1 first."
}

# Check testsigning status
$bcd = (bcdedit /enum "{current}" 2>&1) -join "`n"
if ($bcd -notmatch '(?mi)testsigning\s+Yes') {
    Write-Warning "Windows testsigning mode is NOT enabled yet!"
    Write-Host "Please run as Administrator and reboot once:"
    Write-Host "  bcdedit /set testsigning on"
    Write-Host "  shutdown /r /t 0"
    exit 2
}

# Trust local test certificate in LocalMachine\Root and LocalMachine\TrustedPublisher
$certObj = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2($cerPath)
foreach ($storeName in @("Root", "TrustedPublisher")) {
    $existing = Get-ChildItem "Cert:\LocalMachine\$storeName" | Where-Object { $_.Thumbprint -eq $certObj.Thumbprint }
    if (-not $existing) {
        Write-Host "==> Importing test certificate into LocalMachine\$storeName ..."
        Import-Certificate -FilePath $cerPath -CertStoreLocation "Cert:\LocalMachine\$storeName" | Out-Null
    }
}

Write-Host "==> Installing CalabiVirtualDisplay driver ..."
& $probeExe install $infPath
if ($LASTEXITCODE -eq 3010) { Write-Warning "Restart Windows to finish installation."; exit 3010 }
if ($LASTEXITCODE -ne 0) {
    throw "calabi-vdd-ctl install failed (exit $LASTEXITCODE)"
}

Start-Sleep -Seconds 1
Write-Host "==> Querying driver status ..."
& $probeExe status
if ($LASTEXITCODE -ne 0) {
    throw "calabi-vdd-ctl status failed (exit $LASTEXITCODE)"
}

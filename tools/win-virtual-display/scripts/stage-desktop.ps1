# Invoked only inside build-desktop.ps1's isolated build tree.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$TauriRoot,
    [string]$Package,
    [switch]$TestDriver
)
$ErrorActionPreference = 'Stop'
if ([bool]$Package -eq [bool]$TestDriver) { throw 'Select exactly one IDD package source.' }
$build = Join-Path (Split-Path -Parent $PSScriptRoot) 'build'
if (Test-Path -LiteralPath $build) { throw "Expected a clean private IDD build tree: $build" }
# Keep the caller's PowerShell host (Windows PowerShell 5.1 or PowerShell 7).
& (Join-Path $PSScriptRoot 'build-and-sign.ps1') -SkipSign:(-not $TestDriver)
if ($LASTEXITCODE -ne 0) { throw "IDD helper/driver build failed ($LASTEXITCODE)" }
if ($TestDriver) {
    $Package = Join-Path $build 'package'
    Write-Warning 'Lab-only installer. New machine trust requires explicit user consent.'
}

# Production includes only the helper and signed driver package.
$stage = Join-Path $TauriRoot 'binaries\vdd'
New-Item -ItemType Directory -Path $stage -ErrorAction Stop | Out-Null
$ctl = Join-Path $stage 'calabi-vdd-ctl.exe'
Copy-Item -LiteralPath (Join-Path $build 'calabi-vdd-ctl.exe') -Destination $ctl
foreach ($ext in 'inf','dll','cat') {
    $file = "CalabiVirtualDisplay.$ext"
    Copy-Item -LiteralPath (Join-Path $Package $file) -Destination (Join-Path $stage $file)
}
$inf = Join-Path $stage 'CalabiVirtualDisplay.inf'
$cat = Join-Path $stage 'CalabiVirtualDisplay.cat'
& $ctl check-inf $inf
if ($LASTEXITCODE -ne 0) { throw 'Wrong display driver identity.' }
$version = [regex]::Match((Get-Content -LiteralPath $inf -Raw), '(?im)^\s*DriverVer\s*=\s*[^,]+,\s*(\d+\.\d+\.\d+\.\d+)\s*$')
if (!$version.Success -or [version]$version.Groups[1].Value -lt [version]'1.0.0.1') {
    throw 'IDD version 1.0.0.1 or newer is required for in-place resizing.'
}
$signature = Get-AuthenticodeSignature -LiteralPath $cat
if ($signature.Status -ne 'Valid') { throw "Untrusted driver catalog: $($signature.Status)" }
if (!$TestDriver -and $signature.SignerCertificate.Subject -notmatch '(?:^|,\s*)O=Microsoft Corporation(?:,|$)') {
    throw 'Production IDD requires a Microsoft-signed catalog.'
}
$tool = Get-ChildItem -Path "$([Environment]::GetFolderPath('ProgramFilesX86'))\Windows Kits\10\bin\*\x64\signtool.exe" |
    Sort-Object FullName -Descending | Select-Object -First 1
if (!$tool) { throw 'Missing Windows SDK x64 signtool.exe.' }
$policy = if ($TestDriver) { '/pa' } else { '/kp' }
foreach ($member in $inf,(Join-Path $stage 'CalabiVirtualDisplay.dll')) {
    & $tool.FullName verify $policy /c $cat $member
    if ($LASTEXITCODE -ne 0) { throw "Driver catalog verification failed: $member" }
}
$hooks = Join-Path $TauriRoot 'nsis-hooks.nsh'
$define = '!define CALABI_VDD_DIR "${__FILEDIR__}\binaries\vdd"'
if ($TestDriver) {
    $cer = Join-Path $Package 'CalabiLocalTest.cer'
    $public = [Security.Cryptography.X509Certificates.X509Certificate2]::new($cer)
    if ($public.HasPrivateKey -or $public.Subject -ne 'CN=Calabi Local Test Driver' -or
        $public.Issuer -ne $public.Subject -or $public.Thumbprint -ne $signature.SignerCertificate.Thumbprint) {
        throw 'The public test certificate must match the test catalog signer.'
    }
    $publicFile = Join-Path $stage 'CalabiLocalTest.cer'
    [IO.File]::WriteAllBytes($publicFile, $public.RawData)
    $hash = (Get-FileHash -LiteralPath $publicFile -Algorithm SHA256).Hash
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'test-driver-setup.ps1') -Destination $stage
    $define += [Environment]::NewLine + "!define CALABI_TEST_VDD_SHA256 $hash"
}
[IO.File]::WriteAllText($hooks, $define + [Environment]::NewLine + [IO.File]::ReadAllText($hooks), [Text.UTF8Encoding]::new($false))
Write-Host "Verified IDD $($version.Groups[1].Value) for NSIS: $($signature.SignerCertificate.Subject)"

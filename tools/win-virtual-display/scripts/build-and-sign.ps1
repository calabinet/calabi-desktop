#Requires -Version 5.1
<#
.SYNOPSIS
  Compiles CalabiVirtualDisplay.dll (UMDF 2.0 + IddCx 1.4), calabi-vdd-ctl.exe,
  generates CalabiVirtualDisplay.cat via inf2cat, and signs with a local test certificate.
#>
[CmdletBinding()]
param(
    [string]$CertSubject = "CN=Calabi Local Test Driver",
    [switch]$SkipSign
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$buildDir = Join-Path $root "build"
$pkgDir = Join-Path $buildDir "package"
New-Item -ItemType Directory -Force -Path $buildDir, $pkgDir | Out-Null

# 1. Locate Windows Kits 10 + WDK (IddCx.h + wdf.h + inf2cat.exe + signtool.exe)
$kitsRoot = "C:\Program Files (x86)\Windows Kits\10"
if (-not (Test-Path $kitsRoot)) {
    throw "Windows Kits 10 not found at $kitsRoot"
}

$iddHeader = Get-ChildItem "$kitsRoot\Include" -Recurse -Filter "IddCx.h" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1
if (-not $iddHeader) {
    throw "IddCx.h not found under $kitsRoot\Include. Please install Windows Driver Kit (WDK)."
}

# Expected layout: ...\Include\<wdkVer>\um\iddcx\1.4\IddCx.h
$iddIncDir = $iddHeader.DirectoryName
$wdkVer = $null
if ($iddIncDir -match '\\Include\\(10\.0\.\d+\.\d+)\\') {
    $wdkVer = $Matches[1]
}
$sdkVer = (Get-ChildItem "$kitsRoot\Include" -Directory |
    Where-Object { $_.Name -match '^10\.0\.\d+\.\d+$' -and (Test-Path (Join-Path $_.FullName "um\Windows.h")) } |
    Sort-Object Name -Descending | Select-Object -First 1).Name
if (-not $sdkVer) {
    throw "No 10.0.* SDK version directory with Windows.h found under $kitsRoot\Include"
}
if (-not $wdkVer) { $wdkVer = $sdkVer }

# Prefer UMDF 2.31 (built into Win10 2004+, Windows Server 2022, and Win11; required by IddCx 1.4)
$wdf231 = Join-Path $kitsRoot "Include\wdf\umdf\2.31"
if (Test-Path (Join-Path $wdf231 "wdf.h")) {
    $wdfInc = Get-Item $wdf231
} else {
    $wdfInc = Get-ChildItem "$kitsRoot\Include\wdf\umdf" -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path (Join-Path $_.FullName "wdf.h") } |
        Sort-Object Name -Descending | Select-Object -First 1
}
if (-not $wdfInc) {
    throw "UMDF wdf.h not found under $kitsRoot\Include\wdf\umdf"
}
$wdfVer = $wdfInc.Name

$iddLib = Get-ChildItem "$kitsRoot\Lib" -Recurse -Filter "IddCxStub.lib" -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\' } |
    Sort-Object FullName -Descending | Select-Object -First 1
$wdfLib = Get-ChildItem "$kitsRoot\Lib\wdf\umdf\x64\$wdfVer" -Filter "WdfDriverStubUm.lib" -ErrorAction SilentlyContinue |
    Select-Object -First 1
if (-not $iddLib -or -not $wdfLib) {
    throw "Missing x64 IddCxStub.lib or WdfDriverStubUm.lib under $kitsRoot\Lib"
}

# Match IddCx version from header path (e.g. ...\iddcx\1.4 -> major=1, minor=4)
$iddMajor = 1
$iddMinor = 4
if ($iddIncDir -match 'iddcx\\(\d+)\.(\d+)$') {
    $iddMajor = [int]$Matches[1]
    $iddMinor = [int]$Matches[2]
}
# Prefer 1.4 if present for Win10 1903+ / Server 2022 compatibility
$idd14Dir = Join-Path $kitsRoot "Include\$wdkVer\um\iddcx\1.4"
$idd14Lib = Join-Path $kitsRoot "Lib\$wdkVer\um\x64\iddcx\1.4\IddCxStub.lib"
if ((Test-Path (Join-Path $idd14Dir "IddCx.h")) -and (Test-Path $idd14Lib)) {
    $iddIncDir = $idd14Dir
    $iddLib = Get-Item $idd14Lib
    $iddMajor = 1
    $iddMinor = 4
}

$signtoolItem = Get-ChildItem "$kitsRoot\bin" -Recurse -Filter "signtool.exe" -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\' } |
    Sort-Object FullName -Descending | Select-Object -First 1
$inf2cat = Get-ChildItem "$kitsRoot\bin" -Recurse -Filter "inf2cat.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1
if (-not $signtoolItem) { throw "x64 signtool.exe not found under $kitsRoot\bin" }
if (-not $inf2cat) { throw "inf2cat.exe not found under $kitsRoot\bin" }
$signtool = $signtoolItem.FullName

# 2. Locate VS2022 vcvars64.bat
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vsPath) {
    throw "Visual Studio with C++ x64 build tools not found"
}
$vcvars = Join-Path $vsPath "VC\Auxiliary\Build\vcvars64.bat"
if (-not (Test-Path $vcvars)) {
    throw "vcvars64.bat not found at $vcvars"
}

$wdfParts = $wdfVer.Split('.')
$wdfMajor = $wdfParts[0]
$wdfMinor = $wdfParts[1]

Write-Host "==> SDK=$sdkVer UMDF=$wdfVer IddCx=$iddMajor.$iddMinor"
Write-Host "    IddCx include : $iddIncDir"
Write-Host "    IddCx lib     : $($iddLib.FullName)"
Write-Host "    WDF include   : $($wdfInc.FullName)"
Write-Host "    WDF lib       : $($wdfLib.FullName)"

# 3. Compile CalabiVirtualDisplay.dll & calabi-vdd-ctl.exe in a single MSVC x64 subshell
$driverSrc = Join-Path $root "driver\Driver.cpp"
$driverDll = Join-Path $pkgDir "CalabiVirtualDisplay.dll"
$driverObj = Join-Path $buildDir "Driver.obj"
$probeSrc = Join-Path $root "probe\calabi_vdd_ctl.cpp"
$probeExe = Join-Path $buildDir "calabi-vdd-ctl.exe"
$probeObj = Join-Path $buildDir "calabi_vdd_ctl.obj"

$incFlags = @(
    "/I`"$($wdfInc.FullName)`"",
    "/I`"$iddIncDir`"",
    "/I`"$kitsRoot\Include\$sdkVer\um`"",
    "/I`"$kitsRoot\Include\$sdkVer\shared`"",
    "/I`"$kitsRoot\Include\$sdkVer\ucrt`""
) -join " "

$defFlags = "/D_AMD64_ /DAMD64 /DUMDF_VERSION_MAJOR=$wdfMajor /DUMDF_VERSION_MINOR=$wdfMinor /DIDDCX_VERSION_MAJOR=$iddMajor /DIDDCX_VERSION_MINOR=$iddMinor /D_WIN32_WINNT=0x0A00 /DNTDDI_VERSION=0x0A000007"

$batPath = Join-Path $buildDir "build-cmd.bat"
$batContent = @"
@echo off
call "$vcvars" >nul
if errorlevel 1 exit /b 1
echo ==^> Compiling CalabiVirtualDisplay.dll ...
cl.exe /nologo /W3 /O2 /EHsc /MT /std:c++17 $defFlags $incFlags /c "$driverSrc" /Fo"$driverObj"
if errorlevel 1 exit /b 1
link.exe /nologo /DLL /MACHINE:X64 /SUBSYSTEM:WINDOWS /OUT:"$driverDll" "$driverObj" "$($wdfLib.FullName)" "$($iddLib.FullName)" d3d11.lib dxgi.lib ole32.lib ntdll.lib kernel32.lib user32.lib advapi32.lib onecoreuap.lib
if errorlevel 1 exit /b 1
echo ==^> Compiling calabi-vdd-ctl.exe ...
cl.exe /nologo /W3 /O2 /EHsc /MT /std:c++17 /c "$probeSrc" /Fo"$probeObj"
if errorlevel 1 exit /b 1
link.exe /nologo /MACHINE:X64 /SUBSYSTEM:CONSOLE /OUT:"$probeExe" "$probeObj" setupapi.lib newdev.lib cfgmgr32.lib user32.lib advapi32.lib
if errorlevel 1 exit /b 1
"@
Set-Content -Path $batPath -Value $batContent -Encoding ASCII
cmd.exe /c "`"$batPath`""
if ($LASTEXITCODE -ne 0) {
    throw "MSVC build failed (exit $LASTEXITCODE)"
}

# 4. Stage INF (with matched UmdfLibraryVersion & UmdfExtensions) and generate .cat via inf2cat
$infSrc = Join-Path $root "driver\CalabiVirtualDisplay.inf"
$infDst = Join-Path $pkgDir "CalabiVirtualDisplay.inf"
$infText = Get-Content -Raw -Path $infSrc
$infText = $infText -replace 'UmdfLibraryVersion=.*', "UmdfLibraryVersion=$wdfVer.0"
# Windows always registers the IddCx class extension service as "IddCx0102" (even for IddCx 1.4+).
$infText = $infText -replace 'UmdfExtensions=.*', "UmdfExtensions=IddCx0102"
$today = (Get-Date).ToString("MM/dd/yyyy")
$infText = $infText -replace 'DriverVer=.*', "DriverVer=$today,1.0.0.6"
Set-Content -Path $infDst -Value $infText -Encoding ASCII

Write-Host "==> Generating CalabiVirtualDisplay.cat via inf2cat ..."
& $inf2cat.FullName "/driver:$pkgDir" "/os:10_X64,Server10_X64"
if ($LASTEXITCODE -ne 0) {
    throw "inf2cat failed (exit $LASTEXITCODE)"
}

if ($SkipSign) {
    Write-Host "==> Build complete (SkipSign=true). Package: $pkgDir"
    exit 0
}

# 5. Create or reuse local test code-signing certificate & sign DLL + CAT
$cert = Get-ChildItem Cert:\LocalMachine\My |
    Where-Object { $_.Subject -eq $CertSubject -and $_.HasPrivateKey -and $_.NotAfter -gt (Get-Date).AddDays(7) } |
    Sort-Object NotAfter -Descending | Select-Object -First 1

if (-not $cert) {
    Write-Host "==> Creating local self-signed test certificate: $CertSubject"
    $cert = New-SelfSignedCertificate `
        -Type CodeSigningCert `
        -Subject $CertSubject `
        -CertStoreLocation "Cert:\LocalMachine\My" `
        -KeyAlgorithm RSA `
        -KeyLength 2048 `
        -HashAlgorithm SHA256 `
        -NotAfter (Get-Date).AddYears(3)
}

$cerPath = Join-Path $pkgDir "CalabiLocalTest.cer"
Export-Certificate -Cert $cert -FilePath $cerPath -Force | Out-Null

$catPath = Join-Path $pkgDir "CalabiVirtualDisplay.cat"
Write-Host "==> Signing CalabiVirtualDisplay.dll and CalabiVirtualDisplay.cat (Thumbprint=$($cert.Thumbprint)) ..."
& $signtool sign /v /sm /s My /sha1 $cert.Thumbprint /fd SHA256 $driverDll $catPath
if ($LASTEXITCODE -ne 0) {
    throw "signtool failed (exit $LASTEXITCODE). Run from elevated PowerShell with access to the LocalMachine test signing key."
}

Write-Host ""
Write-Host "==> SUCCESS! Signed driver package ready at: $pkgDir"
Write-Host "    CLI probe: $probeExe"
Write-Host "    Test cert: $cerPath (Thumbprint: $($cert.Thumbprint))"

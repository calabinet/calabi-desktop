# Windows PowerShell 5.1. Only embedded in explicitly requested lab installers.
[CmdletBinding()]
param(
    [ValidateSet('Try','Approved','Remove')][string]$Action,
    [ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$Fingerprint
)
$ErrorActionPreference = 'Stop'
$statePath = 'SOFTWARE\Calabi\VirtualDisplayTest'
$ctl = Join-Path $PSScriptRoot 'calabi-vdd-ctl.exe'

function Get-CertificateHash($Certificate) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash($Certificate.RawData)).Replace('-', '') }
    finally { $sha.Dispose() }
}

function Read-TestCertificate {
    $file = Join-Path $PSScriptRoot 'CalabiLocalTest.cer'
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $Fingerprint) {
        throw 'Test certificate fingerprint mismatch'
    }
    $cert = [Security.Cryptography.X509Certificates.X509Certificate2]::new($file)
    if ($cert.HasPrivateKey -or $cert.Subject -ne 'CN=Calabi Local Test Driver' -or
        $cert.Issuer -ne $cert.Subject -or (Get-CertificateHash $cert) -ne $Fingerprint -or
        $cert.NotBefore -gt (Get-Date) -or $cert.NotAfter -le (Get-Date)) {
        throw 'Invalid or expired Calabi test certificate'
    }
    return $cert
}

function Get-MachineStore([string]$Name, [bool]$Write) {
    $store = [Security.Cryptography.X509Certificates.X509Store]::new($Name, 'LocalMachine')
    $flags = [Security.Cryptography.X509Certificates.OpenFlags]::OpenExistingOnly
    if ($Write) { $flags = $flags -bor [Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite }
    $store.Open($flags)
    return $store
}

function Find-ExactCertificate($Store, [string]$Hash) {
    foreach ($item in $Store.Certificates) {
        if ((Get-CertificateHash $item) -eq $Hash) { return $item }
    }
}

function Test-Trusted([string]$Name, [string]$Hash) {
    $store = Get-MachineStore $Name $false
    try { return $null -ne (Find-ExactCertificate $store $Hash) }
    finally { $store.Close() }
}

function Add-TestTrust($State, [string]$Name, $Certificate) {
    $hash = Get-CertificateHash $Certificate
    $store = Get-MachineStore $Name $true
    try {
        if (Find-ExactCertificate $store $hash) { return }
        $value = "$Name-$hash"
        $store.Add($Certificate)
        try {
            $State.SetValue($value, 1, [Microsoft.Win32.RegistryValueKind]::DWord)
            $State.Flush()
        } catch {
            $store.Remove($Certificate)
            throw
        }
        return $value
    } finally { $store.Close() }
}

function Remove-TestTrust($State, [string]$Value) {
    if ($Value -notmatch '^(Root|TrustedPublisher)-([A-Fa-f0-9]{64})$' -or $State.GetValue($Value) -ne 1) { return }
    $name = $Matches[1]
    $hash = $Matches[2]
    $store = Get-MachineStore $name $true
    try {
        $cert = Find-ExactCertificate $store $hash
        if ($cert) {
            if ($cert.Subject -ne 'CN=Calabi Local Test Driver' -or $cert.Issuer -ne $cert.Subject) {
                throw 'Refusing to remove a non-Calabi certificate'
            }
            $store.Remove($cert)
        }
        $State.DeleteValue($Value, $false)
    } finally { $store.Close() }
}

function Get-TestEnvironment {
    $os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    $secure = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\SecureBoot\State' -ErrorAction SilentlyContinue).UEFISecureBootEnabled
    $hvci = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity' -ErrorAction SilentlyContinue).Enabled
    $boot = 'unknown'
    try {
        $config = & "$env:WINDIR\System32\bcdedit.exe" /enum '{current}' 2>$null
        if ($LASTEXITCODE -eq 0 -and ($config -join [Environment]::NewLine) -match '(?im)^\s*testsigning\s+(\S+)') {
            $boot = $Matches[1]
        }
    } catch {}
    Write-Host "Windows build=$($os.CurrentBuildNumber) SecureBoot=$secure HVCI=$hvci TestSigning=$boot"
    if (![Environment]::Is64BitOperatingSystem -or [int]$os.CurrentBuildNumber -lt 19041) {
        throw 'Requires Windows 10 2004 or newer on x64'
    }
}

function Invoke-DriverTool([string]$Operation) {
    $arguments = @($Operation)
    if ($Operation -eq 'install') { $arguments += (Join-Path $PSScriptRoot 'CalabiVirtualDisplay.inf') }
    & $ctl @arguments | ForEach-Object { Write-Host $_ }
    return $LASTEXITCODE
}

function Install-TestDisplay($State, [bool]$Approved) {
    Get-TestEnvironment
    $cert = Read-TestCertificate
    $missing = @('Root','TrustedPublisher' | Where-Object { !(Test-Trusted $_ $Fingerprint) })
    if ($missing.Count -and !$Approved) { return 10 }
    $added = @()
    try {
        foreach ($name in $missing) {
            $value = Add-TestTrust $State $name $cert
            if ($value) { $added += $value }
        }
        $signature = Get-AuthenticodeSignature -LiteralPath (Join-Path $PSScriptRoot 'CalabiVirtualDisplay.cat')
        if ($signature.Status -ne 'Valid' -or (Get-CertificateHash $signature.SignerCertificate) -ne $Fingerprint) {
            throw 'Driver catalog signature mismatch'
        }
        $result = Invoke-DriverTool 'install'
        if ($result -in 0,3010,11) {
            # 11 means that Windows still owns a newly staged node or package.
            $State.SetValue('Installed', 1, [Microsoft.Win32.RegistryValueKind]::DWord)
        }
        if ($result -notin 0,3010) { throw "Driver installation failed ($result)" }
        return $result
    } catch {
        foreach ($value in $added) {
            try { Remove-TestTrust $State $value }
            catch { Write-Host "Trust rollback pending: $_" }
        }
        throw
    }
}

function Uninstall-TestDisplay($State) {
    if ($State.GetValue('Installed') -eq 1) {
        if ((Invoke-DriverTool 'uninstall') -ne 0) { throw 'Driver removal failed. Retaining ownership for retry.' }
        $State.DeleteValue('Installed', $false)
    }
    foreach ($key in $State.GetValueNames()) { Remove-TestTrust $State $key }
}

if ($MyInvocation.InvocationName -eq '.') { return }
try {
    if (!$Action -or !$Fingerprint) { throw 'Missing installer parameters' }
    $machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
    $state = $machine.CreateSubKey($statePath)
    try {
        if ($Action -eq 'Remove') {
            Uninstall-TestDisplay $state
            $result = 0
        } else {
            $result = Install-TestDisplay $state ($Action -eq 'Approved')
        }
    } finally { $state.Dispose() }
    if ($Action -eq 'Remove') { $machine.DeleteSubKey($statePath, $false) }
    exit $result
} catch {
    Write-Host "Calabi test IDD: $_"
    exit 1
}

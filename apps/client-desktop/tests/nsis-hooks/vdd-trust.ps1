# Pure in-memory fakes. Never open a machine store, registry key or PnP device.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '../../../../tools/win-virtual-display/scripts/test-driver-setup.ps1')
$cert = [pscustomobject]@{ Subject='CN=Calabi Local Test Driver'; Issuer='CN=Calabi Local Test Driver'; RawData=[byte[]](1,2,3) }
$Fingerprint = Get-CertificateHash $cert
$state = [pscustomobject]@{ Keys=@{} }
$state | Add-Member ScriptMethod SetValue { param($k,$v,$type) $this.Keys[$k]=$v }
$state | Add-Member ScriptMethod GetValue { param($k) $this.Keys[$k] }
$state | Add-Member ScriptMethod GetValueNames { @($this.Keys.Keys) }
$state | Add-Member ScriptMethod DeleteValue { param($k,$strict) $this.Keys.Remove($k) }
$state | Add-Member ScriptMethod Flush {}
$stores = @{}
foreach ($name in 'Root','TrustedPublisher') {
    $entry = [pscustomobject]@{ Certificates=[Collections.ArrayList]::new() }
    $entry | Add-Member ScriptMethod Add { param($item) [void]$this.Certificates.Add($item) }
    $entry | Add-Member ScriptMethod Remove { param($item) $this.Certificates.Remove($item) }
    $entry | Add-Member ScriptMethod Close {}
    $stores[$name] = $entry
}
function Get-MachineStore($Name,$Write) { $stores[$Name] }
function Get-TestEnvironment {}
function Read-TestCertificate { $cert }
function Get-AuthenticodeSignature($LiteralPath) { [pscustomobject]@{ Status=$signatureStatus; SignerCertificate=$cert } }
function Invoke-DriverTool($Operation) { [void]$trace.Add($Operation); return $toolResult }
function Require($condition, $message) { if (!$condition) { throw $message } }
function Expect-Failure([scriptblock]$block, [string]$expected) {
    try { & $block } catch { if ("$_" -notlike "*$expected*") { throw }; return }
    throw "Did not reject: $expected"
}
$trace = [Collections.ArrayList]::new()
$signatureStatus = 'Valid'
$toolResult = 0
Require ((Install-TestDisplay $state $false) -eq 10) 'Missing consent did not block import'
Require ($trace.Count -eq 0 -and !$state.Keys.Count) 'Changed system before approval'
$stores.Root.Add($cert)
$toolResult = 1
Expect-Failure { Install-TestDisplay $state $true } 'Driver installation failed'
Require ($stores.Root.Certificates.Count -eq 1 -and !$stores.TrustedPublisher.Certificates.Count) 'Rollback changed pre-existing trust'
Require (!$state.Keys.Count) 'Rollback left ownership'
$toolResult = 11
Expect-Failure { Install-TestDisplay $state $true } 'Driver installation failed'
Require ($state.GetValue('Installed') -eq 1 -and !$stores.TrustedPublisher.Certificates.Count) 'Lost staged cleanup or trust rollback'
$toolResult = 0
Uninstall-TestDisplay $state
Require (!$state.Keys.Count -and $trace[-1] -eq 'uninstall') 'Residual package not cleaned'
$signatureStatus = 'HashMismatch'
Expect-Failure { Install-TestDisplay $state $true } 'catalog signature mismatch'
Require (!$stores.TrustedPublisher.Certificates.Count) 'Catalog failure left trust'
$signatureStatus = 'Valid'
Require ((Install-TestDisplay $state $true) -eq 0) 'Approved setup failed'
Require ((Install-TestDisplay $state $false) -eq 0) 'Trusted reinstall prompted again'
Require ($state.Keys.Count -eq 2) 'Expected driver and one owned store'
$toolResult = 1
Expect-Failure { Uninstall-TestDisplay $state } 'Driver removal failed'
Require ($state.Keys.Count -eq 2) 'Lost ownership on failed uninstall'
$toolResult = 0
Uninstall-TestDisplay $state
Require ($stores.Root.Certificates.Count -eq 1 -and !$stores.TrustedPublisher.Certificates.Count) 'Removed wrong certificate'
Require (!$state.Keys.Count) 'Ownership left after successful uninstall'
$stores.Root.Remove($cert)
$toolResult = 3010
Require ((Install-TestDisplay $state $true) -eq 3010) 'Reboot status lost'
$toolResult = 0
Uninstall-TestDisplay $state
Require (!$stores.Root.Certificates.Count -and !$stores.TrustedPublisher.Certificates.Count) 'New certificates were not both removed'
Write-Host 'PASS consent, rollback, pre-existing trust, reinstall, retry, reboot and cleanup'

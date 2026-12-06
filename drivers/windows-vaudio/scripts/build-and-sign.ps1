# Build, test-sign, and install `omniput-vaudio` on Windows with WDK installed.
# Run from an elevated WDK Developer PowerShell prompt after enabling test signing:
#   bcdedit /set testsigning on   (requires reboot once)

param(
    [string]$OutDir = "$PSScriptRoot\out",
    [string]$CertSubject = "CN=omniput-vaudio-test"
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Write-Host "NOTE: Compile src\driver.cpp into $OutDir\omniput-vaudio.sys using your WDK/VS project (portcls.lib, ntoskrnl.lib, ksguid.lib)."
Copy-Item "$PSScriptRoot\..\omniput-vaudio.inf" "$OutDir\omniput-vaudio.inf" -Force

# 1. Generate catalog (.cat) for Windows 10/11 x64
inf2cat /driver:"$OutDir" /os:10_X64

# 2. Create or reuse local test-signing certificate
$cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object { $_.Subject -eq $CertSubject } | Select-Object -First 1
if (-not $cert) {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $CertSubject -CertStoreLocation Cert:\CurrentUser\My
}

# 3. Sign .sys and .cat
signtool sign /fd SHA256 /s My /n "omniput-vaudio-test" "$OutDir\omniput-vaudio.sys"
signtool sign /fd SHA256 /s My /n "omniput-vaudio-test" "$OutDir\omniput-vaudio.cat"

# 4. Install driver package
pnputil /add-driver "$OutDir\omniput-vaudio.inf" /install

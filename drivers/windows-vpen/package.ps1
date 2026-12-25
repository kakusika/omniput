# Builds and signs the virtual pen driver. Needs Visual Studio and the Windows
# Driver Kit. Leaves vpen.dll, .inf, .cat and .cer in $OutDir.
#
# Every run makes a new certificate whose key cannot be exported and is deleted
# at the end: PCs that trust the certificate trust this one package, and nothing
# can be signed with it afterwards.
param([Parameter(Mandatory)][string]$OutDir)
$ErrorActionPreference = 'Stop'

function Invoke-Tool($Tool) {
    & $Tool @args
    if ($LASTEXITCODE) { throw "$Tool failed: $LASTEXITCODE" }
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$msbuild = & $vswhere -latest -products * -find 'MSBuild\**\Bin\amd64\MSBuild.exe' | Select-Object -First 1
Invoke-Tool $msbuild "$PSScriptRoot\vpen.vcxproj" /p:Configuration=Release /p:Platform=x64 /v:minimal

$OutDir = (New-Item -ItemType Directory -Force $OutDir).FullName
foreach ($name in 'vpen.dll', 'vpen.inf') {
    $file = Get-ChildItem -Recurse "$PSScriptRoot\out", "$PSScriptRoot\obj" -Filter $name | Select-Object -First 1
    Copy-Item $file.FullName $OutDir
}

$kits = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin" -Directory -Filter '10.0.*' | Sort-Object Name -Descending
function Find-Tool($Path) {
    $kits | ForEach-Object { Join-Path $_.FullName $Path } | Where-Object { Test-Path $_ } | Select-Object -First 1
}
$inf2cat = Find-Tool 'x86\inf2cat.exe'
$signtool = Find-Tool 'x64\signtool.exe'

$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=omniput virtual pen' `
    -CertStoreLocation Cert:\CurrentUser\My -KeyExportPolicy NonExportable -NotAfter (Get-Date).AddYears(20)
try {
    Invoke-Tool $signtool sign /fd SHA256 /sha1 $cert.Thumbprint "$OutDir\vpen.dll"
    Invoke-Tool $inf2cat /driver:"$OutDir" /os:10_CO_X64
    Invoke-Tool $signtool sign /fd SHA256 /sha1 $cert.Thumbprint "$OutDir\vpen.cat"
    Export-Certificate -Cert $cert -FilePath "$OutDir\vpen.cer" | Out-Null
} finally {
    Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" -DeleteKey
}
Get-ChildItem $OutDir

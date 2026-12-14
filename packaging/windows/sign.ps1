# Sign Windows programs with Authenticode (signtool), or say why not.
#
#   powershell -File packaging\windows\sign.ps1 file1.exe [file2.exe ...]
#
# The certificate comes from the environment. Nothing set: the files are left
# unsigned and this exits 0 (local and fork builds). Then UAC shows
# "Unknown publisher" for the helper and SmartScreen warns about the setup.
#
#   FOUNDLING_WIN_CERT_THUMBPRINT   SHA-1 thumbprint of a certificate already in
#                                   the Windows certificate store, e.g. one on a
#                                   hardware token or in a cloud HSM whose
#                                   provider is installed (publicly trusted
#                                   code-signing keys must live in hardware since
#                                   2023, so this is the usual case).
#   FOUNDLING_WIN_CERT_PFX_BASE64   or: a .pfx file, base64-encoded (a
#   FOUNDLING_WIN_CERT_PASSWORD     self-signed test certificate, or an older one)
#   FOUNDLING_WIN_TIMESTAMP_URL     RFC 3161 timestamp server
#                                   (default http://timestamp.digicert.com)
#
# Signing services that don't go through signtool's certificate store
# (Azure Trusted Signing, SignPath) replace this script; see docs/packaging.md.

param(
    [Parameter(Mandatory = $true, ValueFromRemainingArguments = $true)]
    [string[]] $Files
)

$ErrorActionPreference = 'Stop'

$thumb = $env:FOUNDLING_WIN_CERT_THUMBPRINT
$pfx64 = $env:FOUNDLING_WIN_CERT_PFX_BASE64
if (-not $thumb -and -not $pfx64) {
    Write-Host "sign.ps1: no certificate configured; leaving unsigned: $($Files -join ', ')"
    exit 0
}

$ts = $env:FOUNDLING_WIN_TIMESTAMP_URL
if (-not $ts) { $ts = 'http://timestamp.digicert.com' }

# signtool comes with the Windows SDK; take the newest x64 one.
$signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
    Sort-Object { [version]($_.Directory.Parent.Name) } -Descending |
    Select-Object -First 1
if (-not $signtool) { throw 'signtool.exe not found (install the Windows SDK)' }

$pfxPath = $null
try {
    $signArgs = @('sign', '/fd', 'SHA256', '/tr', $ts, '/td', 'SHA256', '/d', 'Foundling')
    if ($thumb) {
        $signArgs += @('/sha1', $thumb)
    } else {
        $pfxPath = Join-Path ([IO.Path]::GetTempPath()) ("foundling-sign-" + [guid]::NewGuid() + '.pfx')
        [IO.File]::WriteAllBytes($pfxPath, [Convert]::FromBase64String($pfx64))
        $signArgs += @('/f', $pfxPath)
        if ($env:FOUNDLING_WIN_CERT_PASSWORD) { $signArgs += @('/p', $env:FOUNDLING_WIN_CERT_PASSWORD) }
    }
    foreach ($f in $Files) {
        & $signtool.FullName @signArgs $f
        if ($LASTEXITCODE -ne 0) { throw "signing $f failed" }
        & $signtool.FullName verify /pa $f
        if ($LASTEXITCODE -ne 0) { throw "$f doesn't verify after signing" }
    }
} finally {
    if ($pfxPath) { Remove-Item -Force $pfxPath -ErrorAction SilentlyContinue }
}

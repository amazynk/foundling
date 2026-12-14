# Build Foundling's Windows installer.
#
#   powershell -File packaging\windows\build.ps1 [-Arch x64|arm64]
#
# Needs: the Rust toolchain from rust-toolchain.toml with the MSVC target,
# Visual Studio Build Tools (C++), Inno Setup 6 (ISCC.exe), and, to sign,
# the Windows SDK plus the variables described in sign.ps1.
#
# Output: target\installer\Foundling-<version>-windows-<arch>-setup.exe

param(
    [ValidateSet('x64', 'arm64')]
    [string] $Arch = 'x64'
)

$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
Set-Location $root

$triple = @{ x64 = 'x86_64-pc-windows-msvc'; arm64 = 'aarch64-pc-windows-msvc' }[$Arch]

# The version every crate shares (workspace.package.version).
$meta = cargo metadata --format-version 1 --no-deps | ConvertFrom-Json
$version = ($meta.packages | Where-Object name -eq 'foundling-gui').version
if (-not $version) { throw "can't read the version from cargo metadata" }

# Link the C runtime statically, so no Visual C++ redistributable is needed.
# With an explicit --target this applies to the programs only, not build scripts.
rustup target add $triple
if ($LASTEXITCODE -ne 0) { throw 'rustup target add failed' }
# Preserve spaces in paths and keep user names out of compiled diagnostics.
$originalFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        '-Ctarget-feature=+crt-static'
        "--remap-path-prefix=$HOME=/build"
        "--remap-path-prefix=$root=/build/foundling"
    ) -join [char]31
    # The optional check stays inactive until UPDATE_URL is set.
    cargo build --release --locked --target $triple -p foundling-gui -p foundling-helper -p foundling-cli --features foundling-gui/update-check
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $originalFlags
}

$bin = Join-Path $root "target\$triple\release"
# Signed under cargo's names; the installer renames foundling-gui.exe to
# foundling.exe and foundling.exe to foundling.com (see foundling.iss). The
# signature is inside each file, so it survives the rename.
$exes = 'foundling-gui.exe', 'foundling-helper.exe', 'foundling.exe' | ForEach-Object { Join-Path $bin $_ }
& (Join-Path $PSScriptRoot 'sign.ps1') @exes

$iscc = (Get-Command iscc.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) { $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" }
if (-not (Test-Path $iscc)) { throw 'Inno Setup 6 (ISCC.exe) not found' }
& $iscc "/DAppVersion=$version" "/DArch=$Arch" "/DBinDir=$bin" (Join-Path $PSScriptRoot 'foundling.iss')
if ($LASTEXITCODE -ne 0) { throw 'ISCC failed' }

$setup = Join-Path $root "target\installer\Foundling-$version-windows-$Arch-setup.exe"
& (Join-Path $PSScriptRoot 'sign.ps1') $setup
Write-Host "Built $setup"

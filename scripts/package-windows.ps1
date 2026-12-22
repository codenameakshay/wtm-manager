#Requires -Version 5.1
<#
.SYNOPSIS
    Builds wtm-gui for Windows and packages it into a zip.

.DESCRIPTION
    The Windows counterpart of scripts/package-linux.sh. Writes
    wtm-gui-<version>-x86_64-windows.zip, which holds one folder of the same
    name with wtm-gui.exe, LICENSE-APACHE, LICENSE-MIT and install.ps1, plus
    a .sha256 file beside the zip. Run it on Windows; it does not
    cross-compile.

.PARAMETER Configuration
    release (default) or debug.

.PARAMETER Output
    Directory the zip is written into. A relative path is resolved against
    the repository root. Default: target/package-windows.

.PARAMETER SkipBuild
    Reuse the existing <target>\<configuration>\wtm-gui.exe instead of
    running cargo. The file must already exist and be an x86_64 PE binary.

.EXAMPLE
    scripts\package-windows.ps1

.EXAMPLE
    scripts\package-windows.ps1 -Configuration debug -SkipBuild
#>
[CmdletBinding()]
param(
    [ValidateSet('release', 'debug')]
    [string]$Configuration = 'release',

    [string]$Output = 'target/package-windows',

    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
    throw 'package-windows.ps1 runs on Windows only.'
}

$repoRoot = Split-Path -Parent $PSScriptRoot

function Resolve-RepoPath([string]$Path) {
    if ([System.IO.Path]::IsPathRooted($Path)) {
        return $Path
    }
    return [System.IO.Path]::GetFullPath((Join-Path $repoRoot $Path))
}

# Test-PeMachine: true when $Path is a PE file for the given machine type.
function Test-PeMachine([string]$Path, [int]$Machine) {
    $header = New-Object byte[] 4096
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $read = $stream.Read($header, 0, $header.Length)
    } finally {
        $stream.Dispose()
    }
    if ($read -lt 0x40 -or $header[0] -ne 0x4D -or $header[1] -ne 0x5A) {
        return $false
    }
    $peOffset = [BitConverter]::ToInt32($header, 0x3C)
    if ($peOffset -lt 0 -or $peOffset + 6 -gt $read) {
        return $false
    }
    if ($header[$peOffset] -ne 0x50 -or $header[$peOffset + 1] -ne 0x45 -or
        $header[$peOffset + 2] -ne 0 -or $header[$peOffset + 3] -ne 0) {
        return $false
    }
    return [BitConverter]::ToUInt16($header, $peOffset + 4) -eq $Machine
}

# ---------------------------------------------------------------------------
# Build
#
# Resolve the target dir the way cargo does, since CI and some developer
# setups set CARGO_TARGET_DIR. A relative value is only resolvable when this
# script runs cargo itself, from the repository root.
# ---------------------------------------------------------------------------

$targetDir = Join-Path $repoRoot 'target'
if ($env:CARGO_TARGET_DIR) {
    if ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
        $targetDir = $env:CARGO_TARGET_DIR
    } elseif ($SkipBuild) {
        throw "CARGO_TARGET_DIR=$($env:CARGO_TARGET_DIR) is relative and -SkipBuild is set. Set it to an absolute path, or unset it."
    } else {
        $targetDir = Join-Path $repoRoot $env:CARGO_TARGET_DIR
    }
}

# Release builds of gpui compile shaders with fxc.exe, but gpui only looks on
# PATH and in one fixed SDK version. Point it at the newest installed SDK.
if (-not $SkipBuild -and -not $env:GPUI_FXC_PATH) {
    $sdkBin = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $fxc = Get-ChildItem -Path (Join-Path $sdkBin '10.*\x64\fxc.exe') -ErrorAction SilentlyContinue |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
        Select-Object -First 1
    if ($fxc) {
        $env:GPUI_FXC_PATH = $fxc.FullName
        Write-Host "==> shader compiler $($fxc.FullName)"
    }
}

if (-not $SkipBuild) {
    $cargoArgs = @('build', '-p', 'wtm-gui', '--locked')
    if ($Configuration -eq 'release') {
        $cargoArgs += '--release'
    }
    Write-Host "==> cargo $($cargoArgs -join ' ')"
    Push-Location $repoRoot
    try {
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$binary = Join-Path (Join-Path $targetDir $Configuration) 'wtm-gui.exe'
if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
    throw "$binary does not exist (run without -SkipBuild, or build it first)"
}

# Catch a binary built for another architecture, or a stray file, before it is
# packaged. The Linux script does the same check with the ELF magic bytes.
if (-not (Test-PeMachine -Path $binary -Machine 0x8664)) {
    throw "$binary is not an x86_64 Windows PE binary"
}

# ---------------------------------------------------------------------------
# Version: read from crates/wtm-gui/Cargo.toml, as package-linux.sh does.
# ---------------------------------------------------------------------------

$cargoToml = Join-Path $repoRoot 'crates/wtm-gui/Cargo.toml'
$version = $null
$inPackage = $false
foreach ($line in Get-Content -LiteralPath $cargoToml) {
    if ($line -match '^\[package\]') {
        $inPackage = $true
        continue
    }
    if ($line -match '^\[') {
        $inPackage = $false
    }
    if ($inPackage -and $line -match '^version\s*=\s*"([^"]*)"') {
        $version = $Matches[1]
        break
    }
}
if (-not $version) {
    throw "could not find version = ""..."" in [package] of $cargoToml"
}

Write-Host "==> version $version (from $cargoToml)"

$pkgName = "wtm-gui-$version-x86_64-windows"
$outputDir = Resolve-RepoPath $Output
$zipPath = Join-Path $outputDir "$pkgName.zip"
$shaPath = "$zipPath.sha256"

# ---------------------------------------------------------------------------
# Assemble the zip layout in a scratch directory, then compress it.
# ---------------------------------------------------------------------------

$work = Join-Path ([System.IO.Path]::GetTempPath()) ('wtm-package-' + [guid]::NewGuid().ToString('N'))
$root = Join-Path $work $pkgName

try {
    New-Item -ItemType Directory -Path $root -Force | Out-Null

    Copy-Item -LiteralPath $binary -Destination (Join-Path $root 'wtm-gui.exe')
    Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE-APACHE') -Destination $root
    Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE-MIT') -Destination $root
    Copy-Item -LiteralPath (Join-Path $repoRoot 'scripts/windows/install.ps1') -Destination (Join-Path $root 'install.ps1')

    New-Item -ItemType Directory -Path $outputDir -Force | Out-Null
    if (Test-Path -LiteralPath $zipPath) {
        Remove-Item -LiteralPath $zipPath -Force
    }

    Write-Host "==> writing $zipPath"
    Compress-Archive -LiteralPath $root -DestinationPath $zipPath

    # Same two-space layout as sha256sum, so `sha256sum -c` works on it.
    $hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $line = "$hash  $(Split-Path -Leaf $zipPath)`n"
    [System.IO.File]::WriteAllText($shaPath, $line, (New-Object System.Text.UTF8Encoding $false))
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "==> built $zipPath"
Write-Host "==> built $shaPath"
Write-Host "    install: Expand-Archive '$zipPath' -DestinationPath <dir>; then run <dir>\$pkgName\install.ps1"

#Requires -Version 5.1
<#
.SYNOPSIS
    Install wtm and, optionally, its PowerShell shell integration.

.DESCRIPTION
    The Windows counterpart of install.sh. Checks for Git, skips the install
    when wtm is already present, otherwise installs it with cargo (if cargo is
    on PATH) or the prebuilt-binary installer. Then offers to add
    `wtm init powershell` to your PowerShell profile. Idempotent.

    Windows PowerShell 5.1 (`powershell`) and PowerShell 7 (`pwsh`) have
    separate profiles. Run this with the one you use: only its profile is
    changed.

    See ../reference.md for the full command reference.

.PARAMETER Yes
    Skip the shell-integration confirmation and add it non-interactively.
    Still idempotent: skipped when the profile already mentions wtm.

.EXAMPLE
    pwsh -ExecutionPolicy Bypass -File skills\wtm\scripts\install.ps1 -Yes

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File skills\wtm\scripts\install.ps1 -Yes
#>
[CmdletBinding()]
param(
    [switch]$Yes
)

$ErrorActionPreference = 'Stop'

# Pick up PATH changes made by an installer earlier in this same session.
function Update-SessionPath {
    $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:Path = (@($env:Path, $machine, $user) | Where-Object { $_ }) -join ';'
}

function Test-Command([string]$Name) {
    return [bool](Get-Command $Name -ErrorAction SilentlyContinue)
}

# --- Step 1: git is required ------------------------------------------------

if (-not (Test-Command 'git')) {
    Write-Error "git is required but was not found on PATH. Install Git for Windows first: https://git-scm.com/downloads"
    exit 1
}

# --- Step 2: skip install if wtm is already present -------------------------

if (Test-Command 'wtm') {
    Write-Host "wtm is already installed: $(wtm --version)"
} else {
    # --- Step 3: install via the best available method ----------------------

    if (Test-Command 'cargo') {
        Write-Host 'Installing wtm from the GitHub repository via cargo...'
        cargo install --git https://github.com/codenameakshay/wtm-manager --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo install failed with exit code $LASTEXITCODE" }
    } else {
        Write-Host 'Installing wtm via the prebuilt-binary installer...'
        $installerUrl = 'https://github.com/codenameakshay/wtm-manager/releases/latest/download/wtm-installer.ps1'
        # Run the installer in its own process so its exit code is checked.
        powershell -NoProfile -ExecutionPolicy Bypass -Command "irm '$installerUrl' | iex"
        if ($LASTEXITCODE -ne 0) { throw "the prebuilt-binary installer failed with exit code $LASTEXITCODE" }
    }

    # --- Step 4: verify -----------------------------------------------------

    Update-SessionPath
    if (Test-Command 'wtm') {
        Write-Host "Installed: $(wtm --version)"
    } else {
        Write-Host 'wtm was installed but is not on PATH yet.' -ForegroundColor Yellow
        Write-Host 'Open a new PowerShell window, or add the folder that holds wtm.exe to PATH.' -ForegroundColor Yellow
        Write-Host '  cargo installs to: $env:USERPROFILE\.cargo\bin'
        exit 1
    }
}

# --- Step 5: shell integration (with confirmation) --------------------------

$profilePath = $PROFILE.CurrentUserCurrentHost
$integrationLine = 'wtm init powershell | Out-String | Invoke-Expression'

if ((Test-Path -LiteralPath $profilePath -PathType Leaf) -and
    (Select-String -LiteralPath $profilePath -Pattern 'wtm init' -Quiet)) {
    Write-Host "Shell integration already present in $profilePath; leaving it as-is."
    exit 0
}

$doInstall = $false
if ($Yes) {
    $doInstall = $true
} elseif (-not [Console]::IsInputRedirected) {
    $reply = Read-Host "Add wtm shell integration to $profilePath? [y/N]"
    $doInstall = $reply -match '^(y|yes)$'
} else {
    Write-Host 'Non-interactive shell and -Yes not given; skipping shell integration.'
    Write-Host "To add it later, append this line to ${profilePath}:"
    Write-Host "  $integrationLine"
    exit 0
}

if ($doInstall) {
    $profileDir = Split-Path -Parent $profilePath
    if (-not (Test-Path -LiteralPath $profileDir -PathType Container)) {
        New-Item -ItemType Directory -Path $profileDir -Force | Out-Null
    }
    if (-not (Test-Path -LiteralPath $profilePath -PathType Leaf)) {
        New-Item -ItemType File -Path $profilePath | Out-Null
    }
    Add-Content -LiteralPath $profilePath -Value @(
        '',
        '# wtm shell integration (cd-on-switch, completions)',
        $integrationLine
    ) -Encoding UTF8
    Write-Host "Added shell integration to ${profilePath}:"
    Write-Host "  $integrationLine"
    Write-Host 'Open a new PowerShell window for it to take effect.'
} else {
    Write-Host 'Skipped shell integration. Add it later with:'
    Write-Host "  $integrationLine"
}

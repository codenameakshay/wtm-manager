#Requires -Version 5.1
<#
.SYNOPSIS
    Installs or removes the wtm desktop app for the current user.

.DESCRIPTION
    Copies wtm-gui.exe, which sits next to this script in the release zip, to
    %LOCALAPPDATA%\Programs\wtm\. `wtm app` looks for it there. It also adds a
    Start menu shortcut named "wtm". Neither step needs administrator rights.

    -Uninstall removes exactly those two items. It removes the wtm folder too,
    but only when the folder is empty afterwards.

    Run it from the extracted zip folder:
        powershell -ExecutionPolicy Bypass -File .\install.ps1
        powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall

    Works in Windows PowerShell 5.1 and PowerShell 7.

.PARAMETER Uninstall
    Remove the app and its Start menu shortcut instead of installing them.
#>
[CmdletBinding()]
param(
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'

# Paths come from the environment, not from known-folder lookups, so a test
# can point LOCALAPPDATA and APPDATA at a temp directory.
if (-not $env:LOCALAPPDATA -or -not $env:APPDATA) {
    throw 'LOCALAPPDATA and APPDATA must be set.'
}

$exeName = 'wtm-gui.exe'
$installDir = Join-Path (Join-Path $env:LOCALAPPDATA 'Programs') 'wtm'
$installedExe = Join-Path $installDir $exeName
$startMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
$shortcutPath = Join-Path $startMenuDir 'wtm.lnk'

if ($Uninstall) {
    foreach ($path in @($shortcutPath, $installedExe)) {
        if (Test-Path -LiteralPath $path -PathType Leaf) {
            Remove-Item -LiteralPath $path -Force
            Write-Host "removed $path"
        }
    }
    if (Test-Path -LiteralPath $installDir -PathType Container) {
        $remaining = @(Get-ChildItem -LiteralPath $installDir -Force)
        if ($remaining.Count -eq 0) {
            Remove-Item -LiteralPath $installDir -Force
            Write-Host "removed empty folder $installDir"
        } else {
            Write-Host "kept $installDir (it contains other files)"
        }
    }
    Write-Host 'wtm desktop app uninstalled.'
    return
}

$source = Join-Path $PSScriptRoot $exeName
if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
    throw "$exeName was not found next to install.ps1 ($PSScriptRoot). Extract the whole zip first."
}

New-Item -ItemType Directory -Path $installDir -Force | Out-Null
try {
    Copy-Item -LiteralPath $source -Destination $installedExe -Force
} catch {
    throw "could not copy $exeName to $installDir. If the wtm app is running, close it and run this again. ($($_.Exception.Message))"
}
Write-Host "installed $installedExe"

New-Item -ItemType Directory -Path $startMenuDir -Force | Out-Null
$shell = New-Object -ComObject WScript.Shell
try {
    $shortcut = $shell.CreateShortcut($shortcutPath)
    $shortcut.TargetPath = $installedExe
    $shortcut.WorkingDirectory = $installDir
    $shortcut.IconLocation = "$installedExe,0"
    $shortcut.Description = 'wtm: Git worktree manager'
    $shortcut.Save()
} finally {
    [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
}
Write-Host "added Start menu shortcut $shortcutPath"
Write-Host 'Done. Open "wtm" from the Start menu, or run `wtm app` in a terminal.'

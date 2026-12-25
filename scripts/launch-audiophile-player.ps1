# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 androxylo

<#
.SYNOPSIS
    Launches Audiophile Player in Windows system-tray mode (or opens the running Web Control UI).

.DESCRIPTION
    Resolves audiophile-player.exe from install-receipt.yaml, the portable folder, or
    target\release\audiophile-player.exe, and launches it with `--tray`.
    - When not running: starts in system-tray mode, opens the authenticated Web Control UI once,
      and reports any DAC/config error via a native dialog pointing to player.log.
    - When already running: tray single-instance handoff mints a fresh login nonce and opens the
      running Web Control UI once without disturbing playback or launching a duplicate engine.
#>

$ErrorActionPreference = 'SilentlyContinue'

$repoRoot    = Split-Path -Parent $PSScriptRoot
$receiptPath = Join-Path $repoRoot 'install-receipt.yaml'
$receiptExe  = $null
if (Test-Path -LiteralPath $receiptPath) {
    $receiptRaw = Get-Content -LiteralPath $receiptPath -Raw
    if ($receiptRaw -match "(?m)^exe_path:\s*'?([^'`r`n]+)'?") {
        $cand = $Matches[1].Trim()
        if ($cand -and (Test-Path -LiteralPath $cand)) {
            $receiptExe = $cand
        }
    }
}
$releaseExe = Join-Path $repoRoot 'audiophile-player.exe'
$cargoExe   = Join-Path $repoRoot 'target\release\audiophile-player.exe'
$exePath    = if ($receiptExe) { $receiptExe } elseif (Test-Path -LiteralPath $releaseExe) { $releaseExe } else { $cargoExe }

function Show-PlayerWarning([string]$Message) {
    Add-Type -AssemblyName PresentationFramework
    [System.Windows.MessageBox]::Show(
        $Message,
        "Audiophile Player",
        [System.Windows.MessageBoxButton]::OK,
        [System.Windows.MessageBoxImage]::Warning
    ) | Out-Null
}

if (-not (Test-Path -LiteralPath $exePath)) {
    Show-PlayerWarning "audiophile-player.exe was not found at:`n$exePath`n`nBuild it first with:`ncargo build --release --bin audiophile-player"
    exit 1
}

# Tray mode handles single-instance handoff (opening the running Web UI once), initial browser
# launch, and native error dialogs on DAC/config failures without spawning duplicate browser tabs.
Start-Process -FilePath $exePath -ArgumentList '--tray' -WorkingDirectory $repoRoot
exit 0
